//! Multi-account environment resolution, interactive OAuth sign-in helpers,
//! and live quota / token usage probing for external CLI agents
//! (`Antigravity`, `Codex`, `Claude Code`, `Gemini CLI`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tylos_terminal::resolve_command_for_spawn;
use tylos_workspace::{
    AgentAccountAuthKind, AgentAccountConfig, AgentAccountProvider, TokenUsageSummary,
    TylosSettings, agent_accounts_dir, unprotect_secret_string,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Single rate-limit / quota window bucket (e.g., `Gemini Models · 5h` or `Codex · Weekly`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QuotaBucketSnapshot {
    pub id: String,
    pub group_name: String,
    pub window_label: String,
    pub remaining_percent: Option<u8>,
    pub used_percent: Option<u8>,
    pub reset_label: Option<String>,
    pub disabled: bool,
    pub description: Option<String>,
}

impl QuotaBucketSnapshot {
    /// Returns `true` when this bucket is active and <= 20% remaining (>= 80% used).
    pub fn is_warning(&self) -> bool {
        !self.disabled && self.remaining_percent.is_some_and(|r| r <= 20)
    }

    /// Returns `true` when this bucket is active and completely depleted (0% remaining).
    pub fn is_exhausted(&self) -> bool {
        !self.disabled && self.remaining_percent == Some(0)
    }
}

/// Aggregated token telemetry from local CLI session logs and/or Tylos task stores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokenMetricsSnapshot {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_micros_usd: u64,
    pub source_label: String,
}

/// Live quota, authentication status, and token usage snapshot for one agent account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountQuotaSnapshot {
    pub provider: AgentAccountProvider,
    pub account_id: String,
    pub account_label: String,
    pub is_active: bool,
    pub auth_kind: AgentAccountAuthKind,
    pub cli_installed: bool,
    pub signed_in: bool,
    pub identity: Option<String>,
    pub plan_label: Option<String>,
    pub buckets: Vec<QuotaBucketSnapshot>,
    pub token_metrics: TokenMetricsSnapshot,
    pub diagnostic: Option<String>,
    pub updated_at_unix: u64,
}

impl AccountQuotaSnapshot {
    /// Lowest remaining percentage across non-disabled buckets (worst-case alert metric).
    pub fn min_remaining_percent(&self) -> Option<u8> {
        self.buckets
            .iter()
            .filter(|b| !b.disabled)
            .filter_map(|b| b.remaining_percent)
            .min()
    }

    /// Primary headline remaining percentage: first non-disabled bucket if any.
    pub fn primary_remaining_percent(&self) -> Option<u8> {
        self.buckets
            .iter()
            .filter(|b| !b.disabled)
            .filter_map(|b| b.remaining_percent)
            .next()
    }

    pub fn has_warning(&self) -> bool {
        self.buckets.iter().any(QuotaBucketSnapshot::is_warning)
    }

    pub fn has_exhausted(&self) -> bool {
        self.buckets.iter().any(QuotaBucketSnapshot::is_exhausted)
    }

    /// Returns `true` ONLY when every distinct model group in `buckets` is exhausted
    /// (i.e. hit 0% on an active window or has no available >0% windows left).
    /// When at least one model group (e.g. `Gemini Models` at 95%) still has quota,
    /// this returns `false` even if another group (`Claude and GPT models`) is at 0%.
    pub fn all_models_exhausted(&self) -> bool {
        if self.buckets.is_empty() {
            return false;
        }
        let mut groups: HashMap<String, (bool, bool)> = HashMap::new();
        for b in &self.buckets {
            let key = b.group_name.trim().to_ascii_lowercase();
            let entry = groups.entry(key).or_insert((false, false));
            if !b.disabled {
                match b.remaining_percent {
                    Some(0) => entry.1 = true,
                    Some(_) => entry.0 = true,
                    None => {}
                }
            }
        }
        if groups.is_empty() {
            return false;
        }
        groups
            .values()
            .all(|&(has_avail, has_zero)| has_zero || !has_avail)
    }

    /// Best remaining percentage across model groups that still have quota available
    /// (each group's effective remaining is the minimum of its active windows, so a group
    /// with 0% weekly is 0%, while Gemini 95% weekly / 100% 5h is 95%).
    pub fn best_available_remaining_percent(&self) -> Option<u8> {
        let mut group_mins: HashMap<String, Option<u8>> = HashMap::new();
        for b in &self.buckets {
            let key = b.group_name.trim().to_ascii_lowercase();
            let entry = group_mins.entry(key).or_insert(None);
            if !b.disabled
                && let Some(rem) = b.remaining_percent
            {
                *entry = Some(entry.map_or(rem, |cur| cur.min(rem)));
            }
        }
        group_mins.into_values().flatten().max()
    }

    /// Returns the effective remaining percentage for a specific model ID by matching its family
    /// against `buckets` group names (e.g. `gemini-*` -> `"Gemini Models"`, `claude-*`/`gpt-*` -> `"Claude and GPT models"`).
    pub fn remaining_percent_for_model(&self, model_id: &str) -> Option<u8> {
        if self.buckets.is_empty() {
            return None;
        }
        let lower_id = model_id.to_ascii_lowercase();
        let wanted = if lower_id.contains("claude") || lower_id.contains("gpt") || lower_id.starts_with("o3") || lower_id.starts_with("o4") {
            "claude"
        } else if lower_id.contains("gemini") || lower_id.contains("orchestrator") {
            "gemini"
        } else {
            ""
        };

        let matching: Vec<&QuotaBucketSnapshot> = if wanted.is_empty() {
            self.buckets.iter().collect()
        } else {
            let filtered: Vec<&QuotaBucketSnapshot> = self
                .buckets
                .iter()
                .filter(|b| {
                    let g = b.group_name.to_ascii_lowercase();
                    if wanted == "claude" {
                        g.contains("claude") || g.contains("gpt") || g.contains("3p")
                    } else {
                        g.contains("gemini")
                    }
                })
                .collect();
            if filtered.is_empty() {
                self.buckets.iter().collect()
            } else {
                filtered
            }
        };

        matching
            .into_iter()
            .filter(|b| !b.disabled)
            .filter_map(|b| b.remaining_percent)
            .min()
    }
}

/// Selectable AI model entry surfaced in the Chat composer's model dropdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentModelOption {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Builds a sanitized isolated directory path for a new CLI account under `%APPDATA%\Tylos\agent_accounts`.
pub fn allocate_isolated_account_dir(provider: AgentAccountProvider, account_id: &str) -> PathBuf {
    let safe_id: String = account_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    agent_accounts_dir()
        .join(provider.key())
        .join(if safe_id.is_empty() {
            "account".to_string()
        } else {
            safe_id
        })
}

/// Computes process environment variables needed to run an agent CLI under the currently
/// active account for `provider` from `settings`.
pub fn resolve_account_env_for_provider(
    settings: &TylosSettings,
    provider: AgentAccountProvider,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    let Some(account) = settings.active_account_for(provider) else {
        return env;
    };
    apply_account_config_to_env(account, &mut env);
    env
}

