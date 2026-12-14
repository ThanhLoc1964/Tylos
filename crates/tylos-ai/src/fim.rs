//! Low-latency Fill-in-the-Middle (FIM) inline ghost-text completions and
//! inline code editing helpers (`Tab` autocomplete & `Ctrl+I` inline edit).

use crate::providers::{
    ChatMessage, LlmProviderConfig, LlmProviderKind, LlmStreamDelta, stream_llm_chat,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::time::Duration;

const MAX_PREFIX_CHARS: usize = 3500;
const MAX_SUFFIX_CHARS: usize = 1500;

/// Request payload for an inline FIM completion at the user's cursor.
#[derive(Debug, Clone)]
pub struct FimRequest {
    pub file_path: String,
    pub language: String,
    pub prefix: String,
    pub suffix: String,
    pub provider: LlmProviderConfig,
    pub max_tokens: u32,
    pub timeout_ms: u64,
}

impl FimRequest {
    pub fn from_document(
        file_path: impl Into<String>,
        language: impl Into<String>,
        document: &str,
        byte_offset: usize,
        provider: LlmProviderConfig,
    ) -> Self {
        let (prefix, suffix) = extract_fim_window(document, byte_offset);
        Self {
            file_path: file_path.into(),
            language: language.into(),
            prefix,
            suffix,
            provider,
            max_tokens: 128,
            timeout_ms: 2500,
        }
    }
}

/// Extracts bounded UTF-8-safe prefix & suffix windows around `byte_offset`.
pub fn extract_fim_window(document: &str, byte_offset: usize) -> (String, String) {
    let clamped = byte_offset.min(document.len());
    let mut split = clamped;
    while split > 0 && !document.is_char_boundary(split) {
        split -= 1;
    }
    let raw_prefix = &document[..split];
    let raw_suffix = &document[split..];

    let prefix: String = {
        let chars: Vec<char> = raw_prefix.chars().collect();
        if chars.len() > MAX_PREFIX_CHARS {
            chars[chars.len() - MAX_PREFIX_CHARS..].iter().collect()
        } else {
            raw_prefix.to_string()
        }
    };
    let suffix: String = raw_suffix.chars().take(MAX_SUFFIX_CHARS).collect();
    (prefix, suffix)
}

/// Strips markdown fences, `<think>...</think>` reasoning blocks, and overlapping suffix echoes.
pub fn clean_fim_output(raw: &str, suffix: &str) -> String {
    let mut text = raw.to_string();
    // Strip any <think>...</think> blocks emitted by reasoning models.
    while let Some(start) = text.find("<think>") {
        if let Some(end) = text[start..].find("</think>") {
            text.replace_range(start..start + end + "</think>".len(), "");
        } else {
            text.truncate(start);
            break;
        }
    }
    // Strip surrounding triple-backtick fences if a chat model wrapped the snippet.
    let trimmed = text.trim_matches('\r');
    let stripped = if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .find('\n')
            .map(|idx| &rest[idx + 1..])
            .unwrap_or(rest);
        after_lang
            .trim_end()
            .strip_suffix("```")
            .unwrap_or(after_lang)
            .to_string()
    } else {
        trimmed.to_string()
    };

    // Trim trailing overlap with the start of `suffix` (common with chat-based FIM).
    let suffix_first_line = suffix.lines().next().unwrap_or("");
    let cleaned = if !suffix_first_line.is_empty()
        && suffix_first_line.len() >= 3
        && stripped.ends_with(suffix_first_line)
    {
        stripped[..stripped.len() - suffix_first_line.len()].to_string()
    } else {
        stripped
    };

    cleaned.trim_end_matches('\r').to_string()
}

#[derive(Deserialize)]
struct OllamaGenerateResponse {
    #[serde(default)]
    response: String,
}

