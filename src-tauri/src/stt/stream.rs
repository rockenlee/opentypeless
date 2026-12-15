use std::time::Duration;

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

use super::TranscriptEvent;

pub(super) type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
type Parser = fn(&Value) -> Option<TranscriptEvent>;

/// While recording, a closed stream is an error. Returning Ok(None) on EOF
/// would make every subsequent recv immediately ready in the pipeline's select.
pub(super) async fn recv<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut Option<WebSocketStream<S>>,
    provider: &str,
    parse: Parser,
) -> Result<Option<TranscriptEvent>> {
    let ws = socket
        .as_mut()
        .ok_or_else(|| anyhow!("{provider}: not connected"))?;
    let event = loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Some(event) = parse(&serde_json::from_str(&text)?) {
                    break Some(event);
                }
            }
            Some(Ok(Message::Close(_))) | None => break Some(TranscriptEvent::SpeechEnded),
            Some(Err(e)) => {
                break Some(TranscriptEvent::Error {
                    message: format!("{provider}: {e}"),
                })
            }
            _ => continue,
        }
    };
    match event {
        Some(TranscriptEvent::SpeechEnded) => {
            *socket = None;
            Ok(Some(TranscriptEvent::Error {
                message: format!("{provider}: stream ended while recording"),
            }))
        }
        Some(TranscriptEvent::Error { .. }) => {
            *socket = None;
            Ok(event)
        }
        _ => Ok(event),
    }
}

/// The server may still have the final words buffered when the key is released.
/// Use a single deadline across the write, all trailing frames and the close.
pub(super) async fn finish<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: WebSocketStream<S>,
    provider: &str,
    command: Value,
    parse: Parser,
) -> Result<Option<String>> {
    let mut trailing = String::new();
    let drain = async {
        ws.send(Message::Text(command.to_string())).await?;
        while let Some(frame) = ws.next().await {
            match frame? {
                Message::Text(text) => match parse(&serde_json::from_str(&text)?) {
                    Some(TranscriptEvent::Final { text, .. }) => {
                        if !trailing.is_empty() {
                            trailing.push(' ');
                        }
                        trailing.push_str(&text);
                    }
                    Some(TranscriptEvent::SpeechEnded) => break,
                    Some(TranscriptEvent::Error { message }) => {
                        anyhow::bail!("{provider}: {message}")
                    }
                    _ => {}
                },
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = ws.close(None).await;
        Ok(())
    };
    let outcome = tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "{provider}: timed out waiting for final transcript"
            ))
        });
    if let Err(e) = outcome {
        if trailing.is_empty() {
            return Err(e);
        }
        // Already confirmed segments are still useful after a network interruption.
        tracing::warn!("{provider}: stream ended after partial finalization: {e}");
    }
    Ok((!trailing.is_empty()).then_some(trailing))
}