/// Populates `env` with isolation directory / decrypted API key / custom overrides for `account`.
pub fn apply_account_config_to_env(
    account: &AgentAccountConfig,
    env: &mut HashMap<String, String>,
) {
    if account.auth_kind == AgentAccountAuthKind::IsolatedCliHome
        && let Some(dir_var) = account.provider.config_dir_env_var()
    {
        let dir = account
            .config_dir
            .clone()
            .unwrap_or_else(|| allocate_isolated_account_dir(account.provider, &account.id));
        let _ = fs::create_dir_all(&dir);
        env.insert(dir_var.to_string(), dir.to_string_lossy().into_owned());
    }

    let mut explicit_api_key = false;
    if let Some(ref secret) = account.api_key_secret
        && let Ok(plain) = unprotect_secret_string(secret)
    {
        let trimmed = plain.trim();
        if !trimmed.is_empty() {
            explicit_api_key = true;
            env.insert(
                account.provider.api_key_env_var().to_string(),
                trimmed.to_string(),
            );
        }
    }

    // When using an isolated OAuth CLI home without an explicit API key, remove any inherited
    // host provider API key so the CLI authenticates with the selected OAuth account instead of
    // silently billing the host environment's API key.
    if account.auth_kind == AgentAccountAuthKind::IsolatedCliHome && !explicit_api_key {
        env.insert(
            account.provider.api_key_env_var().to_string(),
            crate::driver::ENV_REMOVE_SENTINEL.to_string(),
        );
        if account.provider == AgentAccountProvider::Gemini {
            env.insert(
                "GOOGLE_API_KEY".to_string(),
                crate::driver::ENV_REMOVE_SENTINEL.to_string(),
            );
        }
    }

    for (k, v) in &account.env_overrides {
        if !k.trim().is_empty() {
            env.insert(k.clone(), v.clone());
        }
    }
}

fn provider_cli_command(provider: AgentAccountProvider) -> &'static str {
    match provider {
        AgentAccountProvider::Antigravity => "agy",
        AgentAccountProvider::Codex => "codex",
        AgentAccountProvider::Claude => "claude",
        AgentAccountProvider::Gemini => "gemini",
    }
}

fn apply_env_map(cmd: &mut Command, extra_env: &HashMap<String, String>) {
    for (k, v) in extra_env {
        if v == crate::driver::ENV_REMOVE_SENTINEL {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }
}

fn run_cli_capture(
    raw_cmd: &str,
    args: &[&str],
    extra_env: &HashMap<String, String>,
    timeout: Duration,
) -> Result<(i32, String, String)> {
    let arg_strings: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let (program, resolved_args) = match resolve_command_for_spawn(raw_cmd, &arg_strings) {
        Some(r) => (r.program, r.args),
        None => bail!("command '{raw_cmd}' not found in PATH"),
    };

    let mut cmd = Command::new(&program);
    cmd.args(&resolved_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_env_map(&mut cmd, extra_env);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch '{program}'"))?;

    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            let mut stdout = String::new();
            let mut stderr = String::new();
            if let Some(mut out) = child.stdout.take() {
                let _ = std::io::Read::read_to_string(&mut out, &mut stdout);
            }
            if let Some(mut err) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut err, &mut stderr);
            }
            return Ok((status.code().unwrap_or(-1), stdout, stderr));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out waiting for '{raw_cmd}'");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Parses an RFC3339 / ISO8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`) into UNIX seconds.
pub fn parse_iso8601_utc_to_unix(iso: &str) -> Option<u64> {
    let trimmed = iso.trim().strip_suffix('Z').unwrap_or(iso.trim());
    let (date_part, time_part) = trimmed.split_once('T')?;
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: u32 = d_it.next()?.parse().ok()?;
    let day: u32 = d_it.next()?.parse().ok()?;
    let time_no_frac = time_part.split('.').next().unwrap_or(time_part);
    let mut t_it = time_no_frac.split(':');
    let hour: u64 = t_it.next()?.parse().ok()?;
    let min: u64 = t_it.next()?.parse().ok()?;
    let sec: u64 = t_it.next().unwrap_or("0").parse().ok()?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    // Howard Hinnant's civil-from-days inverse algorithm (proleptic Gregorian -> UNIX days).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3600 + min * 60 + sec)
}

/// Formats a future UNIX timestamp as a concise human countdown (`"4h 6m"`, `"6d 8h"`, `"23m"`).
pub fn format_reset_countdown(reset_unix: u64, now_unix: u64) -> String {
    if reset_unix <= now_unix {
        return "soon".to_string();
    }
    let rem = reset_unix - now_unix;
    let days = rem / 86_400;
    let hours = (rem % 86_400) / 3600;
    let mins = (rem % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{}m", mins.max(1))
    }
}

/// Parses `agy login --status` output (e.g. `"Signed in as user@gmail.com (Google OAuth)."`).
pub fn parse_agy_login_status(exit_code: i32, stdout: &str, stderr: &str) -> (bool, Option<String>, Option<String>) {
    let combined = format!("{stdout}\n{stderr}");
    for line in combined.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Signed in as ") {
            let rest = rest.trim_end_matches('.');
            if let Some((ident, plan_part)) = rest.split_once('(') {
                let identity = ident.trim().to_string();
                let plan = plan_part.trim_end_matches(')').trim().to_string();
                return (
                    true,
                    (!identity.is_empty()).then_some(identity),
                    (!plan.is_empty()).then_some(plan),
                );
            }
            let identity = rest.trim().to_string();
            return (true, (!identity.is_empty()).then_some(identity), None);
        }
    }
    (exit_code == 0, None, None)
}

