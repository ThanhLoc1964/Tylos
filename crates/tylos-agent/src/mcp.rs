//! Model Context Protocol (MCP) client supporting Stdio (NDJSON) and
//! HTTP/SSE transports, plus `tylos_ai::ToolExecutor` integration.

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, oneshot};
use tylos_ai::{BoxFuture, ToolDefinition, ToolExecutor};
use tylos_terminal::{ProcessTreeGuard, resolve_command_for_spawn};
use tylos_workspace::{McpServerConfig, McpTransportKind};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Transport configuration for connecting to an MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
    },
    Http {
        url: String,
        headers: HashMap<String, String>,
    },
}

impl McpTransport {
    pub fn from_config(cfg: &McpServerConfig) -> Result<Self> {
        match cfg.transport {
            McpTransportKind::Stdio => {
                let command = cfg
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("MCP stdio server '{}' is missing 'command'", cfg.name)
                    })?
                    .to_string();
                Ok(Self::Stdio {
                    command: interpolate_env_vars(&command),
                    args: cfg.args.iter().map(|a| interpolate_env_vars(a)).collect(),
                    env: cfg
                        .env
                        .iter()
                        .map(|(k, v)| (k.clone(), interpolate_env_vars(v)))
                        .collect(),
                })
            }
            McpTransportKind::Http => {
                let url = cfg
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!("MCP HTTP server '{}' is missing 'url'", cfg.name)
                    })?
                    .to_string();
                Ok(Self::Http {
                    url: interpolate_env_vars(&url),
                    headers: cfg
                        .headers
                        .iter()
                        .map(|(k, v)| (k.clone(), interpolate_env_vars(v)))
                        .collect(),
                })
            }
        }
    }
}

/// Interpolates `${ENV_VAR}` placeholders using the current process environment.
pub fn interpolate_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var_name = &after[..end];
            if !var_name.is_empty()
                && var_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && let Ok(val) = std::env::var(var_name)
            {
                out.push_str(&val);
            } else {
                out.push_str(&rest[start..start + 2 + end + 1]);
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

/// Resource descriptor returned by MCP `resources/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceInfo {
    pub uri: String,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

/// Prompt descriptor returned by MCP `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptInfo {
    pub name: String,
    pub description: Option<String>,
}

/// Tool metadata returned by MCP `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub read_only_hint: bool,
}

enum ClientInner {
    Stdio {
        stdin: Arc<Mutex<Option<ChildStdin>>>,
        child: Arc<Mutex<Option<Child>>>,
        process_job: Arc<Mutex<Option<ProcessTreeGuard>>>,
        pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
        closed: Arc<AtomicBool>,
        close_notify: Arc<Notify>,
    },
    Http {
        client: Client,
        url: String,
        headers: HashMap<String, String>,
        session_id: Mutex<Option<String>>,
        closed: AtomicBool,
    },
}

/// Connected MCP client speaking JSON-RPC 2.0 over Stdio NDJSON or HTTP/SSE.
pub struct McpClient {
    server_name: String,
    next_id: AtomicU64,
    inner: ClientInner,
}

impl McpClient {
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Connects to an MCP server and executes the `initialize` + `notifications/initialized` handshake.
    pub async fn connect(
        server_name: impl Into<String>,
        transport: McpTransport,
    ) -> Result<Arc<Self>> {
        Self::connect_with_root(server_name, transport, None).await
    }

    /// Connects to an MCP server anchored to `workspace_root` (used for stdio cwd & `roots/list`).
    pub async fn connect_with_root(
        server_name: impl Into<String>,
        transport: McpTransport,
        workspace_root: Option<PathBuf>,
    ) -> Result<Arc<Self>> {
        let server_name = server_name.into();
        let client = match transport {
            McpTransport::Stdio { command, args, env } => {
                Self::connect_stdio(&server_name, &command, &args, &env, workspace_root).await?
            }
            McpTransport::Http { url, headers } => {
                Self::connect_http(&server_name, url, headers)?
            }
        };

        let _init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "roots": { "listChanged": false } },
                    "clientInfo": {
                        "name": "Tylos",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await
            .with_context(|| format!("MCP initialize failed for '{}'", client.server_name))?;

        let _ = client.notify("notifications/initialized", json!({})).await;

        Ok(client)
    }

