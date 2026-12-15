//! ConPTY / PTY-backed integrated terminal session and VT100 screen model for Tylos.

pub mod jobs;
pub use jobs::{
    AgentJobInfo, AgentJobRegistry, AgentJobStatus, RegisterAgentJob, detect_localhost_urls,
};

use anyhow::{Context, Result};
use futures_channel::mpsc;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
#[cfg(windows)]
use std::collections::HashSet;
use std::ffi::OsStr;
#[cfg(windows)]
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SCROLLBACK_LIMIT: usize = 2000;
const MAX_PERSISTED_LOG_BYTES: usize = 2 * 1024 * 1024;
const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(200);
const WAITING_FOR_INPUT_PAUSE_MS: u64 = 800;
const IDLE_PAUSE_MS: u64 = 1500;

/// Cross-platform guard ensuring that when a spawned child process (including
/// Windows `.cmd`/`.ps1` shims spawning Node/Python grandchildren) is terminated
/// or dropped, its entire descendant process tree is cleaned up via a Windows
/// Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub struct ProcessTreeGuard {
    #[cfg(windows)]
    handle: *mut core::ffi::c_void,
}

#[cfg(windows)]
unsafe impl Send for ProcessTreeGuard {}
#[cfg(windows)]
unsafe impl Sync for ProcessTreeGuard {}

#[cfg(windows)]
mod win_job {
    use core::ffi::c_void;

    pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    pub const PROCESS_SET_QUOTA: u32 = 0x0100;
    pub const PROCESS_TERMINATE: u32 = 0x0001;

    #[repr(C)]
    #[derive(Default)]
    pub struct JobObjectBasicLimitInformation {
        pub per_process_user_time_limit: i64,
        pub per_job_user_time_limit: i64,
        pub limit_flags: u32,
        pub minimum_working_set_size: usize,
        pub maximum_working_set_size: usize,
        pub active_process_limit: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct IoCounters {
        pub read_operation_count: u64,
        pub write_operation_count: u64,
        pub other_operation_count: u64,
        pub read_transfer_count: u64,
        pub write_transfer_count: u64,
        pub other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct JobObjectExtendedLimitInformation {
        pub basic_limit_information: JobObjectBasicLimitInformation,
        pub io_info: IoCounters,
        pub process_memory_limit: usize,
        pub job_memory_limit: usize,
        pub peak_process_memory_used: usize,
        pub peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateJobObjectW(
            lp_job_attributes: *const c_void,
            lp_name: *const u16,
        ) -> *mut c_void;
        pub fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        pub fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        pub fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        pub fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        pub fn CloseHandle(h_object: *mut c_void) -> i32;
    }
}

impl ProcessTreeGuard {
    /// Creates a kill-on-close process-tree guard attached to `pid` on Windows.
    /// Returns `None` on non-Windows platforms or if the OS rejects assignment
    /// (for example, when the process already exited).
    pub fn for_pid(pid: u32) -> Option<Self> {
        #[cfg(windows)]
        {
            if pid == 0 {
                return None;
            }
            unsafe {
                let job = win_job::CreateJobObjectW(core::ptr::null(), core::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info = win_job::JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags =
                    win_job::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok_info = win_job::SetInformationJobObject(
                    job,
                    win_job::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const win_job::JobObjectExtendedLimitInformation).cast(),
                    core::mem::size_of::<win_job::JobObjectExtendedLimitInformation>() as u32,
                );
                if ok_info == 0 {
                    win_job::CloseHandle(job);
                    return None;
                }
                let proc = win_job::OpenProcess(
                    win_job::PROCESS_SET_QUOTA | win_job::PROCESS_TERMINATE,
                    0,
                    pid,
                );
                if proc.is_null() {
                    win_job::CloseHandle(job);
                    return None;
                }
                let ok_assign = win_job::AssignProcessToJobObject(job, proc);
                win_job::CloseHandle(proc);
                if ok_assign == 0 {
                    win_job::CloseHandle(job);
                    return None;
                }
                Some(Self { handle: job })
            }
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            None
        }
    }

    /// Immediately terminates all processes inside the guarded process tree.
    pub fn terminate(&self) {
        #[cfg(windows)]
        unsafe {
            if !self.handle.is_null() {
                win_job::TerminateJobObject(self.handle, 1);
            }
        }
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.handle.is_null() {
                win_job::TerminateJobObject(self.handle, 1);
                win_job::CloseHandle(self.handle);
                self.handle = core::ptr::null_mut();
            }
        }
    }
}

/// Terminal cell color derived from VT100 SGR attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColor {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl From<vt100::Color> for TerminalColor {
    fn from(color: vt100::Color) -> Self {
        match color {
            vt100::Color::Default => Self::Default,
            vt100::Color::Idx(idx) => Self::Indexed(idx),
            vt100::Color::Rgb(r, g, b) => Self::Rgb(r, g, b),
        }
    }
}

/// A run of consecutive cells on a terminal line sharing identical visual styling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSpan {
    pub text: String,
    pub fg: TerminalColor,
    pub bg: TerminalColor,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub is_cursor: bool,
}

/// Semantic terminal metadata parsed from OSC 0/2/7/8/52/133/633 sequences.
#[derive(Debug, Clone, Default)]
pub struct TerminalOscState {
    pub title: Option<String>,
    pub cwd_osc7: Option<String>,
    pub last_hyperlink: Option<String>,
    pub last_clipboard_b64: Option<String>,
    pub last_prompt_mark: Option<String>,
}

/// Encodes keyboard strokes for modern TUI apps (`application_cursor`, `F1-F12`, `Alt+key`).
pub fn encode_terminal_key(
    key: &str,
    ctrl: bool,
    alt: bool,
    _shift: bool,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    if ctrl && !alt && key.len() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_alphabetic() {
            let code = (ch.to_ascii_lowercase() as u8) - b'a' + 1;
            return Some(vec![code]);
        }
    }
    let seq: Option<&'static [u8]> = match key {
        "enter" => Some(b"\r"),
        "backspace" => Some(b"\x7f"),
        "tab" => Some(b"\t"),
        "escape" => Some(b"\x1b"),
        "up" => Some(if application_cursor { b"\x1bOA" } else { b"\x1b[A" }),
        "down" => Some(if application_cursor { b"\x1bOB" } else { b"\x1b[B" }),
        "right" => Some(if application_cursor { b"\x1bOC" } else { b"\x1b[C" }),
        "left" => Some(if application_cursor { b"\x1bOD" } else { b"\x1b[D" }),
        "home" => Some(if application_cursor { b"\x1bOH" } else { b"\x1b[H" }),
        "end" => Some(if application_cursor { b"\x1bOF" } else { b"\x1b[F" }),
        "insert" => Some(b"\x1b[2~"),
        "delete" => Some(b"\x1b[3~"),
        "pageup" => Some(b"\x1b[5~"),
        "pagedown" => Some(b"\x1b[6~"),
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(bytes) = seq {
        return Some(bytes.to_vec());
    }
    if alt && !ctrl && key.len() == 1 {
        let mut out = vec![0x1b];
        out.extend_from_slice(key.as_bytes());
        return Some(out);
    }
    None
}

/// Wraps pasted text in bracketed paste markers when enabled by the terminal application.
pub fn encode_bracketed_paste(text: &str, bracketed_paste: bool) -> Vec<u8> {
    if !bracketed_paste {
        return text.as_bytes().to_vec();
    }
    let sanitized = text.replace("\x1b[201~", "");
    let mut out = Vec::with_capacity(sanitized.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

/// A single rendered row of the terminal screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRow {
    pub spans: Vec<TerminalSpan>,
}

/// Immutable snapshot of the visible terminal grid for GPU rendering.
#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub rows: Vec<TerminalRow>,
    pub scrollback_offset: usize,
    pub exited: bool,
    pub cols: u16,
    pub rows_count: u16,
}

/// Lifecycle status of a managed terminal process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalStatus {
    Working,
    WaitingForInput,
    Idle,
    Exited,
}