/// Parses `agy usage --json` output into structured [`QuotaBucketSnapshot`] entries.
pub fn parse_agy_usage_json(raw_json: &str, now_unix: u64) -> Result<Vec<QuotaBucketSnapshot>> {
    // `agy` may occasionally print log lines before the JSON line; pick the JSON object line.
    let json_slice = raw_json
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('{') && l.ends_with('}'))
        .unwrap_or(raw_json.trim());
    let val: Value =
        serde_json::from_str(json_slice).context("failed to parse `agy usage --json` payload")?;

    let groups = val
        .pointer("/command/data/groups")
        .or_else(|| val.get("groups"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for group in groups {
        let group_name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Models")
            .to_string();
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for b in buckets {
            let id = b
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("bucket")
                .to_string();
            let window_raw = b
                .get("window")
                .or_else(|| b.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("quota");
            let window_label = match window_raw.to_ascii_lowercase().as_str() {
                "5h" | "five_hour" => "5h".to_string(),
                "weekly" | "7d" => "Weekly".to_string(),
                other => other.to_string(),
            };
            let disabled = b.get("disabled").and_then(Value::as_bool).unwrap_or(false);
            let remaining_percent = if disabled {
                None
            } else {
                b.get("remaining_fraction")
                    .and_then(Value::as_f64)
                    .map(|f| (f.clamp(0.0, 1.0) * 100.0).round() as u8)
            };
            let used_percent = remaining_percent.map(|r| 100u8.saturating_sub(r));
            let reset_label = b
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(parse_iso8601_utc_to_unix)
                .map(|ts| format_reset_countdown(ts, now_unix));
            let description = b
                .get("description")
                .and_then(Value::as_str)
                .map(String::from);

            out.push(QuotaBucketSnapshot {
                id,
                group_name: group_name.clone(),
                window_label,
                remaining_percent,
                used_percent,
                reset_label,
                disabled,
                description,
            });
        }
    }
    Ok(out)
}

/// Scans a Codex `sessions/` directory (pure local disk read) for the newest `rate_limits`
/// JSON snapshot and cumulative token usage across recent session files.
pub fn scan_codex_sessions_dir(
    codex_home: &Path,
    now_unix: u64,
) -> (Vec<QuotaBucketSnapshot>, TokenMetricsSnapshot, Option<String>) {
    let sessions_dir = codex_home.join("sessions");
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_jsonl_files(&sessions_dir, 4, &mut files);
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(25);

    let mut latest_buckets: Vec<QuotaBucketSnapshot> = Vec::new();
    let mut plan_label: Option<String> = None;
    let mut metrics = TokenMetricsSnapshot {
        source_label: "Codex local logs".to_string(),
        ..Default::default()
    };

    for (_, path) in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        let mut session_in = 0u64;
        let mut session_out = 0u64;
        let mut session_cached = 0u64;
        let mut session_total = 0u64;

        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("token_count") && !line.contains("rate_limits") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let payload = v.get("payload").unwrap_or(&v);

            if let Some(usage) = payload.pointer("/info/total_token_usage") {
                session_in = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(session_in);
                session_cached = usage
                    .get("cached_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(session_cached);
                session_out = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(session_out);
                session_total = usage
                    .get("total_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(session_in.saturating_add(session_out));
            }

            if latest_buckets.is_empty()
                && let Some(rl) = payload.get("rate_limits").filter(|r| r.is_object())
            {
                if let Some(plan) = rl.get("plan_type").and_then(Value::as_str) {
                    plan_label = Some(plan.to_string());
                }
                for (key, default_window) in [("primary", "5h"), ("secondary", "7d")] {
                    if let Some(win) = rl.get(key).filter(|w| w.is_object()) {
                        let used = win
                            .get("used_percent")
                            .and_then(Value::as_f64)
                            .map(|f| f.clamp(0.0, 100.0).round() as u8);
                        let remaining = used.map(|u| 100u8.saturating_sub(u));
                        let reset_label = win
                            .get("resets_at")
                            .and_then(Value::as_u64)
                            .map(|ts| format_reset_countdown(ts, now_unix));
                        let window_mins = win.get("window_minutes").and_then(Value::as_u64);
                        let window_label = match window_mins {
                            Some(m) if m >= 1440 => format!("{}d", m / 1440),
                            Some(m) if m >= 60 => format!("{}h", m / 60),
                            _ => default_window.to_string(),
                        };
                        if remaining.is_some() {
                            latest_buckets.push(QuotaBucketSnapshot {
                                id: format!("codex-{key}"),
                                group_name: "Codex".to_string(),
                                window_label,
                                remaining_percent: remaining,
                                used_percent: used,
                                reset_label,
                                disabled: false,
                                description: None,
                            });
                        }
                    }
                }
            }
        }

        metrics.input_tokens = metrics.input_tokens.saturating_add(session_in);
        metrics.output_tokens = metrics.output_tokens.saturating_add(session_out);
        metrics.cached_tokens = metrics.cached_tokens.saturating_add(session_cached);
        metrics.total_tokens = metrics.total_tokens.saturating_add(session_total);
    }

    (latest_buckets, metrics, plan_label)
}

/// Scans Claude Code's local `<CLAUDE_CONFIG_DIR>/projects/**/*.jsonl` logs (last 7 days)
/// to summarize real token consumption without hitting any network rate-limit endpoint.
pub fn scan_claude_sessions_dir(claude_home: &Path, now_unix: u64) -> TokenMetricsSnapshot {
    let projects_dir = claude_home.join("projects");
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_jsonl_files(&projects_dir, 4, &mut files);
    let cutoff = now_unix.saturating_sub(7 * 86_400);
    files.retain(|(mtime, _)| {
        mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() >= cutoff)
            .unwrap_or(false)
    });
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(30);

    let mut metrics = TokenMetricsSnapshot {
        source_label: "Claude 7d local logs".to_string(),
        ..Default::default()
    };

    for (_, path) in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("\"usage\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let usage = v
                .pointer("/message/usage")
                .or_else(|| v.get("usage"))
                .filter(|u| u.is_object());
            if let Some(u) = usage {
                let inp = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let out = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cache_r = u
                    .get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_c = u
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                metrics.input_tokens = metrics.input_tokens.saturating_add(inp);
                metrics.output_tokens = metrics.output_tokens.saturating_add(out);
                metrics.cached_tokens = metrics
                    .cached_tokens
                    .saturating_add(cache_r.saturating_add(cache_c));
                metrics.total_tokens = metrics
                    .total_tokens
                    .saturating_add(inp.saturating_add(out));
            }
        }
    }
    metrics
}

fn collect_jsonl_files(dir: &Path, max_depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    if max_depth == 0 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, max_depth - 1, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            out.push((mtime, path));
        }
    }
}

fn default_home_for_provider(provider: AgentAccountProvider) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    match provider {
        AgentAccountProvider::Codex => Some(home.join(".codex")),
        AgentAccountProvider::Claude => Some(home.join(".claude")),
        AgentAccountProvider::Gemini | AgentAccountProvider::Antigravity => Some(home.join(".gemini")),
    }
}

fn merge_tylos_tracked(metrics: &mut TokenMetricsSnapshot, tracked: Option<&TokenUsageSummary>) {
    let Some(t) = tracked else {
        return;
    };
    if metrics.total_tokens == 0 && t.total_tokens() > 0 {
        metrics.input_tokens = t.input_tokens;
        metrics.output_tokens = t.output_tokens;
        metrics.cached_tokens = t.cache_read_tokens;
        metrics.total_tokens = t.total_tokens();
        metrics.estimated_cost_micros_usd = t.estimated_cost_micros_usd;
        metrics.source_label = "Tylos tracked".to_string();
    } else if t.estimated_cost_micros_usd > 0 {
        metrics.estimated_cost_micros_usd = metrics
            .estimated_cost_micros_usd
            .max(t.estimated_cost_micros_usd);
    }
}

