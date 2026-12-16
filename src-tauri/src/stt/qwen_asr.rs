use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};

use super::{whisper_compat::WhisperCompatProvider, SttConfig, SttProvider, TranscriptEvent};

pub(crate) const ENDPOINT: &str =
    "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation";
const MODEL: &str = "qwen-audio-3.1-asr-flash";
const MAX_HOTWORDS: usize = 2_000;
const HOTWORD_WEIGHT: u8 = 3;
// Covers the app's maximum 180 s of 16 kHz mono PCM, with callback headroom.
const MAX_AUDIO_BYTES: usize = 6 * 1024 * 1024;

pub struct QwenAsrProvider {
    stt_config: Option<SttConfig>,
    audio_buffer: Vec<u8>,
    client: reqwest::Client,
}

impl Default for QwenAsrProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl QwenAsrProvider {
    pub fn new() -> Self {
        Self {
            stt_config: None,
            audio_buffer: Vec::new(),
            client: reqwest::Client::new(),
        }
    }

    pub fn with_client(client: reqwest::Client) -> Self {
        Self {
            stt_config: None,
            audio_buffer: Vec::new(),
            client,
        }
    }

    // The pipeline maps the saved "multi" preference to None. Explicit "auto"
    // leaves detection unconstrained, including when importing an unsupported locale.
    fn request_body(pcm: &[u8], config: &SttConfig) -> Value {
        let mut parameters = json!({
            "format": "wav",
            "sample_rate": config.sample_rate.to_string()
        });
        let lang = config
            .language
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match lang.as_str() {
            "" | "multi" => parameters["language_hints"] = json!(["zh", "en"]),
            "zh" | "en" | "ja" | "ko" | "fr" | "de" | "es" | "pt" | "ru" | "ar" | "hi" | "th"
            | "vi" | "it" | "nl" | "tr" | "pl" | "id" | "ms" => {
                parameters["language_hints"] = json!([lang]);
            }
            _ => {}
        }

        // Instant vocabulary accepts at most seven ASCII words or fifteen
        // characters in a mixed-script entry. Never truncate an identifier.
        let mut vocabulary = serde_json::Map::new();
        for entry in &config.hotwords {
            let word = entry.trim();
            if word.chars().any(char::is_control) || !word.chars().any(char::is_alphanumeric) {
                continue;
            }
            let valid = if word.is_ascii() {
                word.split(' ').count() <= 7
            } else {
                word.chars().count() <= 15
            };
            if valid {
                vocabulary.insert(word.to_owned(), HOTWORD_WEIGHT.into());
                if vocabulary.len() == MAX_HOTWORDS {
                    break;
                }
            }
        }
        if !vocabulary.is_empty() {
            parameters["vocabulary"] = Value::Object(vocabulary);
        }

        let wav = WhisperCompatProvider::build_wav(pcm, config.sample_rate);
        let mut uri = String::from("data:audio/wav;base64,");
        base64::engine::general_purpose::STANDARD.encode_string(wav, &mut uri);
        json!({
            "model": MODEL,
            "input": {"messages": [{
                "role": "user",
                "content": [{"type":"input_audio", "input_audio":{"data":uri}}]
            }]},
            "parameters": parameters
        })
    }

    fn parse_response(status: reqwest::StatusCode, body: &[u8]) -> Result<Option<String>> {
        let response: Value = serde_json::from_slice(body)
            .with_context(|| format!("{MODEL}: invalid JSON (HTTP {status})"))?;
        if !status.is_success() || response.get("code").is_some_and(|code| !code.is_null()) {
            // The 3.1 endpoint returns this specific 400 for valid audio without speech.
            if status == reqwest::StatusCode::BAD_REQUEST
                && response["code"] == "CLIENT_ERROR"
                && response["message"] == "ASR_RESPONSE_HAVE_NO_WORDS"
            {
                return Ok(None);
            }
            // Service messages can echo input. Only expose the status and error code.
            let code = response["code"]
                .as_str()
                .filter(|s| {
                    s.len() <= 80
                        && s.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                })
                .unwrap_or("RecognitionError");
            anyhow::bail!("{MODEL}: HTTP {status} ({code})");
        }
        // output.sentence.text may contain just the last segment of a long take.
        let text = response["output"]["text"]
            .as_str()
            .context("Qwen Audio 3.1: missing output.text")?
            .trim();
        Ok((!text.is_empty()).then(|| text.to_owned()))
    }

    async fn recognize(
        client: &reqwest::Client,
        config: &SttConfig,
        body: Value,
        timeout: Duration,
    ) -> Result<Option<String>> {
        let response = client
            .post(ENDPOINT)
            .bearer_auth(config.api_key.trim())
            .timeout(timeout)
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        Self::parse_response(status, &response.bytes().await?)
    }