    pub async fn connect_from_config(cfg: &McpServerConfig) -> Result<Arc<Self>> {
        Self::connect_from_config_in_workspace(cfg, None).await
    }

    pub async fn connect_from_config_in_workspace(
        cfg: &McpServerConfig,
        workspace_root: Option<PathBuf>,
    ) -> Result<Arc<Self>> {
        let transport = McpTransport::from_config(cfg)?;
        Self::connect_with_root(cfg.name.clone(), transport, workspace_root).await
    }

    async fn connect_stdio(
        server_name: &str,
        raw_command: &str,
        raw_args: &[String],
        env: &HashMap<String, String>,
        workspace_root: Option<PathBuf>,
    ) -> Result<Arc<Self>> {
        let (program, args) = match resolve_command_for_spawn(raw_command, raw_args) {
            Some(resolved) => (resolved.program, resolved.args),
            None => (raw_command.to_string(), raw_args.to_vec()),
        };

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ref root) = workspace_root
            && root.is_dir()
        {
            cmd.current_dir(root);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().with_context(|| {
            format!("failed to spawn MCP stdio server '{server_name}' ({program})")
        })?;
        let process_job = Arc::new(Mutex::new(
            child.id().and_then(ProcessTreeGuard::for_pid),
        ));

        let child_stdin = child
            .stdin
            .take()
            .context("failed to capture MCP stdio stdin")?;
        let child_stdout = child
            .stdout
            .take()
            .context("failed to capture MCP stdio stdout")?;
        if let Some(child_stderr) = child.stderr.take() {
            let sname = server_name.to_string();
            tokio::spawn(async move {
                let mut lines = BufReader::new(child_stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        tracing::debug!(mcp = %sname, stderr = %line, "mcp stderr");
                    }
                }
            });
        }

