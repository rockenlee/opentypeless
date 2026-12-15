use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{mpsc as sync_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CaptureState {
    Idle,
    Recording,
}

#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub chunk_duration_ms: u32,
    /// Preferred input device name (as reported by `Device::name()`). Empty =
    /// use the system default input. Lets the user pin a specific mic — chiefly
    /// the built-in one, so recording doesn't force AirPods into low-quality
    /// HFP mode and degrade music playback.
    pub preferred_input_device: String,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 16000,
            channels: 1,
            chunk_duration_ms: 20,
            preferred_input_device: String::new(),
        }
    }
}

/// List the names of available input devices. Used by the frontend mic picker.
pub fn list_input_device_names() -> Vec<String> {
    let host = cpal::default_host();
    match host.input_devices() {
        Ok(devices) => devices.filter_map(|d| d.name().ok()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Maximum audio buffer size in samples before we stop accumulating.
/// ~24 MB of i16 samples ≈ 12.5 min at 16kHz mono, matching the STT provider limits.
const MAX_BUFFER_SAMPLES: usize = 12 * 1024 * 1024;

// Some devices report play() success after sleep but never invoke the input callback.
// Leave room within start()'s five-second deadline for device discovery and teardown.
const START_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_CHUNK_TIMEOUTS: [Duration; 2] = [Duration::from_secs(1), Duration::from_millis(1500)];
const REOPEN_DELAY: Duration = Duration::from_millis(100);
type AudioQueue = (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>);
type FirstChunkSignal = sync_mpsc::SyncSender<Result<(), String>>;

/// Handle to control audio capture running on a dedicated thread.
/// Only channels and shared volume leave the driver thread.
pub struct AudioCaptureHandle {
    // Dropping these together closes the audio queue and releases the driver thread.
    running: Option<(mpsc::Sender<Vec<u8>>, sync_mpsc::Sender<()>)>,
    volume: Arc<Mutex<f32>>,
}

impl AudioCaptureHandle {
    /// Return only after the first complete PCM chunk is queued for the caller.
    pub async fn start(config: AudioConfig) -> Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        let (stop_tx, stop_rx) = sync_mpsc::channel::<()>();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<AudioQueue, String>>();
        let deadline = Instant::now() + START_TIMEOUT;
        let volume = Arc::new(Mutex::new(0.0f32));
        let vol_clone = volume.clone();

        // Audio capture must run on a dedicated OS thread because cpal::Stream is !Send
        std::thread::spawn(move || {
            let (stream, queue) =
                match start_stream(&stop_rx, deadline, FIRST_CHUNK_TIMEOUTS, |tx, first| {
                    open_stream(&config, tx, vol_clone.clone(), first, &stop_rx)
                }) {
                    Ok(started) => started,
                    Err(e) => {
                        tracing::error!("Audio capture startup failed: {e:#}");
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                        return;
                    }
                };

            // If the caller timed out while opening the device, tear down immediately.
            if ready_tx.send(Ok(queue)).is_ok() {
                let _ = stop_rx.recv();
            }
            drop(stream);
            tracing::info!("Audio capture stopped");
        });

        let (sender, audio_rx) = match tokio::time::timeout(START_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(queue))) => queue,
            Ok(Ok(Err(message))) => return Err(anyhow!(message)),
            Err(_) => {
                return Err(anyhow!("Audio capture did not start within 5 seconds"));
            }
            Ok(Err(_)) => {
                return Err(anyhow!("Audio capture thread exited before starting"));
            }
        };

        Ok((
            Self {
                running: Some((sender, stop_tx)),
                volume,
            },
            audio_rx,
        ))
    }

    pub fn stop(&mut self) {
        // Invalidate even a lingering driver callback before stopping the stream.
        self.running = None;
        *self.volume.lock().unwrap_or_else(|e| e.into_inner()) = 0.0;
    }

    pub fn get_volume(&self) -> f32 {
        *self.volume.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn state(&self) -> CaptureState {
        if self.running.is_some() {
            CaptureState::Recording
        } else {
            CaptureState::Idle
        }
    }
}

struct ProcessContext {
    device_sample_rate: u32,
    device_channels: u16,
    target_rate: u32,
    target_channels: u16,
    samples_per_chunk: usize,
    buffer: Vec<i16>,
    volume: Arc<Mutex<f32>>,
    sender: mpsc::WeakSender<Vec<u8>>,
    first_chunk: Option<FirstChunkSignal>,
}

fn process_input_samples(samples: &[f32], ctx: &mut ProcessContext) {
    if samples.is_empty() {
        return;
    }

    let Some(sender) = ctx.sender.upgrade() else {
        return;
    };

    // Calculate RMS volume from raw data
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    if let Ok(mut v) = ctx.volume.lock() {
        *v = rms.min(1.0);
    }

    // Convert to mono if needed
    let mono = if ctx.device_channels > ctx.target_channels {
        to_mono(samples, ctx.device_channels)
    } else {
        samples.to_vec()
    };

    // Downsample to target rate if needed
    let resampled = if ctx.device_sample_rate != ctx.target_rate {
        downsample(&mono, ctx.device_sample_rate, ctx.target_rate)
    } else {
        mono
    };

    // Convert f32 to i16 PCM and buffer
    let buf = &mut ctx.buffer;
    for &sample in &resampled {
        if buf.len() >= MAX_BUFFER_SAMPLES {
            break;
        }
        let s = (sample * 32767.0).clamp(-32768.0, 32767.0) as i16;
        buf.push(s);
    }

    // Send complete chunks
    while buf.len() >= ctx.samples_per_chunk {
        let chunk: Vec<i16> = buf.drain(..ctx.samples_per_chunk).collect();
        let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
        // Real silence is valid PCM. Signal only after enqueueing, leaving the
        // first chunk in the stream for STT and never blocking the audio thread.
        if sender.try_send(bytes).is_ok() {
            if let Some(first_chunk) = ctx.first_chunk.take() {
                let _ = first_chunk.try_send(Ok(()));
            }
        }
    }
}

/// Downsample audio from `from_rate` to `to_rate` (simple linear interpolation, mono).
fn downsample(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate {
        return samples.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = (samples.len() as f64 / ratio) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_idx = i as f64 * ratio;
        let idx = src_idx as usize;
        let frac = src_idx - idx as f64;
        let s = if idx + 1 < samples.len() {
            samples[idx] as f64 * (1.0 - frac) + samples[idx + 1] as f64 * frac
        } else {
            samples[idx.min(samples.len() - 1)] as f64
        };
        out.push(s as f32);
    }
    out
}

/// Mix multi-channel audio down to mono by averaging channels.
fn to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }
    let ch = channels as usize;
    samples
        .chunks(ch)
        .map(|frame| frame.iter().sum::<f32>() / ch as f32)
        .collect()
}