    /// Check access to the actual ASR model without opening a microphone or
    /// sending the user's dictionary. The generic model list cannot do this.
    pub(crate) async fn check_connection(api_key: String) -> Result<u32> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let config = SttConfig {
            api_key,
            ..Default::default()
        };
        let silence = vec![0; config.sample_rate as usize * 2];
        let body = Self::request_body(&silence, &config);
        let start = Instant::now();
        Self::recognize(&client, &config, body, Duration::from_secs(10)).await?;
        Ok(start.elapsed().as_millis() as u32)
    }
}

#[async_trait]
impl SttProvider for QwenAsrProvider {
    async fn connect(&mut self, config: &SttConfig) -> Result<()> {
        if config.api_key.trim().is_empty() {
            anyhow::bail!("Qwen ASR API key is empty");
        }
        self.stt_config = Some(config.clone());
        self.audio_buffer.clear();
        Ok(())
    }

    async fn send_audio(&mut self, chunk: &[u8]) -> Result<()> {
        if self.audio_buffer.len() + chunk.len() > MAX_AUDIO_BYTES {
            anyhow::bail!("Qwen ASR: audio exceeds maximum length (~3 min)");
        }
        self.audio_buffer.extend_from_slice(chunk);
        Ok(())
    }

    async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>> {
        // Batch provider: the transcript is produced in disconnect(), not
        // streamed. Returning Ok(None) immediately makes the pipeline's select!
        // loop busy-spin at 100% CPU (this branch is always instantly ready),
        // pegging a core for the whole recording and freezing the UI on longer
        // takes. Never resolve, so the loop only wakes on incoming audio chunks.
        std::future::pending::<Result<Option<TranscriptEvent>>>().await
    }

    async fn disconnect(&mut self) -> Result<Option<String>> {
        let config = match self.stt_config.take() {
            Some(c) => c,
            None => return Ok(None),
        };

        if self.audio_buffer.is_empty() {
            return Ok(None);
        }

        let audio_len_secs = self.audio_buffer.len() as f64 / (config.sample_rate as f64 * 2.0);

        // Silence guard: measure the recorded signal (i16 LE PCM). When the mic
        // captured essentially nothing — wrong/dead input device, Bluetooth
        // headset in its case, muted mic — ASR models don't return empty; they
        // HALLUCINATE a stock phrase ("Thank you.", "Thanks for watching."). So
        // we detect near-silence here and return None, which the pipeline shows
        // as an honest "No speech detected" instead of a bogus transcript.
        let (peak, rms) = {
            let mut peak: i32 = 0;
            let mut sum_sq: f64 = 0.0;
            let mut n: usize = 0;
            let (samples, _) = self.audio_buffer.as_chunks::<2>();
            for &sample in samples {
                let s = i32::from(i16::from_le_bytes(sample));
                peak = peak.max(s.abs());
                sum_sq += (s as f64) * (s as f64);
                n += 1;
            }
            let rms = if n > 0 {
                (sum_sq / n as f64).sqrt()
            } else {
                0.0
            };
            (peak, rms)
        };
        // Peak well under ~1.5% of full scale over the whole take means there
        // was no real speech. Conservative — ordinary quiet speech far exceeds it.
        const SILENCE_PEAK_THRESHOLD: i32 = 500;
        if peak < SILENCE_PEAK_THRESHOLD {
            tracing::warn!(
                "Qwen ASR: audio is near-silent (peak={}, rms={:.1}, {:.1}s) — skipping STT \
                 to avoid a hallucinated transcript. Check the input microphone.",
                peak,
                rms,
                audio_len_secs
            );
            self.audio_buffer.clear();
            return Ok(None);
        }

        let body = Self::request_body(&self.audio_buffer, &config);
        self.audio_buffer.clear();
        tracing::info!(
            "{MODEL}: sending {:.1}s of audio (peak={}, rms={:.1})",
            audio_len_secs,
            peak,
            rms
        );
        Self::recognize(&self.client, &config, body, Duration::from_secs(60)).await
    }

