//! Live registry for AI-spawned foreground and background terminal jobs / dev servers.
//!
//! Tracks every terminal process launched by Tier 1 ACP adapters (`terminal/create`) or
//! Tier 3 Native AI (`run_command`, including long-running `background: true` dev servers),
//! scans live output for localhost URLs (`http://localhost:PORT`, `http://127.0.0.1:PORT`),
//! and lets both the IDE UI (`Jobs` bottom tab) and AI tools inspect, stream, interact with,
//! restart, or stop processes cleanly.

use crate::{TerminalSession, TerminalSpawnOptions, read_persisted_log_from};
use anyhow::{Result, bail};
use futures_channel::mpsc;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_RETAINED_JOBS: usize = 64;

/// Lifecycle state of a tracked agent terminal job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentJobStatus {
    Running,
    Exited(Option<i32>),
    Killed,
}

impl AgentJobStatus {
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(self) -> String {
        match self {
            Self::Running => "Running".to_string(),
            Self::Exited(Some(0)) => "Exited (0)".to_string(),
            Self::Exited(Some(code)) => format!("Failed ({code})"),
            Self::Exited(None) => "Exited".to_string(),
            Self::Killed => "Stopped".to_string(),
        }
    }
}

/// Snapshot metadata for a tracked agent terminal job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentJobInfo {
    pub job_id: String,
    pub task_id: Option<String>,
    pub command: String,
    pub cwd: PathBuf,
    pub source: String,
    pub is_background: bool,
    pub started_at_unix: u64,
    pub finished_at_unix: Option<u64>,
    pub status: AgentJobStatus,
    pub detected_urls: Vec<String>,
}

/// Parameters for registering a newly spawned terminal session in [`AgentJobRegistry`].
pub struct RegisterAgentJob {
    pub job_id: Option<String>,
    pub task_id: Option<String>,
    pub command: String,
    pub cwd: PathBuf,
    pub source: String,
    pub is_background: bool,
    pub session: Arc<TerminalSession>,
    pub log_path: Option<PathBuf>,
}

struct AgentJobEntry {
    info: AgentJobInfo,
    session: Arc<TerminalSession>,
    log_path: Option<PathBuf>,
}

/// Thread-safe singleton registry of all agent-owned terminal sessions and dev servers.
pub struct AgentJobRegistry {
    seq: AtomicU64,
    entries: Arc<Mutex<HashMap<String, AgentJobEntry>>>,
    subscribers: Arc<Mutex<Vec<mpsc::UnboundedSender<()>>>>,
}

