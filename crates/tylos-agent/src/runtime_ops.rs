//! System runtime intelligence inspired by Orca:
//! - Auto Dev-Server Port Scanner (listening TCP ports mapped to PID, process, cwd, workspace)
//! - Resource Manager (active agent/dev processes, RAM, disk space alerts, safe process termination)
//! - Agent CLI Version Checker & 1-Click Auto-Updater (`claude`, `codex`, `opencode`, `gemini`, `agy`, `copilot`)
//! - Local Voice Dictation helper (custom Whisper CLI or native Windows Speech Recognition)
//! - Windows WSL distro discovery for cross-OS session history bridging.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tylos_terminal::resolve_command_for_spawn;
use tylos_workspace::query_disk_space_bytes;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Listening localhost developer server port detected on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListeningPortInfo {
    pub port: u16,
    pub pid: u32,
    pub process_name: String,
    pub cwd: Option<PathBuf>,
    pub command_line: String,
    pub memory_mb: u64,
    pub url: String,
}

/// Active developer/agent process entry surfaced in Resource Manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedProcessInfo {
    pub pid: u32,
    pub name: String,
    pub memory_mb: u64,
    pub cwd: Option<PathBuf>,
    pub command_line: String,
    pub is_agent_cli: bool,
}

/// Combined host RAM, disk, listening dev ports, and active agent/dev processes snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResourceSnapshot {
    pub total_memory_mb: u64,
    pub used_memory_mb: u64,
    pub disk_free_gb: u64,
    pub disk_total_gb: u64,
    pub disk_low_warning: bool,
    pub ports: Vec<ListeningPortInfo>,
    pub processes: Vec<ManagedProcessInfo>,
}

/// Version & update availability for an installed external Agent CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCliVersionInfo {
    pub id: String,
    pub name: String,
    pub command: String,
    pub npm_package: Option<String>,
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub update_command: String,
}

fn run_hidden_output(program: &str, args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output().ok()
}

fn is_dev_port_candidate(port: u16) -> bool {
    if port < 1024 {
        return matches!(port, 80 | 443);
    }
    // Skip Windows dynamic RPC/ephemeral system ports above 49151 unless commonly used dev ports
    port <= 49_151
}

/// Parses `netstat -ano -p tcp` (Windows) or `lsof` (Unix) into `(port, pid)` listening pairs.
pub fn parse_listening_tcp_ports_output(raw: &str) -> Vec<(u16, u32)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        // Windows `netstat -ano -p tcp`: TCP 127.0.0.1:5173 0.0.0.0:0 LISTENING 12345
        if cols.len() >= 5
            && cols[0].eq_ignore_ascii_case("TCP")
            && cols[3].eq_ignore_ascii_case("LISTENING")
        {
            if let Some((_, port_str)) = cols[1].rsplit_once(':')
                && let (Ok(port), Ok(pid)) = (port_str.parse::<u16>(), cols[4].parse::<u32>())
                && pid > 4
                && is_dev_port_candidate(port)
                && seen.insert((port, pid))
            {
                out.push((port, pid));
            }
            continue;
        }
        // Unix `lsof -nP -iTCP -sTCP:LISTEN`: node 12345 user ... TCP 127.0.0.1:5173 (LISTEN)
        if cols.len() >= 9
            && let Ok(pid) = cols[1].parse::<u32>()
        {
            for tok in &cols[7..] {
                if let Some((_, port_str)) = tok.rsplit_once(':')
                    && let Ok(port) = port_str.parse::<u16>()
                    && is_dev_port_candidate(port)
                    && seen.insert((port, pid))
                {
                    out.push((port, pid));
                    break;
                }
            }
        }
    }
    out.sort_by_key(|(port, pid)| (*port, *pid));
    out
}