        let stdin = Arc::new(Mutex::new(Some(child_stdin)));
        let child = Arc::new(Mutex::new(Some(child)));
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());

        {
            let pending_bg = Arc::clone(&pending);
            let stdin_bg = Arc::clone(&stdin);
            let closed_bg = Arc::clone(&closed);
            let notify_bg = Arc::clone(&close_notify);
            let sname = server_name.to_string();
            let root_for_mcp = workspace_root.clone();

            tokio::spawn(async move {
                let mut lines = BufReader::new(child_stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                        tracing::debug!(mcp = %sname, line = %trimmed, "ignoring non-JSON MCP line");
                        continue;
                    };
                    // Handle server-initiated requests (e.g., `roots/list` & `ping`).
                    if let Some(method) = val.get("method").and_then(Value::as_str)
                        && let Some(req_id) = val.get("id").filter(|id| !id.is_null())
                    {
                        let result = match method {
                            "roots/list" => {
                                let root_dir = root_for_mcp
                                    .clone()
                                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                                let root_name = root_dir
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("workspace")
                                    .to_string();
                                let uri = format!(
                                    "file:///{}",
                                    root_dir.to_string_lossy().trim_start_matches('/').replace('\\', "/")
                                );
                                json!({ "roots": [{ "uri": uri, "name": root_name }] })
                            }
                            "ping" => json!({}),
                            _ => json!({}),
                        };
                        let resp = json!({ "jsonrpc": "2.0", "id": req_id, "result": result });
                        if let Ok(mut s) = serde_json::to_string(&resp) {
                            s.push('\n');
                            let mut guard = stdin_bg.lock().await;
                            if let Some(w) = guard.as_mut() {
                                let _ = w.write_all(s.as_bytes()).await;
                                let _ = w.flush().await;
                            }
                        }
                        continue;
                    }
                    if let Some(id) = val.get("id").and_then(Value::as_u64)
                        && let Some(tx) = pending_bg.lock().await.remove(&id)
                    {
                        if let Some(err_obj) = val.get("error").filter(|e| !e.is_null()) {
                            let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                            let msg = err_obj
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("MCP error");
                            let _ = tx.send(Err(anyhow::anyhow!("MCP error ({code}): {msg}")));
                        } else {
                            let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                }

                closed_bg.store(true, Ordering::SeqCst);
                let mut guard = pending_bg.lock().await;
                for (_, tx) in guard.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("MCP stdio server '{sname}' disconnected")));
                }
                notify_bg.notify_waiters();
            });
        }

        Ok(Arc::new(Self {
            server_name: server_name.to_string(),
            next_id: AtomicU64::new(1),
            inner: ClientInner::Stdio {
                stdin,
                child,
                process_job,
                pending,
                closed,
                close_notify,
            },
        }))
    }

    fn connect_http(
        server_name: &str,
        url: String,
        headers: HashMap<String, String>,
    ) -> Result<Arc<Self>> {
        let mut builder = Client::builder().timeout(Duration::from_secs(60));
        let lower = url.to_ascii_lowercase();
        if lower.contains("127.0.0.1") || lower.contains("localhost") || lower.contains("::1") {
            builder = builder.no_proxy();
        }
        let client = builder.build().context("failed to build MCP HTTP client")?;
        Ok(Arc::new(Self {
            server_name: server_name.to_string(),
            next_id: AtomicU64::new(1),
            inner: ClientInner::Http {
                client,
                url,
                headers,
                session_id: Mutex::new(None),
                closed: AtomicBool::new(false),
            },
        }))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        match &self.inner {
            ClientInner::Stdio {
                stdin,
                pending,
                closed,
                close_notify,
                ..
            } => {
                if closed.load(Ordering::SeqCst) {
                    bail!("MCP stdio client '{}' is closed", self.server_name);
                }
                let (tx, rx) = oneshot::channel();
                pending.lock().await.insert(id, tx);

                let mut line = serde_json::to_string(&payload)?;
                line.push('\n');
                let write_res = async {
                    let mut guard = stdin.lock().await;
                    let w = guard
                        .as_mut()
                        .ok_or_else(|| anyhow::anyhow!("MCP stdin closed"))?;
                    w.write_all(line.as_bytes()).await?;
                    w.flush().await?;
                    Ok::<(), anyhow::Error>(())
                }
                .await;

                if let Err(err) = write_res {
                    pending.lock().await.remove(&id);
                    return Err(err);
                }

                tokio::select! {
                    biased;
                    _ = close_notify.notified() => {
                        pending.lock().await.remove(&id);
                        bail!("MCP stdio server '{}' closed while waiting for '{method}'", self.server_name);
                    }
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {
                        pending.lock().await.remove(&id);
                        bail!("MCP stdio server '{}' timed out after 30s on '{method}'", self.server_name);
                    }
                    res = rx => {
                        res.map_err(|_| anyhow::anyhow!("MCP response channel dropped for '{method}'"))?
                    }
                }
            }
            ClientInner::Http {
                client,
                url,
                headers,
                session_id,
                closed,
            } => {
                if closed.load(Ordering::SeqCst) {
                    bail!("MCP HTTP client '{}' is closed", self.server_name);
                }
                let mut req = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream")
                    .json(&payload);

                for (k, v) in headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(sid) = session_id.lock().await.as_deref() {
                    req = req.header("Mcp-Session-Id", sid);
                }

                let resp = req
                    .send()
                    .await
                    .with_context(|| format!("MCP HTTP POST '{url}' failed"))?;

                if let Some(new_sid) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                {
                    *session_id.lock().await = Some(new_sid.to_string());
                }

                let status = resp.status();
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body = resp.text().await?;

                if !status.is_success() {
                    bail!("MCP HTTP endpoint returned {status}: {body}");
                }

                let rpc_val = if content_type.contains("text/event-stream") {
                    parse_sse_jsonrpc_response(&body, id)?
                } else {
                    serde_json::from_str::<Value>(&body).with_context(|| {
                        format!("invalid JSON-RPC response from MCP HTTP server: {body}")
                    })?
                };

                if let Some(err_obj) = rpc_val.get("error").filter(|e| !e.is_null()) {
                    let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                    let msg = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP error");
                    bail!("MCP HTTP error ({code}): {msg}");
                }
                Ok(rpc_val.get("result").cloned().unwrap_or(Value::Null))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        match &self.inner {
            ClientInner::Stdio { stdin, closed, .. } => {
                if closed.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let mut line = serde_json::to_string(&payload)?;
                line.push('\n');
                let mut guard = stdin.lock().await;
                if let Some(w) = guard.as_mut() {
                    w.write_all(line.as_bytes()).await?;
                    w.flush().await?;
                }
                Ok(())
            }
            ClientInner::Http {
                client,
                url,
                headers,
                session_id,
                closed,
            } => {
                if closed.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let mut req = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream")
                    .json(&payload);
                for (k, v) in headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(sid) = session_id.lock().await.as_deref() {
                    req = req.header("Mcp-Session-Id", sid);
                }
                let _ = req.send().await;
                Ok(())
            }
        }
    }

    /// Queries all tools offered by the MCP server (`tools/list`, following `nextCursor`).
    pub async fn list_tools(&self) -> Result<Vec<McpToolInfo>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..32 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let res = self.request("tools/list", params).await?;
            if let Some(tools) = res.get("tools").and_then(Value::as_array) {
                for tool in tools {
                    let Some(name) = tool.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let description = tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let input_schema = tool
                        .get("inputSchema")
                        .or_else(|| tool.get("input_schema"))
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    let read_only_hint = tool
                        .pointer("/annotations/readOnlyHint")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    all.push(McpToolInfo {
                        name: name.to_string(),
                        description,
                        input_schema,
                        read_only_hint,
                    });
                }
            }
            cursor = res
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if cursor.is_none() {
                break;
            }
        }

        Ok(all)
    }

    /// Queries resources exposed by the MCP server (`resources/list`).
    pub async fn list_resources(&self) -> Result<Vec<McpResourceInfo>> {
        let res = self.request("resources/list", json!({})).await?;
        let mut out = Vec::new();
        if let Some(arr) = res.get("resources").and_then(Value::as_array) {
            for r in arr {
                let Some(uri) = r.get("uri").and_then(Value::as_str) else {
                    continue;
                };
                out.push(McpResourceInfo {
                    uri: uri.to_string(),
                    name: r
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(uri)
                        .to_string(),
                    description: r.get("description").and_then(Value::as_str).map(ToString::to_string),
                    mime_type: r.get("mimeType").and_then(Value::as_str).map(ToString::to_string),
                });
            }
        }
        Ok(out)
    }

    /// Reads an MCP resource by URI (`resources/read`).
    pub async fn read_resource(&self, uri: &str) -> Result<String> {
        let res = self.request("resources/read", json!({ "uri": uri })).await?;
        let mut parts = Vec::new();
        if let Some(arr) = res.get("contents").and_then(Value::as_array) {
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                } else if let Some(b) = item.get("blob").and_then(Value::as_str) {
                    parts.push(format!("[binary blob: {} base64 chars]", b.len()));
                }
            }
        }
        Ok(if parts.is_empty() {
            res.to_string()
        } else {
            parts.join("\n")
        })
    }

    /// Lists reusable prompt templates offered by the MCP server (`prompts/list`).
    pub async fn list_prompts(&self) -> Result<Vec<McpPromptInfo>> {
        let res = self.request("prompts/list", json!({})).await?;
        let mut out = Vec::new();
        if let Some(arr) = res.get("prompts").and_then(Value::as_array) {
            for p in arr {
                let Some(name) = p.get("name").and_then(Value::as_str) else {
                    continue;
                };
                out.push(McpPromptInfo {
                    name: name.to_string(),
                    description: p.get("description").and_then(Value::as_str).map(ToString::to_string),
                });
            }
        }
        Ok(out)
    }

    /// Expands a named MCP prompt template (`prompts/get`).
    pub async fn get_prompt(&self, name: &str, arguments: Value) -> Result<String> {
        let res = self
            .request(
                "prompts/get",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let mut parts = Vec::new();
        if let Some(arr) = res.get("messages").and_then(Value::as_array) {
            for m in arr {
                if let Some(t) = m.pointer("/content/text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                } else if let Some(t) = m.get("content").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
        }
        Ok(if parts.is_empty() {
            res.to_string()
        } else {
            parts.join("\n")
        })
    }

    /// Invokes `tools/call` on the MCP server and formats the returned content as text.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<String> {
        let res = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;

        let is_error = res
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut parts = Vec::new();
        if let Some(content) = res.get("content").and_then(Value::as_array) {
            for item in content {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    parts.push(text.to_string());
                } else {
                    parts.push(item.to_string());
                }
            }
        }
        let text = if parts.is_empty() {
            res.to_string()
        } else {
            parts.join("\n")
        };

        if is_error {
            bail!("MCP tool '{name}' failed: {text}");
        }
        Ok(text)
    }

    pub async fn close(&self) -> Result<()> {
        match &self.inner {
            ClientInner::Stdio {
                stdin,
                child,
                process_job,
                pending,
                closed,
                close_notify,
            } => {
                closed.store(true, Ordering::SeqCst);
                *stdin.lock().await = None;
                if let Some(guard) = process_job.lock().await.take() {
                    guard.terminate();
                    drop(guard);
                }
                if let Some(mut ch) = child.lock().await.take() {
                    let _ = ch.kill().await;
                    let _ = tokio::time::timeout(Duration::from_millis(500), ch.wait()).await;
                }
                let mut guard = pending.lock().await;
                for (_, tx) in guard.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("MCP client closed")));
                }
                close_notify.notify_waiters();
                Ok(())
            }
            ClientInner::Http { closed, .. } => {
                closed.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
    }
}

