//! Unified streaming LLM provider client across OpenAI, Anthropic, Gemini,
//! OpenAI-compatible endpoints, Ollama, and Tylos Managed Sidecar (`llama-server`).

use crate::hardware::HardwareProfile;
use crate::sidecar::{ManagedSidecar, find_model_spec, find_sidecar_binary, models_dir};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;
use tylos_workspace::{AiProviderKindSetting, AiProviderProfileConfig};

static ACTIVE_REASONING_EFFORT: OnceLock<RwLock<String>> = OnceLock::new();

fn normalize_reasoning_effort(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => "low".to_string(),
        "high" => "high".to_string(),
        _ => "medium".to_string(),
    }
}

/// Updates the process-wide default reasoning effort (`"low"`, `"medium"`, `"high"`)
/// forwarded to OpenAI reasoning models and Anthropic extended thinking.
pub fn set_default_reasoning_effort(effort: &str) {
    let lock = ACTIVE_REASONING_EFFORT.get_or_init(|| RwLock::new("medium".to_string()));
    if let Ok(mut guard) = lock.write() {
        *guard = normalize_reasoning_effort(effort);
    }
}

/// Returns the active normalized reasoning effort (`"low"`, `"medium"`, or `"high"`).
pub fn default_reasoning_effort() -> String {
    let lock = ACTIVE_REASONING_EFFORT.get_or_init(|| RwLock::new("medium".to_string()));
    lock.read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "medium".to_string())
}

/// Supported LLM provider backends for Tier 3 Native Built-in Agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlmProviderKind {
    OpenAi,
    Anthropic,
    Gemini,
    OpenAiCompatible,
    Ollama,
    ManagedSidecar,
}

impl LlmProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::OpenAiCompatible => "OpenAI Compatible",
            Self::Ollama => "Ollama",
            Self::ManagedSidecar => "Managed Sidecar",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
            Self::OpenAiCompatible => "http://127.0.0.1:8080",
            Self::Ollama => "http://127.0.0.1:11434",
            Self::ManagedSidecar => "sidecar://auto",
        }
    }
}

impl From<AiProviderKindSetting> for LlmProviderKind {
    fn from(value: AiProviderKindSetting) -> Self {
        match value {
            AiProviderKindSetting::OpenAi => Self::OpenAi,
            AiProviderKindSetting::Anthropic => Self::Anthropic,
            AiProviderKindSetting::Gemini => Self::Gemini,
            AiProviderKindSetting::OpenAiCompatible => Self::OpenAiCompatible,
            AiProviderKindSetting::Ollama => Self::Ollama,
            AiProviderKindSetting::ManagedSidecar => Self::ManagedSidecar,
        }
    }
}

/// Configuration for a streaming chat/tool-calling LLM request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmProviderConfig {
    pub kind: LlmProviderKind,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub keep_alive_secs: u64,
}

impl Default for LlmProviderConfig {
    fn default() -> Self {
        Self {
            kind: LlmProviderKind::OpenAi,
            base_url: LlmProviderKind::OpenAi.default_base_url().to_string(),
            api_key: None,
            model: "gpt-4o".to_string(),
            temperature: Some(0.2),
            max_tokens: None,
            keep_alive_secs: 30,
        }
    }
}

impl LlmProviderConfig {
    /// Builds an `LlmProviderConfig` from a workspace settings profile, resolving `api_key_env`
    /// if `api_key` is not directly populated.
    pub fn from_profile(profile: &AiProviderProfileConfig) -> Self {
        let api_key = profile
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| {
                tylos_workspace::unprotect_secret_string(raw)
                    .unwrap_or_else(|_| raw.to_string())
            })
            .or_else(|| {
                profile
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|var| std::env::var(var).ok())
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            });

        let kind = LlmProviderKind::from(profile.kind);
        let base_url = if profile.base_url.trim().is_empty() {
            kind.default_base_url().to_string()
        } else {
            profile.base_url.trim().to_string()
        };

        Self {
            kind,
            base_url,
            api_key,
            model: profile.model.clone(),
            temperature: profile.temperature,
            max_tokens: profile.max_tokens,
            keep_alive_secs: profile.keep_alive_secs,
        }
    }
}

/// Role of a message in a multi-turn agent conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

/// A tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

/// Base64-encoded image attachment for multimodal chat turns (vision screenshots/mockups).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub mime_type: String,
    pub base64_data: String,
}

/// Unified chat/tool message across all 6 LLM provider backends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRequest>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub images: Vec<ImageAttachment>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub thinking_signature: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            images: Vec::new(),
            thinking: None,
            thinking_signature: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            images: Vec::new(),
            thinking: None,
            thinking_signature: None,
        }
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        let mut m = Self::user(content);
        m.images = images;
        m
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            images: Vec::new(),
            thinking: None,
            thinking_signature: None,
        }
    }

    pub fn assistant_with_tool_calls(
        content: impl Into<String>,
        tool_calls: Vec<ToolCallRequest>,
    ) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            images: Vec::new(),
            thinking: None,
            thinking_signature: None,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
            is_error: false,
            images: Vec::new(),
            thinking: None,
            thinking_signature: None,
        }
    }

    pub fn tool_error(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        let mut m = Self::tool_result(tool_call_id, tool_name, content);
        m.is_error = true;
        m
    }
}

/// Declarative tool schema passed to LLM providers and executed by `ToolExecutor`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub requires_approval: bool,
}

/// Normalized streaming delta emitted across all 6 LLM backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmStreamDelta {
    Thinking(String),
    Text(String),
    ToolCall {
        id: String,
        name: String,
        arguments_json: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    Done,
}

/// Aggregated result returned after a single streaming LLM turn completes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LlmCompletion {
    pub thinking: String,
    pub text: String,
    pub tool_calls: Vec<ToolCallRequest>,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost_micros_usd: u64,
    pub finish_reason: Option<String>,
    pub thinking_signature: Option<String>,
}

/// Estimates turn cost in micro-USD ($1 = 1_000_000 micros) from model pricing tiers.
pub fn estimate_cost_micros_usd(
    model: &str,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
) -> u64 {
    let m = model.to_ascii_lowercase();
    let (in_rate, cache_rate, out_rate): (f64, f64, f64) =
        if m.contains("claude-opus") || m.contains("opus-4") {
            (15.0, 1.5, 75.0)
        } else if m.contains("claude-sonnet")
            || m.contains("sonnet-4")
            || m.contains("claude-3-7")
            || m.contains("claude-3-5")
        {
            (3.0, 0.3, 15.0)
        } else if m.contains("claude-haiku") {
            (0.8, 0.08, 4.0)
        } else if m.contains("gpt-4o-mini")
            || m.contains("gpt-4.1-mini")
            || m.contains("o4-mini")
            || m.contains("o3-mini")
        {
            (0.15, 0.075, 0.6)
        } else if m.contains("gpt-4o")
            || m.contains("gpt-4.1")
            || m.contains("o3")
            || m.contains("gpt-5")
        {
            (2.5, 1.25, 10.0)
        } else if m.contains("gemini-2.5-pro") || m.contains("gemini-3") {
            (1.25, 0.31, 10.0)
        } else if m.contains("gemini-2.5-flash") || m.contains("gemini-2.0-flash") {
            (0.15, 0.0375, 0.6)
        } else if m.contains("deepseek") {
            (0.27, 0.07, 1.1)
        } else {
            return 0;
        };

    let uncached = input_tokens.saturating_sub(cached_input_tokens);
    let usd = (uncached as f64 * in_rate
        + cached_input_tokens as f64 * cache_rate
        + output_tokens as f64 * out_rate)
        / 1_000_000.0;
    (usd * 1_000_000.0).round() as u64
}