/// Event broadcast to subscribers when a session's `TerminalStatus` changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalStatusEvent {
    pub status: TerminalStatus,
    pub exit_code: Option<i32>,
    pub reason: String,
}

/// Command resolved against `PATH` / `PATHEXT` and wrapped for Windows shims if required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub resolved_path: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    pub display_name: String,
}

/// Options for spawning an arbitrary program inside a PTY/ConPTY via [`TerminalSession::spawn_command`].
#[derive(Debug, Clone)]
pub struct TerminalSpawnOptions {
    pub session_id: Option<String>,
    pub log_path_override: Option<PathBuf>,
    pub cwd: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub rows: u16,
    pub cols: u16,
    pub prompt_patterns: Vec<String>,
}

impl Default for TerminalSpawnOptions {
    fn default() -> Self {
        Self {
            session_id: None,
            log_path_override: None,
            cwd: PathBuf::from("."),
            program: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 24,
            cols: 80,
            prompt_patterns: Vec::new(),
        }
    }
}

/// Probes `command` on `PATH` / filesystem and returns `None` if not installed.
///
/// On Windows, enforces `PATHEXT` priority (`.exe`, `.com`, `.cmd`, `.bat`, `.ps1` BEFORE
/// extensionless files so POSIX npm/bun shell shims never shadow `.cmd`/`.ps1` shims),
/// wrapping `.cmd`/`.bat` via `cmd.exe /C <path>` and `.ps1` via
/// `pwsh.exe`/`powershell.exe -NoProfile -ExecutionPolicy Bypass -File <path>`.
pub fn resolve_command_for_spawn(command: &str, args: &[String]) -> Option<ResolvedCommand> {
    let path_var = std::env::var_os("PATH");
    let pathext_var = std::env::var_os("PATHEXT");
    resolve_command_with_env(
        command,
        args,
        path_var.as_deref(),
        pathext_var.as_deref(),
    )
}

fn resolve_command_with_env(
    command: &str,
    args: &[String],
    path_var: Option<&OsStr>,
    pathext_var: Option<&OsStr>,
) -> Option<ResolvedCommand> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }

    #[cfg(windows)]
    {
        resolve_command_windows(trimmed, args, path_var, pathext_var)
    }

    #[cfg(not(windows))]
    {
        let _ = pathext_var;
        resolve_command_unix(trimmed, args, path_var)
    }
}

#[cfg(windows)]
fn windows_pathext_priority(pathext_var: Option<&OsStr>) -> Vec<String> {
    let canonical = [".exe", ".com", ".cmd", ".bat", ".ps1"];
    let mut out: Vec<String> = Vec::with_capacity(8);
    let mut seen: HashSet<String> = HashSet::new();

    for ext in canonical {
        let lower = ext.to_string();
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }

    if let Some(raw) = pathext_var.and_then(|v| v.to_str()) {
        for part in raw.split(';') {
            let p = part.trim().to_ascii_lowercase();
            if p.is_empty() {
                continue;
            }
            let normalized = if p.starts_with('.') {
                p
            } else {
                format!(".{p}")
            };
            if seen.insert(normalized.clone()) {
                out.push(normalized);
            }
        }
    }

    out
}

#[cfg(windows)]
fn append_extension(base: &Path, ext: &str) -> PathBuf {
    let mut os = OsString::from(base.as_os_str());
    os.push(ext);
    PathBuf::from(os)
}

#[cfg(windows)]
fn has_known_pathext(path: &Path, pathext_list: &[String]) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let dotted = format!(".{}", ext.to_ascii_lowercase());
    pathext_list.iter().any(|candidate| candidate == &dotted)
}

#[cfg(windows)]
fn has_explicit_path_component(command: &str) -> bool {
    command.contains('/') || command.contains('\\') || Path::new(command).components().count() > 1
}

#[cfg(windows)]
fn wrap_windows_resolved(
    resolved_path: PathBuf,
    command: &str,
    args: &[String],
    path_var: Option<&OsStr>,
) -> ResolvedCommand {
    let display_name = resolved_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(command)
        .to_string();
    let ext = resolved_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let path_str = resolved_path.to_string_lossy().into_owned();

    match ext.as_str() {
        "cmd" | "bat" => {
            // Prefix with `call` so the first token after `/C` is not a quote character;
            // otherwise `cmd.exe /C` strips outer quotes whenever >2 quotes appear in the
            // command line (e.g., spaced `.cmd` path + spaced arguments).
            let mut wrapped_args = Vec::with_capacity(args.len() + 3);
            wrapped_args.push("/C".to_string());
            wrapped_args.push("call".to_string());
            wrapped_args.push(path_str);
            wrapped_args.extend(args.iter().cloned());
            ResolvedCommand {
                resolved_path,
                program: "cmd.exe".to_string(),
                args: wrapped_args,
                display_name,
            }
        }
        "ps1" => {
            let ps_host = if command_exists_in_path("pwsh.exe", path_var) {
                "pwsh.exe"
            } else {
                "powershell.exe"
            };
            let mut wrapped_args = Vec::with_capacity(args.len() + 4);
            wrapped_args.push("-NoProfile".to_string());
            wrapped_args.push("-ExecutionPolicy".to_string());
            wrapped_args.push("Bypass".to_string());
            wrapped_args.push("-File".to_string());
            wrapped_args.push(path_str);
            wrapped_args.extend(args.iter().cloned());
            ResolvedCommand {
                resolved_path,
                program: ps_host.to_string(),
                args: wrapped_args,
                display_name,
            }
        }
        _ => ResolvedCommand {
            resolved_path,
            program: path_str,
            args: args.to_vec(),
            display_name,
        },
    }
}

#[cfg(windows)]
fn resolve_command_windows(
    command: &str,
    args: &[String],
    path_var: Option<&OsStr>,
    pathext_var: Option<&OsStr>,
) -> Option<ResolvedCommand> {
    let pathext = windows_pathext_priority(pathext_var);

    if has_explicit_path_component(command) {
        let base = Path::new(command);
        if has_known_pathext(base, &pathext) {
            if base.is_file() {
                return Some(wrap_windows_resolved(
                    base.to_path_buf(),
                    command,
                    args,
                    path_var,
                ));
            }
            return None;
        }
        for ext in &pathext {
            let candidate = append_extension(base, ext);
            if candidate.is_file() {
                return Some(wrap_windows_resolved(candidate, command, args, path_var));
            }
        }
        if base.is_file() {
            return Some(wrap_windows_resolved(
                base.to_path_buf(),
                command,
                args,
                path_var,
            ));
        }
        return None;
    }

    let dirs: Vec<PathBuf> = path_var
        .map(std::env::split_paths)
        .map(|it| it.collect())
        .unwrap_or_default();

    let cmd_path = Path::new(command);
    if has_known_pathext(cmd_path, &pathext) {
        for dir in &dirs {
            let candidate = dir.join(command);
            if candidate.is_file() {
                return Some(wrap_windows_resolved(candidate, command, args, path_var));
            }
        }
        return None;
    }

    // Pass 1: Strict PATHEXT priority across PATH directories so extensionless POSIX
    // shims never shadow `.exe`/`.com`/`.cmd`/`.bat`/`.ps1` shims.
    for dir in &dirs {
        let base = dir.join(command);
        for ext in &pathext {
            let candidate = append_extension(&base, ext);
            if candidate.is_file() {
                return Some(wrap_windows_resolved(candidate, command, args, path_var));
            }
        }
    }

    // Pass 2: Fallback to extensionless files only if no PATHEXT match existed anywhere.
    for dir in &dirs {
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(wrap_windows_resolved(candidate, command, args, path_var));
        }
    }

    None
}