fn parse_sse_jsonrpc_response(body: &str, expected_id: u64) -> Result<Value> {
    let mut fallback: Option<Value> = None;
    let mut data_buf = String::new();

    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !data_buf.is_empty() {
                if let Ok(val) = serde_json::from_str::<Value>(data_buf.trim()) {
                    if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
                        return Ok(val);
                    }
                    if val.get("id").is_some_and(|id| !id.is_null()) {
                        fallback = Some(val);
                    }
                }
                data_buf.clear();
            }
            continue;
        }
        if let Some(payload) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(payload.trim_start());
        }
    }

    if !data_buf.is_empty()
        && let Ok(val) = serde_json::from_str::<Value>(data_buf.trim())
    {
        if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return Ok(val);
        }
        if val.get("id").is_some_and(|id| !id.is_null()) {
            fallback = Some(val);
        }
    }

    fallback.ok_or_else(|| anyhow::anyhow!("no JSON-RPC payload found in MCP SSE response"))
}

fn sanitize_tool_segment(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "server".to_string()
    } else {
        out
    }
}

/// Adapts a connected [`McpClient`] into a `tylos_ai::ToolExecutor`, exposing
/// tools under `mcp__<server>__<tool>`.
pub struct McpToolExecutor {
    client: Arc<McpClient>,
    requires_approval: bool,
    tools: Vec<(ToolDefinition, String)>,
}