fn is_interesting_dev_process(name_lower: &str, cmd_lower: &str) -> (bool, bool) {
    let agent_keywords = [
        "claude",
        "codex",
        "opencode",
        "gemini",
        "agy",
        "copilot",
        "tylosd",
        "cursor-agent",
    ];
    let is_agent = agent_keywords
        .iter()
        .any(|k| name_lower.contains(k) || cmd_lower.contains(k));
    if is_agent {
        return (true, true);
    }
    let dev_keywords = [
        "node",
        "bun",
        "deno",
        "vite",
        "next",
        "cargo",
        "rustc",
        "python",
        "uvicorn",
        "go",
        "dotnet",
        "php",
        "java",
        "ruby",
        "webpack",
        "esbuild",
        "tsx",
        "pnpm",
        "npm",
        "yarn",
        "pwsh",
        "powershell",
        "bash",
        "zsh",
    ];
    let is_dev = dev_keywords.iter().any(|k| name_lower.starts_with(k));
    (is_dev, false)
}

/// Scans all currently listening developer TCP ports cross-referenced with process metadata.
pub fn scan_listening_dev_ports() -> Vec<ListeningPortInfo> {
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_memory()
            .with_cwd(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet),
    );
    scan_listening_dev_ports_with_sys(&sys)
}

fn scan_listening_dev_ports_with_sys(sys: &System) -> Vec<ListeningPortInfo> {
    #[cfg(windows)]
    let raw = run_hidden_output("netstat", &["-ano", "-p", "tcp"])
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    #[cfg(not(windows))]
    let raw = run_hidden_output("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN"])
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let pairs = parse_listening_tcp_ports_output(&raw);
    let mut seen_ports: HashSet<u16> = HashSet::new();
    let mut ports = Vec::new();

    for (port, pid) in pairs {
        let Some(proc_info) = sys.process(Pid::from_u32(pid)) else {
            continue;
        };
        let proc_name = proc_info.name().to_string_lossy().to_string();
        let name_lower = proc_name.to_ascii_lowercase();
        let cmd_line = proc_info
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let cmd_lower = cmd_line.to_ascii_lowercase();

        // Filter out OS system services & internal IDE / language server daemons so the port list
        // highlights real developer servers (Vite, Next, Node, PHP, Python, Cargo, Docker DBs, etc.).
        if matches!(
            name_lower.as_str(),
            "system"
                | "svchost.exe"
                | "services.exe"
                | "lsass.exe"
                | "spoolsv.exe"
                | "wininit.exe"
                | "msdtc.exe"
                | "sqlservr.exe"
                | "tylos.exe"
                | "tylosd.exe"
                | "antigravity.exe"
                | "cursor.exe"
                | "code.exe"
                | "wslrelay.exe"
                | "wslservice.exe"
                | "com.docker.backend.exe"
                | "vmmemwsl"
        ) || name_lower.starts_with("language_server")
            || name_lower.contains("crashpad")
            || cmd_lower.contains("language_server")
        {
            continue;
        }
        let (is_dev, _) = is_interesting_dev_process(&name_lower, &cmd_lower);
        // Keep known dev runtimes OR common dev port ranges (3000..=9999).
        if !is_dev && !(3000..=9999).contains(&port) {
            continue;
        }
        if !seen_ports.insert(port) {
            continue;
        }

        let scheme = if port == 443 { "https" } else { "http" };
        ports.push(ListeningPortInfo {
            port,
            pid,
            process_name: proc_name,
            cwd: proc_info.cwd().map(Path::to_path_buf),
            command_line: cmd_line.chars().take(180).collect(),
            memory_mb: proc_info.memory() / (1024 * 1024),
            url: format!("{scheme}://localhost:{port}"),
        });
    }
    ports
}

/// Filters `ports` to those whose process `cwd` or command line belongs to `workspace_root`.
pub fn match_ports_for_workspace(
    ports: &[ListeningPortInfo],
    workspace_root: &Path,
) -> Vec<ListeningPortInfo> {
    let norm_root = workspace_root
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if norm_root.is_empty() {
        return Vec::new();
    }
    ports
        .iter()
        .filter(|p| {
            let cwd_match = p.cwd.as_ref().is_some_and(|c| {
                let s = c.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
                s == norm_root || s.starts_with(&format!("{norm_root}/"))
            });
            let cmd_match = p
                .command_line
                .replace('\\', "/")
                .to_ascii_lowercase()
                .contains(&norm_root);
            cwd_match || cmd_match
        })
        .cloned()
        .collect()
}