#[cfg(not(windows))]
fn resolve_command_unix(
    command: &str,
    args: &[String],
    path_var: Option<&OsStr>,
) -> Option<ResolvedCommand> {
    let display_name = Path::new(command)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(command)
        .to_string();

    if command.contains('/') {
        let p = PathBuf::from(command);
        if p.is_file() {
            return Some(ResolvedCommand {
                program: p.to_string_lossy().into_owned(),
                resolved_path: p,
                args: args.to_vec(),
                display_name,
            });
        }
        return None;
    }

    if let Some(pv) = path_var {
        for dir in std::env::split_paths(pv) {
            let candidate = dir.join(command);
            if candidate.is_file() {
                return Some(ResolvedCommand {
                    program: candidate.to_string_lossy().into_owned(),
                    resolved_path: candidate,
                    args: args.to_vec(),
                    display_name,
                });
            }
        }
    }

    None
}

/// Detects the preferred interactive shell on the host OS.
pub fn detect_default_shell() -> (String, Vec<String>, String) {
    #[cfg(windows)]
    {
        if command_exists("pwsh.exe") {
            return (
                "pwsh.exe".to_string(),
                vec!["-NoLogo".to_string()],
                "pwsh".to_string(),
            );
        }
        if command_exists("powershell.exe") {
            return (
                "powershell.exe".to_string(),
                vec!["-NoLogo".to_string()],
                "powershell".to_string(),
            );
        }
        return ("cmd.exe".to_string(), Vec::new(), "cmd".to_string());
    }

    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let label = Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sh")
            .to_string();
        (shell, Vec::new(), label)
    }
}

#[cfg(windows)]
fn command_exists(exe: &str) -> bool {
    let path_var = std::env::var_os("PATH");
    command_exists_in_path(exe, path_var.as_deref())
}

#[cfg(windows)]
fn command_exists_in_path(exe: &str, path_var: Option<&OsStr>) -> bool {
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            if dir.join(exe).is_file() {
                return true;
            }
        }
    }
    false
}

fn sanitize_session_id(session_id: &str) -> String {
    let sanitized: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "session".to_string()
    } else {
        sanitized
    }
}

/// Returns `%LOCALAPPDATA%\Tylos\sessions\<sanitized-id>.log` (or OS local data dir equivalent).
pub fn session_log_path(session_id: &str) -> PathBuf {
    let base = dirs::data_local_dir().unwrap_or_else(std::env::temp_dir);
    base.join("Tylos")
        .join("sessions")
        .join(format!("{}.log", sanitize_session_id(session_id)))
}

/// Reads the trailing `tail_lines` from an arbitrary persisted session log file.
pub fn read_persisted_log_from(path: &Path, tail_lines: usize) -> Result<String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to read persisted terminal log '{}'", path.display())
            });
        }
    };

    if tail_lines == 0 {
        return Ok(String::new());
    }

    let text = String::from_utf8_lossy(&bytes);
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let start = lines.len().saturating_sub(tail_lines);
    Ok(lines[start..].join("\n"))
}

/// Reads the trailing `tail_lines` from `%LOCALAPPDATA%\Tylos\sessions\<session_id>.log`.
pub fn read_persisted_log(session_id: &str, tail_lines: usize) -> Result<String> {
    read_persisted_log_from(&session_log_path(session_id), tail_lines)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnsiParseState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    StringSeq,
    StringSeqEsc,
    Charset,
}

struct ScrollbackLogger {
    path: PathBuf,
    pending_utf8: Vec<u8>,
    line_buf: String,
    ansi_state: AnsiParseState,
    current_file_bytes: usize,
    dropped_bytes: Arc<AtomicU64>,
}

impl ScrollbackLogger {
    fn new(path: PathBuf, dropped_bytes: Arc<AtomicU64>) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create session log directory '{}'", parent.display())
            })?;
        }
        let current_file_bytes = std::fs::metadata(&path)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        Ok(Self {
            path,
            pending_utf8: Vec::new(),
            line_buf: String::new(),
            ansi_state: AnsiParseState::Normal,
            current_file_bytes,
            dropped_bytes,
        })
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.pending_utf8.extend_from_slice(bytes);
        let mut flushed_text = String::new();

        loop {
            match std::str::from_utf8(&self.pending_utf8) {
                Ok(valid) => {
                    Self::consume_str_parts(
                        &mut self.line_buf,
                        &mut self.ansi_state,
                        valid,
                        &mut flushed_text,
                    );
                    self.pending_utf8.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // Safety: `from_utf8` guarantees `..valid_up_to` is valid UTF-8.
                        let valid = std::str::from_utf8(&self.pending_utf8[..valid_up_to])
                            .expect("valid_up_to slice must be valid UTF-8");
                        Self::consume_str_parts(
                            &mut self.line_buf,
                            &mut self.ansi_state,
                            valid,
                            &mut flushed_text,
                        );
                    }
                    if let Some(invalid_len) = err.error_len() {
                        Self::consume_char_parts(
                            &mut self.line_buf,
                            &mut self.ansi_state,
                            '\u{FFFD}',
                            &mut flushed_text,
                        );
                        self.pending_utf8.drain(..valid_up_to + invalid_len);
                    } else {
                        if valid_up_to > 0 {
                            self.pending_utf8.drain(..valid_up_to);
                        }
                        break;
                    }
                }
            }
        }

        if !flushed_text.is_empty() {
            self.append_ring_bytes(flushed_text.as_bytes());
        }
    }

    fn flush_remaining(&mut self) {
        let mut flushed_text = String::new();
        if !self.pending_utf8.is_empty() {
            let tail = String::from_utf8_lossy(&self.pending_utf8).into_owned();
            self.pending_utf8.clear();
            Self::consume_str_parts(
                &mut self.line_buf,
                &mut self.ansi_state,
                &tail,
                &mut flushed_text,
            );
        }
        if !self.line_buf.is_empty() {
            flushed_text.push_str(&self.line_buf);
            flushed_text.push('\n');
            self.line_buf.clear();
        }
        if !flushed_text.is_empty() {
            self.append_ring_bytes(flushed_text.as_bytes());
        }
    }

    fn consume_str_parts(
        line_buf: &mut String,
        ansi_state: &mut AnsiParseState,
        text: &str,
        flushed_out: &mut String,
    ) {
        for ch in text.chars() {
            Self::consume_char_parts(line_buf, ansi_state, ch, flushed_out);
        }
    }

    fn consume_char_parts(
        line_buf: &mut String,
        ansi_state: &mut AnsiParseState,
        ch: char,
        flushed_out: &mut String,
    ) {
        match *ansi_state {
            AnsiParseState::Normal => match ch {
                '\x1b' => *ansi_state = AnsiParseState::Esc,
                '\n' => {
                    flushed_out.push_str(line_buf);
                    flushed_out.push('\n');
                    line_buf.clear();
                }
                '\r' => {}
                '\x08' => {
                    line_buf.pop();
                }
                '\t' => line_buf.push('\t'),
                c if (c as u32) < 0x20 || c == '\x7f' => {}
                c => line_buf.push(c),
            },
            AnsiParseState::Esc => match ch {
                '[' => *ansi_state = AnsiParseState::Csi,
                ']' => *ansi_state = AnsiParseState::Osc,
                'P' | '^' | '_' | 'X' => *ansi_state = AnsiParseState::StringSeq,
                '(' | ')' | '*' | '+' | '-' | '.' | '/' => {
                    *ansi_state = AnsiParseState::Charset;
                }
                _ => *ansi_state = AnsiParseState::Normal,
            },
            AnsiParseState::Csi => {
                let code = ch as u32;
                if (0x40..=0x7E).contains(&code) {
                    *ansi_state = AnsiParseState::Normal;
                }
            }
            AnsiParseState::Osc => match ch {
                '\x07' => *ansi_state = AnsiParseState::Normal,
                '\x1b' => *ansi_state = AnsiParseState::OscEsc,
                _ => {}
            },
            AnsiParseState::OscEsc => match ch {
                '\\' => *ansi_state = AnsiParseState::Normal,
                '\x07' => *ansi_state = AnsiParseState::Normal,
                '\x1b' => {}
                _ => *ansi_state = AnsiParseState::Osc,
            },
            AnsiParseState::StringSeq => match ch {
                '\x07' => *ansi_state = AnsiParseState::Normal,
                '\x1b' => *ansi_state = AnsiParseState::StringSeqEsc,
                _ => {}
            },
            AnsiParseState::StringSeqEsc => match ch {
                '\\' => *ansi_state = AnsiParseState::Normal,
                '\x1b' => {}
                _ => *ansi_state = AnsiParseState::StringSeq,
            },
            AnsiParseState::Charset => {
                *ansi_state = AnsiParseState::Normal;
            }
        }
    }

    fn append_ring_bytes(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }

        if self.current_file_bytes + chunk.len() <= MAX_PERSISTED_LOG_BYTES {
            match OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                Ok(mut f) => {
                    if let Err(err) = f.write_all(chunk) {
                        tracing::warn!(
                            path = %self.path.display(),
                            error = %err,
                            "failed to append terminal scrollback log"
                        );
                    } else {
                        self.current_file_bytes += chunk.len();
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        path = %self.path.display(),
                        error = %err,
                        "failed to open terminal scrollback log"
                    );
                }
            }
            return;
        }

        // Ring cap exceeded: keep the newest half (up to MAX_PERSISTED_LOG_BYTES / 2),
        // aligned cleanly to a valid UTF-8 and line boundary.
        let mut combined = std::fs::read(&self.path).unwrap_or_default();
        combined.extend_from_slice(chunk);

        let target_keep = MAX_PERSISTED_LOG_BYTES / 2;
        let mut start = combined.len().saturating_sub(target_keep);
        while start < combined.len() && (combined[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        if let Some(rel_nl) = combined[start..].iter().position(|&b| b == b'\n')
            && start + rel_nl + 1 < combined.len()
        {
            start += rel_nl + 1;
        }

        let kept = &combined[start..];
        match std::fs::write(&self.path, kept) {
            Ok(()) => {
                self.current_file_bytes = kept.len();
                self.dropped_bytes.fetch_add(start as u64, Ordering::SeqCst);
            }
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "failed to rotate terminal scrollback log"
                );
            }
        }
    }
}

