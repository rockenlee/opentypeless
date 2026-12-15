pub mod assemblyai;
pub mod cloud;
pub mod dashscope_stream;
pub mod deepgram;
pub mod qwen_asr;
mod stream;
pub mod whisper_compat;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use whisper_compat::{WhisperCompatConfig, WhisperCompatProvider};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttConfig {
    pub api_key: String,
    pub language: Option<String>,
    pub smart_format: bool,
    pub sample_rate: u32,
    /// Provider-specific hints for Qwen Audio and compatible Whisper models.
    #[serde(default)]
    pub hotwords: Vec<String>,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            language: None,
            smart_format: true,
            sample_rate: 16000,
            hotwords: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum TranscriptEvent {
    Partial { text: String },
    Final { text: String, confidence: f32 },
    SpeechStarted,
    SpeechEnded,
    Error { message: String },
}

#[async_trait]
pub trait SttProvider: Send + Sync {
    async fn connect(&mut self, config: &SttConfig) -> Result<()>;
    async fn send_audio(&mut self, chunk: &[u8]) -> Result<()>;
    async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>>;
    /// Return the batch transcript or any trailing finals buffered by the stream.
    async fn disconnect(&mut self) -> Result<Option<String>>;
    fn name(&self) -> &str;
}

pub fn create_provider(
    provider_name: &str,
    client: Option<reqwest::Client>,
) -> Result<Box<dyn SttProvider>> {
    let make = |cfg: WhisperCompatConfig| -> Box<dyn SttProvider> {
        match client {
            Some(ref c) => Box::new(WhisperCompatProvider::with_client(cfg, c.clone())),
            None => Box::new(WhisperCompatProvider::new(cfg)),
        }
    };
    Ok(match provider_name {
        "cloud" => {
            let api_base_url = crate::api_base_url();
            match client {
                Some(ref c) => Box::new(cloud::CloudSttProvider::with_client(
                    api_base_url,
                    c.clone(),
                )),
                None => Box::new(cloud::CloudSttProvider::new(api_base_url)),
            }
        }
        "deepgram" => Box::new(deepgram::DeepgramProvider::new()),
        "assemblyai" => Box::new(assemblyai::AssemblyAiProvider::new()),
        "dashscope-stream" => Box::new(dashscope_stream::DashscopeStreamProvider::new()),
        "qwen-asr" => match client {
            Some(ref c) => Box::new(qwen_asr::QwenAsrProvider::with_client(c.clone())),
            None => Box::new(qwen_asr::QwenAsrProvider::new()),
        },
        "glm-asr" => make(WhisperCompatConfig {
            provider_name: "GLM-ASR",
            endpoint: "https://open.bigmodel.cn/api/paas/v4/audio/transcriptions",
            model: "glm-asr-2512",
            extra_fields: &[("stream", "false")],
            supports_prompt: false,
        }),
        "openai-whisper" => make(WhisperCompatConfig {
            provider_name: "OpenAI Whisper",
            endpoint: "https://api.openai.com/v1/audio/transcriptions",
            model: "whisper-1",
            extra_fields: &[],
            supports_prompt: true,
        }),
        "groq-whisper" => make(WhisperCompatConfig {
            provider_name: "Groq Whisper",
            endpoint: "https://api.groq.com/openai/v1/audio/transcriptions",
            model: "whisper-large-v3-turbo",
            extra_fields: &[],
            supports_prompt: true,
        }),
        "siliconflow" => make(WhisperCompatConfig {
            provider_name: "SiliconFlow",
            endpoint: "https://api.siliconflow.cn/v1/audio/transcriptions",
            model: "FunAudioLLM/SenseVoiceSmall",
            extra_fields: &[],
            supports_prompt: false,
        }),
        _ => {
            anyhow::bail!("Unrecognized speech provider. Please check Speech Recognition settings.")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_provider_never_receives_audio_or_credentials() {
        assert!(create_provider("unknown", None).is_err());
    }

    #[test]
    fn deepgram_uses_its_own_endpoint() {
        assert_eq!(
            create_provider("deepgram", None).unwrap().name(),
            "Deepgram Nova-3"
        );
    }
}