static GLOBAL_JOB_REGISTRY: OnceLock<AgentJobRegistry> = OnceLock::new();

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl AgentJobRegistry {
    /// Returns the process-wide shared registry observed by the IDE UI, ACP runtime, and Native AI.
    pub fn global() -> &'static Self {
        GLOBAL_JOB_REGISTRY.get_or_init(Self::new)
    }

    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            entries: Arc::new(Mutex::new(HashMap::new())),
            subscribers: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn notify_subscribers(subscribers: &Arc<Mutex<Vec<mpsc::UnboundedSender<()>>>>) {
        if let Ok(mut list) = subscribers.lock() {
            list.retain(|tx| tx.unbounded_send(()).is_ok());
        }
    }

    /// Subscribes to change notifications whenever any job starts, streams output,
    /// discovers a localhost URL, exits, or is stopped.
    pub fn subscribe_changes(&self) -> mpsc::UnboundedReceiver<()> {
        let (tx, rx) = mpsc::unbounded();
        if let Ok(mut list) = self.subscribers.lock() {
            list.push(tx);
        }
        rx
    }

    /// Registers a live [`TerminalSession`] and spawns a lightweight monitor that tracks
    /// output updates, localhost dev-server URLs, and process exit.
    pub fn register_job(&self, req: RegisterAgentJob) -> String {
        let job_id = req.job_id.unwrap_or_else(|| {
            let n = self.seq.fetch_add(1, Ordering::Relaxed);
            format!("job-{n}")
        });
        let started_at_unix = now_unix_secs();
        let initial_status = if req.session.is_exited() {
            AgentJobStatus::Exited(req.session.exit_code())
        } else {
            AgentJobStatus::Running
        };

        let entry = AgentJobEntry {
            info: AgentJobInfo {
                job_id: job_id.clone(),
                task_id: req.task_id,
                command: req.command,
                cwd: req.cwd,
                source: req.source,
                is_background: req.is_background,
                started_at_unix,
                finished_at_unix: (!initial_status.is_running()).then_some(started_at_unix),
                status: initial_status,
                detected_urls: Vec::new(),
            },
            session: Arc::clone(&req.session),
            log_path: req.log_path.clone(),
        };

        if let Ok(mut map) = self.entries.lock() {
            map.insert(job_id.clone(), entry);
            // Keep registry bounded by evicting the oldest finished entries first.
            if map.len() > MAX_RETAINED_JOBS {
                let mut finished: Vec<(String, u64)> = map
                    .iter()
                    .filter(|(_, e)| !e.info.status.is_running())
                    .map(|(k, e)| (k.clone(), e.info.started_at_unix))
                    .collect();
                finished.sort_by_key(|(_, ts)| *ts);
                let excess = map.len().saturating_sub(MAX_RETAINED_JOBS);
                for (old_id, _) in finished.into_iter().take(excess) {
                    map.remove(&old_id);
                }
            }
        }
        Self::notify_subscribers(&self.subscribers);

        let entries_bg = Arc::clone(&self.entries);
        let subs_bg = Arc::clone(&self.subscribers);
        let session_bg = req.session;
        let log_path_bg = req.log_path;
        let jid_bg = job_id.clone();

        let _ = std::thread::Builder::new()
            .name(format!("tylos-job-mon-{job_id}"))
            .spawn(move || {
                let mut last_seen_out_ms = u64::MAX;
                loop {
                    let cur_out_ms = session_bg.last_output_ms();
                    let exited = session_bg.is_exited();
                    let output_changed = cur_out_ms != last_seen_out_ms;

                    if output_changed || exited {
                        last_seen_out_ms = cur_out_ms;
                        let mut sample = session_bg.visible_plain_text();
                        if let Some(ref lp) = log_path_bg
                            && let Ok(log_tail) = read_persisted_log_from(lp, 120)
                            && !log_tail.is_empty()
                        {
                            sample.push('\n');
                            sample.push_str(&log_tail);
                        }
                        let urls = detect_localhost_urls(&sample);

                        let mut still_tracked = false;
                        if let Ok(mut map) = entries_bg.lock()
                            && let Some(e) = map.get_mut(&jid_bg)
                        {
                            still_tracked = true;
                            for url in urls {
                                if !e.info.detected_urls.contains(&url) {
                                    e.info.detected_urls.push(url);
                                }
                            }
                            if exited && e.info.status == AgentJobStatus::Running {
                                e.info.status = AgentJobStatus::Exited(session_bg.exit_code());
                                e.info.finished_at_unix = Some(now_unix_secs());
                            }
                        }

                        Self::notify_subscribers(&subs_bg);

                        if exited || !still_tracked {
                            break;
                        }
                    }

                    std::thread::sleep(Duration::from_millis(160));
                }
            });

        job_id
    }

    /// Returns all tracked jobs ordered with running jobs first, then newest first.
    pub fn list_jobs(&self) -> Vec<AgentJobInfo> {
        let Ok(map) = self.entries.lock() else {
            return Vec::new();
        };
        let mut list: Vec<AgentJobInfo> = map.values().map(|e| e.info.clone()).collect();
        list.sort_by(|a, b| {
            b.status
                .is_running()
                .cmp(&a.status.is_running())
                .then_with(|| b.started_at_unix.cmp(&a.started_at_unix))
                .then_with(|| b.job_id.cmp(&a.job_id))
        });
        list
    }

    /// Count of currently running agent jobs.
    pub fn running_count(&self) -> usize {
        self.entries
            .lock()
            .map(|m| m.values().filter(|e| e.info.status.is_running()).count())
            .unwrap_or(0)
    }

    /// Returns the live job metadata and [`TerminalSession`] handle for GPU rendering or interaction.
    pub fn get_job(&self, job_id: &str) -> Option<(AgentJobInfo, Arc<TerminalSession>)> {
        self.entries
            .lock()
            .ok()
            .and_then(|m| m.get(job_id).map(|e| (e.info.clone(), Arc::clone(&e.session))))
    }

    /// Returns just the live [`TerminalSession`] handle for a job.
    pub fn get_session(&self, job_id: &str) -> Option<Arc<TerminalSession>> {
        self.entries
            .lock()
            .ok()
            .and_then(|m| m.get(job_id).map(|e| Arc::clone(&e.session)))
    }

    /// Reads the recent plain-text output (tail lines) of a tracked job.
    pub fn read_output(&self, job_id: &str, tail_lines: usize) -> Result<String> {
        let (session, log_path) = {
            let map = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("job registry lock poisoned"))?;
            let entry = map
                .get(job_id)
                .ok_or_else(|| anyhow::anyhow!("unknown job_id '{job_id}'"))?;
            (Arc::clone(&entry.session), entry.log_path.clone())
        };

        let clamped = tail_lines.clamp(1, 2000);
        if let Some(ref lp) = log_path
            && let Ok(text) = read_persisted_log_from(lp, clamped)
            && !text.trim().is_empty()
        {
            return Ok(text);
        }

        let visible = session.visible_plain_text();
        let lines: Vec<&str> = visible.lines().collect();
        let start = lines.len().saturating_sub(clamped);
        Ok(lines[start..].join("\n"))
    }

    /// Sends raw UTF-8 text / keystrokes directly into the job's PTY stdin.
    pub fn send_input(&self, job_id: &str, input: &str) -> Result<()> {
        let session = self
            .get_session(job_id)
            .ok_or_else(|| anyhow::anyhow!("unknown job_id '{job_id}'"))?;
        if session.is_exited() {
            bail!("job '{job_id}' has already exited");
        }
        session.write_bytes(input.as_bytes());
        Self::notify_subscribers(&self.subscribers);
        Ok(())
    }

    /// Terminates a running job (including its full Windows process tree) and marks it `Killed`.
    pub fn stop_job(&self, job_id: &str) -> Result<()> {
        let session = {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("job registry lock poisoned"))?;
            let entry = map
                .get_mut(job_id)
                .ok_or_else(|| anyhow::anyhow!("unknown job_id '{job_id}'"))?;
            if entry.info.status.is_running() {
                entry.info.status = AgentJobStatus::Killed;
                entry.info.finished_at_unix = Some(now_unix_secs());
            }
            Arc::clone(&entry.session)
        };
        session.kill();
        Self::notify_subscribers(&self.subscribers);
        Ok(())
    }

    /// Marks an externally killed job as `Killed` (used by ACP `terminal/kill`).
    pub fn mark_killed(&self, job_id: &str) {
        if let Ok(mut map) = self.entries.lock()
            && let Some(entry) = map.get_mut(job_id)
            && entry.info.status.is_running()
        {
            entry.info.status = AgentJobStatus::Killed;
            entry.info.finished_at_unix = Some(now_unix_secs());
        }
        Self::notify_subscribers(&self.subscribers);
    }

    /// Restarts an existing job with the same command and working directory.
    /// Stops the previous instance if still running and returns the new `job_id`.
    pub fn restart_job(&self, job_id: &str) -> Result<String> {
        let prev = {
            let map = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("job registry lock poisoned"))?;
            map.get(job_id)
                .map(|e| e.info.clone())
                .ok_or_else(|| anyhow::anyhow!("unknown job_id '{job_id}'"))?
        };

        if prev.status.is_running() {
            let _ = self.stop_job(job_id);
        }

        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), prev.command.clone()],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "sh".to_string(),
            vec!["-c".to_string(), prev.command.clone()],
        );

        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let new_id = format!("job-{seq}");
        let log_path = std::env::temp_dir().join(format!(
            "tylos_agent_job_{}_{seq}.log",
            std::process::id()
        ));

        let (session, _rx) = TerminalSession::spawn_command(TerminalSpawnOptions {
            session_id: None,
            log_path_override: Some(log_path.clone()),
            cwd: prev.cwd.clone(),
            program,
            args,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 32,
            cols: 120,
            prompt_patterns: Vec::new(),
        })?;

        Ok(self.register_job(RegisterAgentJob {
            job_id: Some(new_id),
            task_id: prev.task_id,
            command: prev.command,
            cwd: prev.cwd,
            source: prev.source,
            is_background: true,
            session,
            log_path: Some(log_path),
        }))
    }

    /// Removes all finished (Exited or Killed) jobs from the registry and returns how many were cleared.
    pub fn clear_finished(&self) -> usize {
        let removed = if let Ok(mut map) = self.entries.lock() {
            let before = map.len();
            map.retain(|_, e| e.info.status.is_running());
            before.saturating_sub(map.len())
        } else {
            0
        };
        if removed > 0 {
            Self::notify_subscribers(&self.subscribers);
        }
        removed
    }

    /// Terminates every currently running agent job (invoked on application/daemon shutdown).
    pub fn kill_all_running(&self) {
        let running: Vec<Arc<TerminalSession>> = if let Ok(mut map) = self.entries.lock() {
            let mut out = Vec::new();
            let now = now_unix_secs();
            for entry in map.values_mut() {
                if entry.info.status.is_running() {
                    entry.info.status = AgentJobStatus::Killed;
                    entry.info.finished_at_unix = Some(now);
                    out.push(Arc::clone(&entry.session));
                }
            }
            out
        } else {
            Vec::new()
        };
        for session in running {
            session.kill();
        }
        Self::notify_subscribers(&self.subscribers);
    }
}