const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

fn build_http_client(base_url: &str) -> Result<Client> {
    static REMOTE_CLIENT: OnceLock<Client> = OnceLock::new();
    static LOCAL_CLIENT: OnceLock<Client> = OnceLock::new();

    let lower = base_url.to_ascii_lowercase();
    let is_local =
        lower.contains("127.0.0.1") || lower.contains("localhost") || lower.contains("::1");

    if is_local {
        let client = LOCAL_CLIENT.get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .pool_idle_timeout(Duration::from_secs(90))
                .no_proxy()
                .build()
                .expect("failed to build local HTTP client")
        });
        Ok(client.clone())
    } else {
        let client = REMOTE_CLIENT.get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .pool_idle_timeout(Duration::from_secs(90))
                .build()
                .expect("failed to build remote HTTP client")
        });
        Ok(client.clone())
    }
}

/// Sends a prepared HTTP request with exponential backoff & `Retry-After` handling on 429/502/503/504.
async fn send_with_retry<F>(url: &str, mut make_req: F) -> Result<reqwest::Response>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let backoffs_ms = [250u64, 750, 1500];
    let mut attempt = 0usize;
    loop {
        let resp = make_req()
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;
        let status = resp.status();
        if matches!(status.as_u16(), 429 | 502 | 503 | 504) && attempt < backoffs_ms.len() {
            let retry_after_ms = resp
                .headers()
                .get("retry-after")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|secs| secs.min(10) * 1000)
                .unwrap_or(backoffs_ms[attempt]);
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(retry_after_ms)).await;
            continue;
        }
        return Ok(resp);
    }
}

/// Recursively strips JSON Schema fields rejected by Gemini's `functionDeclarations` API.
pub fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut clean = serde_json::Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema"
                        | "additionalProperties"
                        | "$defs"
                        | "definitions"
                        | "default"
                        | "title"
                ) {
                    continue;
                }
                clean.insert(k.clone(), sanitize_gemini_schema(v));
            }
            Value::Object(clean)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

fn resolve_openai_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        LlmProviderKind::OpenAi.default_base_url()
    } else {
        trimmed
    };
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

fn resolve_anthropic_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        LlmProviderKind::Anthropic.default_base_url()
    } else {
        trimmed
    };
    if base.ends_with("/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn resolve_gemini_url(base_url: &str, model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        LlmProviderKind::Gemini.default_base_url()
    } else {
        trimmed
    };
    let clean_model = model.trim().strip_prefix("models/").unwrap_or(model.trim());
    format!("{base}/v1beta/models/{clean_model}:streamGenerateContent?alt=sse")
}

fn resolve_ollama_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        LlmProviderKind::Ollama.default_base_url()
    } else {
        trimmed
    };
    if base.ends_with("/api/chat") {
        base.to_string()
    } else {
        format!("{base}/api/chat")
    }
}

async fn resolve_sidecar_base_url(
    config: &LlmProviderConfig,
    sidecar: Option<&ManagedSidecar>,
    hardware: Option<&HardwareProfile>,
) -> Result<String> {
    let trimmed = config.base_url.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("sidecar://auto") {
        return Ok(trimmed.to_string());
    }

    let sidecar = sidecar.ok_or_else(|| {
        anyhow::anyhow!("ManagedSidecar provider requires either a running base_url or ManagedSidecar instance")
    })?;
    if let Some(port) = sidecar.running_port() {
        return Ok(format!("http://127.0.0.1:{port}"));
    }

    let binary = find_sidecar_binary().ok_or_else(|| {
        anyhow::anyhow!("llama-server binary is not installed; download or configure it before starting ManagedSidecar")
    })?;
    let spec = find_model_spec(&config.model);
    let model_path = models_dir().join(spec.filename);
    if !model_path.is_file() {
        bail!(
            "GGUF model '{}' not found at {}",
            spec.id,
            model_path.display()
        );
    }

    let (use_gpu, threads) = match hardware {
        Some(hw) => (hw.gpu_name.is_some(), hw.cpu_threads),
        None => (false, std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)),
    };
    let port = sidecar
        .ensure_started(&binary, &model_path, use_gpu, threads)
        .await?;
    Ok(format!("http://127.0.0.1:{port}"))
}

/// Streams a chat/tool-calling completion from any of the 6 supported LLM backends,
/// emitting normalized [`LlmStreamDelta`] events and returning the aggregated [`LlmCompletion`].
pub async fn stream_llm_chat<F>(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    sidecar: Option<&ManagedSidecar>,
    hardware: Option<&HardwareProfile>,
    mut on_delta: F,
) -> Result<LlmCompletion>
where
    F: FnMut(LlmStreamDelta),
{
    match config.kind {
        LlmProviderKind::OpenAi | LlmProviderKind::OpenAiCompatible => {
            let url = resolve_openai_url(&config.base_url);
            stream_openai_chat(&url, config, messages, tools, true, &mut on_delta).await
        }
        LlmProviderKind::ManagedSidecar => {
            let base = resolve_sidecar_base_url(config, sidecar, hardware).await?;
            let url = resolve_openai_url(&base);
            let res =
                stream_openai_chat(&url, config, messages, tools, false, &mut on_delta).await;
            if let Some(sc) = sidecar
                && sc.running_port().is_some()
            {
                sc.schedule_idle_unload(config.keep_alive_secs);
            }
            res
        }
        LlmProviderKind::Anthropic => {
            stream_anthropic_chat(config, messages, tools, &mut on_delta).await
        }
        LlmProviderKind::Gemini => {
            stream_gemini_chat(config, messages, tools, &mut on_delta).await
        }
        LlmProviderKind::Ollama => {
            stream_ollama_chat(config, messages, tools, &mut on_delta).await
        }
    }
}

pub(crate) fn take_next_line(buf: &mut Vec<u8>) -> Option<String> {
    let pos = buf.iter().position(|&b| b == b'\n')?;
    let mut line_bytes: Vec<u8> = buf.drain(..=pos).collect();
    if line_bytes.ends_with(b"\n") {
        line_bytes.pop();
    }
    if line_bytes.ends_with(b"\r") {
        line_bytes.pop();
    }
    Some(String::from_utf8_lossy(&line_bytes).into_owned())
}

pub(crate) fn drain_remaining_line(buf: &mut Vec<u8>) -> Option<String> {
    if buf.is_empty() {
        return None;
    }
    let mut line_bytes = std::mem::take(buf);
    if line_bytes.ends_with(b"\r") {
        line_bytes.pop();
    }
    let s = String::from_utf8_lossy(&line_bytes).into_owned();
    if s.trim().is_empty() { None } else { Some(s) }
}

// ---------------------------------------------------------------------------
// OpenAI / OpenAI-Compatible / ManagedSidecar (`/v1/chat/completions` SSE)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct PendingOpenAiTool {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiChunk {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<OpenAiCompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct OpenAiPromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    #[serde(default)]
    delta: OpenAiDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCallDelta>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<OpenAiFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct OpenAiFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