struct PtyCallbacks {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    osc_state: Arc<Mutex<TerminalOscState>>,
}

impl PtyCallbacks {
    fn reply(&self, bytes: &[u8]) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(bytes);
            let _ = w.flush();
        }
    }
}

impl vt100::Callbacks for PtyCallbacks {
    fn set_window_title(&mut self, _screen: &mut vt100::Screen, title: &[u8]) {
        if let Ok(mut g) = self.osc_state.lock() {
            g.title = Some(String::from_utf8_lossy(title).into_owned());
        }
    }

    fn copy_to_clipboard(&mut self, _screen: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        if let Ok(mut g) = self.osc_state.lock() {
            g.last_clipboard_b64 = Some(String::from_utf8_lossy(data).into_owned());
        }
    }

    fn unhandled_osc(&mut self, _screen: &mut vt100::Screen, params: &[&[u8]]) {
        let Some(code_bytes) = params.first() else {
            return;
        };
        let code = String::from_utf8_lossy(code_bytes);
        match code.as_ref() {
            // OSC 7: shell CWD reporting (`file://host/path`)
            "7" => {
                if let Some(uri) = params.get(1)
                    && let Ok(mut g) = self.osc_state.lock()
                {
                    g.cwd_osc7 = Some(String::from_utf8_lossy(uri).into_owned());
                }
            }
            // OSC 8: inline hyperlinks
            "8" => {
                if let Some(uri) = params.get(2)
                    && let Ok(mut g) = self.osc_state.lock()
                {
                    let s = String::from_utf8_lossy(uri).into_owned();
                    g.last_hyperlink = if s.is_empty() { None } else { Some(s) };
                }
            }
            // OSC 10 / 11: foreground/background color queries (reply dark theme RGB)
            "10" => {
                if params.get(1).is_some_and(|p| *p == b"?") {
                    self.reply(b"\x1b]10;rgb:e6e6/eded/f3f3\x1b\\");
                }
            }
            "11" => {
                if params.get(1).is_some_and(|p| *p == b"?") {
                    self.reply(b"\x1b]11;rgb:0d0d/1111/1717\x1b\\");
                }
            }
            // OSC 133 (FinalTerm) & OSC 633 (VS Code shell integration) prompt marks
            "133" | "633" => {
                if let Some(mark) = params.get(1)
                    && let Ok(mut g) = self.osc_state.lock()
                {
                    g.last_prompt_mark = Some(String::from_utf8_lossy(mark).into_owned());
                }
            }
            _ => {}
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i1 == Some(b'>') && i2.is_none() && c == 'c' {
            // Secondary Device Attributes (DA2)
            self.reply(b"\x1b[>0;276;0c");
            return;
        }
        if i1.is_none() && i2.is_none() {
            match c {
                // Device Status Report (DSR): ConPTY sends ESC[6n on startup when
                // PSEUDOCONSOLE_INHERIT_CURSOR is active and blocks until answered.
                'n' => match params {
                    [[6]] => {
                        let (r, col) = screen.cursor_position();
                        let reply = format!("\x1b[{};{}R", r + 1, col + 1);
                        self.reply(reply.as_bytes());
                    }
                    [[5]] => self.reply(b"\x1b[0n"),
                    _ => {}
                },
                // Primary Device Attributes (DA1)
                'c' => self.reply(b"\x1b[?1;2c"),
                _ => {}
            }
        }
    }
}

struct StatusState {
    status: TerminalStatus,
    exit_code: Option<i32>,
    subscribers: Vec<mpsc::UnboundedSender<TerminalStatusEvent>>,
}

impl StatusState {
    fn transition(&mut self, next: TerminalStatus, exit_code: Option<i32>, reason: impl Into<String>) {
        if self.status == next && self.exit_code == exit_code {
            return;
        }
        let reason = reason.into();
        self.status = next;
        if exit_code.is_some() {
            self.exit_code = exit_code;
        }
        let event = TerminalStatusEvent {
            status: self.status,
            exit_code: self.exit_code,
            reason,
        };
        tracing::debug!(?event, "terminal status transition");
        self.subscribers
            .retain(|tx| tx.unbounded_send(event.clone()).is_ok());
    }
}

fn extract_last_non_empty_line(parser: &Mutex<vt100::Parser<PtyCallbacks>>) -> String {
    let Ok(guard) = parser.lock() else {
        return String::new();
    };
    guard
        .screen()
        .contents()
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

fn matches_prompt_pattern(line: &str, custom_patterns: &[String]) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }

    for pattern in custom_patterns {
        if !pattern.is_empty() && trimmed.contains(pattern.as_str()) {
            return true;
        }
    }

    if trimmed.ends_with('?') || trimmed.ends_with('>') || trimmed.ends_with('❯') {
        return true;
    }

    const DEFAULT_MARKERS: &[&str] = &[
        "(y/n)",
        "(Y/n)",
        "(y/N)",
        "(Y/N)",
        "[Y/n]",
        "[y/N]",
        "[y/n]",
        "[Y/N]",
        "Allow",
        "Approve",
    ];
    if DEFAULT_MARKERS.iter().any(|m| trimmed.contains(m)) {
        return true;
    }

    trimmed.to_ascii_lowercase().contains("password:")
}

/// Live PTY-backed shell or command session paired with a VT100 terminal emulator parser.
pub struct TerminalSession {
    cwd: PathBuf,
    shell_label: String,
    parser: Arc<Mutex<vt100::Parser<PtyCallbacks>>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    process_job: Mutex<Option<ProcessTreeGuard>>,
    last_size: Mutex<(u16, u16)>,
    exited: Arc<AtomicBool>,
    status_state: Arc<Mutex<StatusState>>,
    last_output_ms: Arc<AtomicU64>,
    started_at: Instant,
    stop_watchdog: Arc<AtomicBool>,
    logger: Option<Arc<Mutex<ScrollbackLogger>>>,
    log_dropped_bytes: Arc<AtomicU64>,
    log_path: Option<PathBuf>,
    osc_state: Arc<Mutex<TerminalOscState>>,
}