/// Collects a full Resource Manager snapshot (host RAM, disk free/warning, dev ports, agent/dev processes).
pub fn collect_resource_snapshot(workspace_root: Option<&Path>) -> ResourceSnapshot {
    let mut sys = System::new();
    sys.refresh_memory();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_memory()
            .with_cwd(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet),
    );

    let total_memory_mb = sys.total_memory() / (1024 * 1024);
    let used_memory_mb = sys.used_memory() / (1024 * 1024);

    let disk_probe_path = workspace_root
        .map(Path::to_path_buf)
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir);
    let (disk_free_gb, disk_total_gb, disk_low_warning) =
        match query_disk_space_bytes(&disk_probe_path) {
            Some((free_b, total_b)) => {
                let free_gb = free_b / (1024 * 1024 * 1024);
                let total_gb = total_b / (1024 * 1024 * 1024);
                let low = free_gb < 15 || (total_b > 0 && (free_b * 100 / total_b) < 8);
                (free_gb, total_gb, low)
            }
            None => (0, 0, false),
        };

    let ports = scan_listening_dev_ports_with_sys(&sys);

    let mut processes = Vec::new();
    for (pid, proc_info) in sys.processes() {
        let name = proc_info.name().to_string_lossy().to_string();
        let name_lower = name.to_ascii_lowercase();
        let cmd_line = proc_info
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let cmd_lower = cmd_line.to_ascii_lowercase();
        let (interesting, is_agent_cli) = is_interesting_dev_process(&name_lower, &cmd_lower);
        if !interesting {
            continue;
        }
        let memory_mb = proc_info.memory() / (1024 * 1024);
        if !is_agent_cli && memory_mb < 15 {
            continue;
        }
        processes.push(ManagedProcessInfo {
            pid: pid.as_u32(),
            name,
            memory_mb,
            cwd: proc_info.cwd().map(Path::to_path_buf),
            command_line: cmd_line.chars().take(180).collect(),
            is_agent_cli,
        });
    }
    processes.sort_by(|a, b| {
        b.is_agent_cli
            .cmp(&a.is_agent_cli)
            .then_with(|| b.memory_mb.cmp(&a.memory_mb))
    });
    processes.truncate(60);

    ResourceSnapshot {
        total_memory_mb,
        used_memory_mb,
        disk_free_gb,
        disk_total_gb,
        disk_low_warning,
        ports,
        processes,
    }
}