fn build_openai_request_body(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    include_usage: bool,
) -> Value {
    let msgs: Vec<Value> = messages
        .iter()
        .map(|m| match m.role {
            ChatRole::System => json!({ "role": "system", "content": m.content }),
            ChatRole::User => {
                if m.images.is_empty() {
                    json!({ "role": "user", "content": m.content })
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": m.content })];
                    for img in &m.images {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!("data:{};base64,{}", img.mime_type, img.base64_data)
                            }
                        }));
                    }
                    json!({ "role": "user", "content": parts })
                }
            }
            ChatRole::Assistant => {
                if m.tool_calls.is_empty() {
                    json!({ "role": "assistant", "content": m.content })
                } else {
                    let tcs: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments_json,
                                }
                            })
                        })
                        .collect();
                    let content_val = if m.content.is_empty() {
                        Value::Null
                    } else {
                        Value::String(m.content.clone())
                    };
                    json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": tcs,
                    })
                }
            }
            ChatRole::Tool => json!({
                "role": "tool",
                "tool_call_id": m.tool_call_id.as_deref().unwrap_or(""),
                "content": m.content,
            }),
        })
        .collect();

    let mut body = json!({
        "model": config.model,
        "messages": msgs,
        "stream": true,
    });

    if let Some(obj) = body.as_object_mut() {
        let lower_model = config.model.to_ascii_lowercase();
        let is_reasoning_model = lower_model.starts_with("o1")
            || lower_model.starts_with("o3")
            || lower_model.starts_with("o4")
            || lower_model.starts_with("gpt-5")
            || lower_model.contains("/o1")
            || lower_model.contains("/o3")
            || lower_model.contains("/o4")
            || lower_model.contains("/gpt-5");
        if is_reasoning_model {
            obj.insert("reasoning_effort".to_string(), json!(default_reasoning_effort()));
        } else if let Some(temp) = config.temperature {
            obj.insert("temperature".to_string(), json!(temp));
        }
        if let Some(max_toks) = config.max_tokens {
            if is_reasoning_model {
                obj.insert("max_completion_tokens".to_string(), json!(max_toks));
            } else {
                obj.insert("max_tokens".to_string(), json!(max_toks));
            }
        }
        if include_usage {
            obj.insert(
                "stream_options".to_string(),
                json!({ "include_usage": true }),
            );
        }
        if !tools.is_empty() {
            let tool_vals: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tool_vals));
        }
    }

    body
}

async fn stream_openai_chat<F>(
    url: &str,
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    include_usage: bool,
    on_delta: &mut F,
) -> Result<LlmCompletion>
where
    F: FnMut(LlmStreamDelta),
{
    let client = build_http_client(url)?;
    let body = build_openai_request_body(config, messages, tools, include_usage);
    let api_key = config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let resp = send_with_retry(url, || {
        let mut req = client.post(url).json(&body);
        if let Some(ref key) = api_key {
            req = req.bearer_auth(key);
        }
        req
    })
    .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        bail!("OpenAI-compatible endpoint returned {status}: {err_body}");
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut pending_tools: BTreeMap<usize, PendingOpenAiTool> = BTreeMap::new();
    let mut completion = LlmCompletion::default();
    let mut done_seen = false;

    while let Some(chunk_res) = tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, stream.next())
        .await
        .context("OpenAI stream timed out waiting for next chunk")?
    {
        let bytes = chunk_res?;
        raw_buf.extend_from_slice(&bytes);
        while let Some(line) = take_next_line(&mut raw_buf) {
            if process_openai_sse_line(
                &line,
                &mut pending_tools,
                &mut completion,
                &mut done_seen,
                on_delta,
            )? {
                break;
            }
        }
        if done_seen {
            break;
        }
    }

    if !done_seen && let Some(line) = drain_remaining_line(&mut raw_buf) {
        let _ = process_openai_sse_line(
            &line,
            &mut pending_tools,
            &mut completion,
            &mut done_seen,
            on_delta,
        )?;
    }

    flush_openai_tools(&mut pending_tools, &mut completion, on_delta);
    completion.estimated_cost_micros_usd = estimate_cost_micros_usd(
        &config.model,
        completion.input_tokens,
        completion.cached_input_tokens,
        completion.output_tokens,
    );
    if completion.input_tokens > 0 || completion.output_tokens > 0 {
        on_delta(LlmStreamDelta::Usage {
            input_tokens: completion.input_tokens,
            output_tokens: completion.output_tokens,
        });
    }
    on_delta(LlmStreamDelta::Done);
    Ok(completion)
}

fn process_openai_sse_line<F>(
    line: &str,
    pending_tools: &mut BTreeMap<usize, PendingOpenAiTool>,
    completion: &mut LlmCompletion,
    done_seen: &mut bool,
    on_delta: &mut F,
) -> Result<bool>
where
    F: FnMut(LlmStreamDelta),
{
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(false);
    }
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return Ok(false);
    };
    let payload = payload.trim();
    if payload == "[DONE]" {
        *done_seen = true;
        return Ok(true);
    }

    let chunk: OpenAiChunk = match serde_json::from_str(payload) {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };

    if let Some(err) = chunk.error {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| err.as_str().map(ToString::to_string))
            .unwrap_or_else(|| err.to_string());
        bail!("OpenAI stream error: {msg}");
    }

    if let Some(usage) = chunk.usage {
        if usage.prompt_tokens > 0 {
            completion.input_tokens = usage.prompt_tokens;
        }
        if usage.completion_tokens > 0 {
            completion.output_tokens = usage.completion_tokens;
        }
        if let Some(d) = usage.prompt_tokens_details {
            completion.cached_input_tokens = d.cached_tokens;
        }
        if let Some(d) = usage.completion_tokens_details {
            completion.reasoning_tokens = d.reasoning_tokens;
        }
    }

    if let Some(choice) = chunk.choices.first() {
        if let Some(ref reason) = choice.finish_reason
            && !reason.is_empty()
        {
            completion.finish_reason = Some(reason.clone());
        }
        let reasoning = choice
            .delta
            .reasoning_content
            .as_deref()
            .or(choice.delta.reasoning.as_deref())
            .or(choice.delta.thinking.as_deref());
        if let Some(thought) = reasoning
            && !thought.is_empty()
        {
            completion.thinking.push_str(thought);
            on_delta(LlmStreamDelta::Thinking(thought.to_string()));
        }

        if let Some(text) = &choice.delta.content
            && !text.is_empty()
        {
            completion.text.push_str(text);
            on_delta(LlmStreamDelta::Text(text.clone()));
        }

        for tc in &choice.delta.tool_calls {
            let entry = pending_tools.entry(tc.index).or_default();
            if let Some(id) = &tc.id
                && !id.is_empty()
                && entry.id.is_empty()
            {
                entry.id = id.clone();
            }
            if let Some(func) = &tc.function {
                if let Some(name) = &func.name
                    && !name.is_empty()
                    && entry.name.is_empty()
                {
                    entry.name = name.clone();
                }
                if let Some(args) = &func.arguments {
                    entry.arguments.push_str(args);
                }
            }
        }
    }

    Ok(false)
}