fn probe_single_account(
    provider: AgentAccountProvider,
    account: Option<&AgentAccountConfig>,
    is_active: bool,
    tracked: Option<&TokenUsageSummary>,
) -> AccountQuotaSnapshot {
    let now = unix_now_secs();
    let cli = provider_cli_command(provider);
    let cli_installed = resolve_command_for_spawn(cli, &[]).is_some();

    let (account_id, account_label, auth_kind) = match account {
        Some(a) => (a.id.clone(), a.label.clone(), a.auth_kind),
        None => (
            "default".to_string(),
            "Default Account".to_string(),
            AgentAccountAuthKind::SystemDefault,
        ),
    };

    let mut extra_env = HashMap::new();
    if let Some(a) = account {
        apply_account_config_to_env(a, &mut extra_env);
    }

    let mut snap = AccountQuotaSnapshot {
        provider,
        account_id,
        account_label,
        is_active,
        auth_kind,
        cli_installed,
        signed_in: false,
        identity: None,
        plan_label: None,
        buckets: Vec::new(),
        token_metrics: TokenMetricsSnapshot {
            source_label: "Tylos tracked".to_string(),
            ..Default::default()
        },
        diagnostic: None,
        updated_at_unix: now,
    };

    // Dedicated API Key accounts don't query OAuth quota endpoints.
    if auth_kind == AgentAccountAuthKind::ApiKey {
        let has_key = extra_env
            .get(provider.api_key_env_var())
            .is_some_and(|v| !v.trim().is_empty());
        snap.signed_in = has_key;
        snap.plan_label = Some(format!("API Key ({})", provider.api_key_env_var()));
        snap.identity = Some(if has_key {
            "Key configured (DPAPI)".to_string()
        } else {
            "Missing API key".to_string()
        });
        merge_tylos_tracked(&mut snap.token_metrics, tracked);
        return snap;
    }

    match provider {
        AgentAccountProvider::Antigravity => {
            if !cli_installed {
                snap.diagnostic = Some("`agy` CLI not installed".to_string());
                merge_tylos_tracked(&mut snap.token_metrics, tracked);
                return snap;
            }
            if let Ok((code, out, err)) =
                run_cli_capture("agy", &["login", "--status"], &extra_env, Duration::from_secs(8))
            {
                let (signed, ident, plan) = parse_agy_login_status(code, &out, &err);
                snap.signed_in = signed;
                snap.identity = ident;
                snap.plan_label = plan.or_else(|| signed.then(|| "Google OAuth".to_string()));
            }
            match run_cli_capture("agy", &["usage", "--json"], &extra_env, Duration::from_secs(12))
            {
                Ok((code, out, _err)) if code == 0 => match parse_agy_usage_json(&out, now) {
                    Ok(buckets) => {
                        snap.buckets = buckets;
                        if !snap.buckets.is_empty() {
                            snap.signed_in = true;
                        }
                    }
                    Err(e) => {
                        snap.diagnostic = Some(format!("Usage parse failed: {e}"));
                    }
                },
                Ok((_, out, err)) => {
                    let msg = if !err.trim().is_empty() {
                        err.lines().next().unwrap_or("").trim().to_string()
                    } else {
                        out.lines().next().unwrap_or("").trim().to_string()
                    };
                    if !msg.is_empty() {
                        snap.diagnostic = Some(msg);
                    }
                }
                Err(e) => {
                    snap.diagnostic = Some(e.to_string());
                }
            }
            merge_tylos_tracked(&mut snap.token_metrics, tracked);
        }
        AgentAccountProvider::Codex => {
            let codex_home = account
                .and_then(|a| a.config_dir.clone())
                .or_else(|| default_home_for_provider(AgentAccountProvider::Codex));
            if let Some(ref home) = codex_home {
                let (buckets, metrics, plan) = scan_codex_sessions_dir(home, now);
                snap.buckets = buckets;
                snap.token_metrics = metrics;
                snap.plan_label = plan;
                if home.join("auth.json").is_file() {
                    snap.signed_in = true;
                }
            }
            if !cli_installed {
                snap.diagnostic = Some("`codex` CLI not installed".to_string());
                merge_tylos_tracked(&mut snap.token_metrics, tracked);
                return snap;
            }
            if let Ok((code, out, err)) = run_cli_capture(
                "codex",
                &["login", "status"],
                &extra_env,
                Duration::from_secs(8),
            ) {
                let combined = format!("{out}\n{err}");
                let first_line = combined
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
                    .to_string();
                if code == 0 {
                    snap.signed_in = true;
                    if !first_line.is_empty() {
                        snap.identity = Some(first_line);
                    }
                } else if !first_line.is_empty() {
                    snap.diagnostic = Some(first_line);
                }
            }
            merge_tylos_tracked(&mut snap.token_metrics, tracked);
        }
        AgentAccountProvider::Claude => {
            let claude_home = account
                .and_then(|a| a.config_dir.clone())
                .or_else(|| default_home_for_provider(AgentAccountProvider::Claude));
            if let Some(ref home) = claude_home {
                snap.token_metrics = scan_claude_sessions_dir(home, now);
                if home.join(".credentials.json").is_file() || home.join("credentials.json").is_file()
                {
                    snap.signed_in = true;
                }
            }
            if !cli_installed {
                snap.diagnostic = Some("`claude` CLI not installed".to_string());
                merge_tylos_tracked(&mut snap.token_metrics, tracked);
                return snap;
            }
            if let Ok((code, out, err)) = run_cli_capture(
                "claude",
                &["auth", "status"],
                &extra_env,
                Duration::from_secs(8),
            ) {
                let combined = format!("{out}\n{err}");
                if let Some(line) = combined.lines().map(str::trim).find(|l| !l.is_empty()) {
                    if code == 0 {
                        snap.signed_in = true;
                        snap.identity = Some(line.chars().take(80).collect());
                    } else {
                        snap.diagnostic = Some(line.chars().take(120).collect());
                    }
                }
            }
            merge_tylos_tracked(&mut snap.token_metrics, tracked);
        }
        AgentAccountProvider::Gemini => {
            let gemini_home = account
                .and_then(|a| a.config_dir.clone())
                .or_else(|| default_home_for_provider(AgentAccountProvider::Gemini));
            if let Some(ref home) = gemini_home {
                let has_oauth = home.join("oauth_creds.json").is_file()
                    || home.join("google_accounts.json").is_file();
                if has_oauth {
                    snap.signed_in = true;
                    snap.plan_label = Some("Google OAuth".to_string());
                    if let Some(email) = read_gemini_active_account_email(home) {
                        snap.identity = Some(email);
                    }
                }
            }
            if !cli_installed {
                snap.diagnostic = Some("`gemini` CLI not installed".to_string());
            }
            merge_tylos_tracked(&mut snap.token_metrics, tracked);
        }
    }

    snap
}

/// Parses tab-separated output of `agy models` (`<model_id>\t<Display Name>`) into structured options.
pub fn parse_agy_models_output(stdout: &str) -> Vec<AgentModelOption> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Fetching ") {
            continue;
        }
        let (id, name) = if let Some((left, right)) = trimmed.split_once('\t') {
            (left.trim(), right.trim())
        } else {
            let mut parts = trimmed.split_whitespace();
            let Some(first) = parts.next() else {
                continue;
            };
            let rest: String = parts.collect::<Vec<_>>().join(" ");
            if rest.is_empty() {
                (first, first)
            } else {
                // Only accept single-token model IDs (no spaces) followed by display name.
                if !first
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
                {
                    continue;
                }
                if !seen.insert(first.to_string()) {
                    continue;
                }
                let group = infer_model_group(first);
                out.push(AgentModelOption {
                    id: first.to_string(),
                    name: rest,
                    group,
                });
                continue;
            }
        };
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
            || !seen.insert(id.to_string())
        {
            continue;
        }
        out.push(AgentModelOption {
            id: id.to_string(),
            name: if name.is_empty() {
                id.to_string()
            } else {
                name.to_string()
            },
            group: infer_model_group(id),
        });
    }
    out
}

