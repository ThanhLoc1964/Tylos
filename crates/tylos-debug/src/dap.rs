//! Debug Adapter Protocol (DAP) stdio client for Tylos.

use anyhow::{Context, Result, anyhow, bail};
use futures_channel::mpsc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc as tokio_mpsc, oneshot};
use tylos_terminal::{ProcessTreeGuard, resolve_command_for_spawn};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Supported built-in DAP adapter presets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DapAdapterSpec {
    pub id: String,
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
    pub adapter_id: String,
}

pub fn builtin_dap_adapters() -> Vec<DapAdapterSpec> {
    vec![
        DapAdapterSpec {
            id: "codelldb".to_string(),
            label: "CodeLLDB (Rust / C / C++)".to_string(),
            command: "codelldb".to_string(),
            args: vec![],
            adapter_id: "lldb".to_string(),
        },
        DapAdapterSpec {
            id: "lldb-dap".to_string(),
            label: "LLDB-DAP (Rust / C / C++)".to_string(),
            command: "lldb-dap".to_string(),
            args: vec![],
            adapter_id: "lldb".to_string(),
        },
        DapAdapterSpec {
            id: "debugpy".to_string(),
            label: "debugpy (Python)".to_string(),
            command: "python".to_string(),
            args: vec!["-m".to_string(), "debugpy.adapter".to_string()],
            adapter_id: "python".to_string(),
        },
        DapAdapterSpec {
            id: "dlv".to_string(),
            label: "Delve (Go)".to_string(),
            command: "dlv".to_string(),
            args: vec!["dap".to_string()],
            adapter_id: "go".to_string(),
        },
        DapAdapterSpec {
            id: "netcoredbg".to_string(),
            label: "netcoredbg (.NET / C#)".to_string(),
            command: "netcoredbg".to_string(),
            args: vec!["--interpreter=vscode".to_string()],
            adapter_id: "coreclr".to_string(),
        },
        DapAdapterSpec {
            id: "node".to_string(),
            label: "Node.js / TS (js-debug-adapter)".to_string(),
            command: "js-debug-adapter".to_string(),
            args: vec![],
            adapter_id: "pwa-node".to_string(),
        },
    ]
}

/// Declarative debug configuration parsed from `.tylos/launch.json` or `.vscode/launch.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchConfig {
    pub name: String,
    pub adapter: String,
    pub request: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub port: Option<u16>,
    pub pid: Option<u32>,
    pub stop_on_entry: bool,
}

fn strip_jsonc_line_comments(raw: &str) -> String {
    raw.lines()
        .map(|line| {
            let mut in_str = false;
            let mut escaped = false;
            let bytes = line.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if in_str {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else if b == b'"' {
                    in_str = true;
                } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    return &line[..i];
                }
                i += 1;
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Discovers debug configurations from `.tylos/launch.json` and `.vscode/launch.json` across workspace roots.
pub fn discover_launch_configs(roots: &[tylos_workspace::WorkspaceRoot]) -> Vec<LaunchConfig> {
    let mut configs = Vec::new();
    for root in roots {
        let root_str = root.path.to_string_lossy().to_string();
        for rel in [".tylos/launch.json", ".vscode/launch.json"] {
            let path = root.path.join(rel);
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let cleaned = strip_jsonc_line_comments(&raw);
            let Ok(val) = serde_json::from_str::<Value>(&cleaned) else {
                continue;
            };
            let Some(arr) = val.get("configurations").and_then(Value::as_array) else {
                continue;
            };
            for item in arr {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let raw_type = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("lldb")
                    .to_ascii_lowercase();
                let adapter = match raw_type.as_str() {
                    "lldb" | "codelldb" => "codelldb",
                    "lldb-dap" => "lldb-dap",
                    "python" | "debugpy" => "debugpy",
                    "go" | "dlv" => "dlv",
                    "coreclr" | "netcoredbg" => "netcoredbg",
                    "node" | "pwa-node" | "node2" | "javascript" => "node",
                    other => other,
                }
                .to_string();
                let request = item
                    .get("request")
                    .and_then(Value::as_str)
                    .unwrap_or("launch")
                    .to_ascii_lowercase();
                let program = item
                    .get("program")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace("${workspaceFolder}", &root_str);
                let args = item
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.replace("${workspaceFolder}", &root_str))
                            .collect()
                    })
                    .unwrap_or_default();
                let cwd = item
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(|s| PathBuf::from(s.replace("${workspaceFolder}", &root_str)))
                    .unwrap_or_else(|| root.path.clone());
                let port = item
                    .get("port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok());
                let pid = item
                    .get("processId")
                    .and_then(Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok());
                let stop_on_entry = item
                    .get("stopOnEntry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                configs.push(LaunchConfig {
                    name: name.to_string(),
                    adapter,
                    request,
                    program,
                    args,
                    cwd,
                    port,
                    pid,
                    stop_on_entry,
                });
            }
        }
    }
    configs
}