fn flush_openai_tools<F>(
    pending_tools: &mut BTreeMap<usize, PendingOpenAiTool>,
    completion: &mut LlmCompletion,
    on_delta: &mut F,
) where
    F: FnMut(LlmStreamDelta),
{
    for (idx, pending) in std::mem::take(pending_tools) {
        if pending.name.is_empty() && pending.arguments.is_empty() {
            continue;
        }
        let id = if pending.id.is_empty() {
            format!("call_{idx}")
        } else {
            pending.id
        };
        let arguments_json = if pending.arguments.trim().is_empty() {
            "{}".to_string()
        } else {
            pending.arguments
        };
        completion.tool_calls.push(ToolCallRequest {
            id: id.clone(),
            name: pending.name.clone(),
            arguments_json: arguments_json.clone(),
        });
        on_delta(LlmStreamDelta::ToolCall {
            id,
            name: pending.name,
            arguments_json,
        });
    }
}

// ---------------------------------------------------------------------------
// Anthropic (`/v1/messages` SSE)
// ---------------------------------------------------------------------------

enum AnthropicActiveBlock {
    Thinking,
    Text,
    ToolUse {
        id: String,
        name: String,
        arguments: String,
    },
}

fn build_anthropic_request_body(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> Value {
    let mut system_parts = Vec::new();
    let mut out_messages: Vec<Value> = Vec::new();

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.clone());
                }
            }
            ChatRole::User => {
                let mut blocks: Vec<Value> = Vec::new();
                for img in &msg.images {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.mime_type,
                            "data": img.base64_data,
                        }
                    }));
                }
                if !msg.content.is_empty() || blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": msg.content }));
                }
                let merged = if let Some(last) = out_messages.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                {
                    if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                        arr.extend(blocks.clone());
                        true
                    } else if let Some(prev_str) =
                        last.get("content").and_then(Value::as_str).map(ToString::to_string)
                    {
                        let mut combined = vec![json!({ "type": "text", "text": prev_str })];
                        combined.extend(blocks.clone());
                        last["content"] = Value::Array(combined);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !merged {
                    if msg.images.is_empty() {
                        out_messages.push(json!({
                            "role": "user",
                            "content": msg.content,
                        }));
                    } else {
                        out_messages.push(json!({
                            "role": "user",
                            "content": blocks,
                        }));
                    }
                }
            }
            ChatRole::Assistant => {
                if msg.tool_calls.is_empty() && msg.thinking_signature.is_none() {
                    out_messages.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                } else {
                    let mut blocks = Vec::new();
                    if let Some(sig) = &msg.thinking_signature
                        && let Some(thought) = msg.thinking.as_deref()
                        && !thought.is_empty()
                    {
                        blocks.push(json!({
                            "type": "thinking",
                            "thinking": thought,
                            "signature": sig,
                        }));
                    }
                    if !msg.content.is_empty() {
                        blocks.push(json!({
                            "type": "text",
                            "text": msg.content,
                        }));
                    }
                    for tc in &msg.tool_calls {
                        let input: Value = serde_json::from_str(&tc.arguments_json)
                            .unwrap_or_else(|_| json!({}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": input,
                        }));
                    }
                    out_messages.push(json!({
                        "role": "assistant",
                        "content": blocks,
                    }));
                }
            }
            ChatRole::Tool => {
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": msg.tool_call_id.as_deref().unwrap_or(""),
                    "content": msg.content,
                });
                if msg.is_error
                    && let Some(obj) = block.as_object_mut()
                {
                    obj.insert("is_error".to_string(), Value::Bool(true));
                }
                let appended = if let Some(last) = out_messages.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                    && last.get("content").is_some_and(Value::is_array)
                    && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
                {
                    arr.push(block.clone());
                    true
                } else {
                    false
                };
                if !appended {
                    out_messages.push(json!({
                        "role": "user",
                        "content": [block],
                    }));
                }
            }
        }
    }

    if out_messages.len() >= 3
        && let Some(target) = out_messages.iter_mut().rev().nth(1)
        && let Some(content) = target.get_mut("content")
    {
        if let Some(arr) = content.as_array_mut()
            && let Some(last_block) = arr.last_mut().and_then(Value::as_object_mut)
        {
            last_block.insert(
                "cache_control".to_string(),
                json!({ "type": "ephemeral" }),
            );
        } else if let Some(text) = content.as_str().map(ToString::to_string) {
            *content = json!([{
                "type": "text",
                "text": text,
                "cache_control": { "type": "ephemeral" }
            }]);
        }
    }

    let lower_model = config.model.to_ascii_lowercase();
    let supports_thinking = lower_model.contains("claude-3-7")
        || lower_model.contains("claude-3.7")
        || lower_model.contains("claude-sonnet-4")
        || lower_model.contains("claude-opus-4")
        || lower_model.contains("claude-4");
    let enable_thinking = supports_thinking && default_reasoning_effort() == "high";
    let effective_max_tokens = if enable_thinking {
        config.max_tokens.unwrap_or(8192).max(8192)
    } else {
        config.max_tokens.unwrap_or(4096)
    };

    let mut body = json!({
        "model": config.model,
        "max_tokens": effective_max_tokens,
        "messages": out_messages,
        "stream": true,
    });

    if let Some(obj) = body.as_object_mut() {
        if !system_parts.is_empty() {
            obj.insert(
                "system".to_string(),
                json!([{
                    "type": "text",
                    "text": system_parts.join("\n\n"),
                    "cache_control": { "type": "ephemeral" }
                }]),
            );
        }
        if enable_thinking {
            obj.insert(
                "thinking".to_string(),
                json!({ "type": "enabled", "budget_tokens": 4096 }),
            );
        } else if let Some(temp) = config.temperature {
            obj.insert("temperature".to_string(), json!(temp));
        }
        if !tools.is_empty() {
            let mut tool_vals: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema,
                    })
                })
                .collect();
            if let Some(last_tool) = tool_vals.last_mut().and_then(Value::as_object_mut) {
                last_tool.insert(
                    "cache_control".to_string(),
                    json!({ "type": "ephemeral" }),
                );
            }
            obj.insert("tools".to_string(), Value::Array(tool_vals));
        }
    }

    body
}

async fn stream_anthropic_chat<F>(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    on_delta: &mut F,
) -> Result<LlmCompletion>
where
    F: FnMut(LlmStreamDelta),
{
    let url = resolve_anthropic_url(&config.base_url);
    let client = build_http_client(&url)?;
    let body = build_anthropic_request_body(config, messages, tools);

    let api_key = config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let resp = send_with_retry(&url, || {
        let mut req = client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(ref key) = api_key {
            req = req.header("x-api-key", key);
        }
        req
    })
    .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        bail!("Anthropic API returned {status}: {err_body}");
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut active_blocks: BTreeMap<usize, AnthropicActiveBlock> = BTreeMap::new();
    let mut completion = LlmCompletion::default();
    let mut stop_seen = false;

    while let Some(chunk_res) = tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, stream.next())
        .await
        .context("Anthropic stream timed out waiting for next chunk")?
    {
        let bytes = chunk_res?;
        raw_buf.extend_from_slice(&bytes);
        while let Some(line) = take_next_line(&mut raw_buf) {
            if process_anthropic_sse_line(
                &line,
                &mut active_blocks,
                &mut completion,
                &mut stop_seen,
                on_delta,
            )? {
                break;
            }
        }
        if stop_seen {
            break;
        }
    }

    if !stop_seen && let Some(line) = drain_remaining_line(&mut raw_buf) {
        let _ = process_anthropic_sse_line(
            &line,
            &mut active_blocks,
            &mut completion,
            &mut stop_seen,
            on_delta,
        )?;
    }

    for (_, block) in std::mem::take(&mut active_blocks) {
        finalize_anthropic_block(block, &mut completion, on_delta);
    }
    completion.estimated_cost_micros_usd = estimate_cost_micros_usd(
        &config.model,
        completion.input_tokens,
        completion.cached_input_tokens,
        completion.output_tokens,
    );
    if completion.input_tokens > 0 || completion.output_tokens > 0 {
        on_delta(LlmStreamDelta::Usage {
            input_tokens: completion.input_tokens,
            output_tokens: completion.output_tokens,
        });
    }
    on_delta(LlmStreamDelta::Done);
    Ok(completion)
}