/// Each attempt has its own queue. A late callback from a timed-out device must
/// never signal readiness or send audio into the replacement stream.
fn start_stream<S>(
    stop: &sync_mpsc::Receiver<()>,
    deadline: Instant,
    timeouts: [Duration; 2],
    mut open: impl FnMut(mpsc::WeakSender<Vec<u8>>, FirstChunkSignal) -> Result<S>,
) -> Result<(S, AudioQueue)> {
    let mut attempt = |timeout: Duration| {
        if Instant::now() >= deadline
            || !matches!(stop.try_recv(), Err(sync_mpsc::TryRecvError::Empty))
        {
            return Err(anyhow!("Audio capture startup cancelled"));
        }
        let (tx, rx) = mpsc::channel(200);
        let (first_tx, first_rx) = sync_mpsc::sync_channel(1);
        let stream = open(tx.downgrade(), first_tx)?;
        let timeout = timeout.min(deadline.saturating_duration_since(Instant::now()));
        let error = match first_rx.recv_timeout(timeout) {
            Ok(Ok(())) => return Ok((stream, (tx, rx))),
            Ok(Err(message)) => anyhow!(message),
            Err(sync_mpsc::RecvTimeoutError::Timeout) => {
                anyhow!("No microphone audio received within {timeout:?}")
            }
            Err(sync_mpsc::RecvTimeoutError::Disconnected) => {
                anyhow!("Input stream closed before delivering audio")
            }
        };
        // The driver can take time to pause. Invalidate the callback first.
        drop((tx, rx));
        drop(stream);
        Err(error)
    };

    attempt(timeouts[0]).or_else(|error| {
        tracing::warn!("Microphone startup failed: {error:#}. Reopening the input device once");
        match stop.recv_timeout(REOPEN_DELAY) {
            Err(sync_mpsc::RecvTimeoutError::Timeout) => attempt(timeouts[1])
                .map_err(|e| anyhow!("Microphone failed after reopening: {e:#}")),
            _ => Err(anyhow!("Audio capture startup cancelled")),
        }
    })
}

