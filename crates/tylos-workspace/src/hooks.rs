//! Scriptable lifecycle hooks loaded from `.tylos/hooks.json` and `.tylos/project.toml`.

use crate::agent_store::{HookDefinition, HookEventKind, ProjectConfig};
use serde::Deserialize;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawHooksFile {
    List(Vec<HookDefinition>),
    Wrapped { hooks: Vec<HookDefinition> },
}

/// Result of running a single matching lifecycle hook command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookExecutionResult {
    pub event: HookEventKind,
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// `true` when `hook.blocking == true` and the hook exited with code 2 (explicit deny/block).
    pub blocked: bool,
}

/// Loads lifecycle hooks from `<workspace>/.tylos/hooks.json` merged with `.tylos/project.toml`.
pub fn load_project_hooks(workspace_root: &Path) -> Vec<HookDefinition> {
    let mut hooks = Vec::new();

    if let Ok(cfg) = ProjectConfig::load_for_project(workspace_root) {
        hooks.extend(cfg.hooks);
    }

    let json_path = workspace_root.join(".tylos").join("hooks.json");
    if json_path.is_file()
        && let Ok(raw) = fs::read_to_string(&json_path)
        && let Ok(parsed) = serde_json::from_str::<RawHooksFile>(&raw)
    {
        match parsed {
            RawHooksFile::List(list) => hooks.extend(list),
            RawHooksFile::Wrapped { hooks: list } => hooks.extend(list),
        }
    }

    hooks
        .into_iter()
        .filter(|h| !h.command.trim().is_empty())
        .collect()
}

fn hook_matches_target(matcher: Option<&str>, target: Option<&str>) -> bool {
    let Some(pat) = matcher.map(str::trim).filter(|s| !s.is_empty() && *s != "*") else {
        return true;
    };
    let Some(t) = target else {
        return false;
    };
    let pat_lower = pat.to_ascii_lowercase();
    let t_lower = t.to_ascii_lowercase();
    if let Some(prefix) = pat_lower.strip_suffix('*') {
        t_lower.starts_with(prefix)
    } else if let Some(suffix) = pat_lower.strip_prefix('*') {
        t_lower.ends_with(suffix)
    } else {
        t_lower == pat_lower || t_lower.contains(&pat_lower)
    }
}

/// Executes all matching lifecycle hooks for `event` synchronously with bounded timeout,
/// passing `payload` as JSON on stdin.
pub fn run_lifecycle_hooks(
    workspace_root: &Path,
    event: HookEventKind,
    matcher_target: Option<&str>,
    payload: &serde_json::Value,
) -> Vec<HookExecutionResult> {
    let hooks = load_project_hooks(workspace_root);
    let matching: Vec<HookDefinition> = hooks
        .into_iter()
        .filter(|h| h.event == event && hook_matches_target(h.matcher.as_deref(), matcher_target))
        .collect();

    if matching.is_empty() {
        return Vec::new();
    }

    let payload_bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut results = Vec::with_capacity(matching.len());

    for hook in matching {
        let res = execute_single_hook(workspace_root, &hook, &payload_bytes);
        let blocked = res.blocked;
        results.push(res);
        if blocked {
            break;
        }
    }
    results
}

fn execute_single_hook(
    workspace_root: &Path,
    hook: &HookDefinition,
    stdin_payload: &[u8],
) -> HookExecutionResult {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", &hook.command]);
        #[cfg(windows)]
        c.creation_flags(CREATE_NO_WINDOW);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &hook.command]);
        c
    };

    cmd.current_dir(workspace_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return HookExecutionResult {
                event: hook.event,
                command: hook.command.clone(),
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("failed to spawn hook: {err}"),
                timed_out: false,
                blocked: false,
            };
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_payload);
    }

    // Drain stdout and stderr concurrently to avoid pipe deadlocks.
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let timeout = Duration::from_secs(hook.timeout_secs.clamp(1, 300));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break -1;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break -1,
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    let blocked = hook.blocking && exit_code == 2;

    HookExecutionResult {
        event: hook.event,
        command: hook.command.clone(),
        exit_code,
        stdout,
        stderr,
        timed_out,
        blocked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn loads_and_executes_hooks_with_blocking_semantics() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("tylos_hooks_{nanos}"));
        let tylos_dir = root.join(".tylos");
        fs::create_dir_all(&tylos_dir).unwrap();

        let hooks_json = r#"{
            "hooks": [
                {
                    "event": "post_turn",
                    "command": "echo hook-ok",
                    "timeout_secs": 10,
                    "blocking": false
                },
                {
                    "event": "pre_tool_use",
                    "matcher": "run_*",
                    "command": "exit 2",
                    "timeout_secs": 10,
                    "blocking": true
                }
            ]
        }"#;
        fs::write(tylos_dir.join("hooks.json"), hooks_json).unwrap();

        let loaded = load_project_hooks(&root);
        assert_eq!(loaded.len(), 2);

        let post = run_lifecycle_hooks(
            &root,
            HookEventKind::PostTurn,
            None,
            &serde_json::json!({"task_id": "t-1"}),
        );
        assert_eq!(post.len(), 1);
        assert_eq!(post[0].exit_code, 0);
        assert!(post[0].stdout.contains("hook-ok"));
        assert!(!post[0].blocked);

        // Non-matching tool skips the pre_tool_use hook
        let skipped = run_lifecycle_hooks(
            &root,
            HookEventKind::PreToolUse,
            Some("read_file"),
            &serde_json::json!({}),
        );
        assert!(skipped.is_empty());

        // Matching tool triggers blocking exit code 2
        let blocked = run_lifecycle_hooks(
            &root,
            HookEventKind::PreToolUse,
            Some("run_command"),
            &serde_json::json!({"tool": "run_command"}),
        );
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].exit_code, 2);
        assert!(blocked[0].blocked);

        let _ = fs::remove_dir_all(root);
    }
}
