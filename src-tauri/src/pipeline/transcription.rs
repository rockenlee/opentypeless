use crate::stt::{SttProvider, TranscriptEvent};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, Notify};
use tokio::time::{sleep, timeout, Instant};

const MAX_AUDIO_GAP: Duration = Duration::from_secs(4);

async fn send(provider: &mut dyn SttProvider, data: &[u8]) -> Result<()> {
    timeout(Duration::from_secs(5), provider.send_audio(data))
        .await
        .context("Speech recognition audio upload timed out")?
}

/// All transcript data belongs to this task. Dropping the task discards the
/// take without issuing the batch request in disconnect().
pub(super) async fn transcribe(
    mut provider: Box<dyn SttProvider>,
    mut audio: mpsc::Receiver<Vec<u8>>,
    finalize: Arc<Notify>,
    mut emit: impl FnMut(&str, &str),
) -> Result<String> {
    let mut text = String::new();
    let gap = sleep(MAX_AUDIO_GAP);
    tokio::pin!(gap);
    loop {
        tokio::select! {
            biased;
            _ = finalize.notified() => {
                // Stop accepting new callbacks, but keep the first and last packets.
                audio.close();
                while let Some(chunk) = audio.recv().await {
                    send(provider.as_mut(), &chunk).await?;
                }
                break;
            }
            // EOF can arrive between polling the stop signal and this branch.
            // Wait for explicit finalization, or the gap deadline on a real fault.
            Some(chunk) = audio.recv() => {
                send(provider.as_mut(), &chunk).await?;
                gap.as_mut().reset(Instant::now() + MAX_AUDIO_GAP);
            }
            _ = &mut gap => anyhow::bail!("Microphone stopped delivering audio. Check the input device and try again."),
            event = provider.recv_transcript() => match event? {
                Some(TranscriptEvent::Partial {text}) => emit("stt:partial", &text),
                Some(TranscriptEvent::Final {text: segment, ..}) => {
                    text.push_str(&segment);
                    text.push(' ');
                    emit("stt:final", &text);
                }
                Some(TranscriptEvent::Error {message}) => anyhow::bail!("{message}"),
                None => anyhow::bail!("Speech recognition stream closed"),
                _ => {}
            }
        }
    }
    if let Some(tail) = provider.disconnect().await? {
        text.push_str(&tail);
        emit("stt:final", &text);
    }
    Ok(text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stt::SttConfig;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct TestProvider {
        finalized: Arc<AtomicBool>,
        packets: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl SttProvider for TestProvider {
        async fn connect(&mut self, _: &SttConfig) -> Result<()> {
            Ok(())
        }
        async fn send_audio(&mut self, data: &[u8]) -> Result<()> {
            anyhow::ensure!(!data.is_empty(), "upload failed");
            self.packets.extend_from_slice(data);
            Ok(())
        }
        async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>> {
            std::future::pending().await
        }
        async fn disconnect(&mut self) -> Result<Option<String>> {
            self.finalized.store(true, Ordering::SeqCst);
            Ok(Some(String::from_utf8(self.packets.clone())?))
        }
        fn name(&self) -> &str {
            "offline"
        }
    }

    #[tokio::test]
    async fn fast_stop_drains_queued_audio_exactly_once() {
        let (tx, rx) = mpsc::channel(2);
        tx.try_send(b"first ".to_vec()).unwrap();
        tx.try_send(b"last".to_vec()).unwrap();
        let stop = Arc::new(Notify::new());
        stop.notify_one();
        let result = transcribe(Box::<TestProvider>::default(), rx, stop, |_, _| {}).await;
        assert_eq!(result.unwrap(), "first last");
        assert!(tx.is_closed());
    }

    #[tokio::test]
    async fn stop_and_channel_close_can_race_without_losing_audio() {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(b"test".to_vec()).unwrap();
        let stop = Arc::new(Notify::new());
        let task = tokio::spawn(transcribe(
            Box::<TestProvider>::default(),
            rx,
            stop.clone(),
            |_, _| {},
        ));
        drop(tx);
        tokio::task::yield_now().await;
        stop.notify_one();
        assert_eq!(task.await.unwrap().unwrap(), "test");
    }

    #[tokio::test]
    async fn stalled_device_does_not_finalize_empty_batch_or_hang() {
        let (_tx, rx) = mpsc::channel(1);
        let provider = TestProvider::default();
        let finalized = provider.finalized.clone();
        let task = transcribe(Box::new(provider), rx, Arc::default(), |_, _| {});
        let err = timeout(MAX_AUDIO_GAP + Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("Microphone stopped"));
        assert!(!finalized.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn send_failure_is_not_silence() {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Vec::new()).unwrap();
        let err = transcribe(
            Box::<TestProvider>::default(),
            rx,
            Arc::default(),
            |_, _| {},
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "upload failed");
    }

    #[tokio::test]
    async fn cancelled_take_never_submits_or_contaminates_next_take() {
        let (tx, rx) = mpsc::channel(1);
        let old = TestProvider::default();
        let finalized = old.finalized.clone();
        tx.try_send(b"old".to_vec()).unwrap();
        let task = super::super::ScopedTask(tokio::spawn(transcribe(
            Box::new(old),
            rx,
            Arc::default(),
            |_, _| {},
        )));
        tokio::task::yield_now().await;
        drop(task);
        timeout(Duration::from_secs(1), tx.closed()).await.unwrap();
        assert!(!finalized.load(Ordering::SeqCst));
        let (new_tx, new_rx) = mpsc::channel(1);
        new_tx.try_send(b"new".to_vec()).unwrap();
        let stop = Arc::new(Notify::new());
        stop.notify_one();
        assert_eq!(
            transcribe(Box::<TestProvider>::default(), new_rx, stop, |_, _| {})
                .await
                .unwrap(),
            "new"
        );
    }
}
