use anyhow::Result;
use async_trait::async_trait;
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

use super::{OutputMode, TextOutput};

/// Maximum characters per enigo.text() call to avoid input buffer overflow.
const TYPE_CHUNK_SIZE: usize = 200;
/// Delay between typing chunks.
const TYPE_CHUNK_DELAY_MS: u64 = 5;
/// Settle delay after typing a single lead-in BMP character so unfocused
/// Electron/web views with single-key typing-redirect guards (such as Orca's
/// `e.key.length === 1` check after middle-click blurs `[contenteditable]`)
/// refocus their editor before multi-character `CGEvent` chunks arrive.
const FOCUS_PRIME_DELAY_MS: u64 = 20;

fn split_focus_prime_prefix(line: &str) -> Option<(&str, &str)> {
    let mut chars = line.chars();
    let first = chars.next()?;
    if chars.next().is_none() || first.is_whitespace() || first.len_utf16() != 1 {
        return None;
    }
    let split_at = first.len_utf8();
    Some((&line[..split_at], &line[split_at..]))
}

pub struct KeyboardOutput;

impl Default for KeyboardOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardOutput {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl TextOutput for KeyboardOutput {
    async fn type_text(&self, text: &str) -> Result<()> {
        let text = text.to_string();
        tokio::task::spawn_blocking(move || {
            let mut enigo = Enigo::new(&Settings::default())
                .map_err(|e| anyhow::anyhow!("Failed to create Enigo: {:?}", e))?;

            let lines: Vec<&str> = text.split('\n').collect();
            let mut focus_primed = false;
            for (i, line) in lines.iter().enumerate() {
                if !line.is_empty() {
                    let remaining = if !focus_primed {
                        focus_primed = true;
                        if let Some((first, rest)) = split_focus_prime_prefix(line) {
                            enigo
                                .text(first)
                                .map_err(|e| anyhow::anyhow!("Failed to type text: {:?}", e))?;
                            std::thread::sleep(std::time::Duration::from_millis(
                                FOCUS_PRIME_DELAY_MS,
                            ));
                            rest
                        } else {
                            line
                        }
                    } else {
                        line
                    };
                    for chunk in remaining
                        .chars()
                        .collect::<Vec<_>>()
                        .chunks(TYPE_CHUNK_SIZE)
                    {
                        let s: String = chunk.iter().collect();
                        enigo
                            .text(&s)
                            .map_err(|e| anyhow::anyhow!("Failed to type text: {:?}", e))?;
                        std::thread::sleep(std::time::Duration::from_millis(TYPE_CHUNK_DELAY_MS));
                    }
                }
                if i < lines.len() - 1 {
                    enigo
                        .key(Key::Shift, Direction::Press)
                        .map_err(|e| anyhow::anyhow!("Key error: {:?}", e))?;
                    enigo
                        .key(Key::Return, Direction::Click)
                        .map_err(|e| anyhow::anyhow!("Key error: {:?}", e))?;
                    enigo
                        .key(Key::Shift, Direction::Release)
                        .map_err(|e| anyhow::anyhow!("Key error: {:?}", e))?;
                }
            }

            Ok(())
        })
        .await?
    }

    fn mode(&self) -> OutputMode {
        OutputMode::Keyboard
    }
}

#[cfg(test)]
mod tests {
    use super::split_focus_prime_prefix;

    #[test]
    fn splits_multi_char_bmp_prefix_for_cjk_and_ascii() {
        assert_eq!(split_focus_prime_prefix("今天测试"), Some(("今", "天测试")));
        assert_eq!(split_focus_prime_prefix("Hello"), Some(("H", "ello")));
    }

    #[test]
    fn skips_single_empty_whitespace_or_non_bmp_prefix() {
        assert_eq!(split_focus_prime_prefix("好"), None);
        assert_eq!(split_focus_prime_prefix(""), None);
        assert_eq!(split_focus_prime_prefix(" hi"), None);
        assert_eq!(split_focus_prime_prefix("😀hello"), None);
    }
}