impl TerminalSession {
    /// Spawns a new interactive shell inside a native PTY/ConPTY.
    pub fn spawn(
        cwd: PathBuf,
        rows: u16,
        cols: u16,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<()>)> {
        let (program, args, _label) = detect_default_shell();
        Self::spawn_command(TerminalSpawnOptions {
            cwd,
            program,
            args,
            rows,
            cols,
            ..Default::default()
        })
    }

    /// Spawns a configured program (with Windows shim resolution, status watchdog, and
    /// optional line-buffered ANSI-stripped scrollback persistence) inside a native PTY/ConPTY.
    pub fn spawn_command(
        opts: TerminalSpawnOptions,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<()>)> {
        if opts.program.trim().is_empty() {
            anyhow::bail!("cannot spawn terminal command with empty program name");
        }

        let rows = opts.rows.max(4);
        let cols = opts.cols.max(20);
        let working_dir = if opts.cwd.is_dir() {
            opts.cwd
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };

        let (resolved_program, resolved_args, shell_label) =
            match resolve_command_for_spawn(&opts.program, &opts.args) {
                Some(resolved) => (resolved.program, resolved.args, resolved.display_name),
                None => {
                    let fallback_label = Path::new(&opts.program)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&opts.program)
                        .to_string();
                    (opts.program.clone(), opts.args.clone(), fallback_label)
                }
            };

        let log_path = opts
            .log_path_override
            .or_else(|| opts.session_id.as_deref().map(session_log_path));
        let log_dropped_bytes = Arc::new(AtomicU64::new(0));
        let logger = match &log_path {
            Some(path) => Some(Arc::new(Mutex::new(ScrollbackLogger::new(
                path.clone(),
                Arc::clone(&log_dropped_bytes),
            )?))),
            None => None,
        };

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to allocate native PTY")?;

        let mut cmd = CommandBuilder::new(&resolved_program);
        for arg in &resolved_args {
            cmd.arg(arg);
        }
        cmd.cwd(&working_dir);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        for key in &opts.env_remove {
            cmd.env_remove(key);
        }
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn command '{resolved_program}'"))?;
        let process_job = child.process_id().and_then(ProcessTreeGuard::for_pid);
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = Arc::new(Mutex::new(
            pair.master
                .take_writer()
                .context("failed to open PTY writer")?,
        ));

