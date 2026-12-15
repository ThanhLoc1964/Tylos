//! Cross-platform NDJSON IPC protocol and transport for `tylosd` (`tylos-daemon`),
//! `tylos-cli`, and `tylos-ui` (`Tylos.exe`).
//!
//! - Windows: Named Pipe `\\.\pipe\tylosd-<sanitized-username>`
//! - Unix: `$XDG_RUNTIME_DIR/tylosd.sock` or `/tmp/tylosd-<uid>.sock`

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tylos_agent::{AgentEvent, AgentStatus, PermissionDecision};
use tylos_git::{MergeStrategy, WorktreeDiffSummary};
use tylos_workspace::{
    AgentTaskRecord, AgentThreadRecord, PersistedAttachment, PersistedTaskStatus, ProjectEntry,
    ReviewAnnotation, ScheduledTaskRecord, TaskWorkspaceKind, TokenUsageSummary,
    VerificationSummary,
};

/// Current IPC wire protocol version (v2 adds sequenced replay, full task detail,
/// annotations sync, pending permission recovery, checkpoints, verification, and schedules).
pub const IPC_PROTOCOL_VERSION: u32 = 2;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

const MAX_NDJSON_LINE_BYTES: usize = 32 * 1024 * 1024;
static TEST_ENDPOINT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Sanitizes an endpoint segment (such as username) to `[a-zA-Z0-9_-]`.
pub fn sanitize_endpoint_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "user".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Platform IPC endpoint (Windows Named Pipe path or Unix domain socket path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcEndpoint {
    pub address: String,
}

impl IpcEndpoint {
    /// Returns the default per-user endpoint for the current OS.
    pub fn default_endpoint() -> Self {
        #[cfg(windows)]
        {
            let user = std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_else(|_| "user".to_string());
            let safe = sanitize_endpoint_segment(&user);
            Self {
                address: format!(r"\\.\pipe\tylosd-{safe}"),
            }
        }
        #[cfg(not(windows))]
        {
            if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
                let trimmed = runtime_dir.trim();
                if !trimmed.is_empty() {
                    let path = PathBuf::from(trimmed).join("tylosd.sock");
                    return Self {
                        address: path.to_string_lossy().into_owned(),
                    };
                }
            }
            let uid = std::env::var("UID")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_else(|_| "user".to_string());
            let safe = sanitize_endpoint_segment(&uid);
            Self {
                address: format!("/tmp/tylosd-{safe}.sock"),
            }
        }
    }

    /// Creates an endpoint from an explicit pipe name or socket path override.
    pub fn from_override(address: impl Into<String>) -> Self {
        let raw = address.into();
        let trimmed = raw.trim().to_string();
        #[cfg(windows)]
        {
            if !trimmed.starts_with(r"\\") && !trimmed.contains('\\') && !trimmed.contains('/') {
                return Self {
                    address: format!(r"\\.\pipe\{trimmed}"),
                };
            }
        }
        Self { address: trimmed }
    }

    /// Generates an isolated unique endpoint suitable for concurrent tests.
    pub fn test_endpoint(label: &str) -> Self {
        let seq = TEST_ENDPOINT_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let safe_label = sanitize_endpoint_segment(label);
        #[cfg(windows)]
        {
            Self {
                address: format!(r"\\.\pipe\tylosd-test-{safe_label}-{pid}-{seq}-{nanos}"),
            }
        }
        #[cfg(not(windows))]
        {
            let short_label: String = safe_label.chars().take(12).collect();
            let dir = if std::path::Path::new("/tmp").is_dir() {
                PathBuf::from("/tmp")
            } else {
                std::env::temp_dir()
            };
            let path = dir.join(format!("tylosd-t-{short_label}-{pid}-{seq}-{}.sock", nanos % 1_000_000));
            Self {
                address: path.to_string_lossy().into_owned(),
            }
        }
    }

    pub fn as_str(&self) -> &str {
        &self.address
    }
}

impl Default for IpcEndpoint {
    fn default() -> Self {
        Self::default_endpoint()
    }
}