fn process_anthropic_sse_line<F>(
    line: &str,
    active_blocks: &mut BTreeMap<usize, AnthropicActiveBlock>,
    completion: &mut LlmCompletion,
    stop_seen: &mut bool,
    on_delta: &mut F,
) -> Result<bool>
where
    F: FnMut(LlmStreamDelta),
{
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') || trimmed.starts_with("event:") {
        return Ok(false);
    }
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return Ok(false);
    };
    let payload = payload.trim();
    if payload.is_empty() {
        return Ok(false);
    }

    let val: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");

    match event_type {
        "error" => {
            let msg = val
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Anthropic streaming error");
            bail!("Anthropic stream error: {msg}");
        }
        "message_start" => {
            if let Some(in_tok) = val
                .pointer("/message/usage/input_tokens")
                .and_then(Value::as_u64)
            {
                completion.input_tokens = in_tok;
            }
            if let Some(cache_read) = val
                .pointer("/message/usage/cache_read_input_tokens")
                .and_then(Value::as_u64)
            {
                completion.cached_input_tokens = cache_read;
            }
        }
        "content_block_start" => {
            let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let block_type = val
                .pointer("/content_block/type")
                .and_then(Value::as_str)
                .unwrap_or("");
            match block_type {
                "thinking" => {
                    active_blocks.insert(index, AnthropicActiveBlock::Thinking);
                    if let Some(initial) = val
                        .pointer("/content_block/thinking")
                        .and_then(Value::as_str)
                        && !initial.is_empty()
                    {
                        completion.thinking.push_str(initial);
                        on_delta(LlmStreamDelta::Thinking(initial.to_string()));
                    }
                }
                "tool_use" => {
                    let id = val
                        .pointer("/content_block/id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = val
                        .pointer("/content_block/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    active_blocks.insert(
                        index,
                        AnthropicActiveBlock::ToolUse {
                            id,
                            name,
                            arguments: String::new(),
                        },
                    );
                }
                _ => {
                    active_blocks.insert(index, AnthropicActiveBlock::Text);
                    if let Some(initial) = val
                        .pointer("/content_block/text")
                        .and_then(Value::as_str)
                        && !initial.is_empty()
                    {
                        completion.text.push_str(initial);
                        on_delta(LlmStreamDelta::Text(initial.to_string()));
                    }
                }
            }
        }
        "content_block_delta" => {
            let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let delta_type = val
                .pointer("/delta/type")
                .and_then(Value::as_str)
                .unwrap_or("");
            match delta_type {
                "thinking_delta" => {
                    if let Some(chunk) = val.pointer("/delta/thinking").and_then(Value::as_str)
                        && !chunk.is_empty()
                    {
                        completion.thinking.push_str(chunk);
                        on_delta(LlmStreamDelta::Thinking(chunk.to_string()));
                    }
                }
                "signature_delta" => {
                    if let Some(sig) = val.pointer("/delta/signature").and_then(Value::as_str)
                        && !sig.is_empty()
                    {
                        completion
                            .thinking_signature
                            .get_or_insert_with(String::new)
                            .push_str(sig);
                    }
                }
                "text_delta" => {
                    if let Some(chunk) = val.pointer("/delta/text").and_then(Value::as_str)
                        && !chunk.is_empty()
                    {
                        completion.text.push_str(chunk);
                        on_delta(LlmStreamDelta::Text(chunk.to_string()));
                    }
                }
                "input_json_delta" => {
                    if let Some(partial) = val.pointer("/delta/partial_json").and_then(Value::as_str)
                        && let Some(AnthropicActiveBlock::ToolUse { arguments, .. }) =
                            active_blocks.get_mut(&index)
                    {
                        arguments.push_str(partial);
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some(block) = active_blocks.remove(&index) {
                finalize_anthropic_block(block, completion, on_delta);
            }
        }
        "message_delta" => {
            if let Some(out_tok) = val.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                completion.output_tokens = out_tok;
            }
            if let Some(reason) = val.pointer("/delta/stop_reason").and_then(Value::as_str) {
                completion.finish_reason = Some(reason.to_string());
            }
        }
        "message_stop" => {
            *stop_seen = true;
            return Ok(true);
        }
        _ => {}
    }

    Ok(false)
}

fn finalize_anthropic_block<F>(
    block: AnthropicActiveBlock,
    completion: &mut LlmCompletion,
    on_delta: &mut F,
) where
    F: FnMut(LlmStreamDelta),
{
    if let AnthropicActiveBlock::ToolUse {
        id,
        name,
        arguments,
    } = block
    {
        let arguments_json = if arguments.trim().is_empty() {
            "{}".to_string()
        } else {
            arguments
        };
        completion.tool_calls.push(ToolCallRequest {
            id: id.clone(),
            name: name.clone(),
            arguments_json: arguments_json.clone(),
        });
        on_delta(LlmStreamDelta::ToolCall {
            id,
            name,
            arguments_json,
        });
    }
}

// ---------------------------------------------------------------------------
// Google Gemini (`:streamGenerateContent?alt=sse`)
// ---------------------------------------------------------------------------

fn build_gemini_request_body(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.clone());
                }
            }
            ChatRole::User => {
                let mut parts = Vec::new();
                for img in &msg.images {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": img.mime_type,
                            "data": img.base64_data,
                        }
                    }));
                }
                parts.push(json!({ "text": msg.content }));
                contents.push(json!({
                    "role": "user",
                    "parts": parts,
                }));
            }
            ChatRole::Assistant => {
                let mut parts = Vec::new();
                if !msg.content.is_empty() {
                    parts.push(json!({ "text": msg.content }));
                }
                for (ix, tc) in msg.tool_calls.iter().enumerate() {
                    let args: Value =
                        serde_json::from_str(&tc.arguments_json).unwrap_or_else(|_| json!({}));
                    let mut part = json!({
                        "functionCall": {
                            "name": tc.name,
                            "args": args,
                        }
                    });
                    if ix == 0
                        && let Some(sig) = &msg.thinking_signature
                        && let Some(obj) = part.as_object_mut()
                    {
                        obj.insert("thoughtSignature".to_string(), json!(sig));
                    }
                    parts.push(part);
                }
                if parts.is_empty() {
                    parts.push(json!({ "text": "" }));
                }
                contents.push(json!({
                    "role": "model",
                    "parts": parts,
                }));
            }
            ChatRole::Tool => {
                let part = json!({
                    "functionResponse": {
                        "name": msg.tool_name.as_deref().unwrap_or("tool"),
                        "response": {
                            "result": msg.content,
                        }
                    }
                });
                let appended = if let Some(last) = contents.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                    && let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut)
                    && parts
                        .first()
                        .and_then(|p| p.get("functionResponse"))
                        .is_some()
                {
                    parts.push(part.clone());
                    true
                } else {
                    false
                };
                if !appended {
                    contents.push(json!({
                        "role": "user",
                        "parts": [part],
                    }));
                }
            }
        }
    }

    let mut body = json!({
        "contents": contents,
    });

    if let Some(obj) = body.as_object_mut() {
        if !system_parts.is_empty() {
            obj.insert(
                "systemInstruction".to_string(),
                json!({
                    "parts": [{ "text": system_parts.join("\n\n") }]
                }),
            );
        }
        if !tools.is_empty() {
            let decls: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": sanitize_gemini_schema(&t.input_schema),
                    })
                })
                .collect();
            obj.insert(
                "tools".to_string(),
                json!([{ "functionDeclarations": decls }]),
            );
        }
        if config.temperature.is_some() || config.max_tokens.is_some() {
            let mut gen_cfg = serde_json::Map::new();
            if let Some(temp) = config.temperature {
                gen_cfg.insert("temperature".to_string(), json!(temp));
            }
            if let Some(max_tok) = config.max_tokens {
                gen_cfg.insert("maxOutputTokens".to_string(), json!(max_tok));
            }
            obj.insert("generationConfig".to_string(), Value::Object(gen_cfg));
        }
    }

    body
}