fn infer_model_group(model_id: &str) -> Option<String> {
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("claude") {
        Some("Claude".to_string())
    } else if lower.contains("gpt") || lower.starts_with("o3") || lower.starts_with("o4") {
        Some("GPT / OpenAI".to_string())
    } else if lower.contains("orchestrator") {
        Some("Gemini".to_string())
    } else if lower.contains("gemini") {
        Some("Gemini".to_string())
    } else {
        None
    }
}

/// Curated fallback models for each built-in provider when CLI dynamic listing isn't available.
pub fn builtin_models_for_provider(provider: AgentAccountProvider) -> Vec<AgentModelOption> {
    let mk = |id: &str, name: &str, group: &str| AgentModelOption {
        id: id.to_string(),
        name: name.to_string(),
        group: Some(group.to_string()),
    };
    match provider {
        AgentAccountProvider::Antigravity => vec![
            mk("gemini-4-neon-high", "Gemini 4 Neon (High)", "Gemini"),
            mk("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)", "Gemini"),
            mk("gemini-4-neon-medium", "Gemini 4 Neon (Medium)", "Gemini"),
            mk("gemini-4-carbon-high", "Gemini 4 Carbon (High)", "Gemini"),
            mk("gemini-4-hydrogen-high", "Gemini 4 Hydrogen (High)", "Gemini"),
            mk("claude-opus-5-5-high", "Claude Opus 5.5 (High)", "Claude"),
            mk("claude-sonnet-5-5-high", "Claude Sonnet 5.5 (High)", "Claude"),
        ],
        AgentAccountProvider::Codex => vec![
            mk("gpt-5.4", "GPT-5.4", "OpenAI"),
            mk("gpt-5.3-codex", "GPT-5.3 Codex", "OpenAI"),
            mk("gpt-5.2-codex", "GPT-5.2 Codex", "OpenAI"),
            mk("gpt-5-codex", "GPT-5 Codex", "OpenAI"),
            mk("o4-mini", "o4-mini", "OpenAI"),
            mk("o3", "o3", "OpenAI"),
        ],
        AgentAccountProvider::Claude => vec![
            mk("claude-sonnet-4-6", "Claude Sonnet 4.6", "Claude"),
            mk("claude-opus-4-6", "Claude Opus 4.6", "Claude"),
            mk("claude-haiku-4-5", "Claude Haiku 4.5", "Claude"),
        ],
        AgentAccountProvider::Gemini => vec![
            mk("gemini-2.5-pro", "Gemini 2.5 Pro", "Gemini"),
            mk("gemini-2.5-flash", "Gemini 2.5 Flash", "Gemini"),
            mk("gemini-3-pro-preview", "Gemini 3 Pro Preview", "Gemini"),
        ],
    }
}

/// Probes available models for all built-in agent providers (running live `agy models`
/// for Antigravity and using curated / config-backed lists for Codex, Claude, Gemini).
pub fn probe_all_provider_models(
    settings: &TylosSettings,
) -> HashMap<String, Vec<AgentModelOption>> {
    let mut out = HashMap::new();
    for &provider in AgentAccountProvider::all() {
        let mut models = if provider == AgentAccountProvider::Antigravity
            && resolve_command_for_spawn("agy", &[]).is_some()
        {
            let extra_env = resolve_account_env_for_provider(settings, provider);
            match run_cli_capture("agy", &["models"], &extra_env, Duration::from_secs(10)) {
                Ok((0, stdout, _)) => {
                    let parsed = parse_agy_models_output(&stdout);
                    if parsed.is_empty() {
                        builtin_models_for_provider(provider)
                    } else {
                        parsed
                    }
                }
                _ => builtin_models_for_provider(provider),
            }
        } else {
            builtin_models_for_provider(provider)
        };

        // Ensure any currently saved model override remains visible in the picker.
        if let Some(saved) = settings.selected_agent_models.get(provider.key())
            && !saved.trim().is_empty()
            && !models.iter().any(|m| m.id == *saved)
        {
            models.insert(
                0,
                AgentModelOption {
                    id: saved.clone(),
                    name: saved.clone(),
                    group: infer_model_group(saved),
                },
            );
        }
        out.insert(provider.key().to_string(), models);
    }

    // Native / configured Coding API providers
    let native_models: Vec<AgentModelOption> = settings
        .agent_providers
        .iter()
        .filter(|p| !p.model.trim().is_empty())
        .map(|p| AgentModelOption {
            id: p.model.clone(),
            name: format!("{} ({})", p.model, p.name),
            group: Some(format!("{:?}", p.kind)),
        })
        .collect();
    if !native_models.is_empty() {
        out.insert("tylos-native".to_string(), native_models);
    }

    out
}

/// Probes live quota & authentication status for all configured agent accounts (plus the
/// system default account of each provider) in parallel off the UI thread.
pub fn probe_all_account_quotas(
    settings: &TylosSettings,
    tracked_by_provider: &HashMap<AgentAccountProvider, TokenUsageSummary>,
) -> Vec<AccountQuotaSnapshot> {
    let mut jobs: Vec<(AgentAccountProvider, Option<AgentAccountConfig>, bool)> = Vec::new();
    for &provider in AgentAccountProvider::all() {
        let active_id = settings
            .active_agent_accounts
            .get(provider.key())
            .map(String::as_str);
        let default_is_active = active_id.is_none() || active_id == Some("default") || active_id == Some("");
        jobs.push((provider, None, default_is_active));

        for acc in settings
            .agent_accounts
            .iter()
            .filter(|a| a.provider == provider)
        {
            let is_active = active_id == Some(acc.id.as_str());
            jobs.push((provider, Some(acc.clone()), is_active));
        }
    }

    let mut handles = Vec::with_capacity(jobs.len());
    for (provider, acc_opt, is_active) in jobs {
        let tracked = tracked_by_provider.get(&provider).cloned();
        handles.push(std::thread::spawn(move || {
            probe_single_account(provider, acc_opt.as_ref(), is_active, tracked.as_ref())
        }));
    }

    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(snap) = h.join() {
            out.push(snap);
        }
    }
    out
}

/// Result of a completed interactive OAuth sign-in run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountLoginOutcome {
    pub provider: AgentAccountProvider,
    pub signed_in: bool,
    pub identity: Option<String>,
    pub plan_label: Option<String>,
    pub message: String,
}