/// Active pending permission prompt tracked by `tylosd` so reconnecting clients can resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PendingPermissionInfo {
    pub task_id: String,
    pub thread_id: String,
    pub request_id: String,
    pub tool_name: String,
    pub description: String,
    pub arguments_json: String,
}

/// Summary metadata for a task managed by `tylosd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TaskSummary {
    pub id: String,
    pub project_id: String,
    pub project_name: String,
    pub repo_root: PathBuf,
    pub title: String,
    pub prompt: String,
    pub agent_profile_id: String,
    pub workspace_kind: TaskWorkspaceKind,
    pub status: PersistedTaskStatus,
    pub live_status: Option<AgentStatus>,
    pub status_note: Option<String>,
    pub active_thread_id: Option<String>,
    pub session_log_id: Option<String>,
    pub parent_task_id: Option<String>,
    pub tags: Vec<String>,
    pub pr_url: Option<String>,
    pub token_usage: TokenUsageSummary,
    pub pending_permission_count: usize,
    pub unresolved_annotations_count: usize,
    pub verification_passed: Option<bool>,
    pub diff_additions: usize,
    pub diff_deletions: usize,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

/// Request payload for `DaemonRequest::StartTask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StartTaskParams {
    pub project_root: PathBuf,
    pub workspace_file: Option<PathBuf>,
    pub workspace_roots: Vec<PathBuf>,
    pub prompt: String,
    pub attachments: Vec<PersistedAttachment>,
    pub title: Option<String>,
    pub agent_profile_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    pub base_branch: Option<String>,
    pub use_worktree: bool,
    #[serde(default)]
    pub active_file: Option<PathBuf>,
    #[serde(default)]
    pub initial_mode: Option<String>,
    pub parent_task_id: Option<String>,
    pub fan_out_group_id: Option<String>,
    pub tags: Vec<String>,
}

/// Request payload for `DaemonRequest::MergeTask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeTaskParams {
    pub task_id: String,
    pub target_branch: Option<String>,
    pub strategy: MergeStrategy,
    pub commit_message: Option<String>,
    pub remove_worktree: bool,
}

/// NDJSON request sent by `tylos-cli` or `Tylos.exe` to `tylosd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Shutdown,
    ListProjects,
    RegisterProject {
        root_path: PathBuf,
        name: Option<String>,
        workspace_file: Option<PathBuf>,
        #[serde(default)]
        workspace_roots: Vec<PathBuf>,
    },
    ListTasks {
        project_root: Option<PathBuf>,
    },
    GetTask {
        task_id: String,
    },
    StartTask(StartTaskParams),
    SendPrompt {
        task_id: String,
        prompt: String,
        #[serde(default)]
        attachments: Vec<PersistedAttachment>,
    },
    SendRawPty {
        task_id: String,
        bytes: Vec<u8>,
    },
    SendRawPtyBase64 {
        task_id: String,
        data_b64: String,
    },
    RespondPermission {
        task_id: String,
        request_id: String,
        decision: PermissionDecision,
    },
    ListPendingPermissions {
        task_id: Option<String>,
    },
    SaveAnnotations {
        task_id: String,
        annotations: Vec<ReviewAnnotation>,
    },
    CreateThread {
        task_id: String,
        title: Option<String>,
    },
    StopTask {
        task_id: String,
    },
    CancelTask {
        task_id: String,
    },
    SetModel {
        task_id: String,
        model_id: String,
    },
    SetMode {
        task_id: String,
        mode_id: String,
    },
    CompactContext {
        task_id: String,
    },
    DeleteTask {
        task_id: String,
    },
    SetPrUrl {
        task_id: String,
        pr_url: String,
    },
    ArchiveTask {
        task_id: String,
    },
    GetTaskLogs {
        task_id: String,
        tail_lines: usize,
    },
    GetTaskDiff {
        task_id: String,
    },
    MergeTask(MergeTaskParams),
    RewindCheckpoint {
        task_id: String,
        checkpoint_id: String,
    },
    RunVerification {
        task_id: String,
    },
    ListSchedules,
    UpsertSchedule {
        schedule: ScheduledTaskRecord,
    },
    DeleteSchedule {
        schedule_id: String,
    },
    SubscribeEvents {
        task_id: Option<String>,
        #[serde(default)]
        since_seq: Option<u64>,
    },
}

