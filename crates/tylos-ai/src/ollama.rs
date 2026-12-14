//! Local Ollama REST client with NDJSON streaming and explicit `keep_alive` VRAM control.

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Deserialize)]
struct TagsResponse {
    #[serde(default)]
    models: Vec<OllamaModelTag>,
}

#[derive(Debug, Deserialize)]
struct OllamaModelTag {
    name: String,
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    stream: bool,
    keep_alive: String,
    options: ChatOptions,
}

#[derive(Debug, Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Serialize)]
struct ChatOptions {
    temperature: f32,
    num_predict: u32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatStreamChunk {
    #[serde(default)]
    pub(crate) message: Option<ChunkMessage>,
    #[serde(default)]
    pub(crate) done: bool,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChunkMessage {
    #[serde(default)]
    pub(crate) content: String,
}

#[derive(Debug, Serialize)]
struct UnloadRequest<'a> {
    model: &'a str,
    keep_alive: u64,
}

/// Parses a single NDJSON line from Ollama `/api/chat`.
pub(crate) fn parse_ollama_ndjson_line(line: &str) -> Result<Option<(String, bool)>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let chunk: ChatStreamChunk = serde_json::from_str(trimmed)
        .with_context(|| format!("invalid Ollama stream chunk: {trimmed}"))?;
    if let Some(err) = chunk.error {
        bail!("Ollama error: {err}");
    }
    let token = chunk.message.map(|m| m.content).unwrap_or_default();
    Ok(Some((token, chunk.done)))
}

/// Checks whether Ollama is reachable at `base_url` and returns installed model tags.
pub async fn probe_ollama(base_url: &str) -> Result<Vec<String>> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let url = format!("{}/api/tags", base_url.trim_end_matches('/'));
    let resp = client.get(&url).send().await?;
    if !resp.status().is_success() {
        bail!("Ollama returned HTTP {}", resp.status());
    }
    let parsed: TagsResponse = resp.json().await?;
    Ok(parsed.models.into_iter().map(|m| m.name).collect())
}

/// Starts local `ollama serve` in the background when `base_url` points to localhost/127.0.0.1.
pub async fn try_start_local_ollama(base_url: &str) -> Result<Vec<String>> {
    let lower = base_url.to_ascii_lowercase();
    if !lower.contains("127.0.0.1") && !lower.contains("localhost") {
        bail!("Auto-start is only supported for local Ollama URLs");
    }

    let exe = find_ollama_executable()
        .ok_or_else(|| anyhow::anyhow!("ollama executable not found on this machine"))?;

    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn().context("failed to spawn `ollama serve`")?;

    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(tags) = probe_ollama(base_url).await {
            return Ok(tags);
        }
    }

    bail!("Ollama did not become ready at {base_url} within 10s");
}

/// Returns true when an `ollama` executable is actually present on the system.
pub fn is_ollama_installed() -> bool {
    find_ollama_executable().is_some()
}

fn find_ollama_executable() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "ollama.exe"
    } else {
        "ollama"
    };

    if let Some(local) = dirs::data_local_dir() {
        let candidate = local.join("Programs").join("Ollama").join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Streams a commit message from Ollama `/api/chat` with `keep_alive` enforcement.
pub async fn stream_ollama_commit<F>(
    base_url: &str,
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    keep_alive_secs: u64,
    mut on_token: F,
) -> Result<String>
where
    F: FnMut(&str),
{
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(120))
        .build()?;
    let url = format!("{}/api/chat", base_url.trim_end_matches('/'));

    let req = ChatRequest {
        model,
        messages: vec![
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: user_prompt,
            },
        ],
        stream: true,
        keep_alive: format!("{keep_alive_secs}s"),
        options: ChatOptions {
            temperature: 0.2,
            num_predict: 256,
        },
    };

    let resp = client.post(&url).json(&req).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("Ollama chat failed ({status}): {body}");
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut full = String::new();

    while let Some(chunk_res) = stream.next().await {
        let bytes = chunk_res?;
        raw_buf.extend_from_slice(&bytes);
        while let Some(line) = crate::providers::take_next_line(&mut raw_buf) {
            if let Some((tok, done)) = parse_ollama_ndjson_line(&line)? {
                if !tok.is_empty() {
                    full.push_str(&tok);
                    on_token(&tok);
                }
                if done {
                    return Ok(full);
                }
            }
        }
    }

    if let Some(line) = crate::providers::drain_remaining_line(&mut raw_buf)
        && let Some((tok, _)) = parse_ollama_ndjson_line(&line)?
        && !tok.is_empty()
    {
        full.push_str(&tok);
        on_token(&tok);
    }

    Ok(full)
}

/// Explicitly requests Ollama to evict `model` from VRAM/RAM immediately (`keep_alive: 0`).
pub async fn unload_ollama_model(base_url: &str, model: &str) -> Result<()> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let url = format!("{}/api/generate", base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .json(&UnloadRequest {
            model,
            keep_alive: 0,
        })
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("Ollama unload failed with HTTP {}", resp.status());
    }
    Ok(())
}