/// Safely terminates a managed dev/agent process (and its child tree on Windows).
pub fn terminate_process_pid(pid: u32) -> Result<()> {
    if pid <= 4 || pid == std::process::id() {
        bail!("Refusing to terminate system or Tylos host process (PID {pid})");
    }
    #[cfg(windows)]
    {
        let pid_str = pid.to_string();
        let out = run_hidden_output("taskkill", &["/PID", &pid_str, "/T", "/F"])
            .context("failed to run taskkill")?;
        if !out.status.success() {
            bail!(
                "taskkill failed for PID {pid}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let pid_str = pid.to_string();
        let out = run_hidden_output("kill", &["-TERM", &pid_str])
            .context("failed to run kill")?;
        if !out.status.success() {
            bail!(
                "kill failed for PID {pid}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

/// Extracts the first semver-like version string (`X.Y.Z`) from CLI `--version` output.
pub fn extract_semver_token(raw: &str) -> Option<String> {
    for tok in raw.split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')') {
        let clean = tok.trim_start_matches('v').trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
        let mut dots = 0usize;
        let mut digits_seen = false;
        let mut valid = !clean.is_empty() && clean.as_bytes()[0].is_ascii_digit();
        for ch in clean.chars() {
            if ch == '.' {
                dots += 1;
            } else if ch.is_ascii_digit() {
                digits_seen = true;
            } else if ch == '-' {
                break;
            } else {
                valid = false;
                break;
            }
        }
        if valid && digits_seen && dots >= 2 {
            return Some(clean.to_string());
        }
    }
    None
}

fn fetch_npm_latest_version(pkg: &str) -> Option<String> {
    let url = format!("https://registry.npmjs.org/{pkg}/latest");
    let fut = async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .user_agent("Tylos-IDE")
            .build()
            .ok()?;
        let resp: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
        resp.get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(fut)
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?
            .block_on(fut)
    }
}

/// Checks installed vs latest versions for supported external Agent CLIs.
pub fn check_all_agent_cli_versions() -> Vec<AgentCliVersionInfo> {
    struct Spec {
        id: &'static str,
        name: &'static str,
        cmd: &'static str,
        npm_pkg: Option<&'static str>,
        update_cmd: &'static str,
    }
    const SPECS: &[Spec] = &[
        Spec {
            id: "claude",
            name: "Claude Code",
            cmd: "claude",
            npm_pkg: Some("@anthropic-ai/claude-code"),
            update_cmd: "npm install -g @anthropic-ai/claude-code@latest",
        },
        Spec {
            id: "codex",
            name: "Codex CLI",
            cmd: "codex",
            npm_pkg: Some("@openai/codex"),
            update_cmd: "npm install -g @openai/codex@latest",
        },
        Spec {
            id: "gemini",
            name: "Gemini CLI",
            cmd: "gemini",
            npm_pkg: Some("@google/gemini-cli"),
            update_cmd: "npm install -g @google/gemini-cli@latest",
        },
        Spec {
            id: "opencode",
            name: "OpenCode",
            cmd: "opencode",
            npm_pkg: Some("opencode-ai"),
            update_cmd: "npm install -g opencode-ai@latest",
        },
        Spec {
            id: "agy",
            name: "Antigravity CLI",
            cmd: "agy",
            npm_pkg: None,
            update_cmd: "agy update",
        },
    ];

    let mut out = Vec::with_capacity(SPECS.len());
    for spec in SPECS {
        let installed_version = resolve_command_for_spawn(spec.cmd, &["--version".to_string()])
            .and_then(|resolved| {
                let arg_refs: Vec<&str> = resolved.args.iter().map(String::as_str).collect();
                run_hidden_output(&resolved.program, &arg_refs)
            })
            .filter(|o| o.status.success())
            .and_then(|o| {
                let combined = format!(
                    "{} {}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                extract_semver_token(&combined)
            });

        let latest_version = if installed_version.is_some() {
            spec.npm_pkg.and_then(fetch_npm_latest_version)
        } else {
            None
        };
        let update_available = match (&installed_version, &latest_version) {
            (Some(inst), Some(lat)) => tylos_workspace::is_newer_version(inst, lat),
            _ => false,
        };

        out.push(AgentCliVersionInfo {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            command: spec.cmd.to_string(),
            npm_package: spec.npm_pkg.map(str::to_string),
            installed_version,
            latest_version,
            update_available,
            update_command: spec.update_cmd.to_string(),
        });
    }
    out
}

/// Runs an agent CLI update command (`npm install -g ...` or `agy update`) in a hidden shell.
pub fn run_agent_cli_update(update_command: &str) -> Result<String> {
    let trimmed = update_command.trim();
    if trimmed.is_empty() {
        bail!("Update command is empty");
    }
    #[cfg(windows)]
    let out = run_hidden_output("cmd.exe", &["/C", trimmed])
        .with_context(|| format!("failed to execute `{trimmed}`"))?;
    #[cfg(not(windows))]
    let out = run_hidden_output("sh", &["-lc", trimmed])
        .with_context(|| format!("failed to execute `{trimmed}`"))?;

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string();
    if !out.status.success() {
        bail!(
            "CLI update failed: {}",
            combined.chars().take(400).collect::<String>()
        );
    }
    Ok(if combined.is_empty() {
        "Updated successfully.".to_string()
    } else {
        combined.chars().take(400).collect()
    })
}

/// Captures a single spoken utterance via an optional custom local STT command (e.g. `whisper-cli`)
/// or built-in Windows `System.Speech.Recognition` (zero external dependencies).
pub fn record_voice_dictation_once(custom_cmd: Option<&str>, timeout_secs: u64) -> Result<String> {
    if let Some(cmd_str) = custom_cmd.map(str::trim).filter(|s| !s.is_empty()) {
        #[cfg(windows)]
        let out = run_hidden_output("cmd.exe", &["/C", cmd_str])
            .with_context(|| format!("failed to execute voice command `{cmd_str}`"))?;
        #[cfg(not(windows))]
        let out = run_hidden_output("sh", &["-lc", cmd_str])
            .with_context(|| format!("failed to execute voice command `{cmd_str}`"))?;
        if !out.status.success() {
            bail!(
                "Voice dictation command failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            bail!("No speech recognized");
        }
        return Ok(text);
    }

    #[cfg(windows)]
    {
        let secs = timeout_secs.clamp(3, 30);
        let script = format!(
            "$ErrorActionPreference='Stop';\
             Add-Type -AssemblyName System.Speech;\
             $rec = New-Object System.Speech.Recognition.SpeechRecognitionEngine;\
             $rec.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar));\
             $rec.SetInputToDefaultAudioDevice();\
             $res = $rec.Recognize([TimeSpan]::FromSeconds({secs}));\
             $rec.Dispose();\
             if ($null -ne $res -and -not [string]::IsNullOrWhiteSpace($res.Text)) {{ Write-Output $res.Text }}"
        );
        let out = run_hidden_output(
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ],
        )
        .context("failed to launch Windows Speech Recognition")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!(
                "Voice dictation unavailable (configure `voice_dictation_cmd` or enable Windows Speech microphone): {}",
                err.chars().take(240).collect::<String>()
            );
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            bail!("No speech heard within {secs}s");
        }
        Ok(text)
    }

    #[cfg(not(windows))]
    {
        let _ = timeout_secs;
        bail!("Set `voice_dictation_cmd` in Settings (e.g. a local whisper-cli wrapper) to enable voice dictation on this OS")
    }
}

/// Discovers installed WSL2 distributions on Windows (`wsl.exe -l -q`), decoding UTF-16LE cleanly.
pub fn discover_wsl_distros() -> Vec<String> {
    #[cfg(windows)]
    {
        let Some(out) = run_hidden_output("wsl.exe", &["-l", "-q"]) else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let text = decode_wsl_output_bytes(&out.stdout);
        text.lines()
            .map(|l| l.trim().trim_matches('\0').trim())
            .filter(|l| !l.is_empty() && !l.starts_with("docker-desktop"))
            .map(str::to_string)
            .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(any(windows, test))]
fn decode_wsl_output_bytes(bytes: &[u8]) -> String {
    // `wsl.exe` commonly emits UTF-16LE with NUL bytes between ASCII characters.
    let looks_utf16le = bytes.len() >= 4
        && bytes.len() % 2 == 0
        && bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count() > bytes.len() / 4;
    if looks_utf16le {
        let u16s: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
            .trim_start_matches('\u{feff}')
            .to_string()
    } else {
        String::from_utf8_lossy(bytes)
            .trim_start_matches('\u{feff}')
            .to_string()
    }
}

/// Maps listening ports to workspace root paths for quick badge display on task cards.
pub fn group_ports_by_workspace(
    ports: &[ListeningPortInfo],
    workspace_roots: &[PathBuf],
) -> HashMap<PathBuf, Vec<ListeningPortInfo>> {
    let mut map = HashMap::new();
    for root in workspace_roots {
        let matched = match_ports_for_workspace(ports, root);
        if !matched.is_empty() {
            map.insert(root.clone(), matched);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_netstat_and_extracts_semver() {
        let sample = "\
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       904
  TCP    127.0.0.1:5173         0.0.0.0:0              LISTENING       12456
  TCP    [::]:3000              [::]:0                 LISTENING       22888
  TCP    127.0.0.1:5173         127.0.0.1:55210        ESTABLISHED     12456
";
        let pairs = parse_listening_tcp_ports_output(sample);
        assert_eq!(pairs, vec![(3000, 22888), (5173, 12456)]);
        assert_eq!(
            extract_semver_token("2.1.42 (Claude Code)"),
            Some("2.1.42".to_string())
        );
        assert_eq!(extract_semver_token("codex-cli v0.14.3"), Some("0.14.3".to_string()));
    }

    #[test]
    fn decodes_utf16le_wsl_distro_listing() {
        let raw_u16: Vec<u16> = "Ubuntu-24.04\r\nDebian\r\n".encode_utf16().collect();
        let bytes: Vec<u8> = raw_u16.into_iter().flat_map(|u| u.to_le_bytes()).collect();
        let decoded = decode_wsl_output_bytes(&bytes);
        assert!(decoded.contains("Ubuntu-24.04"));
        assert!(decoded.contains("Debian"));
    }
}