impl McpToolExecutor {
    pub async fn from_client(client: Arc<McpClient>, requires_approval: bool) -> Result<Self> {
        let discovered = client.list_tools().await?;
        let server_seg = sanitize_tool_segment(client.server_name());
        let tools = discovered
            .into_iter()
            .map(|info| {
                let tool_seg = sanitize_tool_segment(&info.name);
                let mut qualified = format!("mcp__{server_seg}__{tool_seg}");
                if qualified.len() > 64 {
                    qualified.truncate(64);
                }
                let def = ToolDefinition {
                    name: qualified,
                    description: if info.description.is_empty() {
                        format!("MCP tool '{}' from '{}'", info.name, client.server_name())
                    } else {
                        info.description
                    },
                    input_schema: info.input_schema,
                    requires_approval: if info.read_only_hint {
                        false
                    } else {
                        requires_approval
                    },
                };
                (def, info.name)
            })
            .collect();

        Ok(Self {
            client,
            requires_approval,
            tools,
        })
    }

    pub fn client(&self) -> &Arc<McpClient> {
        &self.client
    }

    pub fn requires_approval(&self) -> bool {
        self.requires_approval
    }
}

impl ToolExecutor for McpToolExecutor {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|(def, _)| def.clone()).collect()
    }

    fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|(def, _)| def.name == name)
    }

    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let orig_name = self
                .tools
                .iter()
                .find(|(def, _)| def.name == name)
                .map(|(_, orig)| orig.as_str())
                .ok_or_else(|| anyhow::anyhow!("unknown MCP tool '{name}'"))?;
            self.client.call_tool(orig_name, args).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Pure-Rust stdio mock MCP server entrypoint invoked via `current_exe()`.
    #[test]
    fn mock_mcp_stdio_server_entry() {
        if std::env::var("TYLOS_MOCK_MCP_ROLE").as_deref() != Ok("server") {
            return;
        }
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut out = stdout.lock();

        for line_res in stdin.lock().lines() {
            let Ok(line) = line_res else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = msg.get("id").cloned() else {
                continue;
            };

            let resp = match method {
                "initialize" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "mock-stdio-mcp", "version": "1.0.0" }
                    }
                }),
                "tools/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "echo",
                            "description": "Echoes message",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "msg": { "type": "string" } },
                                "required": ["msg"]
                            }
                        }]
                    }
                }),
                "tools/call" => {
                    let msg_arg = msg["params"]["arguments"]["msg"]
                        .as_str()
                        .unwrap_or("");
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("stdio-echo:{msg_arg}") }],
                            "isError": false
                        }
                    })
                }
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "method not found" }
                }),
            };
            writeln!(out, "{resp}").unwrap();
            out.flush().unwrap();
        }
    }

    #[tokio::test]
    async fn mcp_stdio_client_and_tool_executor_roundtrip() {
        let exe = std::env::current_exe().unwrap();
        let mut env = HashMap::new();
        env.insert("TYLOS_MOCK_MCP_ROLE".to_string(), "server".to_string());

        let client = McpClient::connect(
            "demo",
            McpTransport::Stdio {
                command: exe.to_string_lossy().into_owned(),
                args: vec![
                    "--exact".to_string(),
                    "mcp::tests::mock_mcp_stdio_server_entry".to_string(),
                    "--nocapture".to_string(),
                ],
                env,
            },
        )
        .await
        .unwrap();

        let executor = McpToolExecutor::from_client(Arc::clone(&client), false)
            .await
            .unwrap();
        let tools = executor.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__demo__echo");

        let out = executor
            .execute("mcp__demo__echo", json!({ "msg": "tylos" }))
            .await
            .unwrap();
        assert_eq!(out, "stdio-echo:tylos");

        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn mcp_http_sse_client_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(hend) = header_end
                            && buf.len() >= hend + content_len
                        {
                            break;
                        }
                    }

                    let hend = header_end.unwrap_or(buf.len());
                    let body_str = String::from_utf8_lossy(&buf[hend..]);
                    let req: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned();

                    let Some(id_val) = id else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    };

                    if method == "tools/call" {
                        // Respond with SSE text/event-stream to exercise SSE parser
                        let tool_name = req["params"]["name"].as_str().unwrap_or("");
                        let val = req["params"]["arguments"]["x"].as_i64().unwrap_or(0);
                        let rpc = json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "result": {
                                "content": [{ "type": "text", "text": format!("{tool_name}:{}", val + 1) }]
                            }
                        });
                        let sse = format!("event: message\ndata: {rpc}\n\n");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess-http-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let result = match method {
                            "initialize" => json!({
                                "protocolVersion": "2024-11-05",
                                "capabilities": { "tools": {} }
                            }),
                            "tools/list" => json!({
                                "tools": [{
                                    "name": "inc",
                                    "description": "Increment x",
                                    "inputSchema": { "type": "object", "properties": { "x": { "type": "integer" } } }
                                }]
                            }),
                            _ => json!({}),
                        };
                        let rpc = json!({ "jsonrpc": "2.0", "id": id_val, "result": result }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-http-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            rpc.len(),
                            rpc
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let client = McpClient::connect(
            "http-demo",
            McpTransport::Http {
                url: format!("http://127.0.0.1:{port}/mcp"),
                headers: HashMap::new(),
            },
        )
        .await
        .unwrap();

        let executor = McpToolExecutor::from_client(Arc::clone(&client), true)
            .await
            .unwrap();
        let tools = executor.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__http-demo__inc");
        assert!(tools[0].requires_approval);

        let out = executor
            .execute("mcp__http-demo__inc", json!({ "x": 41 }))
            .await
            .unwrap();
        assert_eq!(out, "inc:42");

        client.close().await.unwrap();
    }
}