        let rows_nz = NonZeroU16::new(rows).expect("rows >= 4");
        let cols_nz = NonZeroU16::new(cols).expect("cols >= 20");
        let osc_state = Arc::new(Mutex::new(TerminalOscState::default()));
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            rows_nz,
            cols_nz,
            SCROLLBACK_LIMIT,
            PtyCallbacks {
                writer: Arc::clone(&writer),
                osc_state: Arc::clone(&osc_state),
            },
        )));
        let child = Arc::new(Mutex::new(child));
        let exited = Arc::new(AtomicBool::new(false));
        let stop_watchdog = Arc::new(AtomicBool::new(false));
        let started_at = Instant::now();
        let last_output_ms = Arc::new(AtomicU64::new(0));
        let status_state = Arc::new(Mutex::new(StatusState {
            status: TerminalStatus::Working,
            exit_code: None,
            subscribers: Vec::new(),
        }));
        let (tx, rx) = mpsc::unbounded();

        let parser_bg = Arc::clone(&parser);
        let exited_bg = Arc::clone(&exited);
        let child_bg = Arc::clone(&child);
        let status_bg = Arc::clone(&status_state);
        let last_output_bg = Arc::clone(&last_output_ms);
        let stop_bg = Arc::clone(&stop_watchdog);
        let logger_bg = logger.clone();
        let tx_bg = tx.clone();
        std::thread::Builder::new()
            .name("tylos-pty-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            if let Some(ref l) = logger_bg
                                && let Ok(mut guard) = l.lock()
                            {
                                guard.flush_remaining();
                            }

                            exited_bg.store(true, Ordering::Release);
                            let already_exited = status_bg
                                .lock()
                                .is_ok_and(|g| g.status == TerminalStatus::Exited);
                            if !already_exited {
                                let mut exit_code = None;
                                for attempt in 0..10 {
                                    if let Ok(mut guard) = child_bg.lock()
                                        && let Ok(Some(status)) = guard.try_wait()
                                    {
                                        exit_code = Some(status.exit_code() as i32);
                                        break;
                                    }
                                    if stop_bg.load(Ordering::Relaxed) || attempt == 9 {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(10));
                                }

                                let mut emitted = false;
                                if let Ok(mut guard) = status_bg.lock()
                                    && guard.status != TerminalStatus::Exited
                                {
                                    let reason = match exit_code {
                                        Some(code) => format!("exited with code {code}"),
                                        None => "process exited".to_string(),
                                    };
                                    guard.transition(TerminalStatus::Exited, exit_code, reason);
                                    emitted = true;
                                }
                                if emitted {
                                    let _ = tx_bg.unbounded_send(());
                                }
                            }
                            break;
                        }
                        Ok(n) => {
                            if let Ok(mut guard) = parser_bg.lock() {
                                guard.process(&buf[..n]);
                            }
                            if let Some(ref l) = logger_bg
                                && let Ok(mut guard) = l.lock()
                            {
                                guard.push_bytes(&buf[..n]);
                            }
                            last_output_bg.store(
                                started_at.elapsed().as_millis() as u64,
                                Ordering::Relaxed,
                            );
                            if let Ok(mut guard) = status_bg.lock()
                                && matches!(
                                    guard.status,
                                    TerminalStatus::WaitingForInput | TerminalStatus::Idle
                                )
                            {
                                guard.transition(TerminalStatus::Working, None, "output resumed");
                            }
                            let _ = tx_bg.unbounded_send(());
                        }
                    }
                }
            })
            .context("failed to spawn PTY reader thread")?;

        let parser_wd = Arc::clone(&parser);
        let exited_wd = Arc::clone(&exited);
        let stop_wd = Arc::clone(&stop_watchdog);
        let child_wd = Arc::clone(&child);
        let status_wd = Arc::clone(&status_state);
        let last_output_wd = Arc::clone(&last_output_ms);
        let logger_wd = logger.clone();
        let prompt_patterns = opts.prompt_patterns;
        std::thread::Builder::new()
            .name("tylos-pty-watchdog".to_string())
            .spawn(move || {
                while !stop_wd.load(Ordering::Relaxed) && !exited_wd.load(Ordering::Relaxed) {
                    std::thread::sleep(WATCHDOG_POLL_INTERVAL);
                    if stop_wd.load(Ordering::Relaxed) || exited_wd.load(Ordering::Relaxed) {
                        break;
                    }

                    // On Windows ConPTY, the output pipe stays open until MasterPty is
                    // dropped (ClosePseudoConsole), so we poll child.try_wait() here to
                    // detect process exit promptly without waiting for MasterPty drop.
                    let child_exit = if let Ok(mut guard) = child_wd.lock() {
                        guard.try_wait().ok().flatten()
                    } else {
                        None
                    };
                    if let Some(exit_status) = child_exit {
                        let mut prev_ms = last_output_wd.load(Ordering::Relaxed);
                        for _ in 0..6 {
                            if stop_wd.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(25));
                            let cur_ms = last_output_wd.load(Ordering::Relaxed);
                            if cur_ms == prev_ms {
                                break;
                            }
                            prev_ms = cur_ms;
                        }
                        if let Some(ref l) = logger_wd
                            && let Ok(mut guard) = l.lock()
                        {
                            guard.flush_remaining();
                        }
                        exited_wd.store(true, Ordering::Release);
                        let code = exit_status.exit_code() as i32;
                        let mut emitted = false;
                        if let Ok(mut guard) = status_wd.lock()
                            && guard.status != TerminalStatus::Exited
                        {
                            guard.transition(
                                TerminalStatus::Exited,
                                Some(code),
                                format!("exited with code {code}"),
                            );
                            emitted = true;
                        }
                        if emitted {
                            let _ = tx.unbounded_send(());
                        }
                        break;
                    }

                    let elapsed_ms = started_at.elapsed().as_millis() as u64;
                    let last_ms = last_output_wd.load(Ordering::Relaxed);
                    let quiet_ms = elapsed_ms.saturating_sub(last_ms);
                    if quiet_ms < WAITING_FOR_INPUT_PAUSE_MS {
                        continue;
                    }

                    let current_status = match status_wd.lock() {
                        Ok(guard) => guard.status,
                        Err(_) => break,
                    };
                    if current_status != TerminalStatus::Working {
                        continue;
                    }

                    let last_line = extract_last_non_empty_line(&parser_wd);
                    let is_prompt = matches_prompt_pattern(&last_line, &prompt_patterns);
                    if !is_prompt && quiet_ms < IDLE_PAUSE_MS {
                        continue;
                    }

                    if let Ok(mut guard) = status_wd.lock()
                        && guard.status == TerminalStatus::Working
                        && !exited_wd.load(Ordering::Relaxed)
                    {
                        if is_prompt {
                            guard.transition(
                                TerminalStatus::WaitingForInput,
                                None,
                                format!("prompt detected: {last_line}"),
                            );
                        } else if quiet_ms >= IDLE_PAUSE_MS {
                            guard.transition(
                                TerminalStatus::Idle,
                                None,
                                format!("quiet for {quiet_ms}ms"),
                            );
                        }
                    }
                }
            })
            .context("failed to spawn PTY status watchdog thread")?;

        let session = Arc::new(Self {
            cwd: working_dir,
            shell_label,
            parser,
            writer,
            master: Mutex::new(pair.master),
            child,
            process_job: Mutex::new(process_job),
            last_size: Mutex::new((rows, cols)),
            exited,
            status_state,
            last_output_ms,
            started_at,
            stop_watchdog,
            logger,
            log_dropped_bytes,
            log_path,
            osc_state,
        });

        Ok((session, rx))
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn shell_name(&self) -> &str {
        &self.shell_label
    }

    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> TerminalStatus {
        self.status_state
            .lock()
            .map(|g| g.status)
            .unwrap_or(TerminalStatus::Exited)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.status_state.lock().ok().and_then(|g| g.exit_code)
    }

    pub fn subscribe_status(&self) -> mpsc::UnboundedReceiver<TerminalStatusEvent> {
        let (tx, rx) = mpsc::unbounded();
        if let Ok(mut guard) = self.status_state.lock() {
            let initial = TerminalStatusEvent {
                status: guard.status,
                exit_code: guard.exit_code,
                reason: "subscribed".to_string(),
            };
            if tx.unbounded_send(initial).is_ok() {
                guard.subscribers.push(tx);
            }
        }
        rx
    }

    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// Cumulative bytes trimmed from the front of the persisted ring log due to rotation.
    pub fn log_dropped_bytes(&self) -> u64 {
        self.log_dropped_bytes.load(Ordering::SeqCst)
    }

    /// Milliseconds elapsed since session spawn when the most recent PTY output bytes arrived.
    pub fn last_output_ms(&self) -> u64 {
        self.last_output_ms.load(Ordering::Relaxed)
    }

    /// Returns semantic metadata captured from OSC 0/2/7/8/52/133/633 escape sequences.
    pub fn osc_state(&self) -> TerminalOscState {
        self.osc_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn application_cursor(&self) -> bool {
        self.parser
            .lock()
            .map(|p| p.screen().application_cursor())
            .unwrap_or(false)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.parser
            .lock()
            .map(|p| p.screen().bracketed_paste())
            .unwrap_or(false)
    }

    /// Terminates the child process (and its full process tree on Windows) immediately and
    /// stops the status watchdog, even if additional `Arc<TerminalSession>` handles are alive.
    pub fn kill(&self) {
        self.stop_watchdog.store(true, Ordering::Relaxed);
        if let Ok(mut job) = self.process_job.lock()
            && let Some(guard) = job.take()
        {
            guard.terminate();
            drop(guard);
        }
        let exit_code = if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            match child.try_wait() {
                Ok(Some(status)) => Some(status.exit_code() as i32),
                _ => None,
            }
        } else {
            None
        };
        if let Some(ref logger) = self.logger
            && let Ok(mut guard) = logger.lock()
        {
            guard.flush_remaining();
        }
        self.exited.store(true, Ordering::Release);
        if let Ok(mut guard) = self.status_state.lock()
            && guard.status != TerminalStatus::Exited
        {
            guard.transition(TerminalStatus::Exited, exit_code, "killed");
        }
    }

    /// Writes raw bytes (keystrokes or pasted text) to the shell PTY.
    pub fn write_bytes(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.parser.lock() {
            guard.screen_mut().set_scrollback(0);
        }
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(data);
            let _ = writer.flush();
        }
        if !self.is_exited() {
            self.last_output_ms.store(
                self.started_at.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
            if let Ok(mut guard) = self.status_state.lock()
                && matches!(
                    guard.status,
                    TerminalStatus::WaitingForInput | TerminalStatus::Idle
                )
            {
                guard.transition(TerminalStatus::Working, None, "input sent");
            }
        }
    }

    /// Resizes both the native PTY and the VT100 parser grid when dimensions change.
    pub fn resize(&self, rows: u16, cols: u16) {
        let rows = rows.max(4);
        let cols = cols.max(20);

        if let Ok(mut size_guard) = self.last_size.lock() {
            if *size_guard == (rows, cols) {
                return;
            }
            *size_guard = (rows, cols);
        }

        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        if let Ok(mut parser) = self.parser.lock() {
            let rows_nz = NonZeroU16::new(rows).expect("rows >= 4");
            let cols_nz = NonZeroU16::new(cols).expect("cols >= 20");
            parser.set_size(rows_nz, cols_nz);
        }
    }

    /// Scrolls the VT100 scrollback buffer by `delta_lines` (positive = scroll up into history).
    pub fn scroll_by(&self, delta_lines: isize) {
        if let Ok(mut parser) = self.parser.lock() {
            let cur = parser.screen().scrollback() as isize;
            let next = (cur + delta_lines).clamp(0, SCROLLBACK_LIMIT as isize) as usize;
            parser.screen_mut().set_scrollback(next);
        }
    }

    /// Snaps scrollback back to the live prompt at the bottom.
    pub fn reset_scrollback(&self) {
        if let Ok(mut parser) = self.parser.lock() {
            parser.screen_mut().set_scrollback(0);
        }
    }

    /// Builds a styled row/span snapshot for GPU rendering.
    pub fn snapshot(&self) -> TerminalSnapshot {
        let Ok(parser) = self.parser.lock() else {
            return TerminalSnapshot {
                rows: Vec::new(),
                scrollback_offset: 0,
                exited: self.is_exited(),
                cols: 80,
                rows_count: 16,
            };
        };

        let screen = parser.screen();
        let (rows_nz, cols_nz) = screen.size();
        let rows_count = rows_nz.get();
        let cols = cols_nz.get();
        let scrollback_offset = screen.scrollback();
        let (cursor_r, cursor_c) = screen.cursor_position();
        let hide_cursor = screen.hide_cursor() || scrollback_offset > 0 || self.is_exited();

        let mut rows = Vec::with_capacity(rows_count as usize);
        for r in 0..rows_count {
            let mut spans: Vec<TerminalSpan> = Vec::new();
            for c in 0..cols {
                let is_cursor = !hide_cursor && r == cursor_r && c == cursor_c;
                let (ch, fg, bg, bold, italic, dim, underline, strikethrough) =
                    match screen.cell(r, c) {
                        Some(cell) => {
                            if cell.is_wide_continuation() {
                                continue;
                            }
                            let text = cell.contents();
                            let ch_str = if text.is_empty() { " " } else { text };
                            let (raw_fg, raw_bg) = if cell.inverse() {
                                (cell.bgcolor(), cell.fgcolor())
                            } else {
                                (cell.fgcolor(), cell.bgcolor())
                            };
                            (
                                ch_str,
                                TerminalColor::from(raw_fg),
                                TerminalColor::from(raw_bg),
                                cell.bold(),
                                cell.italic(),
                                cell.dim(),
                                cell.underline(),
                                false,
                            )
                        }
                        None => (
                            " ",
                            TerminalColor::Default,
                            TerminalColor::Default,
                            false,
                            false,
                            false,
                            false,
                            false,
                        ),
                    };

                if let Some(last) = spans.last_mut()
                    && !is_cursor
                    && !last.is_cursor
                    && last.fg == fg
                    && last.bg == bg
                    && last.bold == bold
                    && last.italic == italic
                    && last.dim == dim
                    && last.underline == underline
                    && last.strikethrough == strikethrough
                {
                    last.text.push_str(ch);
                } else {
                    spans.push(TerminalSpan {
                        text: ch.to_string(),
                        fg,
                        bg,
                        bold,
                        italic,
                        dim,
                        underline,
                        strikethrough,
                        is_cursor,
                    });
                }
            }

            // Trim trailing untouched default spaces while preserving the cursor cell.
            while let Some(last) = spans.last_mut() {
                if !last.is_cursor
                    && last.bg == TerminalColor::Default
                    && !last.underline
                    && last.text.trim_end_matches(' ').is_empty()
                {
                    spans.pop();
                } else {
                    if !last.is_cursor
                        && last.bg == TerminalColor::Default
                        && !last.underline
                    {
                        let trimmed_len = last.text.trim_end_matches(' ').len();
                        last.text.truncate(trimmed_len);
                    }
                    break;
                }
            }

            rows.push(TerminalRow { spans });
        }

        TerminalSnapshot {
            rows,
            scrollback_offset,
            exited: self.is_exited(),
            cols,
            rows_count,
        }
    }

    /// Plain text representation of the current terminal viewport for clipboard copy.
    pub fn visible_plain_text(&self) -> String {
        let Ok(parser) = self.parser.lock() else {
            return String::new();
        };
        parser
            .screen()
            .contents()
            .lines()
            .map(|l| l.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_string()
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.stop_watchdog.store(true, Ordering::Relaxed);
        if let Ok(mut job) = self.process_job.lock() {
            job.take();
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
        if let Some(ref logger) = self.logger
            && let Ok(mut guard) = logger.lock()
        {
            guard.flush_remaining();
        }
    }
}

/// Launches the host OS external terminal (Windows Terminal or PowerShell) at `cwd`.
pub fn open_external_terminal(cwd: &Path) -> Result<()> {
    let working_dir = if cwd.is_dir() {
        cwd
    } else {
        Path::new(".")
    };

    #[cfg(windows)]
    {
        if command_exists("wt.exe")
            && Command::new("wt.exe")
                .arg("-d")
                .arg(working_dir)
                .spawn()
                .is_ok()
        {
            return Ok(());
        }

        let escaped = working_dir.display().to_string().replace('\'', "''");
        let ps_cmd = format!("Set-Location -LiteralPath '{escaped}'");
        Command::new("cmd")
            .args([
                "/C",
                "start",
                "",
                "powershell.exe",
                "-NoLogo",
                "-NoExit",
                "-Command",
                &ps_cmd,
            ])
            .spawn()
            .context("failed to launch external PowerShell window")?;
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let _ = working_dir;
        anyhow::bail!("External terminal launch is currently implemented for Windows.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "tylos_terminal_{prefix}_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn spawns_shell_and_captures_output() {
        let cwd = std::env::current_dir().unwrap();
        let (session, _rx) = TerminalSession::spawn(cwd, 20, 90).expect("PTY should spawn");

        session.write_bytes(b"echo TYLOS_PTY_OK\r");
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_marker = false;
        while Instant::now() < deadline {
            if session.visible_plain_text().contains("TYLOS_PTY_OK") {
                saw_marker = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        assert!(
            saw_marker,
            "expected TYLOS_PTY_OK in PTY output (shell={}, exited={}), got:\n{:?}",
            session.shell_name(),
            session.is_exited(),
            session.visible_plain_text()
        );

        session.resize(30, 100);
        let snap = session.snapshot();
        assert_eq!(snap.rows_count, 30);
        assert_eq!(snap.cols, 100);
    }

    #[cfg(windows)]
    #[test]
    fn windows_pathext_priority_and_shim_wrapping() {
        let dir = temp_test_dir("shims");
        let args = vec!["--version".to_string(), "arg with spaces".to_string()];

        // 1. Extensionless POSIX script + .ps1 shim -> .ps1 MUST win over extensionless
        let posix_codex = dir.join("codex");
        let ps1_codex = dir.join("codex.ps1");
        std::fs::write(&posix_codex, "#!/bin/sh\necho posix\n").unwrap();
        std::fs::write(&ps1_codex, "Write-Output 'ps1'\n").unwrap();

        let path_env = std::env::join_paths([&dir]).unwrap();
        let resolved = resolve_command_with_env(
            "codex",
            &args,
            Some(path_env.as_os_str()),
            Some(OsStr::new(".COM;.EXE;.BAT;.CMD;.PS1")),
        )
        .expect("codex.ps1 should resolve");
        assert_eq!(resolved.resolved_path, ps1_codex);
        assert_eq!(resolved.display_name, "codex");
        assert!(
            resolved.program == "pwsh.exe" || resolved.program == "powershell.exe",
            "expected pwsh.exe or powershell.exe wrapper, got {}",
            resolved.program
        );
        assert_eq!(
            resolved.args,
            vec![
                "-NoProfile".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                ps1_codex.to_string_lossy().into_owned(),
                "--version".to_string(),
                "arg with spaces".to_string(),
            ]
        );

        // 2. .cmd beats .ps1 and extensionless
        let cmd_codex = dir.join("codex.cmd");
        std::fs::write(&cmd_codex, "@echo off\r\necho cmd\r\n").unwrap();
        let resolved_cmd = resolve_command_with_env(
            "codex",
            &args,
            Some(path_env.as_os_str()),
            Some(OsStr::new(".PS1;.CMD")),
        )
        .expect("codex.cmd should beat .ps1 regardless of PATHEXT order");
        assert_eq!(resolved_cmd.resolved_path, cmd_codex);
        assert_eq!(resolved_cmd.program, "cmd.exe");
        assert_eq!(
            resolved_cmd.args,
            vec![
                "/C".to_string(),
                "call".to_string(),
                cmd_codex.to_string_lossy().into_owned(),
                "--version".to_string(),
                "arg with spaces".to_string(),
            ]
        );

        // 3. .exe beats .cmd/.bat/.ps1
        let exe_codex = dir.join("codex.exe");
        std::fs::write(&exe_codex, b"MZ").unwrap();
        let resolved_exe = resolve_command_with_env(
            "codex",
            &args,
            Some(path_env.as_os_str()),
            Some(OsStr::new(".CMD;.EXE")),
        )
        .expect("codex.exe should beat .cmd");
        assert_eq!(resolved_exe.resolved_path, exe_codex);
        assert_eq!(resolved_exe.program, exe_codex.to_string_lossy());
        assert_eq!(resolved_exe.args, args);

        // 4. Explicit path with spaces & missing command returns None
        let sub = dir.join("dir with spaces");
        std::fs::create_dir_all(&sub).unwrap();
        let explicit_bat = sub.join("run-me.bat");
        std::fs::write(&explicit_bat, "@echo off\r\n").unwrap();
        let resolved_explicit =
            resolve_command_for_spawn(&sub.join("run-me").to_string_lossy(), &[])
                .expect("explicit path without extension should resolve .bat");
        assert_eq!(resolved_explicit.resolved_path, explicit_bat);
        assert_eq!(resolved_explicit.program, "cmd.exe");

        assert!(resolve_command_for_spawn("definitely_nonexistent_tylos_cmd_12345", &[]).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_log_path_sanitizes_and_persists_ansi_stripped_scrollback() {
        let sanitized = session_log_path("../evil:id*with spaces");
        let fname = sanitized.file_name().unwrap().to_str().unwrap();
        assert!(!fname.contains(".."));
        assert!(!fname.contains(':'));
        assert!(!fname.contains('*'));
        assert!(fname.ends_with(".log"));

        let dir = temp_test_dir("log_persist");
        let log_file = dir.join("session.log");

        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "echo \x1b[32mLINE_ONE\x1b[0m & echo LINE_TWO & echo LINE_THREE".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "printf '\\033[32mLINE_ONE\\033[0m\\nLINE_TWO\\nLINE_THREE\\n'".to_string(),
            ],
        );

        let (session, _rx) = TerminalSession::spawn_command(TerminalSpawnOptions {
            session_id: Some("test-session".to_string()),
            log_path_override: Some(log_file.clone()),
            cwd: dir.clone(),
            program,
            args,
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .expect("spawn_command should succeed");

        assert_eq!(session.log_path(), Some(log_file.as_path()));

        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && session.status() != TerminalStatus::Exited {
            std::thread::sleep(Duration::from_millis(40));
        }
        assert_eq!(session.status(), TerminalStatus::Exited);

        let full = read_persisted_log_from(&log_file, 100).expect("read log");
        assert!(
            full.contains("LINE_ONE") && full.contains("LINE_TWO") && full.contains("LINE_THREE"),
            "expected all marker lines in persisted log, got:\n{full}"
        );
        assert!(
            !full.contains('\x1b'),
            "expected ANSI escape codes to be stripped, got:\n{full:?}"
        );

        let tail = read_persisted_log_from(&log_file, 2).expect("read tail");
        let tail_lines: Vec<&str> = tail.lines().collect();
        assert!(tail_lines.len() <= 2);
        assert!(tail.contains("LINE_THREE"));

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_command_tracks_working_waiting_idle_and_exited_lifecycle() {
        let dir = temp_test_dir("lifecycle");

        // 1. Working -> WaitingForInput (prompt) -> Working (input sent) -> Exited
        #[cfg(windows)]
        let (program, args) = (
            "powershell.exe".to_string(),
            vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "[Console]::Write('Approve action? [Y/n] '); $null = [Console]::ReadLine(); exit 0"
                    .to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "printf 'Approve action? [Y/n] '; read ans; exit 0".to_string(),
            ],
        );

        let (session, _rx) = TerminalSession::spawn_command(TerminalSpawnOptions {
            cwd: dir.clone(),
            program,
            args,
            rows: 24,
            cols: 80,
            prompt_patterns: vec!["Approve action?".to_string()],
            ..Default::default()
        })
        .expect("spawn prompt process");

        let mut sub1 = session.subscribe_status();
        let mut sub2 = session.subscribe_status();

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_waiting = false;
        while Instant::now() < deadline {
            if session.status() == TerminalStatus::WaitingForInput {
                saw_waiting = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            saw_waiting,
            "expected WaitingForInput, current status={:?}, text:\n{}",
            session.status(),
            session.visible_plain_text()
        );

        // Send input to unblock ReadLine and exit cleanly
        session.write_bytes(b"y\r");

        let exit_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < exit_deadline && session.status() != TerminalStatus::Exited {
            std::thread::sleep(Duration::from_millis(40));
        }
        assert_eq!(session.status(), TerminalStatus::Exited);

        let mut events1 = Vec::new();
        while let Ok(ev) = sub1.try_recv() {
            events1.push(ev);
        }
        let mut events2 = Vec::new();
        while let Ok(ev) = sub2.try_recv() {
            events2.push(ev);
        }

        assert!(
            events1.iter().any(|e| e.status == TerminalStatus::WaitingForInput),
            "sub1 missed WaitingForInput: {events1:?}"
        );
        assert!(
            events1.iter().any(|e| e.status == TerminalStatus::Exited && e.exit_code == Some(0)),
            "sub1 missed Exited(0): {events1:?}"
        );
        assert!(
            events2.iter().any(|e| e.status == TerminalStatus::Exited && e.exit_code == Some(0)),
            "sub2 missed Exited(0): {events2:?}"
        );

        // 2. Working -> Idle (quiet >= 1500ms without prompt) -> clean Drop cancellation
        #[cfg(windows)]
        let (idle_prog, idle_args) = (
            "powershell.exe".to_string(),
            vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "Write-Output 'running task'; Start-Sleep -Seconds 5".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (idle_prog, idle_args) = (
            "/bin/sh".to_string(),
            vec![
                "-c".to_string(),
                "echo 'running task'; sleep 5".to_string(),
            ],
        );

        let (idle_session, _rx2) = TerminalSession::spawn_command(TerminalSpawnOptions {
            cwd: dir.clone(),
            program: idle_prog,
            args: idle_args,
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .expect("spawn idle process");

        let idle_deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_idle = false;
        while Instant::now() < idle_deadline {
            if idle_session.status() == TerminalStatus::Idle {
                saw_idle = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        assert!(
            saw_idle,
            "expected Idle after quiet pause, got {:?}, text:\n{}",
            idle_session.status(),
            idle_session.visible_plain_text()
        );

        drop(idle_session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrollback_logger_handles_split_utf8_ansi_and_ring_cap() {
        let dir = temp_test_dir("ring_cap");
        let log_file = dir.join("ring.log");
        let dropped = Arc::new(AtomicU64::new(0));
        let mut logger = ScrollbackLogger::new(log_file.clone(), Arc::clone(&dropped)).unwrap();

        // Split multi-byte UTF-8 '❯' (E2 9D AF) and ANSI CSI across chunks
        let sample = "\x1b[36m❯\x1b[0m Việt Nam\r\n";
        let bytes = sample.as_bytes();
        logger.push_bytes(&bytes[..6]);
        logger.push_bytes(&bytes[6..]);
        logger.flush_remaining();

        let text = read_persisted_log_from(&log_file, 10).unwrap();
        assert_eq!(text, "❯ Việt Nam");

        // Trigger > 2 MB ring cap rotation
        let big_line = format!("{}\n", "A".repeat(4096));
        for _ in 0..560 {
            logger.push_bytes(big_line.as_bytes());
        }
        logger.flush_remaining();

        let size = std::fs::metadata(&log_file).unwrap().len() as usize;
        assert!(
            size <= MAX_PERSISTED_LOG_BYTES,
            "expected log size <= {MAX_PERSISTED_LOG_BYTES}, got {size}"
        );
        assert!(size > 0, "expected rotated log to remain non-empty");
        assert!(
            dropped.load(Ordering::SeqCst) > 0,
            "expected dropped_bytes counter to advance on ring rotation"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn windows_job_object_layout_matches_win32_abi_and_guards_child() {
        assert_eq!(
            core::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(),
            144
        );
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .spawn()
            .expect("spawn cmd child");
        let guard = ProcessTreeGuard::for_pid(child.id())
            .expect("attach child pid to Windows Job Object");
        guard.terminate();
        drop(guard);
        let status = child.wait().expect("wait terminated child");
        assert!(!status.success());
    }

    #[test]
    fn kill_terminates_running_session_even_with_extra_arc_ref() {
        let dir = temp_test_dir("kill_arc");

        #[cfg(windows)]
        let (program, args) = (
            "powershell.exe".to_string(),
            vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "Start-Sleep -Seconds 30".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), "sleep 30".to_string()],
        );

        let (session, _rx) = TerminalSession::spawn_command(TerminalSpawnOptions {
            cwd: dir.clone(),
            program,
            args,
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .expect("spawn long-running session");

        let extra_ref = Arc::clone(&session);
        let mut status_rx = session.subscribe_status();
        assert_ne!(session.status(), TerminalStatus::Exited);

        session.kill();
        assert!(session.is_exited());
        assert_eq!(session.status(), TerminalStatus::Exited);
        assert_eq!(extra_ref.status(), TerminalStatus::Exited);

        let mut saw_exited = false;
        while let Ok(ev) = status_rx.try_recv() {
            if ev.status == TerminalStatus::Exited {
                saw_exited = true;
            }
        }
        assert!(saw_exited, "expected Exited status event after kill()");

        drop(extra_ref);
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