/// NDJSON response sent by `tylosd` back to a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong {
        version: String,
        #[serde(default)]
        protocol_version: u32,
        pid: u32,
        uptime_secs: u64,
    },
    Ok {
        message: Option<String>,
    },
    Error {
        message: String,
    },
    ProjectList {
        projects: Vec<ProjectEntry>,
    },
    ProjectRegistered {
        project: ProjectEntry,
    },
    TaskList {
        tasks: Vec<TaskSummary>,
    },
    TaskDetail {
        task: Box<AgentTaskRecord>,
        live_status: Option<AgentStatus>,
        pending_permissions: Vec<PendingPermissionInfo>,
    },
    TaskStarted {
        task: TaskSummary,
    },
    PendingPermissions {
        permissions: Vec<PendingPermissionInfo>,
    },
    ThreadCreated {
        task_id: String,
        thread: AgentThreadRecord,
    },
    TaskLogs {
        task_id: String,
        session_log_id: Option<String>,
        content: String,
        lines: Vec<String>,
    },
    TaskDiff {
        task_id: String,
        summary: WorktreeDiffSummary,
    },
    TaskMerged {
        task_id: String,
        merged_sha: String,
        target_branch: String,
    },
    VerificationResult {
        task_id: String,
        summary: VerificationSummary,
    },
    ScheduleList {
        schedules: Vec<ScheduledTaskRecord>,
    },
    Subscribed,
}

/// Streaming NDJSON event emitted by `tylosd` after `DaemonResponse::Subscribed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent {
    Agent {
        event: AgentEvent,
        #[serde(default)]
        seq: u64,
    },
    TaskUpdated {
        task: TaskSummary,
        #[serde(default)]
        seq: u64,
    },
    Heartbeat {
        seq: u64,
    },
    DaemonStopping,
}

impl DaemonEvent {
    pub fn agent(event: AgentEvent) -> Self {
        Self::Agent { event, seq: 0 }
    }

    pub fn task_updated(task: TaskSummary) -> Self {
        Self::TaskUpdated { task, seq: 0 }
    }

    pub fn with_seq(self, next_seq: u64) -> Self {
        match self {
            Self::Agent { event, .. } => Self::Agent {
                event,
                seq: next_seq,
            },
            Self::TaskUpdated { task, .. } => Self::TaskUpdated {
                task,
                seq: next_seq,
            },
            Self::Heartbeat { .. } => Self::Heartbeat { seq: next_seq },
            Self::DaemonStopping => Self::DaemonStopping,
        }
    }

    pub fn seq(&self) -> Option<u64> {
        match self {
            Self::Agent { seq, .. } | Self::TaskUpdated { seq, .. } | Self::Heartbeat { seq }
                if *seq > 0 =>
            {
                Some(*seq)
            }
            _ => None,
        }
    }
}

/// Trait unifying Windows Named Pipe and Unix Socket async streams.
pub trait AsyncIpcStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncIpcStream for T {}

/// Connected IPC stream wrapper supporting NDJSON line reads and writes.
pub struct IpcConnection {
    reader: BufReader<Box<dyn AsyncIpcStream>>,
}

