use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::stream::{self, WsStream};
use super::{SttConfig, SttProvider, TranscriptEvent};

const WS_ENDPOINT: &str = "wss://dashscope.aliyuncs.com/api-ws/v1/inference";
const CONNECT_TIMEOUT_SECS: u64 = 10;
const TASK_START_TIMEOUT_SECS: u64 = 8;
const RECV_TIMEOUT_SECS: u64 = 10;

pub struct DashscopeStreamProvider {
    ws: Option<WsStream>,
    task_id: String,
}

impl Default for DashscopeStreamProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DashscopeStreamProvider {
    pub fn new() -> Self {
        Self {
            ws: None,
            task_id: String::new(),
        }
    }

    fn new_task_id() -> String {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        format!("{:010}{:09}", d.as_secs(), d.subsec_nanos())
    }

    fn parse(v: &serde_json::Value) -> Option<TranscriptEvent> {
        match v["header"]["event"].as_str()? {
            "result-generated" => {
                let sentence = &v["payload"]["output"]["sentence"];
                let text = sentence["text"].as_str()?.trim();
                if text.is_empty() {
                    return None;
                }
                if sentence["sentence_end"].as_bool() == Some(true) {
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
            "task-finished" => Some(TranscriptEvent::SpeechEnded),
            "task-failed" => Some(TranscriptEvent::Error {
                message: v["header"]["error_message"]
                    .as_str()
                    .unwrap_or("DashScope 任务失败")
                    .to_string(),
            }),
            _ => None,
        }
    }
}

#[async_trait]
impl SttProvider for DashscopeStreamProvider {
    async fn connect(&mut self, config: &SttConfig) -> Result<()> {
        if config.api_key.is_empty() {
            anyhow::bail!("DashScope 实时转写: API key 为空");
        }

        let request = http::Request::builder()
            .uri(WS_ENDPOINT)
            .header("Authorization", format!("bearer {}", config.api_key))
            .header("Host", "dashscope.aliyuncs.com")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .body(())?;

        let mut ws = tokio::time::timeout(
            std::time::Duration::from_secs(CONNECT_TIMEOUT_SECS),
            connect_async(request),
        )
        .await
        .map_err(|_| anyhow!("DashScope WebSocket 连接超时 ({}s)", CONNECT_TIMEOUT_SECS))?
        .map_err(|e| anyhow!("DashScope WebSocket 连接失败: {}", e))?
        .0;

        let task_id = Self::new_task_id();

        let mut parameters = serde_json::json!({
            "format": "pcm",
            "sample_rate": config.sample_rate,
            "enable_punctuation_prediction": true,
            "enable_inverse_text_normalization": true,
        });

        if let Some(lang) = config.language.as_deref() {
            if !lang.is_empty() && lang != "multi" {
                parameters["language_hints"] = serde_json::json!([lang]);
            }
        }

        let run_task = serde_json::json!({
            "header": {
                "action": "run-task",
                "task_id": task_id,
                "streaming": "duplex"
            },
            "payload": {
                "task_group": "audio",
                "task": "asr",
                "function": "recognition",
                "model": "paraformer-realtime-v2",
                "parameters": parameters,
                "input": {}
            }
        });

        ws.send(Message::Text(run_task.to_string()))
            .await
            .map_err(|e| anyhow!("DashScope: 发送 run-task 失败: {}", e))?;

        // Wait for task-started with a hard timeout
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(TASK_START_TIMEOUT_SECS);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                anyhow::bail!(
                    "DashScope: 等待 task-started 超时 ({}s)",
                    TASK_START_TIMEOUT_SECS
                );
            }
            match tokio::time::timeout(remaining, ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let v: serde_json::Value = serde_json::from_str(&text)
                        .map_err(|e| anyhow!("DashScope: JSON 解析失败: {}", e))?;
                    match v["header"]["event"].as_str().unwrap_or("") {
                        "task-started" => {
                            tracing::info!("DashScope 实时流: 任务已启动 ({})", task_id);
                            break;
                        }
                        "task-failed" => {
                            let msg = v["header"]["error_message"]
                                .as_str()
                                .unwrap_or("未知错误")
                                .to_string();
                            anyhow::bail!("DashScope: 任务启动失败: {}", msg);
                        }
                        other => {
                            tracing::warn!("DashScope: 启动阶段收到意外事件: {}", other);
                        }
                    }
                }
                Ok(Some(Ok(Message::Close(_)))) => {
                    anyhow::bail!("DashScope: WebSocket 在 task-started 前关闭");
                }
                Ok(Some(Err(e))) => {
                    anyhow::bail!("DashScope: WebSocket 错误: {}", e);
                }
                Ok(None) => {
                    anyhow::bail!("DashScope: WebSocket 流提前结束");
                }
                Err(_) => {
                    anyhow::bail!(
                        "DashScope: 等待 task-started 超时 ({}s)",
                        TASK_START_TIMEOUT_SECS
                    );
                }
                _ => {}
            }
        }

        self.ws = Some(ws);
        self.task_id = task_id;
        Ok(())
    }

    async fn send_audio(&mut self, chunk: &[u8]) -> Result<()> {
        if let Some(ws) = &mut self.ws {
            ws.send(Message::Binary(chunk.to_vec()))
                .await
                .map_err(|e| anyhow!("DashScope: 发送音频失败: {}", e))?;
        }
        Ok(())
    }

    async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>> {
        tokio::time::timeout(
            std::time::Duration::from_secs(RECV_TIMEOUT_SECS),
            stream::recv(&mut self.ws, "DashScope", Self::parse),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "DashScope: 接收超时 ({}s)，网络可能已断开",
                RECV_TIMEOUT_SECS
            )
        })?
    }

    async fn disconnect(&mut self) -> Result<Option<String>> {
        let Some(ws) = self.ws.take() else {
            return Ok(None);
        };
        let command = serde_json::json!({
            "header": {
                "action": "finish-task",
                "task_id": self.task_id,
                "streaming": "duplex"
            },
            "payload": { "input": {} }
        });
        stream::finish(ws, "DashScope", command, Self::parse).await
    }

    fn name(&self) -> &str {
        "DashScope Paraformer 实时"
    }
}