/// Executes a fast, timeout-bounded Fill-in-the-Middle completion.
/// Uses native `prompt`+`suffix` on Ollama `/api/generate` and structured FIM chat on other providers.
pub async fn complete_inline_fim(req: &FimRequest) -> Result<Option<String>> {
    if req.prefix.trim().is_empty() && req.suffix.trim().is_empty() {
        return Ok(None);
    }

    let timeout = Duration::from_millis(req.timeout_ms.max(400));

    let raw = match req.provider.kind {
        LlmProviderKind::Ollama => {
            let client = reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .context("failed to construct FIM HTTP client")?;
            let url = format!(
                "{}/api/generate",
                req.provider.base_url.trim_end_matches('/')
            );
            let body = serde_json::json!({
                "model": req.provider.model,
                "prompt": req.prefix,
                "suffix": req.suffix,
                "stream": false,
                "options": {
                    "temperature": 0.0,
                    "num_predict": req.max_tokens,
                    "stop": ["\n\n\n", "<|endoftext|>", "<|fim_pad|>", "<|file_sep|>"]
                }
            });
            let resp = client.post(&url).json(&body).send().await?;
            if !resp.status().is_success() {
                return Ok(None);
            }
            let parsed: OllamaGenerateResponse = resp.json().await?;
            parsed.response
        }
        _ => {
            let mut provider = req.provider.clone();
            provider.temperature = Some(0.0);
            provider.max_tokens = Some(req.max_tokens);
            let system = ChatMessage::system(
                "You are a code completion engine. Return ONLY the exact code to insert at <CURSOR>. No explanations, no markdown fences, no repetition of surrounding code.",
            );
            let user = ChatMessage::user(format!(
                "File: {} ({})\nComplete the code at <CURSOR>:\n{}<CURSOR>{}",
                req.file_path, req.language, req.prefix, req.suffix
            ));
            let msgs = [system, user];
            let fut = stream_llm_chat(&provider, &msgs, &[], None, None, |_| {});
            match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(comp)) => comp.text,
                _ => return Ok(None),
            }
        }
    };

    let cleaned = clean_fim_output(&raw, &req.suffix);
    if cleaned.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(cleaned))
    }
}

/// Streams an inline edit replacement (`Ctrl+I`) for a selected code region.
pub async fn stream_inline_edit<F>(
    provider: &LlmProviderConfig,
    file_path: &str,
    language: &str,
    instruction: &str,
    prefix: &str,
    selected_code: &str,
    suffix: &str,
    mut on_delta: F,
) -> Result<String>
where
    F: FnMut(&str),
{
    let system = ChatMessage::system(
        "You are an expert code editor performing an inline edit. Output ONLY the exact replacement code for the <SELECTED> region. Do not wrap in markdown code fences and do not include explanations.",
    );
    let user = ChatMessage::user(format!(
        "File: {file_path} ({language})\nInstruction: {instruction}\n\n<BEFORE>\n{prefix}\n</BEFORE>\n<SELECTED>\n{selected_code}\n</SELECTED>\n<AFTER>\n{suffix}\n</AFTER>\n\nOutput ONLY the replacement for <SELECTED>:"
    ));
    let mut cfg = provider.clone();
    cfg.temperature = Some(0.1);
    cfg.max_tokens = Some(cfg.max_tokens.unwrap_or(4096).max(4096));
    let completion = stream_llm_chat(&cfg, &[system, user], &[], None, None, |delta| {
        if let LlmStreamDelta::Text(chunk) = delta {
            on_delta(&chunk);
        }
    })
    .await?;
    Ok(clean_fim_output(&completion.text, ""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn extract_window_and_clean_fim_handle_utf8_and_fences() {
        let doc = "fn chào() {\n    let x = 1;\n}\n";
        let off = doc.find("let x").unwrap() + 10;
        let (pre, suf) = extract_fim_window(doc, off);
        assert!(pre.ends_with("let x = 1;"));
        assert!(suf.starts_with("\n}"));

        let raw = "<think>reasoning</think>```rust\n    println!(\"{x}\");\n```";
        assert_eq!(clean_fim_output(raw, "\n}"), "    println!(\"{x}\");\n");
    }

    #[tokio::test]
    async fn complete_inline_fim_queries_ollama_generate_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"response":" + 1;"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let req = FimRequest::from_document(
            "src/main.rs",
            "rust",
            "fn main() { let a = 1\n}",
            21,
            LlmProviderConfig {
                kind: LlmProviderKind::Ollama,
                base_url: format!("http://127.0.0.1:{port}"),
                api_key: None,
                model: "qwen2.5-coder:3b".to_string(),
                temperature: Some(0.0),
                max_tokens: Some(64),
                keep_alive_secs: 60,
            },
        );
        let suggestion = complete_inline_fim(&req).await.unwrap();
        assert_eq!(suggestion.as_deref(), Some(" + 1;"));
    }
}