impl IpcConnection {
    pub fn new<S: AsyncIpcStream + 'static>(stream: S) -> Self {
        Self {
            reader: BufReader::new(Box::new(stream)),
        }
    }

    pub async fn send_json<T: Serialize>(&mut self, value: &T) -> Result<()> {
        let mut line = serde_json::to_string(value).context("failed to serialize NDJSON frame")?;
        line.push('\n');
        self.reader
            .get_mut()
            .write_all(line.as_bytes())
            .await
            .context("failed to write NDJSON frame")?;
        self.reader
            .get_mut()
            .flush()
            .await
            .context("failed to flush NDJSON frame")?;
        Ok(())
    }

    pub async fn recv_json<T: for<'de> Deserialize<'de>>(&mut self) -> Result<Option<T>> {
        self.recv_json_with_limit(MAX_NDJSON_LINE_BYTES).await
    }

    pub(crate) async fn recv_json_with_limit<T: for<'de> Deserialize<'de>>(
        &mut self,
        max_bytes: usize,
    ) -> Result<Option<T>> {
        // Bound the underlying read BEFORE allocating so an attacker or corrupt stream
        // omitting '\n' can never cause unbounded memory growth.
        let mut raw = Vec::new();
        let limit = (max_bytes + 1) as u64;
        let n = {
            let mut limited = (&mut self.reader).take(limit);
            limited
                .read_until(b'\n', &mut raw)
                .await
                .context("failed to read NDJSON frame")?
        };
        if n == 0 {
            return Ok(None);
        }
        if raw.len() > max_bytes {
            bail!("NDJSON frame exceeded max limit of {} bytes", max_bytes);
        }
        let line = String::from_utf8(raw).context("NDJSON frame was not valid UTF-8")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let parsed = serde_json::from_str(trimmed)
            .with_context(|| format!("failed to parse NDJSON frame: {trimmed}"))?;
        Ok(Some(parsed))
    }
}

/// Streaming event subscription returned by [`IpcClient::subscribe_events`].
pub struct EventSubscription {
    conn: IpcConnection,
}

impl EventSubscription {
    pub async fn next_event(&mut self) -> Result<Option<DaemonEvent>> {
        self.conn.recv_json().await
    }
}

/// Client helper for communicating with `tylosd`.
#[derive(Debug, Clone)]
pub struct IpcClient {
    endpoint: IpcEndpoint,
}

impl Default for IpcClient {
    fn default() -> Self {
        Self::new(IpcEndpoint::default_endpoint())
    }
}

#[cfg(windows)]
fn spawn_detached_daemon_command(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    use core::ffi::c_void;
    use std::sync::Mutex;

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const INVALID_HANDLE: *mut c_void = (-1isize) as *mut c_void;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> *mut c_void;
        fn GetHandleInformation(hObject: *mut c_void, lpdwFlags: *mut u32) -> i32;
        fn SetHandleInformation(hObject: *mut c_void, dwMask: u32, dwFlags: u32) -> i32;
    }

    static SPAWN_LOCK: Mutex<()> = Mutex::new(());
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // Clear HANDLE_FLAG_INHERIT on our own stdio handles during CreateProcessW so
    // piped stdout/stderr from a parent shell or test runner are never leaked into `tylosd`.
    let mut saved: Vec<(*mut c_void, u32)> = Vec::with_capacity(3);
    unsafe {
        for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(std_id);
            if !h.is_null() && h != INVALID_HANDLE {
                let mut flags: u32 = 0;
                if GetHandleInformation(h, &mut flags) != 0
                    && (flags & HANDLE_FLAG_INHERIT) != 0
                    && SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) != 0
                {
                    saved.push((h, flags));
                }
            }
        }
    }

    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    let res = cmd.spawn();

    unsafe {
        for (h, flags) in saved {
            let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, flags & HANDLE_FLAG_INHERIT);
        }
    }

    res
}

impl IpcClient {
    pub fn new(endpoint: IpcEndpoint) -> Self {
        Self { endpoint }
    }

    pub fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    /// Connects to the daemon's Named Pipe or Unix Socket.
    pub async fn connect(&self) -> Result<IpcConnection> {
        connect_raw(&self.endpoint).await
    }

    /// Sends a single [`DaemonRequest`] and awaits the single [`DaemonResponse`] with a default 30s timeout.
    pub async fn request(&self, req: DaemonRequest) -> Result<DaemonResponse> {
        self.request_timeout(req, Duration::from_secs(30)).await
    }

