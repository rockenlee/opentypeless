use anyhow::Result;
use futures_util::{Stream, StreamExt};

use super::PolishResponse;

/// OpenAI-compatible streams send one JSON delta per data line. HTTP chunks
/// can split a Unicode character, so decode only after assembling the line.
pub(super) async fn read_polish_stream<B: AsRef<[u8]>>(
    stream: impl Stream<Item = Result<B, reqwest::Error>>,
    mut on_chunk: impl FnMut(&str),
) -> Result<PolishResponse> {
    futures_util::pin_mut!(stream);
    let mut line = Vec::new();
    let mut polished_text = String::new();
    let mut emit = |content: &str| {
        polished_text.push_str(content);
        on_chunk(content);
    };

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        for part in chunk
            .as_ref()
            .split_inclusive(|&b| b == b'\n' || b == b'\r')
        {
            line.extend_from_slice(part);
            if part.ends_with(b"\n") || part.ends_with(b"\r") {
                if consume_line(&line, &mut emit)? {
                    return Ok(PolishResponse { polished_text });
                }
                line.clear();
            }
        }
    }
    if !line.is_empty() {
        consume_line(&line, &mut emit)?;
    }
    Ok(PolishResponse { polished_text })
}

/// Returns true on the terminal event. Reject malformed deltas so the caller
/// can fall back to the transcript instead of typing an incomplete address.
fn consume_line(line: &[u8], emit: &mut impl FnMut(&str)) -> Result<bool> {
    let line = std::str::from_utf8(line)?.trim();
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(false);
    };
    let data = data.trim();
    if data == "[DONE]" {
        return Ok(true);
    }
    if data.is_empty() {
        return Ok(false);
    }

    let event: serde_json::Value = serde_json::from_str(data)?;
    if !event["error"].is_null() {
        anyhow::bail!("LLM returned a streaming error");
    }
    // Only the answer belongs in the target app. A reasoning-only response
    // leaves polished_text empty for the existing raw transcript fallback.
    if let Some(content) = event["choices"][0]["delta"]["content"].as_str() {
        if !content.is_empty() {
            emit(content);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::read_polish_stream;
    use futures_util::stream;

    async fn collect(chunks: impl IntoIterator<Item = &'static [u8]>) -> (String, Vec<String>) {
        let mut displayed = Vec::new();
        let output = read_polish_stream(stream::iter(chunks.into_iter().map(Ok)), |s| {
            displayed.push(s.to_string())
        })
        .await
        .unwrap();
        (output.polished_text, displayed)
    }

    #[tokio::test]
    async fn mixed_language_deltas_survive_every_byte_boundary() {
        let input = concat!(
            ": keepalive\r\n\r\n",
            "data:{\"choices\":[{\"delta\":{\"content\":\"切换 API-gateway_2\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" 到 192.0.2.1 🎙\"}}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes();
        let expected = (
            "切换 API-gateway_2 到 192.0.2.1 🎙".to_owned(),
            vec![
                "切换 API-gateway_2".to_owned(),
                " 到 192.0.2.1 🎙".to_owned(),
            ],
        );
        for at in 0..=input.len() {
            let (first, second) = input.split_at(at);
            assert_eq!(collect([first, second]).await, expected, "split at {at}");
        }
        assert_eq!(collect(input.chunks(1)).await, expected);
    }

    #[tokio::test]
    async fn done_ignores_remaining_bytes_and_stops_polling() {
        let first =
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\ndata:[DONE]\ndata: invalid\n";
        let input = std::iter::once(first.as_slice())
            .chain(std::iter::once_with(|| panic!("polled after DONE")));
        let (out, displayed) = collect(input).await;
        assert_eq!(out, "ok");
        assert_eq!(displayed, ["ok"]);
    }

    #[tokio::test]
    async fn flushes_unterminated_last_line() {
        let data = br#"data: {"choices":[{"delta":{"content":"--dry-run"}}]}"#;
        let (out, displayed) = collect([data.as_slice()]).await;
        assert_eq!(out, "--dry-run");
        assert_eq!(displayed, ["--dry-run"]);
    }

    #[tokio::test]
    async fn empty_content_and_reasoning_are_never_emitted() {
        let data = concat!(
            "data:\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"\",\"reasoning_content\":\"scratch\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":null}}]}\n",
            "data: {\"choices\":[],\"usage\":{}}\n",
            "data: [DONE]"
        );
        assert_eq!(collect([data.as_bytes()]).await, (String::new(), vec![]));
    }

    #[tokio::test]
    async fn invalid_or_failed_event_does_not_return_partial_output() {
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"192.0.\"}}]}\n";
        for bad in ["data: {", "data: {\"error\":{\"message\":\"failed\"}}\n"] {
            let input = stream::iter([Ok(first.as_slice()), Ok(bad.as_bytes())]);
            assert!(read_polish_stream(input, |_| {}).await.is_err());
        }
    }
}