impl Default for AgentJobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Scans plain terminal output for local development server URLs such as
/// `http://localhost:3000`, `http://127.0.0.1:5173`, `http://[::1]:8080`, or `http://0.0.0.0:8000`
/// (normalizing `0.0.0.0` to `localhost` for browser launchability).
pub fn detect_localhost_urls(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &text[i..];
        let scheme_len = if rest.starts_with("http://") {
            7
        } else if rest.starts_with("https://") {
            8
        } else {
            let ch_len = rest.chars().next().map(char::len_utf8).unwrap_or(1);
            i += ch_len;
            continue;
        };

        let after_scheme = &rest[scheme_len..];
        let host_match = if after_scheme.starts_with("localhost:") {
            Some(("localhost:", false))
        } else if after_scheme.starts_with("127.0.0.1:") {
            Some(("127.0.0.1:", false))
        } else if after_scheme.starts_with("[::1]:") {
            Some(("[::1]:", false))
        } else if after_scheme.starts_with("0.0.0.0:") {
            Some(("0.0.0.0:", true))
        } else {
            None
        };

        let Some((host_prefix, normalize_any_host)) = host_match else {
            i += scheme_len;
            continue;
        };

        let after_host = &after_scheme[host_prefix.len()..];
        let port_digits: String = after_host
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let Ok(port) = port_digits.parse::<u16>() else {
            i += scheme_len;
            continue;
        };
        if port == 0 {
            i += scheme_len;
            continue;
        }

        // Collect optional path/query chars until whitespace or delimiter.
        let mut end_rel = scheme_len + host_prefix.len() + port_digits.len();
        for ch in rest[end_rel..].chars() {
            if ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '/' | '-' | '_' | '.' | '~' | '?' | '&' | '=' | '#' | '%' | '+' | ':'
                )
            {
                end_rel += ch.len_utf8();
            } else {
                break;
            }
        }

        let raw_url = rest[..end_rel].trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '\'' | '"' | '>')
        });
        let normalized = if normalize_any_host {
            raw_url.replacen("0.0.0.0:", "localhost:", 1)
        } else {
            raw_url.to_string()
        };

        if !normalized.is_empty() && !found.contains(&normalized) {
            found.push(normalized);
        }

        i += end_rel;
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_normalizes_localhost_urls() {
        let sample = r#"
  VITE v5.4.0  ready in 230 ms

  ➜  Local:   http://localhost:5173/
  ➜  Network: http://192.168.1.5:5173/
  API listening at http://0.0.0.0:8080/api/health.
  Also bound on http://127.0.0.1:3000 and https://localhost:8443/docs)
"#;
        let urls = detect_localhost_urls(sample);
        assert_eq!(
            urls,
            vec![
                "http://localhost:5173/".to_string(),
                "http://localhost:8080/api/health".to_string(),
                "http://127.0.0.1:3000".to_string(),
                "https://localhost:8443/docs".to_string(),
            ]
        );
    }

    #[test]
    fn ignores_non_localhost_and_invalid_ports() {
        let sample = "Visit https://example.com:443 or http://localhost:0 or http://localhost:99999";
        assert!(detect_localhost_urls(sample).is_empty());
    }
}