pub fn detect_installed_adapters() -> Vec<(String, String)> {
    let mut found = Vec::new();
    for spec in builtin_dap_adapters() {
        if !command_on_path(&spec.command) {
            continue;
        }
        if spec.id == "debugpy" && !python_has_module(&spec.command, "debugpy") {
            continue;
        }
        found.push((spec.id, spec.command));
    }
    found
}

fn python_has_module(python_cmd: &str, module: &str) -> bool {
    let mut cmd = std::process::Command::new(python_cmd);
    cmd.args(["-c", &format!("import {module}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

fn command_on_path(cmd: &str) -> bool {
    let p = PathBuf::from(cmd);
    if p.is_absolute() && p.is_file() {
        return true;
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts: &[&str] = if p.extension().is_some() {
        &[""]
    } else {
        &[".exe", ".cmd", ".bat", ""]
    };
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    for dir in std::env::split_paths(&path_var) {
        for ext in exts {
            if dir.join(format!("{cmd}{ext}")).is_file() {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DapStackFrame {
    pub id: i64,
    pub name: String,
    pub source_path: Option<PathBuf>,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DapScope {
    pub name: String,
    pub variables_reference: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DapVariable {
    pub name: String,
    pub value: String,
    pub var_type: Option<String>,
    pub variables_reference: i64,
}

/// Async event emitted by a live DAP debug session.
#[derive(Debug, Clone)]
pub enum DapEvent {
    Initialized,
    Stopped {
        thread_id: i64,
        reason: String,
        description: Option<String>,
    },
    Continued {
        thread_id: i64,
    },
    Output {
        category: String,
        text: String,
    },
    Terminated,
    Exited {
        exit_code: i64,
    },
}

#[derive(Debug, Deserialize)]
struct DapEnvelope {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(default)]
    request_seq: Option<i64>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    event: Option<String>,
}

/// Live stdio DAP session controlling a debuggee process.
pub struct DapClient {
    next_seq: AtomicI64,
    outgoing_tx: tokio_mpsc::UnboundedSender<Value>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>>,
    child: Arc<Mutex<Option<Child>>>,
    process_job: Arc<Mutex<Option<ProcessTreeGuard>>>,
}

impl DapClient {
    pub async fn start(
        command: &str,
        args: &[String],
        cwd: &Path,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<DapEvent>)> {
        let (spawn_prog, spawn_args) = match resolve_command_for_spawn(command, args) {
            Some(resolved) => (resolved.program, resolved.args),
            None => (command.to_string(), args.to_vec()),
        };

        let mut cmd = Command::new(&spawn_prog);
        cmd.args(&spawn_args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn DAP adapter '{command}'"))?;
        let process_job = Arc::new(Mutex::new(
            child.id().and_then(ProcessTreeGuard::for_pid),
        ));
        let stdin = child.stdin.take().context("missing DAP stdin")?;
        let stdout = child.stdout.take().context("missing DAP stdout")?;
        let stderr = child.stderr.take();

        let (outgoing_tx, mut outgoing_rx) = tokio_mpsc::unbounded_channel::<Value>();
        let (event_tx, event_rx) = mpsc::unbounded::<DapEvent>();
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        if let Some(err_stream) = stderr {
            let err_tx = event_tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err_stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        let _ = err_tx.unbounded_send(DapEvent::Output {
                            category: "stderr".to_string(),
                            text: line,
                        });
                    }
                }
            });
        }

        tokio::spawn(async move {
            let mut writer = stdin;
            while let Some(msg) = outgoing_rx.recv().await {
                if write_dap_frame(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let ev_tx = event_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_dap_frame(&mut reader).await {
                    Ok(Some(env)) => match env.msg_type.as_str() {
                        "response" => {
                            if let Some(req_seq) = env.request_seq
                                && let Some(tx) = pending_reader.lock().await.remove(&req_seq)
                            {
                                if env.success.unwrap_or(true) {
                                    let _ = tx.send(Ok(env.body.unwrap_or(Value::Null)));
                                } else {
                                    let _ = tx.send(Err(anyhow!(
                                        "DAP error: {}",
                                        env.message.unwrap_or_else(|| "request failed".to_string())
                                    )));
                                }
                            }
                        }
                        "event" => {
                            if let Some(ev) = parse_dap_event(env.event.as_deref(), env.body) {
                                let _ = ev_tx.unbounded_send(ev);
                            }
                        }
                        _ => {}
                    },
                    Ok(None) | Err(_) => break,
                }
            }
            let mut guard = pending_reader.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(anyhow!("DAP adapter disconnected")));
            }
            let _ = ev_tx.unbounded_send(DapEvent::Terminated);
        });

        let client = Arc::new(Self {
            next_seq: AtomicI64::new(1),
            outgoing_tx,
            pending,
            child: Arc::new(Mutex::new(Some(child))),
            process_job,
        });

        Ok((client, event_rx))
    }

    pub async fn request(&self, command: &str, arguments: Value) -> Result<Value> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            self.pending.lock().await.insert(seq, tx);
        }
        let payload = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        if self.outgoing_tx.send(payload).is_err() {
            self.pending.lock().await.remove(&seq);
            bail!("DAP writer closed");
        }
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("DAP request '{command}' dropped"),
            Err(_) => {
                self.pending.lock().await.remove(&seq);
                bail!("DAP request '{command}' timed out")
            }
        }
    }

    pub async fn initialize(&self, adapter_id: &str) -> Result<Value> {
        self.request(
            "initialize",
            json!({
                "clientID": "tylos",
                "clientName": "Tylos IDE",
                "adapterID": adapter_id,
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "pathFormat": "path",
                "supportsVariableType": true,
            }),
        )
        .await
    }

    pub async fn launch(
        &self,
        program: &str,
        args: &[String],
        cwd: &Path,
        stop_on_entry: bool,
    ) -> Result<()> {
        let _ = self
            .request(
                "launch",
                json!({
                    "program": program,
                    "args": args,
                    "cwd": cwd.to_string_lossy(),
                    "stopOnEntry": stop_on_entry,
                    "console": "internalConsole",
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn attach(
        &self,
        port: Option<u16>,
        pid: Option<u32>,
        cwd: &Path,
    ) -> Result<()> {
        let mut payload = json!({
            "cwd": cwd.to_string_lossy(),
        });
        if let Some(p) = port {
            payload["port"] = json!(p);
        }
        if let Some(id) = pid {
            payload["processId"] = json!(id);
        }
        let _ = self.request("attach", payload).await?;
        Ok(())
    }

    pub async fn set_breakpoints(&self, path: &Path, lines_1based: &[u32]) -> Result<()> {
        let bps: Vec<Value> = lines_1based.iter().map(|l| json!({ "line": l })).collect();
        let _ = self
            .request(
                "setBreakpoints",
                json!({
                    "source": { "path": path.to_string_lossy() },
                    "breakpoints": bps,
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn configuration_done(&self) -> Result<()> {
        let _ = self.request("configurationDone", json!({})).await?;
        Ok(())
    }

    pub async fn continue_exec(&self, thread_id: i64) -> Result<()> {
        let _ = self
            .request("continue", json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    pub async fn next(&self, thread_id: i64) -> Result<()> {
        let _ = self
            .request("next", json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    pub async fn step_in(&self, thread_id: i64) -> Result<()> {
        let _ = self
            .request("stepIn", json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    pub async fn step_out(&self, thread_id: i64) -> Result<()> {
        let _ = self
            .request("stepOut", json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    pub async fn pause(&self, thread_id: i64) -> Result<()> {
        let _ = self
            .request("pause", json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    pub async fn stack_trace(&self, thread_id: i64) -> Result<Vec<DapStackFrame>> {
        let val = self
            .request(
                "stackTrace",
                json!({ "threadId": thread_id, "startFrame": 0, "levels": 30 }),
            )
            .await?;
        let mut frames = Vec::new();
        if let Some(arr) = val.get("stackFrames").and_then(|v| v.as_array()) {
            for f in arr {
                let id = f.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                let name = f
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<frame>")
                    .to_string();
                let source_path = f
                    .get("source")
                    .and_then(|s| s.get("path"))
                    .and_then(|p| p.as_str())
                    .map(PathBuf::from);
                let line = f.get("line").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                let column = f.get("column").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                frames.push(DapStackFrame {
                    id,
                    name,
                    source_path,
                    line,
                    column,
                });
            }
        }
        Ok(frames)
    }

    pub async fn scopes(&self, frame_id: i64) -> Result<Vec<DapScope>> {
        let val = self
            .request("scopes", json!({ "frameId": frame_id }))
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("scopes").and_then(|v| v.as_array()) {
            for s in arr {
                let name = s
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Locals")
                    .to_string();
                let vref = s
                    .get("variablesReference")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                out.push(DapScope {
                    name,
                    variables_reference: vref,
                });
            }
        }
        Ok(out)
    }

    pub async fn variables(&self, variables_reference: i64) -> Result<Vec<DapVariable>> {
        let val = self
            .request(
                "variables",
                json!({ "variablesReference": variables_reference }),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("variables").and_then(|v| v.as_array()) {
            for v in arr {
                let name = v
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let value = v
                    .get("value")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let var_type = v
                    .get("type")
                    .and_then(|x| x.as_str())
                    .map(ToString::to_string);
                let vref = v
                    .get("variablesReference")
                    .and_then(|x| x.as_i64())
                    .unwrap_or(0);
                out.push(DapVariable {
                    name,
                    value,
                    var_type,
                    variables_reference: vref,
                });
            }
        }
        Ok(out)
    }

    pub async fn evaluate(&self, expr: &str, frame_id: Option<i64>) -> Result<String> {
        let mut args = json!({
            "expression": expr,
            "context": "repl",
        });
        if let Some(fid) = frame_id {
            args["frameId"] = json!(fid);
        }
        let val = self.request("evaluate", args).await?;
        Ok(val
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn disconnect(&self) {
        let _ = self
            .request("disconnect", json!({ "terminateDebuggee": true }))
            .await;
        if let Some(guard) = self.process_job.lock().await.take() {
            guard.terminate();
            drop(guard);
        }
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
    }
}

fn parse_dap_event(name: Option<&str>, body: Option<Value>) -> Option<DapEvent> {
    let body = body.unwrap_or(Value::Null);
    match name? {
        "initialized" => Some(DapEvent::Initialized),
        "stopped" => {
            let thread_id = body.get("threadId").and_then(|v| v.as_i64()).unwrap_or(1);
            let reason = body
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("paused")
                .to_string();
            let description = body
                .get("description")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            Some(DapEvent::Stopped {
                thread_id,
                reason,
                description,
            })
        }
        "continued" => {
            let thread_id = body.get("threadId").and_then(|v| v.as_i64()).unwrap_or(1);
            Some(DapEvent::Continued { thread_id })
        }
        "output" => {
            let category = body
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("console")
                .to_string();
            let text = body
                .get("output")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(DapEvent::Output { category, text })
        }
        "terminated" => Some(DapEvent::Terminated),
        "exited" => {
            let exit_code = body.get("exitCode").and_then(|v| v.as_i64()).unwrap_or(0);
            Some(DapEvent::Exited { exit_code })
        }
        _ => None,
    }
}

pub async fn write_dap_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &Value) -> Result<()> {
    let body = serde_json::to_vec(payload)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_dap_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<DapEnvelope>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("Content-Length")
        {
            content_length = v.trim().parse::<usize>().ok();
        }
    }
    let len = content_length.context("missing Content-Length in DAP frame")?;
    if len > 32 * 1024 * 1024 {
        bail!("DAP message exceeds 32 MB limit");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
}