async fn stream_gemini_chat<F>(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    on_delta: &mut F,
) -> Result<LlmCompletion>
where
    F: FnMut(LlmStreamDelta),
{
    let url = resolve_gemini_url(&config.base_url, &config.model);
    let client = build_http_client(&url)?;
    let body = build_gemini_request_body(config, messages, tools);

    let api_key = config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let resp = send_with_retry(&url, || {
        let mut req = client.post(&url).json(&body);
        if let Some(ref key) = api_key {
            req = req.header("x-goog-api-key", key);
        }
        req
    })
    .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        bail!("Gemini API returned {status}: {err_body}");
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut completion = LlmCompletion::default();
    let mut next_call_idx = 0usize;

    while let Some(chunk_res) = tokio::time::timeout(STREAM_CHUNK_IDLE_TIMEOUT, stream.next())
        .await
        .context("Gemini stream timed out waiting for next chunk")?
    {
        let bytes = chunk_res?;
        raw_buf.extend_from_slice(&bytes);
        while let Some(line) = take_next_line(&mut raw_buf) {
            process_gemini_sse_line(&line, &mut next_call_idx, &mut completion, on_delta)?;
        }
    }

    if let Some(line) = drain_remaining_line(&mut raw_buf) {
        process_gemini_sse_line(&line, &mut next_call_idx, &mut completion, on_delta)?;
    }

    completion.estimated_cost_micros_usd = estimate_cost_micros_usd(
        &config.model,
        completion.input_tokens,
        completion.cached_input_tokens,
        completion.output_tokens,
    );
    if completion.input_tokens > 0 || completion.output_tokens > 0 {
        on_delta(LlmStreamDelta::Usage {
            input_tokens: completion.input_tokens,
            output_tokens: completion.output_tokens,
        });
    }
    on_delta(LlmStreamDelta::Done);
    Ok(completion)
}

fn process_gemini_sse_line<F>(
    line: &str,
    next_call_idx: &mut usize,
    completion: &mut LlmCompletion,
    on_delta: &mut F,
) -> Result<()>
where
    F: FnMut(LlmStreamDelta),
{
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(());
    }
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return Ok(());
    };
    let payload = payload.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return Ok(());
    }

    let val: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };

    if let Some(err_msg) = val.pointer("/error/message").and_then(Value::as_str) {
        bail!("Gemini stream error: {err_msg}");
    }

    if let Some(prompt_toks) = val
        .pointer("/usageMetadata/promptTokenCount")
        .and_then(Value::as_u64)
    {
        completion.input_tokens = prompt_toks;
    }
    if let Some(cand_toks) = val
        .pointer("/usageMetadata/candidatesTokenCount")
        .and_then(Value::as_u64)
    {
        completion.output_tokens = cand_toks;
    }

    if let Some(cached_toks) = val
        .pointer("/usageMetadata/cachedContentTokenCount")
        .and_then(Value::as_u64)
    {
        completion.cached_input_tokens = cached_toks;
    }
    if let Some(reason) = val
        .pointer("/candidates/0/finishReason")
        .and_then(Value::as_str)
    {
        completion.finish_reason = Some(reason.to_string());
    }

    if let Some(parts) = val
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(sig) = part.get("thoughtSignature").and_then(Value::as_str)
                && !sig.is_empty()
            {
                completion.thinking_signature = Some(sig.to_string());
            }
            let is_thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
            if let Some(text) = part.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                if is_thought {
                    completion.thinking.push_str(text);
                    on_delta(LlmStreamDelta::Thinking(text.to_string()));
                } else {
                    completion.text.push_str(text);
                    on_delta(LlmStreamDelta::Text(text.to_string()));
                }
            }
            if let Some(fc) = part.get("functionCall")
                && let Some(name) = fc.get("name").and_then(Value::as_str)
            {
                let args_val = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let arguments_json = serde_json::to_string(&args_val)?;
                let id = format!("gemini_call_{}", *next_call_idx);
                *next_call_idx += 1;
                completion.tool_calls.push(ToolCallRequest {
                    id: id.clone(),
                    name: name.to_string(),
                    arguments_json: arguments_json.clone(),
                });
                on_delta(LlmStreamDelta::ToolCall {
                    id,
                    name: name.to_string(),
                    arguments_json,
                });
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Ollama (`/api/chat` NDJSON)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct OllamaNdjsonChunk {
    #[serde(default)]
    message: Option<OllamaNdjsonMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct OllamaNdjsonMessage {
    #[serde(default)]
    content: String,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OllamaToolCall>,
}

#[derive(Debug, Deserialize)]
struct OllamaToolCall {
    #[serde(default)]
    id: Option<String>,
    function: OllamaToolFunction,
}

#[derive(Debug, Deserialize)]
struct OllamaToolFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn build_ollama_request_body(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> Value {
    let msgs: Vec<Value> = messages
        .iter()
        .map(|m| match m.role {
            ChatRole::System => json!({ "role": "system", "content": m.content }),
            ChatRole::User => {
                if m.images.is_empty() {
                    json!({ "role": "user", "content": m.content })
                } else {
                    let imgs: Vec<&str> = m.images.iter().map(|i| i.base64_data.as_str()).collect();
                    json!({ "role": "user", "content": m.content, "images": imgs })
                }
            }
            ChatRole::Assistant => {
                if m.tool_calls.is_empty() {
                    json!({ "role": "assistant", "content": m.content })
                } else {
                    let tcs: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            let args: Value = serde_json::from_str(&tc.arguments_json)
                                .unwrap_or_else(|_| json!({}));
                            json!({
                                "function": {
                                    "name": tc.name,
                                    "arguments": args,
                                }
                            })
                        })
                        .collect();
                    json!({
                        "role": "assistant",
                        "content": m.content,
                        "tool_calls": tcs,
                    })
                }
            }
            ChatRole::Tool => {
                let mut obj = serde_json::Map::new();
                obj.insert("role".to_string(), json!("tool"));
                obj.insert("content".to_string(), json!(m.content));
                if let Some(name) = &m.tool_name {
                    obj.insert("tool_name".to_string(), json!(name));
                }
                Value::Object(obj)
            }
        })
        .collect();

    let mut body = json!({
        "model": config.model,
        "messages": msgs,
        "stream": true,
        "keep_alive": format!("{}s", config.keep_alive_secs),
    });

    if let Some(obj) = body.as_object_mut() {
        if config.temperature.is_some() || config.max_tokens.is_some() {
            let mut opts = serde_json::Map::new();
            if let Some(temp) = config.temperature {
                opts.insert("temperature".to_string(), json!(temp));
            }
            if let Some(max_tok) = config.max_tokens {
                opts.insert("num_predict".to_string(), json!(max_tok));
            }
            obj.insert("options".to_string(), Value::Object(opts));
        }
        if !tools.is_empty() {
            let tool_vals: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tool_vals));
        }
    }

    body
}

