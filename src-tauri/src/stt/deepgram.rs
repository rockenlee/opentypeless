use anyhow::Result;
use async_trait::async_trait;
use futures_util::SinkExt;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::stream::{self, WsStream};
use super::{SttConfig, SttProvider, TranscriptEvent};

pub struct DeepgramProvider {
    ws: Option<WsStream>,
}

impl Default for DeepgramProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DeepgramProvider {
    pub fn new() -> Self {
        Self { ws: None }
    }

    fn build_url(config: &SttConfig) -> String {
        let lang = config.language.as_deref().unwrap_or("multi");
        format!(
            "wss://api.deepgram.com/v1/listen?\
             model=nova-3&\
             smart_format={}&\
             language={}&\
             punctuate=true&\
             utterances=true&\
             interim_results=true&\
             endpointing=150&\
             encoding=linear16&\
             sample_rate={}&\
             channels=1",
            config.smart_format, lang, config.sample_rate
        )
    }

    fn parse(v: &serde_json::Value) -> Option<TranscriptEvent> {
        match v["type"].as_str() {
            Some("Metadata") => return Some(TranscriptEvent::SpeechEnded),
            Some("Error") => {
                return Some(TranscriptEvent::Error {
                    message: v["message"].as_str().unwrap_or("Unknown error").to_string(),
                })
            }
            _ => {}
        }

        let alternative = &v["channel"]["alternatives"][0];
        let text = alternative["transcript"].as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        // speech_final marks an utterance boundary. Its is_final segment
        // still contains real words and must be delivered to the pipeline.
        if v["is_final"].as_bool() == Some(true) {
            Some(TranscriptEvent::Final {
                text: text.to_string(),
                confidence: alternative["confidence"].as_f64().unwrap_or(0.0) as f32,
            })
        } else {
            Some(TranscriptEvent::Partial {
                text: text.to_string(),
            })
        }
    }
}

#[async_trait]
impl SttProvider for DeepgramProvider {
    async fn connect(&mut self, config: &SttConfig) -> Result<()> {
        let url = Self::build_url(config);
        let request = http::Request::builder()
            .uri(&url)
            .header("Authorization", format!("Token {}", config.api_key))
            .header("Host", "api.deepgram.com")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .body(())?;

        let (ws, _) = connect_async(request).await?;
        self.ws = Some(ws);
        tracing::info!("Deepgram WebSocket connected");
        Ok(())
    }

    async fn send_audio(&mut self, chunk: &[u8]) -> Result<()> {
        if let Some(ws) = &mut self.ws {
            ws.send(Message::Binary(chunk.to_vec())).await?;
        }
        Ok(())
    }

    async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>> {
        stream::recv(&mut self.ws, "Deepgram", Self::parse).await
    }

    async fn disconnect(&mut self) -> Result<Option<String>> {
        let Some(ws) = self.ws.take() else {
            return Ok(None);
        };
        let command = serde_json::json!({"type":"CloseStream"});
        stream::finish(ws, "Deepgram", command, Self::parse).await
    }

    fn name(&self) -> &str {
        "Deepgram Nova-3"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;
    use tokio::io::DuplexStream;
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

    async fn socket_pair() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
        let (client, server) = tokio::io::duplex(4096);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            WebSocketStream::from_raw_socket(server, Role::Server, None).await,
        )
    }

    fn result(text: &str, is_final: bool, speech_final: bool) -> serde_json::Value {
        json!({
            "type": "Results",
            "is_final": is_final,
            "speech_final": speech_final,
            "channel": {"alternatives": [{"transcript": text, "confidence": 0.98}]}
        })
    }

    #[test]
    fn endpoint_keeps_final_text_and_confidence() {
        let frame = result("api-server", true, true);
        assert!(matches!(DeepgramProvider::parse(&frame),
            Some(TranscriptEvent::Final { text, confidence }) if text == "api-server" && confidence == 0.98));
        assert!(DeepgramProvider::parse(&result("", true, true)).is_none());
    }

    #[tokio::test]
    async fn stop_collects_buffered_finals_once_through_metadata() {
        let (client, mut server) = socket_pair().await;
        let command = json!({"type":"CloseStream"});
        let peer = async {
            let frame = server.next().await.unwrap().unwrap();
            assert_eq!(frame, Message::Text(command.to_string()));
            for frame in [
                result("interim", false, false),
                result("IP 是", true, false),
                result("10.0.0.1", true, true),
                json!({"type":"Metadata"}),
            ] {
                server.send(Message::Text(frame.to_string())).await.unwrap();
            }
        };
        let drain = stream::finish(client, "Deepgram", command.clone(), DeepgramProvider::parse);
        let (_, text) = tokio::join!(peer, drain);
        assert_eq!(text.unwrap().as_deref(), Some("IP 是 10.0.0.1"));
    }

    #[tokio::test]
    async fn unexpected_close_ends_receiving_instead_of_spinning() {
        let (client, mut server) = socket_pair().await;
        let mut socket = Some(client);
        server.close(None).await.unwrap();
        let event = stream::recv(&mut socket, "Deepgram", DeepgramProvider::parse)
            .await
            .unwrap();
        assert!(matches!(event, Some(TranscriptEvent::Error { .. })));
        assert!(socket.is_none());
    }
}