struct InputStream(cpal::Stream);

impl Drop for InputStream {
    fn drop(&mut self) {
        // Explicitly stop CoreAudio on every exit, including a failed first attempt.
        let _ = self.0.pause();
    }
}

fn open_stream(
    config: &AudioConfig,
    sender: mpsc::WeakSender<Vec<u8>>,
    volume: Arc<Mutex<f32>>,
    first_chunk: FirstChunkSignal,
    stop: &sync_mpsc::Receiver<()>,
) -> Result<InputStream> {
    let host = cpal::default_host();
    // Prefer the user-pinned device by name; fall back to the system default if
    // it's unset or not currently present (e.g. the chosen mic was unplugged).
    let device = {
        let preferred = config.preferred_input_device.trim();
        let by_name = if preferred.is_empty() {
            None
        } else {
            host.input_devices()
                .ok()
                .and_then(|mut ds| ds.find(|d| d.name().map(|n| n == preferred).unwrap_or(false)))
        };
        match by_name {
            Some(d) => d,
            None => {
                if !preferred.is_empty() {
                    tracing::warn!(
                        "Preferred input device '{}' not found — using system default",
                        preferred
                    );
                }
                host.default_input_device()
                    .ok_or_else(|| anyhow::anyhow!("No input device available"))?
            }
        }
    };

    tracing::info!("Using input device: {:?}", device.name());

    // Use the device's default config instead of forcing 16kHz mono
    let default_config = device.default_input_config()?;
    let device_sample_rate = default_config.sample_rate().0;
    let device_channels = default_config.channels();

    tracing::info!(
        "Device default config: {}Hz, {} channels, format: {:?}",
        device_sample_rate,
        device_channels,
        default_config.sample_format()
    );

    let stream_config = cpal::StreamConfig {
        channels: device_channels,
        sample_rate: cpal::SampleRate(device_sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let target_rate = config.sample_rate;
    let target_channels = config.channels;
    let samples_per_chunk = (target_rate * config.chunk_duration_ms / 1000) as usize;
    if samples_per_chunk == 0 || samples_per_chunk > MAX_BUFFER_SAMPLES {
        return Err(anyhow!("Invalid audio chunk size: {samples_per_chunk}"));
    }

    let mut ctx = ProcessContext {
        device_sample_rate,
        device_channels,
        target_rate,
        target_channels,
        samples_per_chunk,
        buffer: Vec::with_capacity(samples_per_chunk),
        volume,
        sender,
        first_chunk: Some(first_chunk.clone()),
    };
    let on_error = move |err: cpal::StreamError| {
        tracing::error!("Audio capture error: {err}");
        let _ = first_chunk.try_send(Err(err.to_string()));
    };

    let stream = match default_config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &stream_config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                process_input_samples(data, &mut ctx);
            },
            on_error,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            &stream_config,
            move |data: &[i16], _: &cpal::InputCallbackInfo| {
                let samples: Vec<f32> = data.iter().map(|s| *s as f32 / i16::MAX as f32).collect();
                process_input_samples(&samples, &mut ctx);
            },
            on_error,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_input_stream(
            &stream_config,
            move |data: &[u16], _: &cpal::InputCallbackInfo| {
                let samples: Vec<f32> = data
                    .iter()
                    .map(|s| (*s as f32 - 32768.0) / 32768.0)
                    .collect();
                process_input_samples(&samples, &mut ctx);
            },
            on_error,
            None,
        )?,
        sample_format => {
            return Err(anyhow!(
                "Unsupported input sample format: {sample_format:?}"
            ));
        }
    };

    let stream = InputStream(stream);
    if !matches!(stop.try_recv(), Err(sync_mpsc::TryRecvError::Empty)) {
        return Err(anyhow!("Audio capture startup cancelled"));
    }
    stream.0.play()?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(sender: mpsc::WeakSender<Vec<u8>>, first_chunk: FirstChunkSignal) -> ProcessContext {
        ProcessContext {
            device_sample_rate: 16000,
            device_channels: 1,
            target_rate: 16000,
            target_channels: 1,
            samples_per_chunk: 320,
            buffer: Vec::new(),
            volume: Arc::new(Mutex::new(0.0)),
            sender,
            first_chunk: Some(first_chunk),
        }
    }

    #[test]
    fn waits_for_a_complete_chunk_and_preserves_silence() {
        let (tx, mut rx) = mpsc::channel(2);
        let (first, ready) = sync_mpsc::sync_channel(1);
        let mut ctx = context(tx.downgrade(), first);
        process_input_samples(&[], &mut ctx);
        process_input_samples(&[0.0; 319], &mut ctx);
        assert!(matches!(
            ready.try_recv(),
            Err(sync_mpsc::TryRecvError::Empty)
        ));
        process_input_samples(&[0.0], &mut ctx);
        assert_eq!(ready.try_recv(), Ok(Ok(())));
        assert_eq!(rx.try_recv().unwrap(), vec![0; 640]);

        process_input_samples(&[1.0; 320], &mut ctx);
        assert!(ready.try_recv().is_err());
        assert_eq!(rx.try_recv().unwrap(), i16::MAX.to_le_bytes().repeat(320));
    }

    #[test]
    fn missing_first_chunk_reopens_and_isolates_the_old_callback() {
        let (stop_tx, stop) = sync_mpsc::channel();
        let mut stale = None;
        let mut attempts = 0;
        let (mut ctx, (tx, mut rx)) = start_stream(
            &stop,
            Instant::now() + START_TIMEOUT,
            [Duration::ZERO; 2],
            |sender, first| {
                attempts += 1;
                let mut ctx = context(sender.clone(), first);
                if attempts == 1 {
                    stale = Some(sender);
                } else {
                    assert!(stale.as_ref().unwrap().upgrade().is_none());
                    process_input_samples(&[1.0; 320], &mut ctx);
                }
                Ok(ctx)
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(rx.try_recv().unwrap(), i16::MAX.to_le_bytes().repeat(320));
        let mut handle = AudioCaptureHandle {
            running: Some((tx, stop_tx)),
            volume: ctx.volume.clone(),
        };
        assert_eq!(handle.state(), CaptureState::Recording);
        handle.stop();
        process_input_samples(&[1.0; 320], &mut ctx);
        assert_eq!(handle.state(), CaptureState::Idle);
        assert_eq!(handle.get_volume(), 0.0);
        assert_eq!(stop.try_recv(), Err(sync_mpsc::TryRecvError::Disconnected));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn repeated_stalls_fail_after_one_retry() {
        let (_stop, stop) = sync_mpsc::channel();
        let mut attempts = 0;
        let result = start_stream(
            &stop,
            Instant::now() + START_TIMEOUT,
            [Duration::ZERO; 2],
            |_, first| {
                attempts += 1;
                Ok(first)
            },
        );
        assert_eq!(attempts, 2);
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("No microphone audio"));
    }

    #[test]
    fn cancellation_prevents_reopening() {
        let (cancel, stop) = sync_mpsc::channel();
        let mut attempts = 0;
        let result = start_stream(
            &stop,
            Instant::now() + START_TIMEOUT,
            FIRST_CHUNK_TIMEOUTS,
            |_, first| {
                attempts += 1;
                cancel.send(()).unwrap();
                first.try_send(Err("device disconnected".into())).unwrap();
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }
}