async fn stream_ollama_chat<F>(
    config: &LlmProviderConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    on_delta: &mut F,
) -> Result<LlmCompletion>
where
    F: FnMut(LlmStreamDelta),
{
    let url = resolve_ollama_url(&config.base_url);
    let client = build_http_client(&url)?;
    let body = build_ollama_request_body(config, messages, tools);

    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url} failed"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        bail!("Ollama /api/chat returned {status}: {err_body}");
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut completion = LlmCompletion::default();
    let mut next_call_idx = 0usize;
    let mut done_seen = false;

    while let Some(chunk_res) = stream.next().await {
        let bytes = chunk_res?;
        raw_buf.extend_from_slice(&bytes);
        while let Some(line) = take_next_line(&mut raw_buf) {
            if process_ollama_ndjson_line(
                &line,
                &mut next_call_idx,
                &mut completion,
                &mut done_seen,
                on_delta,
            )? {
                break;
            }
        }
        if done_seen {
            break;
        }
    }

    if !done_seen && let Some(line) = drain_remaining_line(&mut raw_buf) {
        let _ = process_ollama_ndjson_line(
            &line,
            &mut next_call_idx,
            &mut completion,
            &mut done_seen,
            on_delta,
        )?;
    }

    if completion.input_tokens > 0 || completion.output_tokens > 0 {
        on_delta(LlmStreamDelta::Usage {
            input_tokens: completion.input_tokens,
            output_tokens: completion.output_tokens,
        });
    }
    on_delta(LlmStreamDelta::Done);
    Ok(completion)
}