/// Reads the non-sensitive `active` email string from Gemini CLI's `google_accounts.json`, if present.
pub fn read_gemini_active_account_email(gemini_home: &Path) -> Option<String> {
    let raw = fs::read_to_string(gemini_home.join("google_accounts.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let active = val.get("active").and_then(Value::as_str)?.trim();
    (!active.is_empty()).then(|| active.to_string())
}

/// Builds a human-friendly label for a newly signed-in account when the user left the nickname blank.
pub fn suggest_account_label(
    provider: AgentAccountProvider,
    custom_label: &str,
    detected_identity: Option<&str>,
    existing_custom_count: usize,
) -> String {
    let custom = custom_label.trim();
    if !custom.is_empty() {
        return custom.to_string();
    }
    if let Some(ident) = detected_identity.map(str::trim).filter(|s| !s.is_empty()) {
        // Use email addresses or concise account names directly; skip generic status sentences.
        let lower = ident.to_ascii_lowercase();
        let is_generic = lower.starts_with("logged in")
            || lower.starts_with("signed in")
            || lower.contains("not logged in");
        if !is_generic && ident.len() <= 48 {
            return ident.to_string();
        }
    }
    format!("{} #{}", provider.display_name(), existing_custom_count + 2)
}

/// Safely removes an isolated account directory ONLY if it resides strictly inside
/// `%APPDATA%\Tylos\agent_accounts\`. Never touches directories outside Tylos's managed root.
pub fn remove_isolated_account_dir_if_managed(dir: &Path) {
    let root = agent_accounts_dir();
    let Ok(canon_root) = fs::canonicalize(&root) else {
        return;
    };
    let Ok(canon_dir) = fs::canonicalize(dir) else {
        return;
    };
    if canon_dir != canon_root && canon_dir.starts_with(&canon_root) {
        let _ = fs::remove_dir_all(&canon_dir);
    }
}

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let pid = child.id().to_string();
        let mut tk = Command::new("taskkill");
        tk.args(["/F", "/T", "/PID", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = tk.status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn build_resolved_command(
    cli: &str,
    args: &[&str],
    extra_env: &HashMap<String, String>,
) -> Result<Command> {
    let arg_strings: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let resolved = resolve_command_for_spawn(cli, &arg_strings).ok_or_else(|| {
        anyhow::anyhow!(
            "'{cli}' CLI was not found in PATH. Install it first or use 'Add via API Key'."
        )
    })?;
    let mut cmd = Command::new(&resolved.program);
    cmd.args(&resolved.args);
    apply_env_map(&mut cmd, extra_env);
    Ok(cmd)
}

fn run_child_cancellable(
    mut cmd: Command,
    cancel: &AtomicBool,
    timeout: Duration,
    label: &str,
) -> Result<(i32, String, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start {label}"))?;

    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = std::io::Read::read_to_string(&mut out, &mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = std::io::Read::read_to_string(&mut err, &mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let exit_code = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_process_tree(&mut child);
            bail!("Sign-in cancelled.");
        }
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        if Instant::now() >= deadline {
            kill_process_tree(&mut child);
            bail!("Timed out waiting for browser sign-in to complete.");
        }
        std::thread::sleep(Duration::from_millis(120));
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok((exit_code, stdout, stderr))
}

fn run_interactive_console_cancellable(
    cli: &str,
    args: &[&str],
    extra_env: &HashMap<String, String>,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<i32> {
    let mut cmd = build_resolved_command(cli, args, extra_env)?;
    #[cfg(windows)]
    {
        // `CREATE_NEW_CONSOLE` opens a dedicated interactive console window that closes
        // automatically when the CLI exits, while letting Tylos wait on its exit code
        // directly (works cleanly for `.exe`, `.cmd`, `.bat`, and `.ps1` resolved commands).
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch interactive sign-in for '{cli}'"))?;

    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Relaxed) {
            kill_process_tree(&mut child);
            bail!("Sign-in cancelled.");
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(-1));
        }
        if Instant::now() >= deadline {
            kill_process_tree(&mut child);
            bail!("Timed out waiting for interactive sign-in to complete.");
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn first_meaningful_line(stdout: &str, stderr: &str) -> String {
    stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(180)
        .collect()
}

/// Runs the official OAuth browser sign-in flow for `provider` (in an isolated CLI config
/// directory when `account` is `IsolatedCliHome`), waits until sign-in completes or is
/// cancelled, then probes the new signed-in identity immediately.
pub fn run_account_oauth_login_and_wait(
    provider: AgentAccountProvider,
    account: Option<&AgentAccountConfig>,
    cancel: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<AccountLoginOutcome> {
    let cli = provider_cli_command(provider);
    if resolve_command_for_spawn(cli, &[]).is_none() {
        bail!(
            "'{cli}' CLI was not found in PATH. Install it first or use 'Add via API Key'."
        );
    }

    let mut extra_env = HashMap::new();
    if let Some(a) = account {
        apply_account_config_to_env(a, &mut extra_env);
    }

    match provider {
        AgentAccountProvider::Antigravity => {
            // Clear existing system OAuth session cleanly before opening Google sign-in.
            let _ = run_cli_capture("agy", &["logout"], &extra_env, Duration::from_secs(10));
            if cancel.load(Ordering::Relaxed) {
                bail!("Sign-in cancelled.");
            }

            #[allow(unused_mut)]
            let mut login_cmd = build_resolved_command("agy", &["login"], &extra_env)?;
            #[cfg(windows)]
            login_cmd.creation_flags(CREATE_NO_WINDOW);

            let (code, stdout, stderr) =
                run_child_cancellable(login_cmd, &cancel, timeout, "Antigravity OAuth login")?;

            // Verify resulting signed-in email via official `agy login --status`.
            let (signed_in, identity, plan_label) = run_cli_capture(
                "agy",
                &["login", "--status"],
                &extra_env,
                Duration::from_secs(10),
            )
            .map(|(sc, so, se)| parse_agy_login_status(sc, &so, &se))
            .unwrap_or((code == 0, None, None));

            if !signed_in {
                let detail = first_meaningful_line(&stdout, &stderr);
                if detail.is_empty() {
                    bail!("Antigravity sign-in did not complete (exit code {code}).");
                }
                bail!("Antigravity sign-in failed: {detail}");
            }

            let who = identity.as_deref().unwrap_or("Google account");
            Ok(AccountLoginOutcome {
                provider,
                signed_in: true,
                identity: identity.clone(),
                plan_label: plan_label.or_else(|| Some("Google OAuth".to_string())),
                message: format!("Signed into Antigravity as {who}."),
            })
        }
        AgentAccountProvider::Codex => {
            #[allow(unused_mut)]
            let mut login_cmd = build_resolved_command("codex", &["login"], &extra_env)?;
            #[cfg(windows)]
            login_cmd.creation_flags(CREATE_NO_WINDOW);

            let (code, stdout, stderr) =
                run_child_cancellable(login_cmd, &cancel, timeout, "Codex OAuth login")?;

            let codex_home = account
                .and_then(|a| a.config_dir.clone())
                .or_else(|| default_home_for_provider(AgentAccountProvider::Codex));
            let auth_file_exists = codex_home
                .as_ref()
                .is_some_and(|h| h.join("auth.json").is_file());

            let status_probe = run_cli_capture(
                "codex",
                &["login", "status"],
                &extra_env,
                Duration::from_secs(10),
            );
            let (status_ok, status_line) = match status_probe {
                Ok((sc, so, se)) => (sc == 0, first_meaningful_line(&so, &se)),
                Err(_) => (false, String::new()),
            };

            let signed_in = status_ok || (code == 0 && auth_file_exists);
            if !signed_in {
                let detail = first_meaningful_line(&stdout, &stderr);
                if detail.is_empty() {
                    bail!("Codex sign-in did not complete (exit code {code}).");
                }
                bail!("Codex sign-in failed: {detail}");
            }

            let identity = (!status_line.is_empty()).then_some(status_line);
            Ok(AccountLoginOutcome {
                provider,
                signed_in: true,
                identity,
                plan_label: Some("ChatGPT / OpenAI OAuth".to_string()),
                message: "Signed into Codex successfully.".to_string(),
            })
        }
        AgentAccountProvider::Claude => {
            // Newer Claude Code CLIs support `claude auth login` directly; fall back to
            // an auto-closing interactive console if that subcommand isn't present.
            let supports_auth_login = run_cli_capture(
                "claude",
                &["auth", "--help"],
                &extra_env,
                Duration::from_secs(5),
            )
            .is_ok_and(|(c, _, _)| c == 0);

            if supports_auth_login {
                #[allow(unused_mut)]
                let mut login_cmd =
                    build_resolved_command("claude", &["auth", "login"], &extra_env)?;
                #[cfg(windows)]
                login_cmd.creation_flags(CREATE_NO_WINDOW);
                let _ = run_child_cancellable(
                    login_cmd,
                    &cancel,
                    timeout,
                    "Claude Code OAuth login",
                )?;
            } else {
                let _ = run_interactive_console_cancellable(
                    "claude",
                    &[],
                    &extra_env,
                    &cancel,
                    timeout,
                )?;
            }

            let claude_home = account
                .and_then(|a| a.config_dir.clone())
                .or_else(|| default_home_for_provider(AgentAccountProvider::Claude));
            let cred_exists = claude_home.as_ref().is_some_and(|h| {
                h.join(".credentials.json").is_file() || h.join("credentials.json").is_file()
            });
            let (status_ok, status_line) = run_cli_capture(
                "claude",
                &["auth", "status"],
                &extra_env,
                Duration::from_secs(10),
            )
            .map(|(sc, so, se)| (sc == 0, first_meaningful_line(&so, &se)))
            .unwrap_or((false, String::new()));

            if !status_ok && !cred_exists {
                bail!("Claude Code sign-in was not completed.");
            }
            Ok(AccountLoginOutcome {
                provider,
                signed_in: true,
                identity: (!status_line.is_empty()).then_some(status_line),
                plan_label: Some("Anthropic OAuth".to_string()),
                message: "Signed into Claude Code successfully.".to_string(),
            })
        }
        AgentAccountProvider::Gemini => {
            // Gemini CLI performs Google OAuth inside its interactive startup flow;
            // open a clean auto-closing console with GEMINI_CLI_HOME isolated.
            let _ = run_interactive_console_cancellable(
                "gemini",
                &[],
                &extra_env,
                &cancel,
                timeout,
            )?;

            let gemini_home = account
                .and_then(|a| a.config_dir.clone())
                .or_else(|| default_home_for_provider(AgentAccountProvider::Gemini));
            let has_oauth = gemini_home.as_ref().is_some_and(|h| {
                h.join("oauth_creds.json").is_file() || h.join("google_accounts.json").is_file()
            });
            if !has_oauth {
                bail!(
                    "Gemini CLI sign-in was not detected. Complete 'Login with Google' in the Gemini window then type /quit."
                );
            }
            let identity = gemini_home
                .as_deref()
                .and_then(read_gemini_active_account_email);
            Ok(AccountLoginOutcome {
                provider,
                signed_in: true,
                identity,
                plan_label: Some("Google OAuth".to_string()),
                message: "Signed into Gemini CLI successfully.".to_string(),
            })
        }
    }
}

/// Launches an interactive terminal window so the user can complete browser OAuth sign-in
/// (or switch Google account on Antigravity) for the selected provider/account.
pub fn launch_interactive_account_login(
    provider: AgentAccountProvider,
    account: Option<&AgentAccountConfig>,
) -> Result<()> {
    let cli = provider_cli_command(provider);
    let resolved = resolve_command_for_spawn(cli, &[])
        .ok_or_else(|| anyhow::anyhow!("'{cli}' CLI is not installed or not found in PATH"))?;
    let mut extra_env = HashMap::new();
    if let Some(a) = account {
        apply_account_config_to_env(a, &mut extra_env);
    }

    #[cfg(windows)]
    {
        let login_cmd = match provider {
            AgentAccountProvider::Antigravity => {
                format!("\"{}\" logout & \"{}\" login", resolved.program, resolved.program)
            }
            AgentAccountProvider::Codex => format!("\"{}\" login", resolved.program),
            AgentAccountProvider::Claude => format!("\"{}\" login", resolved.program),
            AgentAccountProvider::Gemini => format!("\"{}\"", resolved.program),
        };
        let title = format!("Tylos - {} Sign In", provider.display_name());
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "start", &title, "cmd.exe", "/K", &login_cmd]);
        apply_env_map(&mut cmd, &extra_env);
        cmd.spawn()
            .with_context(|| format!("failed to open sign-in terminal for {}", provider.display_name()))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new(&resolved.program);
        match provider {
            AgentAccountProvider::Antigravity | AgentAccountProvider::Codex | AgentAccountProvider::Claude => {
                cmd.arg("login");
            }
            AgentAccountProvider::Gemini => {}
        }
        apply_env_map(&mut cmd, &extra_env);
        cmd.spawn()
            .with_context(|| format!("failed to launch sign-in for {}", provider.display_name()))?;
        Ok(())
    }
}

/// Picks the next healthy, non-paused account for `provider` when the active account hits a
/// rate limit or quota exhaustion (`Some(Some(acct))` = switch to custom account,
/// `Some(None)` = switch back to system default account, `None` = no failover candidate).
pub fn pick_next_failover_account<'a>(
    settings: &'a TylosSettings,
    quotas: &[AccountQuotaSnapshot],
    provider: AgentAccountProvider,
) -> Option<Option<&'a AgentAccountConfig>> {
    let active_id = settings
        .active_agent_accounts
        .get(provider.key())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");

    let is_paused = |id: &str| settings.paused_account_ids.iter().any(|p| p == id);
    let is_exhausted = |id: &str| {
        quotas
            .iter()
            .find(|q| q.provider == provider && q.account_id == id)
            .is_some_and(|q| q.all_models_exhausted() || (!q.signed_in && q.cli_installed))
    };

    // 1. Prefer another configured custom account that isn't active, paused, or exhausted.
    for acct in settings
        .agent_accounts
        .iter()
        .filter(|a| a.provider == provider)
    {
        if acct.id == active_id || is_paused(&acct.id) || is_exhausted(&acct.id) {
            continue;
        }
        return Some(Some(acct));
    }

    // 2. Fall back to the system default account if currently on a custom account and default is healthy.
    if active_id != "default" && !is_paused("default") && !is_exhausted("default") {
        return Some(None);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_usage_json_and_login_status() {
        let raw_json = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9203,"reset_time":"2026-12-19T22:54:35Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9267,"reset_time":"2026-12-13T18:09:44Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0,"reset_time":"2026-12-17T07:35:10Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","disabled":true,"remaining_fraction":1}]}]}}}"#;
        let now = parse_iso8601_utc_to_unix("2026-12-13T14:03:00Z").unwrap();
        let buckets = parse_agy_usage_json(raw_json, now).unwrap();
        assert_eq!(buckets.len(), 4);
        assert_eq!(buckets[0].group_name, "Gemini Models");
        assert_eq!(buckets[0].window_label, "Weekly");
        assert_eq!(buckets[0].remaining_percent, Some(92));
        assert_eq!(buckets[0].used_percent, Some(8));
        assert_eq!(buckets[0].reset_label.as_deref(), Some("6d 8h"));

        assert_eq!(buckets[1].window_label, "5h");
        assert_eq!(buckets[1].remaining_percent, Some(93));
        assert_eq!(buckets[1].reset_label.as_deref(), Some("4h 6m"));

        assert_eq!(buckets[2].remaining_percent, Some(0));
        assert!(buckets[2].is_exhausted());
        assert!(buckets[2].is_warning());

        assert!(buckets[3].disabled);
        assert_eq!(buckets[3].remaining_percent, None);
        assert!(!buckets[3].is_warning());

        let (signed, ident, plan) = parse_agy_login_status(
            0,
            "Signed in as dev@example.com (Google OAuth).\n",
            "",
        );
        assert!(signed);
        assert_eq!(ident.as_deref(), Some("dev@example.com"));
        assert_eq!(plan.as_deref(), Some("Google OAuth"));
    }

    #[test]
    fn parses_codex_session_jsonl_rate_limits_and_tokens() {
        let base = std::env::temp_dir().join(format!(
            "tylos_codex_quota_test_{}",
            std::process::id()
        ));
        let sess_dir = base.join("sessions").join("2026").join("12").join("13");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sess_dir).unwrap();
        let now = 1_800_000_000u64;
        let line = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 12000,
                        "cached_input_tokens": 4000,
                        "output_tokens": 3500,
                        "total_tokens": 15500
                    }
                },
                "rate_limits": {
                    "plan_type": "plus",
                    "primary": { "used_percent": 35.0, "window_minutes": 300, "resets_at": now + 7200 },
                    "secondary": { "used_percent": 82.0, "window_minutes": 10080, "resets_at": now + 172800 }
                }
            }
        });
        fs::write(sess_dir.join("rollout-test.jsonl"), format!("{line}\n")).unwrap();

        let (buckets, metrics, plan) = scan_codex_sessions_dir(&base, now);
        assert_eq!(plan.as_deref(), Some("plus"));
        assert_eq!(metrics.total_tokens, 15_500);
        assert_eq!(metrics.cached_tokens, 4_000);
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].window_label, "5h");
        assert_eq!(buckets[0].remaining_percent, Some(65));
        assert_eq!(buckets[1].window_label, "7d");
        assert_eq!(buckets[1].remaining_percent, Some(18));
        assert!(buckets[1].is_warning());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn account_env_injection_sets_codex_home_and_api_key() {
        let dir = std::env::temp_dir().join(format!(
            "tylos_acc_env_{}",
            std::process::id()
        ));
        let mut settings = TylosSettings::default();
        settings.agent_accounts.push(AgentAccountConfig {
            id: "codex-work".to_string(),
            provider: AgentAccountProvider::Codex,
            label: "Codex Work".to_string(),
            auth_kind: AgentAccountAuthKind::IsolatedCliHome,
            config_dir: Some(dir.clone()),
            api_key_secret: None,
            env_overrides: HashMap::new(),
        });
        settings.set_active_account(AgentAccountProvider::Codex, Some("codex-work".to_string()));

        let env = resolve_account_env_for_provider(&settings, AgentAccountProvider::Codex);
        assert_eq!(
            env.get("CODEX_HOME").map(String::as_str),
            Some(dir.to_string_lossy().as_ref())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggests_clean_labels_and_reads_gemini_account_email() {
        assert_eq!(
            suggest_account_label(
                AgentAccountProvider::Codex,
                "  Work Plus  ",
                Some("dev@company.com"),
                0
            ),
            "Work Plus"
        );
        assert_eq!(
            suggest_account_label(
                AgentAccountProvider::Gemini,
                "",
                Some("dev@company.com"),
                0
            ),
            "dev@company.com"
        );
        assert_eq!(
            suggest_account_label(
                AgentAccountProvider::Codex,
                "",
                Some("Logged in using ChatGPT"),
                1
            ),
            "Codex #3"
        );

        let dir = std::env::temp_dir().join(format!(
            "tylos_gemini_acc_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("google_accounts.json"),
            r#"{"active":"alice@gmail.com","old":["bob@gmail.com"]}"#,
        )
        .unwrap();
        assert_eq!(
            read_gemini_active_account_email(&dir).as_deref(),
            Some("alice@gmail.com")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_models_exhausted_only_true_when_every_group_depleted_and_parses_agy_models() {
        let mut snap = AccountQuotaSnapshot {
            provider: AgentAccountProvider::Antigravity,
            account_id: "default".to_string(),
            account_label: "Default".to_string(),
            is_active: true,
            auth_kind: AgentAccountAuthKind::SystemDefault,
            cli_installed: true,
            signed_in: true,
            identity: Some("user@gmail.com".to_string()),
            plan_label: Some("Google OAuth".to_string()),
            buckets: vec![
                QuotaBucketSnapshot {
                    id: "gemini-weekly".into(),
                    group_name: "Gemini Models".into(),
                    window_label: "Weekly".into(),
                    remaining_percent: Some(95),
                    used_percent: Some(5),
                    reset_label: Some("6d 1h".into()),
                    disabled: false,
                    description: None,
                },
                QuotaBucketSnapshot {
                    id: "gemini-5h".into(),
                    group_name: "Gemini Models".into(),
                    window_label: "5h".into(),
                    remaining_percent: Some(100),
                    used_percent: Some(0),
                    reset_label: Some("5h 0m".into()),
                    disabled: false,
                    description: None,
                },
                QuotaBucketSnapshot {
                    id: "3p-weekly".into(),
                    group_name: "Claude and GPT models".into(),
                    window_label: "Weekly".into(),
                    remaining_percent: Some(0),
                    used_percent: Some(100),
                    reset_label: Some("3d 10h".into()),
                    disabled: false,
                    description: None,
                },
                QuotaBucketSnapshot {
                    id: "3p-5h".into(),
                    group_name: "Claude and GPT models".into(),
                    window_label: "5h".into(),
                    remaining_percent: None,
                    used_percent: None,
                    reset_label: None,
                    disabled: true,
                    description: None,
                },
            ],
            token_metrics: TokenMetricsSnapshot::default(),
            diagnostic: None,
            updated_at_unix: 0,
        };

        // Gemini still has 95% -> NOT all models exhausted!
        assert!(snap.has_exhausted());
        assert!(!snap.all_models_exhausted());
        assert_eq!(snap.best_available_remaining_percent(), Some(95));
        assert_eq!(snap.remaining_percent_for_model("gemini-4-neon-high"), Some(95));
        assert_eq!(snap.remaining_percent_for_model("claude-opus-5-5-high"), Some(0));

        // Now deplete Gemini too -> ALL model groups exhausted!
        snap.buckets[0].remaining_percent = Some(0);
        assert!(snap.all_models_exhausted());
        assert_eq!(snap.best_available_remaining_percent(), Some(0));

        // Parse live `agy models` output format.
        let raw = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let models = parse_agy_models_output(raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-4-neon-high");
        assert_eq!(models[0].name, "Gemini 4 Neon (High)");
        assert_eq!(models[0].group.as_deref(), Some("Gemini"));
        assert_eq!(models[1].id, "claude-opus-5-5-high");
        assert_eq!(models[1].group.as_deref(), Some("Claude"));
    }
}