    fn name(&self) -> &str {
        MODEL
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    fn body(language: Option<&str>, hotwords: Vec<String>) -> Value {
        let config = SttConfig {
            language: language.map(str::to_owned),
            hotwords,
            ..Default::default()
        };
        QwenAsrProvider::request_body(&[1, 2, 3, 4], &config)
    }

    #[test]
    fn saved_provider_uses_31_and_bilingual_native_wav_contract() {
        let provider = crate::stt::create_provider("qwen-asr", None).unwrap();
        assert_eq!(provider.name(), "qwen-audio-3.1-asr-flash");
        for lang in [None, Some("multi"), Some(" Multi "), Some("")] {
            let b = body(lang, vec![]);
            assert_eq!(b["model"], provider.name());
            assert_eq!(
                b["parameters"],
                json!({
                    "format":"wav","sample_rate":"16000","language_hints":["zh","en"]
                })
            );
            let msg = &b["input"]["messages"][0];
            assert_eq!(msg["role"], "user");
            let part = &msg["content"][0];
            assert_eq!(part["type"], "input_audio");
            assert!(part.get("audio").is_none());
            let encoded = part["input_audio"]["data"]
                .as_str()
                .unwrap()
                .strip_prefix("data:audio/wav;base64,")
                .unwrap();
            let wav = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            assert_eq!(&wav[..4], b"RIFF");
            assert_eq!(&wav[24..28], &16000u32.to_le_bytes());
            assert_eq!(&wav[44..], &[1, 2, 3, 4]);
        }
    }

    #[test]
    fn single_language_and_unrestricted_detection_remain_selectable() {
        for lang in ["en", "zh", "ja", "tr", " FR "] {
            assert_eq!(
                body(Some(lang), vec![])["parameters"]["language_hints"],
                json!([lang.trim().to_ascii_lowercase()])
            );
        }
        for lang in ["auto", " AUTO ", "uk", "unknown"] {
            assert!(body(Some(lang), vec![])["parameters"]
                .get("language_hints")
                .is_none());
        }
    }

    #[test]
    fn native_vocabulary_is_bounded_deduplicated_and_never_truncated() {
        let mut words: Vec<String> = [
            " OpenTypeless ",
            "OpenTypeless",
            "云端ASR",
            "user_name",
            "web-server",
            "two words",
            "a b c d e f g h",
            "",
            " \n ",
            "---",
            "two\nlines",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        words.extend(["词".repeat(15), "词".repeat(16)]);
        let words = body(None, words);
        let v = words["parameters"]["vocabulary"].as_object().unwrap();
        assert_eq!(v.len(), 6);
        for word in [
            "OpenTypeless",
            "云端ASR",
            "user_name",
            "web-server",
            "two words",
            &"词".repeat(15),
        ] {
            assert_eq!(v[word], 3);
        }
        let many = body(None, (0..2050).map(|i| format!("name{i}")).collect());
        assert_eq!(
            many["parameters"]["vocabulary"].as_object().unwrap().len(),
            2000
        );
    }

    #[test]
    fn complete_text_wins_over_last_sentence_and_empty_is_not_an_error() {
        assert_eq!(
            QwenAsrProvider::parse_response(
                StatusCode::OK,
                br#"{"output":{"text":"\nFirst. Next.\n","sentence":{"text":"Next."}}}"#
            )
            .unwrap()
            .as_deref(),
            Some("First. Next.")
        );
        assert_eq!(
            QwenAsrProvider::parse_response(StatusCode::OK, br#"{"output":{"text":" "}}"#).unwrap(),
            None
        );
        assert_eq!(
            QwenAsrProvider::parse_response(
                StatusCode::BAD_REQUEST,
                br#"{"code":"CLIENT_ERROR","message":"ASR_RESPONSE_HAVE_NO_WORDS"}"#
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn malformed_output_auth_and_service_errors_are_not_silence() {
        for (status, body) in [
            (StatusCode::OK, r#"{"output":{"sentence":{"text":"last"}}}"#),
            (
                StatusCode::OK,
                r#"{"code":"ServiceError","message":"private audio"}"#,
            ),
            (
                StatusCode::UNAUTHORIZED,
                r#"{"code":"InvalidApiKey","message":"private audio"}"#,
            ),
            (
                StatusCode::BAD_REQUEST,
                r#"{"code":"CLIENT_ERROR","message":"private audio"}"#,
            ),
            (StatusCode::BAD_GATEWAY, "private audio"),
        ] {
            let err = QwenAsrProvider::parse_response(status, body.as_bytes()).unwrap_err();
            assert!(!err.to_string().contains("private audio"));
        }
    }

    #[tokio::test]
    async fn silent_audio_skips_http_and_does_not_leak_into_next_take() {
        let mut provider = QwenAsrProvider::new();
        provider
            .connect(&SttConfig {
                api_key: "test".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        provider.send_audio(&[0; 3200]).await.unwrap();
        provider
            .send_audio(&(-499_i16).to_le_bytes())
            .await
            .unwrap();
        // A trailing byte is not a complete PCM sample and must be ignored.
        provider.send_audio(&[0xff]).await.unwrap();
        assert_eq!(provider.disconnect().await.unwrap(), None);
        assert!(provider.audio_buffer.is_empty());
        assert!(provider.stt_config.is_none());
        assert_eq!(provider.disconnect().await.unwrap(), None);
    }
}