fn process_ollama_ndjson_line<F>(
    line: &str,
    next_call_idx: &mut usize,
    completion: &mut LlmCompletion,
    done_seen: &mut bool,
    on_delta: &mut F,
) -> Result<bool>
where
    F: FnMut(LlmStreamDelta),
{
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }

    let chunk: OllamaNdjsonChunk = serde_json::from_str(trimmed)
        .with_context(|| format!("invalid Ollama NDJSON chunk: {trimmed}"))?;
    if let Some(err) = chunk.error {
        bail!("Ollama error: {err}");
    }

    if let Some(in_tok) = chunk.prompt_eval_count {
        completion.input_tokens = in_tok;
    }
    if let Some(out_tok) = chunk.eval_count {
        completion.output_tokens = out_tok;
    }

    if let Some(msg) = chunk.message {
        if let Some(thought) = msg.thinking
            && !thought.is_empty()
        {
            completion.thinking.push_str(&thought);
            on_delta(LlmStreamDelta::Thinking(thought));
        }
        if !msg.content.is_empty() {
            completion.text.push_str(&msg.content);
            on_delta(LlmStreamDelta::Text(msg.content));
        }
        for tc in msg.tool_calls {
            let id = tc
                .id
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let id = format!("ollama_call_{}", *next_call_idx);
                    *next_call_idx += 1;
                    id
                });
            let arguments_json = match tc.function.arguments {
                Value::String(s) => s,
                Value::Null => "{}".to_string(),
                other => serde_json::to_string(&other)?,
            };
            completion.tool_calls.push(ToolCallRequest {
                id: id.clone(),
                name: tc.function.name.clone(),
                arguments_json: arguments_json.clone(),
            });
            on_delta(LlmStreamDelta::ToolCall {
                id,
                name: tc.function.name,
                arguments_json,
            });
        }
    }

    if chunk.done {
        *done_seen = true;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
pub(crate) mod test_mock {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(crate) struct RecordedHttpRequest {
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    pub(crate) async fn spawn_one_shot_http_server(
        content_type: &'static str,
        chunks: Vec<&'static str>,
    ) -> (
        String,
        tokio::sync::oneshot::Receiver<RecordedHttpRequest>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut socket).await;
            let _ = tx.send(req);

            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            for chunk in chunks {
                let frame = format!("{:X}\r\n{}\r\n", chunk.len(), chunk);
                socket.write_all(frame.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            socket.flush().await.unwrap();
        });

        (format!("http://127.0.0.1:{port}"), rx)
    }

    pub(crate) async fn read_http_request(
        socket: &mut tokio::net::TcpStream,
    ) -> RecordedHttpRequest {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = socket.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP request headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }

        let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_str.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_string();

        let mut content_length = 0usize;
        let mut headers = Vec::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                }
                headers.push((key, val));
            }
        }

        while buf.len() < header_end + content_length {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        let body_end = (header_end + content_length).min(buf.len());
        let body = String::from_utf8_lossy(&buf[header_end..body_end]).into_owned();
        RecordedHttpRequest {
            path,
            headers,
            body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_mock::spawn_one_shot_http_server;
    use super::*;

    fn sample_tools() -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            requires_approval: false,
        }]
    }

    #[tokio::test]
    async fn streams_openai_with_split_tool_call_reassembly() {
        let chunks = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Checking \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"src/lib.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\n",
            "data: [DONE]\n\n",
        ];
        let (base_url, req_rx) = spawn_one_shot_http_server("text/event-stream", chunks).await;

        let cfg = LlmProviderConfig {
            kind: LlmProviderKind::OpenAi,
            base_url,
            api_key: Some("sk-test".to_string()),
            model: "gpt-4o".to_string(),
            temperature: Some(0.1),
            max_tokens: Some(512),
            keep_alive_secs: 30,
        };
        let msgs = vec![ChatMessage::system("Be concise"), ChatMessage::user("Read lib.rs")];
        let mut deltas = Vec::new();

        let completion = stream_llm_chat(&cfg, &msgs, &sample_tools(), None, None, |d| {
            deltas.push(d);
        })
        .await
        .unwrap();

        let recorded = req_rx.await.unwrap();
        assert_eq!(recorded.path, "/v1/chat/completions");
        assert!(recorded
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer sk-test"));

        assert_eq!(completion.text, "Checking ");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].id, "call_abc");
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(
            completion.tool_calls[0].arguments_json,
            r#"{"path":"src/lib.rs"}"#
        );
        assert_eq!(completion.input_tokens, 12);
        assert_eq!(completion.output_tokens, 8);
        assert!(matches!(deltas.last(), Some(LlmStreamDelta::Done)));
    }

    #[tokio::test]
    async fn streams_anthropic_with_top_level_system_thinking_and_tool_use() {
        let chunks = vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":21}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Planning...\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Opening file.\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\": \"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"Cargo.toml\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":14}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ];
        let (base_url, req_rx) = spawn_one_shot_http_server("text/event-stream", chunks).await;

        let cfg = LlmProviderConfig {
            kind: LlmProviderKind::Anthropic,
            base_url,
            api_key: Some("ant-key".to_string()),
            model: "claude-3-7-sonnet".to_string(),
            temperature: Some(0.0),
            max_tokens: None, // verifies mandatory 4096 default
            keep_alive_secs: 30,
        };
        let msgs = vec![
            ChatMessage::system("Top-level system instruction"),
            ChatMessage::user("Inspect Cargo.toml"),
        ];

        let mut deltas = Vec::new();
        let completion = stream_llm_chat(&cfg, &msgs, &sample_tools(), None, None, |d| {
            deltas.push(d);
        })
        .await
        .unwrap();

        let recorded = req_rx.await.unwrap();
        assert_eq!(recorded.path, "/v1/messages");
        assert!(recorded
            .headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "ant-key"));
        assert!(recorded
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01"));

        let req_json: Value = serde_json::from_str(&recorded.body).unwrap();
        assert_eq!(
            req_json.pointer("/system/0/text").and_then(Value::as_str),
            Some("Top-level system instruction")
        );
        assert_eq!(
            req_json.pointer("/system/0/cache_control/type").and_then(Value::as_str),
            Some("ephemeral")
        );
        assert_eq!(
            req_json.pointer("/tools/0/cache_control/type").and_then(Value::as_str),
            Some("ephemeral")
        );
        assert_eq!(req_json.get("max_tokens").and_then(Value::as_u64), Some(4096));
        let sent_msgs = req_json.get("messages").and_then(Value::as_array).unwrap();
        assert_eq!(sent_msgs.len(), 1);
        assert_eq!(sent_msgs[0].get("role").and_then(Value::as_str), Some("user"));

        assert_eq!(completion.thinking, "Planning...");
        assert_eq!(completion.text, "Opening file.");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].id, "toolu_1");
        assert_eq!(
            completion.tool_calls[0].arguments_json,
            r#"{"path": "Cargo.toml"}"#
        );
        assert_eq!(completion.input_tokens, 21);
        assert_eq!(completion.output_tokens, 14);
        assert!(completion.estimated_cost_micros_usd > 0);
        assert!(deltas.contains(&LlmStreamDelta::Thinking("Planning...".to_string())));
    }

    #[test]
    fn sanitizes_gemini_schema_and_estimates_costs() {
        let dirty = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": { "type": "string", "default": ".", "title": "Path" }
            }
        });
        let clean = sanitize_gemini_schema(&dirty);
        assert!(clean.get("$schema").is_none());
        assert!(clean.get("additionalProperties").is_none());
        assert!(clean.pointer("/properties/path/default").is_none());
        assert_eq!(clean.pointer("/properties/path/type").and_then(Value::as_str), Some("string"));

        let sonnet = estimate_cost_micros_usd("claude-3-7-sonnet", 1000, 500, 1000);
        assert!(sonnet > 0);
        assert_eq!(estimate_cost_micros_usd("qwen2.5-coder:3b", 1000, 0, 1000), 0);
    }

    #[tokio::test]
    async fn streams_gemini_sse_with_thought_text_and_function_call() {
        let chunks = vec![
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"Thinking step\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Calling tool\"},{\"functionCall\":{\"name\":\"read_file\",\"args\":{\"path\":\"README.md\"}}}]}}],\"usageMetadata\":{\"promptTokenCount\":9,\"candidatesTokenCount\":5}}\n\n",
        ];
        let (base_url, req_rx) = spawn_one_shot_http_server("text/event-stream", chunks).await;

        let cfg = LlmProviderConfig {
            kind: LlmProviderKind::Gemini,
            base_url,
            api_key: Some("gem-key".to_string()),
            model: "gemini-2.5-pro".to_string(),
            temperature: Some(0.2),
            max_tokens: Some(1024),
            keep_alive_secs: 30,
        };
        let msgs = vec![
            ChatMessage::system("Sys prompt"),
            ChatMessage::user("Read README"),
        ];

        let completion = stream_llm_chat(&cfg, &msgs, &sample_tools(), None, None, |_| {})
            .await
            .unwrap();

        let recorded = req_rx.await.unwrap();
        assert_eq!(
            recorded.path,
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert!(recorded
            .headers
            .iter()
            .any(|(k, v)| k == "x-goog-api-key" && v == "gem-key"));
        let req_json: Value = serde_json::from_str(&recorded.body).unwrap();
        assert_eq!(
            req_json
                .pointer("/systemInstruction/parts/0/text")
                .and_then(Value::as_str),
            Some("Sys prompt")
        );

        assert_eq!(completion.thinking, "Thinking step");
        assert_eq!(completion.text, "Calling tool");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(
            completion.tool_calls[0].arguments_json,
            r#"{"path":"README.md"}"#
        );
        assert_eq!(completion.input_tokens, 9);
        assert_eq!(completion.output_tokens, 5);
    }

    #[tokio::test]
    async fn streams_ollama_ndjson_with_tool_calls() {
        let chunks = vec![
            "{\"message\":{\"role\":\"assistant\",\"thinking\":\"Let me check\",\"content\":\"\"},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"Sure, \",\"tool_calls\":[{\"function\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/main.rs\"}}}]},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"reading.\"},\"done\":true,\"prompt_eval_count\":15,\"eval_count\":7}\n",
        ];
        let (base_url, req_rx) = spawn_one_shot_http_server("application/x-ndjson", chunks).await;

        let cfg = LlmProviderConfig {
            kind: LlmProviderKind::Ollama,
            base_url,
            api_key: None,
            model: "qwen2.5-coder:3b".to_string(),
            temperature: Some(0.2),
            max_tokens: Some(256),
            keep_alive_secs: 45,
        };
        let msgs = vec![ChatMessage::user("Read main.rs")];

        let completion = stream_llm_chat(&cfg, &msgs, &sample_tools(), None, None, |_| {})
            .await
            .unwrap();

        let recorded = req_rx.await.unwrap();
        assert_eq!(recorded.path, "/api/chat");
        let req_json: Value = serde_json::from_str(&recorded.body).unwrap();
        assert_eq!(
            req_json.get("keep_alive").and_then(Value::as_str),
            Some("45s")
        );

        assert_eq!(completion.thinking, "Let me check");
        assert_eq!(completion.text, "Sure, reading.");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].name, "read_file");
        assert_eq!(
            completion.tool_calls[0].arguments_json,
            r#"{"path":"src/main.rs"}"#
        );
        assert_eq!(completion.input_tokens, 15);
        assert_eq!(completion.output_tokens, 7);
    }

    #[tokio::test]
    async fn openai_mid_stream_error_payload_bails_instead_of_dropping() {
        let chunks = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Partial \"}}]}\n\n",
            "data: {\"error\":{\"message\":\"context length exceeded\",\"type\":\"invalid_request_error\"}}\n\n",
        ];
        let (base_url, _req_rx) = spawn_one_shot_http_server("text/event-stream", chunks).await;

        let cfg = LlmProviderConfig {
            kind: LlmProviderKind::OpenAi,
            base_url,
            api_key: Some("sk-test".to_string()),
            model: "gpt-4o".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 30,
        };
        let msgs = vec![ChatMessage::user("Hello")];

        let err = stream_llm_chat(&cfg, &msgs, &[], None, None, |_| {})
            .await
            .expect_err("mid-stream OpenAI error payload must propagate as Err");
        assert!(
            err.to_string().contains("context length exceeded"),
            "unexpected error message: {err}"
        );
    }
}
