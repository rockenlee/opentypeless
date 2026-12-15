use anyhow::Result;
use async_trait::async_trait;
use futures_util::SinkExt;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::stream::{self, WsStream};
use super::{SttConfig, SttProvider, TranscriptEvent};

pub struct AssemblyAiProvider {
    ws: Option<WsStream>,
}

impl Default for AssemblyAiProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl AssemblyAiProvider {
    pub fn new() -> Self {
        Self { ws: None }
    }

    fn build_url(config: &SttConfig) -> String {
        format!(
            "wss://streaming.assemblyai.com/v3/ws?\
             sample_rate={}&\
             format_turns=true",
            config.sample_rate
        )
    }

    fn parse(v: &serde_json::Value) -> Option<TranscriptEvent> {
        match v["type"].as_str()? {
            "Turn" => {
                let text = v["transcript"].as_str()?.trim();
                if text.is_empty() {
                    return None;
                }
                // Formatted interim turns are revisions, not new segments.
                if v["turn_is_formatted"].as_bool() == Some(true)
                    && v["end_of_turn"].as_bool() == Some(true)
                {
                    Some(TranscriptEvent::Final {
                        text: text.to_string(),
                        confidence: 1.0,
                    })
                } else {
                    Some(TranscriptEvent::Partial {
                        text: text.to_string(),
                    })
                }
            }
            "Termination" => Some(TranscriptEvent::SpeechEnded),
            "Error" => Some(TranscriptEvent::Error {
                message: v["error"].as_str().unwrap_or("Unknown error").to_string(),
            }),
            _ => None,
        }
    }
}

#[async_trait]
impl SttProvider for AssemblyAiProvider {
    async fn connect(&mut self, config: &SttConfig) -> Result<()> {
        let url = Self::build_url(config);
        let request = http::Request::builder()
            .uri(&url)
            .header("Authorization", &config.api_key)
            .header("Host", "streaming.assemblyai.com")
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
        tracing::info!("AssemblyAI WebSocket connected");
        Ok(())
    }

    async fn send_audio(&mut self, chunk: &[u8]) -> Result<()> {
        if let Some(ws) = &mut self.ws {
            ws.send(Message::Binary(chunk.to_vec())).await?;
        }
        Ok(())
    }

    async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>> {
        stream::recv(&mut self.ws, "AssemblyAI", Self::parse).await
    }

    async fn disconnect(&mut self) -> Result<Option<String>> {
        let Some(ws) = self.ws.take() else {
            return Ok(None);
        };
        let command = serde_json::json!({"type":"Terminate"});
        stream::finish(ws, "AssemblyAI", command, Self::parse).await
    }

    fn name(&self) -> &str {
        "AssemblyAI"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_interim_is_not_appended_as_a_second_final() {
        let mut turn = serde_json::json!({
            "type": "Turn", "turn_is_formatted": true, "end_of_turn": false, "transcript": "hello"
        });
        assert!(matches!(
            AssemblyAiProvider::parse(&turn),
            Some(TranscriptEvent::Partial { .. })
        ));
        turn["end_of_turn"] = true.into();
        assert!(matches!(
            AssemblyAiProvider::parse(&turn),
            Some(TranscriptEvent::Final { .. })
        ));
    }
}