    /// Sends a single [`DaemonRequest`] with an explicit timeout.
    pub async fn request_timeout(
        &self,
        req: DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse> {
        let mut conn = tokio::time::timeout(timeout, self.connect())
            .await
            .context("timed out connecting to tylosd")??;
        tokio::time::timeout(timeout, conn.send_json(&req))
            .await
            .context("timed out sending IPC request")??;
        match tokio::time::timeout(timeout, conn.recv_json::<DaemonResponse>())
            .await
            .context("timed out waiting for IPC response")??
        {
            Some(resp) => Ok(resp),
            None => bail!(
                "daemon closed IPC connection without a response ({})",
                self.endpoint.address
            ),
        }
    }

    /// Sends `Ping` and returns `Pong` if the daemon is reachable.
    pub async fn ping(&self) -> Result<DaemonResponse> {
        self.request_timeout(DaemonRequest::Ping, Duration::from_secs(5))
            .await
    }

    /// Opens a streaming event subscription on a dedicated connection.
    pub async fn subscribe_events(&self, task_id: Option<String>) -> Result<EventSubscription> {
        self.subscribe_events_since(task_id, None).await
    }

    /// Opens a streaming event subscription replaying missed journal events after `since_seq`.
    pub async fn subscribe_events_since(
        &self,
        task_id: Option<String>,
        since_seq: Option<u64>,
    ) -> Result<EventSubscription> {
        let mut conn = self.connect().await?;
        conn.send_json(&DaemonRequest::SubscribeEvents { task_id, since_seq })
            .await?;
        match conn.recv_json::<DaemonResponse>().await? {
            Some(DaemonResponse::Subscribed) => Ok(EventSubscription { conn }),
            Some(DaemonResponse::Error { message }) => bail!("subscribe failed: {message}"),
            Some(other) => bail!("unexpected subscribe response: {other:?}"),
            None => bail!("daemon closed connection before confirming subscription"),
        }
    }

    /// Encodes raw PTY bytes as base64 and sends `SendRawPtyBase64`.
    pub async fn send_raw_pty_base64(&self, task_id: String, bytes: &[u8]) -> Result<DaemonResponse> {
        use base64::Engine as _;
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.request(DaemonRequest::SendRawPtyBase64 { task_id, data_b64 })
            .await
    }

    /// Resolves the `tylosd` executable path next to the current binary or on `PATH`.
    pub fn resolve_daemon_binary(override_path: Option<&Path>) -> Option<PathBuf> {
        if let Some(p) = override_path
            && p.is_file()
        {
            return Some(p.to_path_buf());
        }
        if let Ok(env_bin) = std::env::var("TYLOSD_BIN") {
            let p = PathBuf::from(env_bin.trim());
            if p.is_file() {
                return Some(p);
            }
        }

        #[cfg(windows)]
        let bin_name = "tylosd.exe";
        #[cfg(not(windows))]
        let bin_name = "tylosd";

        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Some(parent) = dir.parent() {
                let parent_sibling = parent.join(bin_name);
                if parent_sibling.is_file() {
                    return Some(parent_sibling);
                }
            }
        }

        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(bin_name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        None
    }

    /// Ensures `tylosd` is running at `self.endpoint`, spawning it detached with
    /// `CREATE_NO_WINDOW` if offline and waiting up to 5 seconds for `Ping` readiness.
    pub async fn ensure_daemon_running(&self, daemon_bin_override: Option<&Path>) -> Result<()> {
        self.ensure_daemon_running_with_config(daemon_bin_override, None)
            .await
    }

    /// Like [`Self::ensure_daemon_running`], optionally passing `--config-dir` to `tylosd`.
    pub async fn ensure_daemon_running_with_config(
        &self,
        daemon_bin_override: Option<&Path>,
        config_dir_override: Option<&Path>,
    ) -> Result<()> {
        if let Ok(DaemonResponse::Pong { .. }) = self.ping().await {
            return Ok(());
        }

        let bin = Self::resolve_daemon_binary(daemon_bin_override).ok_or_else(|| {
            anyhow::anyhow!(
                "tylosd daemon is not running and `tylosd` binary could not be found"
            )
        })?;

        let mut cmd = Command::new(&bin);
        cmd.arg("--endpoint").arg(&self.endpoint.address);
        if let Some(cfg_dir) = config_dir_override {
            cmd.arg("--config-dir").arg(cfg_dir);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        let mut child = spawn_detached_daemon_command(&mut cmd)
            .with_context(|| format!("failed to spawn tylosd from {}", bin.display()))?;

        #[cfg(not(windows))]
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn tylosd from {}", bin.display()))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(DaemonResponse::Pong { .. }) = self.ping().await {
                return Ok(());
            }
            if let Ok(Some(status)) = child.try_wait() {
                // Another concurrent starter may have won the race.
                if let Ok(DaemonResponse::Pong { .. }) = self.ping().await {
                    return Ok(());
                }
                bail!("tylosd exited prematurely with status {status}");
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        bail!(
            "timed out waiting for tylosd to become ready at {}",
            self.endpoint.address
        )
    }
}

async fn connect_raw(endpoint: &IpcEndpoint) -> Result<IpcConnection> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match ClientOptions::new().open(&endpoint.address) {
                Ok(client) => return Ok(IpcConnection::new(client)),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    if Instant::now() >= deadline {
                        return Err(err).with_context(|| {
                            format!(
                                "named pipe {} remained busy after retries",
                                endpoint.address
                            )
                        });
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to connect to named pipe {}", endpoint.address)
                    });
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        use tokio::net::UnixStream;
        let stream = UnixStream::connect(&endpoint.address)
            .await
            .with_context(|| format!("failed to connect to unix socket {}", endpoint.address))?;
        Ok(IpcConnection::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tylos_agent::{AgentTier, ToolCallStatus};
    use tylos_git::{ChangedFile, FileStatus};

    #[test]
    fn endpoint_sanitization_and_test_uniqueness() {
        assert_eq!(sanitize_endpoint_segment("Alice Smith!"), "Alice_Smith");
        assert_eq!(sanitize_endpoint_segment("___"), "user");

        let default = IpcEndpoint::default_endpoint();
        #[cfg(windows)]
        assert!(default.address.starts_with(r"\\.\pipe\tylosd-"));
        #[cfg(not(windows))]
        assert!(
            default.address.contains("tylosd") && default.address.ends_with(".sock"),
            "unexpected unix default endpoint: {}",
            default.address
        );

        let a = IpcEndpoint::test_endpoint("ipc");
        let b = IpcEndpoint::test_endpoint("ipc");
        assert_ne!(a, b);
    }

    #[test]
    fn ndjson_round_trip_covers_all_protocol_variants() {
        let requests = vec![
            DaemonRequest::Ping,
            DaemonRequest::Shutdown,
            DaemonRequest::ListTasks {
                project_root: Some(PathBuf::from("d:/repo")),
            },
            DaemonRequest::StartTask(StartTaskParams {
                project_root: PathBuf::from("d:/repo"),
                prompt: "Fix bug".to_string(),
                title: Some("Fix bug".to_string()),
                agent_profile_id: Some("tylos-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: true,
                ..Default::default()
            }),
            DaemonRequest::GetTask {
                task_id: "t1".to_string(),
            },
            DaemonRequest::ListPendingPermissions {
                task_id: Some("t1".to_string()),
            },
            DaemonRequest::SaveAnnotations {
                task_id: "t1".to_string(),
                annotations: vec![],
            },
            DaemonRequest::ListProjects,
            DaemonRequest::ListSchedules,
            DaemonRequest::RunVerification {
                task_id: "t1".to_string(),
            },
            DaemonRequest::SendPrompt {
                task_id: "t1".to_string(),
                prompt: "Continue".to_string(),
                attachments: vec![],
            },
            DaemonRequest::SendRawPty {
                task_id: "t1".to_string(),
                bytes: b"y\n".to_vec(),
            },
            DaemonRequest::RespondPermission {
                task_id: "t1".to_string(),
                request_id: "req-1".to_string(),
                decision: PermissionDecision::ApproveOnce,
            },
            DaemonRequest::StopTask {
                task_id: "t1".to_string(),
            },
            DaemonRequest::ArchiveTask {
                task_id: "t1".to_string(),
            },
            DaemonRequest::GetTaskLogs {
                task_id: "t1".to_string(),
                tail_lines: 50,
            },
            DaemonRequest::GetTaskDiff {
                task_id: "t1".to_string(),
            },
            DaemonRequest::MergeTask(MergeTaskParams {
                task_id: "t1".to_string(),
                target_branch: Some("main".to_string()),
                strategy: MergeStrategy::Squash,
                commit_message: Some("squash".to_string()),
                remove_worktree: true,
            }),
            DaemonRequest::SubscribeEvents {
                task_id: Some("t1".to_string()),
                since_seq: Some(42),
            },
        ];

        for req in requests {
            let line = serde_json::to_string(&req).unwrap();
            assert!(!line.contains('\n'));
            let decoded: DaemonRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(decoded, req);
        }

        let summary = TaskSummary {
            id: "t1".to_string(),
            project_id: "proj-1".to_string(),
            project_name: "Repo".to_string(),
            repo_root: PathBuf::from("d:/repo"),
            title: "Task 1".to_string(),
            prompt: "Do stuff".to_string(),
            agent_profile_id: "tylos-native".to_string(),
            workspace_kind: TaskWorkspaceKind::CurrentTree,
            status: PersistedTaskStatus::Running,
            live_status: Some(AgentStatus::Working),
            status_note: None,
            active_thread_id: Some("th-1".to_string()),
            session_log_id: Some("th-1".to_string()),
            diff_additions: 12,
            diff_deletions: 3,
            created_at_unix: 100,
            updated_at_unix: 101,
            ..Default::default()
        };

        let responses = vec![
            DaemonResponse::Pong {
                version: "0.1.0".to_string(),
                protocol_version: IPC_PROTOCOL_VERSION,
                pid: 42,
                uptime_secs: 7,
            },
            DaemonResponse::Ok {
                message: Some("done".to_string()),
            },
            DaemonResponse::Error {
                message: "boom".to_string(),
            },
            DaemonResponse::TaskList {
                tasks: vec![summary.clone()],
            },
            DaemonResponse::TaskStarted {
                task: summary.clone(),
            },
            DaemonResponse::TaskLogs {
                task_id: "t1".to_string(),
                session_log_id: Some("th-1".to_string()),
                content: "line1\nline2".to_string(),
                lines: vec!["line1".to_string(), "line2".to_string()],
            },
            DaemonResponse::TaskDiff {
                task_id: "t1".to_string(),
                summary: WorktreeDiffSummary {
                    base_ref: "main".to_string(),
                    files_changed: 1,
                    additions: 2,
                    deletions: 1,
                    raw_patch: "patch".to_string(),
                    changed_files: vec![ChangedFile {
                        path: "src/lib.rs".to_string(),
                        status: FileStatus::Modified,
                    }],
                },
            },
            DaemonResponse::TaskMerged {
                task_id: "t1".to_string(),
                merged_sha: "abc1234".to_string(),
                target_branch: "main".to_string(),
            },
            DaemonResponse::Subscribed,
        ];

        for resp in responses {
            let line = serde_json::to_string(&resp).unwrap();
            let decoded: DaemonResponse = serde_json::from_str(&line).unwrap();
            assert_eq!(decoded, resp);
        }

        let events = vec![
            DaemonEvent::Agent {
                event: AgentEvent::ToolCallUpdate {
                    task_id: "t1".to_string(),
                    thread_id: "th-1".to_string(),
                    tool_call_id: "tc-1".to_string(),
                    name: "read_file".to_string(),
                    arguments_json: "{}".to_string(),
                    status: ToolCallStatus::Completed,
                    output: Some("ok".to_string()),
                },
                seq: 1,
            },
            DaemonEvent::TaskUpdated {
                task: summary,
                seq: 2,
            },
            DaemonEvent::DaemonStopping,
        ];

        for ev in events {
            let line = serde_json::to_string(&ev).unwrap();
            let decoded: DaemonEvent = serde_json::from_str(&line).unwrap();
            assert_eq!(decoded, ev);
        }

        let _tier = AgentTier::NativeAi;
    }

    #[tokio::test]
    async fn recv_json_rejects_oversized_frame_without_newline() {
        let (mut writer, reader) = tokio::io::duplex(256);
        let mut conn = IpcConnection::new(reader);
        // Write 128 bytes with NO newline delimiter
        writer.write_all(&vec![b'x'; 128]).await.unwrap();
        let err = conn
            .recv_json_with_limit::<DaemonRequest>(64)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("exceeded max limit of 64 bytes"),
            "unexpected error: {err}"
        );
    }
}
