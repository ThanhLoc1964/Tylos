//! Universal external AI chat history discovery, lazy transcript loading,
//! cross-agent context formatting, and ChatGPT/Claude export file import.
//!
//! Supported local sources (read-only, non-blocking, safe under active WAL writers):
//! - **Antigravity**: `~/.gemini/antigravity/conversation_summaries.db` + `brain/<id>/.system_generated/logs/transcript.jsonl` + Brain `.md` artifacts
//! - **Codex / ChatGPT Desktop & CLI**: `~/.codex/state_5.sqlite` + `session_index.jsonl` + `sessions/**/rollout-*.jsonl`
//! - **Cursor**: `%APPDATA%/Cursor/User/globalStorage/state.vscdb` (`composerData:*` + `bubbleId:*`)
//! - **Claude Code**: `~/.claude/projects/*/*.jsonl` + sibling `memory/MEMORY.md`
//! - **OpenCode**: `~/.local/share/opencode/opencode.db` (`session`, `message`, `part`)
//! - **Gemini CLI**: `~/.gemini/tmp/*/chats/session-*.json` + `logs.json`
//! - **Exported Files**: ChatGPT Web `conversations.json`, Claude Web `conversations.json`, generic `.jsonl` / `.md`

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tylos_workspace::{
    ImportedProjectContextEntry, PersistedMessage, PersistedMessageRole, PersistedToolCall,
    PlanStep, PlanStepStatus, TaskArtifactKind, strip_jsonc_comments_and_trailing_commas,
};

const MAX_IMPORTED_ARTIFACTS: usize = 16;
const MAX_IMPORTED_ARTIFACT_CHARS: usize = 256_000;
const MAX_IMPORTED_THINKING_CHARS: usize = 12_000;
const MAX_IMPORTED_TOOL_ARGS_CHARS: usize = 2_000;
const MAX_IMPORTED_CONTEXT_SUMMARY_CHARS: usize = 16_000;

/// External application or agent CLI where a historical conversation originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExternalHistorySource {
    Antigravity,
    Codex,
    Cursor,
    ClaudeCode,
    OpenCode,
    GeminiCli,
    ChatGptExport,
}

impl ExternalHistorySource {
    pub const ALL_LOCAL: &'static [Self] = &[
        Self::Antigravity,
        Self::Codex,
        Self::Cursor,
        Self::ClaudeCode,
        Self::OpenCode,
        Self::GeminiCli,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::ClaudeCode => "claude",
            Self::OpenCode => "opencode",
            Self::GeminiCli => "gemini",
            Self::ChatGptExport => "chatgpt-export",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Codex => "Codex / ChatGPT",
            Self::Cursor => "Cursor",
            Self::ClaudeCode => "Claude Code",
            Self::OpenCode => "OpenCode",
            Self::GeminiCli => "Gemini CLI",
            Self::ChatGptExport => "ChatGPT Export",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Antigravity => "AGY",
            Self::Codex => "GPT",
            Self::Cursor => "CUR",
            Self::ClaudeCode => "CLD",
            Self::OpenCode => "OC",
            Self::GeminiCli => "GEM",
            Self::ChatGptExport => "EXP",
        }
    }

    /// Preferred built-in Tylos agent profile IDs that can natively resume this source's session ID.
    pub fn native_profile_ids(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &["agy-acp", "agy-pty"],
            Self::Codex => &["codex-acp", "codex-pty"],
            Self::ClaudeCode => &["claude-acp", "claude-pty"],
            Self::OpenCode => &["opencode-acp", "opencode-pty"],
            Self::GeminiCli => &["gemini-acp"],
            Self::Cursor | Self::ChatGptExport => &[],
        }
    }

    /// Returns true if `profile_id` belongs to the same native agent family as this history source.
    pub fn matches_profile_id(self, profile_id: &str) -> bool {
        self.native_profile_ids().contains(&profile_id)
    }
}

/// On-disk location descriptor used to lazy-load full message turns on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalSessionLocator {
    Antigravity {
        brain_dir: PathBuf,
        conversation_id: String,
    },
    CodexRollout {
        path: PathBuf,
    },
    ClaudeJsonl {
        path: PathBuf,
    },
    ClaudeProjectMemory {
        files: Vec<PathBuf>,
    },
    CursorGlobalDb {
        db_path: PathBuf,
        composer_id: String,
    },
    OpenCodeDb {
        db_path: PathBuf,
        session_id: String,
    },
    GeminiSession {
        path: PathBuf,
    },
    ChatGptExportFile {
        path: PathBuf,
        conversation_index: usize,
    },
    MarkdownFile {
        path: PathBuf,
    },
}

/// Lightweight metadata entry for one discovered external conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalChatSessionSummary {
    /// Globally unique ID (`"{source_id}:{native_session_id}"`).
    pub id: String,
    /// Native session/conversation ID in the source app (used for native resume when supported).
    pub native_session_id: String,
    pub source: ExternalHistorySource,
    pub title: String,
    pub preview: String,
    pub workspace_paths: Vec<PathBuf>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    pub updated_at_unix: u64,
    pub message_count_hint: usize,
    /// Companion context artifacts (e.g. Antigravity Brain `.md` plans/walkthroughs, Claude `MEMORY.md`).
    pub artifact_paths: Vec<PathBuf>,
    pub locator: ExternalSessionLocator,
}

impl ExternalChatSessionSummary {
    /// Returns true if any workspace path recorded on this session matches (equals, is inside,
    /// or contains) any of the active workspace root folders.
    pub fn matches_workspace_roots(&self, active_roots: &[PathBuf]) -> bool {
        if active_roots.is_empty() || self.workspace_paths.is_empty() {
            return false;
        }
        let norm_roots: Vec<String> = active_roots
            .iter()
            .map(|p| normalize_path_key(p))
            .filter(|s| !s.is_empty())
            .collect();
        for sp in &self.workspace_paths {
            let sk = normalize_path_key(sp);
            if sk.is_empty() {
                continue;
            }
            for rk in &norm_roots {
                if paths_overlap(&sk, rk) {
                    return true;
                }
            }
        }
        false
    }

    /// Friendly display label for the primary workspace folder associated with this session.
    pub fn workspace_display_label(&self) -> Option<String> {
        let first = self.workspace_paths.first()?;
        let base = first
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| first.to_string_lossy().into_owned());
        if self.workspace_paths.len() > 1 {
            Some(format!("{base} +{}", self.workspace_paths.len() - 1))
        } else {
            Some(base)
        }
    }

    /// Returns true if any workspace path recorded on this session overlaps `project_key`
    /// (a normalized path key produced by [`group_sessions_by_project`]).
    pub fn matches_project_key(&self, project_key: &str) -> bool {
        if project_key.is_empty() || self.workspace_paths.is_empty() {
            return false;
        }
        self.workspace_paths.iter().any(|sp| {
            let sk = normalize_path_key(sp);
            !sk.is_empty() && paths_overlap(&sk, project_key)
        })
    }
}

/// Aggregated project group across all discovered external AI sources (Antigravity, Cursor,
/// Codex, Claude Code, OpenCode, Gemini CLI) for project-level filtering and batch import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalProjectGroup {
    pub key: String,
    pub label: String,
    pub path: PathBuf,
    pub session_count: usize,
    pub sources: Vec<ExternalHistorySource>,
    pub latest_updated_unix: u64,
    pub matches_active_workspace: bool,
}

/// Groups discovered external sessions by their workspace/project path across all sources,
/// sorting projects matching `active_roots` first, then by most recent activity.
pub fn group_sessions_by_project(
    sessions: &[ExternalChatSessionSummary],
    active_roots: &[PathBuf],
) -> Vec<ExternalProjectGroup> {
    let norm_roots: Vec<String> = active_roots
        .iter()
        .map(|p| normalize_path_key(p))
        .filter(|s| !s.is_empty())
        .collect();

    let mut groups: HashMap<String, ExternalProjectGroup> = HashMap::new();
    for s in sessions {
        let mut seen_for_session: HashSet<String> = HashSet::new();
        for wp in &s.workspace_paths {
            let key = normalize_path_key(wp);
            if key.is_empty() || !seen_for_session.insert(key.clone()) {
                continue;
            }
            let label = wp
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| wp.to_string_lossy().into_owned());
            let matches_ws = norm_roots.iter().any(|rk| paths_overlap(&key, rk));
            let entry = groups.entry(key.clone()).or_insert_with(|| ExternalProjectGroup {
                key,
                label,
                path: wp.clone(),
                session_count: 0,
                sources: Vec::new(),
                latest_updated_unix: 0,
                matches_active_workspace: matches_ws,
            });
            entry.session_count += 1;
            if !entry.sources.contains(&s.source) {
                entry.sources.push(s.source);
            }
            if s.updated_at_unix > entry.latest_updated_unix {
                entry.latest_updated_unix = s.updated_at_unix;
            }
            entry.matches_active_workspace |= matches_ws;
        }
    }

    let mut list: Vec<ExternalProjectGroup> = groups.into_values().collect();
    list.sort_by(|a, b| {
        b.matches_active_workspace
            .cmp(&a.matches_active_workspace)
            .then_with(|| b.latest_updated_unix.cmp(&a.latest_updated_unix))
            .then_with(|| b.session_count.cmp(&a.session_count))
    });
    list
}

/// Full companion artifact (plan, walkthrough, task list, report, or project memory)
/// discovered alongside an external AI conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalChatArtifact {
    pub name: String,
    pub title: String,
    pub kind: TaskArtifactKind,
    pub content: String,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub request_feedback: bool,
    #[serde(default)]
    pub updated_at_unix: u64,
}

/// Full lazy-loaded conversation transcript + optional companion artifacts & plan checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalChatTranscript {
    pub summary: ExternalChatSessionSummary,
    pub messages: Vec<PersistedMessage>,
    /// Full companion artifacts (plans, walkthroughs, task docs, memory files).
    pub artifacts: Vec<ExternalChatArtifact>,
    /// Structured plan / checklist steps extracted from tool calls or task/plan artifacts.
    #[serde(default)]
    pub plan_steps: Vec<PlanStep>,
}

/// Formatted single conversation ready to be attached as a composer context chip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedConversationContext {
    pub id: String,
    pub source: ExternalHistorySource,
    pub title: String,
    pub message_count: usize,
    pub artifact_count: usize,
    pub formatted_body: String,
}

/// Discovers external conversation metadata across all supported local AI apps/CLIs.
/// Safe to invoke from a background blocking thread; per-source errors are silently skipped.
pub fn discover_all_external_sessions() -> Vec<ExternalChatSessionSummary> {
    discover_all_external_sessions_with_options(false)
}

/// Discovers external conversations across all local sources plus optional Windows WSL distros.
pub fn discover_all_external_sessions_with_options(
    include_wsl: bool,
) -> Vec<ExternalChatSessionSummary> {
    let mut all = Vec::new();
    let Some(home) = dirs::home_dir() else {
        return all;
    };

    all.extend(scan_antigravity_sessions(&home, 600));
    all.extend(scan_codex_sessions(&home, 500));
    all.extend(scan_claude_code_sessions(&home, 300));
    all.extend(scan_opencode_sessions(&home, 250));
    all.extend(scan_gemini_cli_sessions(&home, 150));

    if let Some(config_dir) = dirs::config_dir() {
        all.extend(scan_cursor_sessions(&config_dir, 500));
    }

    if include_wsl {
        all.extend(scan_wsl_external_sessions(80));
    }

    // Deduplicate by composite ID keeping the freshest record.
    all.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
    let mut seen = HashSet::new();
    all.retain(|s| seen.insert(s.id.clone()));
    all
}

/// Discovers Codex, Claude Code, and OpenCode sessions residing inside Windows WSL2 distributions
/// (`\\wsl.localhost\<distro>\home\<user>`), tagging titles & workspace hints with `[WSL:<distro>]`.
pub fn scan_wsl_external_sessions(limit_per_distro: usize) -> Vec<ExternalChatSessionSummary> {
    #[cfg(not(windows))]
    {
        let _ = limit_per_distro;
        Vec::new()
    }
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        for distro in crate::runtime_ops::discover_wsl_distros().into_iter().take(4) {
            let home_root = PathBuf::from(format!(r"\\wsl.localhost\{distro}\home"));
            let Ok(users) = fs::read_dir(&home_root) else {
                continue;
            };
            for user_entry in users.flatten().take(3) {
                let wsl_home = user_entry.path();
                if !wsl_home.is_dir() {
                    continue;
                }
                let mut found = Vec::new();
                found.extend(scan_codex_sessions(&wsl_home, limit_per_distro));
                found.extend(scan_claude_code_sessions(&wsl_home, limit_per_distro));
                found.extend(scan_opencode_sessions(&wsl_home, limit_per_distro));
                for mut s in found {
                    s.id = format!("wsl-{distro}:{}", s.id);
                    if !s.title.starts_with("[WSL:") {
                        s.title = format!("[WSL:{distro}] {}", s.title);
                    }
                    out.push(s);
                }
            }
        }
        out
    }
}

/// Lazy-loads full conversation turns, structured plan steps, and untruncated companion artifacts
/// for any discovered external session.
pub fn load_external_transcript(
    summary: &ExternalChatSessionSummary,
) -> Result<ExternalChatTranscript> {
    let (mut messages, mut plan_steps, extra_artifact_paths) = match &summary.locator {
        ExternalSessionLocator::Antigravity { brain_dir, .. } => {
            let (msgs, steps) = load_antigravity_transcript_data(brain_dir)?;
            (msgs, steps, collect_antigravity_brain_artifacts(brain_dir))
        }
        ExternalSessionLocator::CodexRollout { path } => {
            let (msgs, steps) = load_codex_rollout_data(path)?;
            (msgs, steps, Vec::new())
        }
        ExternalSessionLocator::ClaudeJsonl { path } => load_claude_jsonl_data(path)?,
        ExternalSessionLocator::ClaudeProjectMemory { files } => {
            (load_claude_memory_files_messages(files)?, Vec::new(), files.clone())
        }
        ExternalSessionLocator::CursorGlobalDb {
            db_path,
            composer_id,
        } => load_cursor_composer_data(db_path, composer_id)?,
        ExternalSessionLocator::OpenCodeDb {
            db_path,
            session_id,
        } => {
            let (msgs, steps) = load_opencode_session_data(db_path, session_id)?;
            (msgs, steps, Vec::new())
        }
        ExternalSessionLocator::GeminiSession { path } => {
            (load_gemini_session_messages(path)?, Vec::new(), Vec::new())
        }
        ExternalSessionLocator::ChatGptExportFile {
            path,
            conversation_index,
        } => {
            let mut list = parse_export_file_transcripts(path)?;
            if *conversation_index < list.len() {
                return Ok(list.swap_remove(*conversation_index));
            }
            bail!("Exported conversation index out of bounds");
        }
        ExternalSessionLocator::MarkdownFile { path } => {
            (load_markdown_file_messages(path)?, Vec::new(), Vec::new())
        }
    };

    // Fallback: if no full transcript messages were found on disk, preserve the preview so
    // the user still gets meaningful context.
    if messages.is_empty() && !summary.preview.trim().is_empty() {
        messages.push(PersistedMessage {
            id: format!("ext-fallback-{}", summary.native_session_id),
            role: PersistedMessageRole::User,
            content: summary.preview.clone(),
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: summary.updated_at_unix,
        });
    }

    // Merge summary artifact paths + any newly discovered on-disk artifact paths without duplicates.
    let mut merged_art_paths: Vec<PathBuf> = Vec::new();
    let mut seen_art_keys: HashSet<String> = HashSet::new();
    for p in summary
        .artifact_paths
        .iter()
        .chain(extra_artifact_paths.iter())
    {
        let key = normalize_path_key(p);
        if !key.is_empty() && seen_art_keys.insert(key) {
            merged_art_paths.push(p.clone());
        }
    }
    sort_artifact_paths_by_priority(&mut merged_art_paths);

    let mut artifacts = Vec::new();
    for art_path in merged_art_paths.iter().take(MAX_IMPORTED_ARTIFACTS) {
        if let Some(art) = load_external_artifact_from_path(art_path) {
            artifacts.push(art);
        }
    }

    // Fallback: if the transcript had no explicit plan tool calls (`update_steps`/`update_plan`/
    // `TodoWrite`), extract structured checklist steps from `task.md` or plan artifacts.
    if plan_steps.is_empty() {
        for art in &artifacts {
            let lower = art.name.to_ascii_lowercase();
            if lower.contains("task") || art.kind == TaskArtifactKind::Plan {
                let parsed = parse_markdown_checklist_steps(&art.content);
                if !parsed.is_empty() {
                    plan_steps = parsed;
                    break;
                }
            }
        }
    }

    let mut updated_summary = summary.clone();
    updated_summary.artifact_paths = merged_art_paths;
    if !messages.is_empty() {
        updated_summary.message_count_hint = messages.len();
    }

    Ok(ExternalChatTranscript {
        summary: updated_summary,
        messages,
        artifacts,
        plan_steps,
    })
}

/// Directly reloads an external conversation from disk by its persisted `external_import_id`
/// (e.g. `"antigravity:<uuid>"`, `"codex:<id>"`, `"cursor:<composer_id>"`, `"opencode:<id>"`),
/// using O(1) direct lookups where possible so re-syncing or upgrading imported tasks is instant.
pub fn reload_external_transcript_by_import_id(
    external_import_id: &str,
) -> Result<ExternalChatTranscript> {
    let Some((src_id, native_id)) = external_import_id.split_once(':') else {
        bail!("invalid external_import_id '{external_import_id}'");
    };
    let home = dirs::home_dir().context("could not resolve user home directory")?;

    match src_id {
        "antigravity" => {
            let agy_root = home.join(".gemini").join("antigravity");
            let brain_dir = agy_root.join("brain").join(native_id);
            if !brain_dir.is_dir() {
                bail!("Antigravity conversation directory not found: {}", brain_dir.display());
            }
            let artifacts = collect_antigravity_brain_artifacts(&brain_dir);
            let mut title = String::new();
            let mut preview = String::new();
            let mut workspace_paths = Vec::new();
            let mut updated_at_unix = file_mtime_unix(&brain_dir);

            let db_path = agy_root.join("conversation_summaries.db");
            if let Ok(conn) = open_sqlite_readonly(&db_path)
                && let Ok((t, p, last_mod, ws_uris)) = conn.query_row(
                    "SELECT title, preview, last_modified_time, workspace_uris \
                     FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
                    [native_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0).unwrap_or_default(),
                            row.get::<_, String>(1).unwrap_or_default(),
                            row.get::<_, String>(2).unwrap_or_default(),
                            row.get::<_, String>(3).unwrap_or_default(),
                        ))
                    },
                )
            {
                if !t.trim().is_empty() {
                    title = t.trim().to_string();
                }
                if !p.trim().is_empty() {
                    preview = truncate_chars(p.trim(), 160);
                }
                workspace_paths = expand_workspace_paths(parse_uri_json_array(&ws_uris));
                if let Some(ts) = parse_iso_timestamp_to_unix(&last_mod) {
                    updated_at_unix = ts;
                }
            }
            if let Some(tfile) = resolve_antigravity_transcript_path(&brain_dir) {
                updated_at_unix = updated_at_unix.max(file_mtime_unix(&tfile));
                if title.is_empty()
                    && let Some(first) = peek_first_antigravity_user_prompt(&tfile)
                {
                    title = truncate_chars(&first, 72);
                    if preview.is_empty() {
                        preview = truncate_chars(&first, 160);
                    }
                }
            }
            if title.is_empty() {
                title = format!("Antigravity {}", &native_id[..native_id.len().min(8)]);
            }

            let summary = ExternalChatSessionSummary {
                id: external_import_id.to_string(),
                native_session_id: native_id.to_string(),
                source: ExternalHistorySource::Antigravity,
                title,
                preview,
                workspace_paths,
                git_branch: None,
                model: None,
                updated_at_unix,
                message_count_hint: 2,
                artifact_paths: artifacts,
                locator: ExternalSessionLocator::Antigravity {
                    brain_dir,
                    conversation_id: native_id.to_string(),
                },
            };
            load_external_transcript(&summary)
        }
        "codex" => {
            let state_db = home.join(".codex").join("state_5.sqlite");
            if let Ok(conn) = open_sqlite_readonly(&state_db)
                && let Ok((title, cwd, updated_at, rollout_path, git_branch, provider)) = conn
                    .query_row(
                        "SELECT title, cwd, updated_at, rollout_path, git_branch, model_provider \
                         FROM threads WHERE id = ?1 LIMIT 1",
                        [native_id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0).unwrap_or_default(),
                                row.get::<_, String>(1).unwrap_or_default(),
                                row.get::<_, i64>(2).unwrap_or(0),
                                row.get::<_, String>(3).unwrap_or_default(),
                                row.get::<_, Option<String>>(4).ok().flatten(),
                                row.get::<_, String>(5).unwrap_or_default(),
                            ))
                        },
                    )
            {
                let rpath = PathBuf::from(&rollout_path);
                if rpath.is_file() {
                    let clean_title = if title.trim().is_empty() {
                        format!("Codex {}", &native_id[..native_id.len().min(8)])
                    } else {
                        truncate_chars(title.trim(), 90)
                    };
                    let summary = ExternalChatSessionSummary {
                        id: external_import_id.to_string(),
                        native_session_id: native_id.to_string(),
                        source: ExternalHistorySource::Codex,
                        title: clean_title.clone(),
                        preview: truncate_chars(&clean_title, 160),
                        workspace_paths: if cwd.trim().is_empty() {
                            Vec::new()
                        } else {
                            vec![PathBuf::from(cwd.trim())]
                        },
                        git_branch: git_branch.filter(|b| !b.trim().is_empty()),
                        model: (!provider.trim().is_empty()).then_some(provider),
                        updated_at_unix: normalize_unix_secs(updated_at.max(0) as u64),
                        message_count_hint: 4,
                        artifact_paths: Vec::new(),
                        locator: ExternalSessionLocator::CodexRollout { path: rpath },
                    };
                    return load_external_transcript(&summary);
                }
            }
            let sessions = scan_codex_sessions(&home, 500);
            let sum = sessions
                .into_iter()
                .find(|s| s.id == external_import_id)
                .context("Codex session not found on disk")?;
            load_external_transcript(&sum)
        }
        "cursor" => {
            let config_dir = dirs::config_dir().context("could not resolve config directory")?;
            let db_path = config_dir
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb");
            let conn = open_sqlite_readonly(&db_path)?;
            let key = format!("composerData:{native_id}");
            let raw: String = conn.query_row(
                "SELECT value FROM cursorDiskKV WHERE key = ?1",
                [&key],
                |r| r.get(0),
            )?;
            let v: Value = serde_json::from_str(&raw)?;
            let name = v
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Cursor Chat {}", &native_id[..native_id.len().min(8)]));
            let subtitle = v
                .get("subtitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let updated_ms = v
                .get("lastUpdatedAt")
                .or_else(|| v.get("createdAt"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let summary = ExternalChatSessionSummary {
                id: external_import_id.to_string(),
                native_session_id: native_id.to_string(),
                source: ExternalHistorySource::Cursor,
                title: truncate_chars(&name, 90),
                preview: truncate_chars(subtitle, 160),
                workspace_paths: extract_cursor_workspace_hints(&v),
                git_branch: None,
                model: v
                    .pointer("/modelConfig/modelName")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                updated_at_unix: normalize_unix_secs(updated_ms),
                message_count_hint: 4,
                artifact_paths: Vec::new(),
                locator: ExternalSessionLocator::CursorGlobalDb {
                    db_path,
                    composer_id: native_id.to_string(),
                },
            };
            load_external_transcript(&summary)
        }
        "opencode" => {
            let db_path = home
                .join(".local")
                .join("share")
                .join("opencode")
                .join("opencode.db");
            let conn = open_sqlite_readonly(&db_path)?;
            let (title, directory, model, time_updated): (String, String, Option<String>, i64) =
                conn.query_row(
                    "SELECT title, directory, model, time_updated FROM session WHERE id = ?1 LIMIT 1",
                    [native_id],
                    |row| {
                        Ok((
                            row.get(0).unwrap_or_default(),
                            row.get(1).unwrap_or_default(),
                            row.get(2).ok().flatten(),
                            row.get(3).unwrap_or(0),
                        ))
                    },
                )?;
            let clean_title = if title.trim().is_empty() {
                format!("OpenCode {}", &native_id[..native_id.len().min(10)])
            } else {
                title.trim().to_string()
            };
            let summary = ExternalChatSessionSummary {
                id: external_import_id.to_string(),
                native_session_id: native_id.to_string(),
                source: ExternalHistorySource::OpenCode,
                title: truncate_chars(&clean_title, 90),
                preview: truncate_chars(&clean_title, 160),
                workspace_paths: if directory.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![PathBuf::from(directory.trim())]
                },
                git_branch: None,
                model,
                updated_at_unix: normalize_unix_secs(time_updated.max(0) as u64),
                message_count_hint: 4,
                artifact_paths: Vec::new(),
                locator: ExternalSessionLocator::OpenCodeDb {
                    db_path,
                    session_id: native_id.to_string(),
                },
            };
            load_external_transcript(&summary)
        }
        "claude" => {
            let sessions = scan_claude_code_sessions(&home, 400);
            let sum = sessions
                .into_iter()
                .find(|s| s.id == external_import_id)
                .context("Claude Code session not found on disk")?;
            load_external_transcript(&sum)
        }
        "gemini" => {
            let sessions = scan_gemini_cli_sessions(&home, 200);
            let sum = sessions
                .into_iter()
                .find(|s| s.id == external_import_id)
                .context("Gemini CLI session not found on disk")?;
            load_external_transcript(&sum)
        }
        _ => bail!("Direct re-sync not supported for source '{src_id}'"),
    }
}

/// Imports an arbitrary exported chat file (ChatGPT Web `conversations.json`, Claude Web export,
/// Codex/Claude `.jsonl`, or Markdown `.md` / `.txt` notes) into lightweight summaries ready
/// to preview, attach, or continue.
pub fn parse_export_file_summaries(path: &Path) -> Result<Vec<ExternalChatSessionSummary>> {
    let transcripts = parse_export_file_transcripts(path)?;
    Ok(transcripts.into_iter().map(|t| t.summary).collect())
}

/// Parses an exported chat file into full transcripts.
pub fn parse_export_file_transcripts(path: &Path) -> Result<Vec<ExternalChatTranscript>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ext == "jsonl" {
        // Auto-detect Antigravity / Codex / Claude JSONL format.
        let (msgs, plan_steps) = load_codex_rollout_data(path)
            .ok()
            .filter(|(m, _)| !m.is_empty())
            .or_else(|| {
                load_claude_jsonl_data(path)
                    .ok()
                    .filter(|(m, _, _)| !m.is_empty())
                    .map(|(m, p, _)| (m, p))
            })
            .or_else(|| {
                let raw = fs::read_to_string(path).ok()?;
                let (parsed, steps) = parse_antigravity_transcript_with_plan(&raw);
                if parsed.is_empty() {
                    None
                } else {
                    Some((parsed, steps))
                }
            })
            .unwrap_or_default();
        if msgs.is_empty() {
            bail!("No recognizable chat messages found in JSONL file");
        }
        let title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Imported JSONL Chat")
            .to_string();
        let preview = first_user_preview(&msgs);
        let mtime = file_mtime_unix(path);
        let native_id = format!("file-{}", fnv1a_hex(&path.to_string_lossy()));
        let summary = ExternalChatSessionSummary {
            id: format!("{}:{native_id}", ExternalHistorySource::ChatGptExport.id()),
            native_session_id: native_id,
            source: ExternalHistorySource::ChatGptExport,
            title,
            preview,
            workspace_paths: Vec::new(),
            git_branch: None,
            model: None,
            updated_at_unix: mtime,
            message_count_hint: msgs.len(),
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::ChatGptExportFile {
                path: path.to_path_buf(),
                conversation_index: 0,
            },
        };
        return Ok(vec![ExternalChatTranscript {
            summary,
            messages: msgs,
            artifacts: Vec::new(),
            plan_steps,
        }]);
    }

    if ext == "md" || ext == "txt" {
        let msgs = load_markdown_file_messages(path)?;
        let title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Imported Notes")
            .to_string();
        let preview = first_user_preview(&msgs);
        let mtime = file_mtime_unix(path);
        let native_id = format!("md-{}", fnv1a_hex(&path.to_string_lossy()));
        let summary = ExternalChatSessionSummary {
            id: format!("{}:{native_id}", ExternalHistorySource::ChatGptExport.id()),
            native_session_id: native_id,
            source: ExternalHistorySource::ChatGptExport,
            title,
            preview,
            workspace_paths: Vec::new(),
            git_branch: None,
            model: None,
            updated_at_unix: mtime,
            message_count_hint: msgs.len(),
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::MarkdownFile {
                path: path.to_path_buf(),
            },
        };
        return Ok(vec![ExternalChatTranscript {
            summary,
            messages: msgs,
            artifacts: Vec::new(),
            plan_steps: Vec::new(),
        }]);
    }

    // JSON export (ChatGPT Web `conversations.json`, Claude Web `conversations.json`, or single conversation JSON)
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read export file '{}'", path.display()))?;
    parse_chatgpt_or_claude_export_json(&raw, path)
}

/// Parses ChatGPT Web (`conversations.json`) or Claude Web (`conversations.json`) JSON payloads.
pub fn parse_chatgpt_or_claude_export_json(
    raw: &str,
    source_path: &Path,
) -> Result<Vec<ExternalChatTranscript>> {
    let val: Value =
        serde_json::from_str(raw).context("export file is not valid JSON")?;
    let items: Vec<&Value> = if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else if val.is_object() {
        vec![&val]
    } else {
        bail!("JSON root must be an array or conversation object");
    };

    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if item.get("mapping").and_then(Value::as_object).is_some() {
            // OpenAI ChatGPT Web export format
            if let Some(t) = parse_single_chatgpt_web_conversation(item, source_path, idx) {
                out.push(t);
            }
        } else if item.get("chat_messages").and_then(Value::as_array).is_some() {
            // Claude Web export format
            if let Some(t) = parse_single_claude_web_conversation(item, source_path, idx) {
                out.push(t);
            }
        } else if item.get("messages").and_then(Value::as_array).is_some() {
            // Generic `{ title, messages: [{ role, content }] }`
            if let Some(t) = parse_generic_messages_conversation(item, source_path, idx) {
                out.push(t);
            }
        }
    }

    if out.is_empty() {
        bail!(
            "No ChatGPT, Claude, or chat conversations found in '{}'",
            source_path.display()
        );
    }
    out.sort_by(|a, b| b.summary.updated_at_unix.cmp(&a.summary.updated_at_unix));
    Ok(out)
}

fn parse_single_chatgpt_web_conversation(
    item: &Value,
    source_path: &Path,
    idx: usize,
) -> Option<ExternalChatTranscript> {
    let mapping = item.get("mapping")?.as_object()?;
    let native_id = item
        .get("id")
        .or_else(|| item.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("chatgpt-{idx}"));
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("ChatGPT Conversation")
        .to_string();
    let updated = item
        .get("update_time")
        .or_else(|| item.get("create_time"))
        .and_then(Value::as_f64)
        .map(|f| f.max(0.0) as u64)
        .unwrap_or_else(|| file_mtime_unix(source_path));

    // Walk active branch from `current_node` back to root, then reverse.
    let mut chain: Vec<&Value> = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = item
        .get("current_node")
        .and_then(Value::as_str)
        .map(str::to_string);

    // Fallback: if `current_node` missing, pick the leaf node with the latest create_time.
    if cursor.is_none() {
        cursor = mapping
            .iter()
            .filter(|(_, node)| {
                node.get("children")
                    .and_then(Value::as_array)
                    .is_none_or(|c| c.is_empty())
            })
            .max_by(|(_, a), (_, b)| {
                let ta = a
                    .pointer("/message/create_time")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let tb = b
                    .pointer("/message/create_time")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                ta.total_cmp(&tb)
            })
            .map(|(k, _)| k.clone());
    }

    while let Some(node_id) = cursor {
        if !visited.insert(node_id.clone()) {
            break;
        }
        let Some(node) = mapping.get(&node_id) else {
            break;
        };
        chain.push(node);
        cursor = node
            .get("parent")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    chain.reverse();

    let mut messages = Vec::new();
    let mut detected_model: Option<String> = None;

    for (mi, node) in chain.iter().enumerate() {
        let Some(msg) = node.get("message").filter(|v| v.is_object()) else {
            continue;
        };
        let author_role = msg
            .pointer("/author/role")
            .and_then(Value::as_str)
            .unwrap_or("");
        let role = match author_role {
            "user" => PersistedMessageRole::User,
            "assistant" => PersistedMessageRole::Assistant,
            _ => continue,
        };
        if detected_model.is_none() {
            detected_model = msg
                .pointer("/metadata/model_slug")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        let mut text_parts = Vec::new();
        if let Some(parts) = msg.pointer("/content/parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(s) = p.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        text_parts.push(t.to_string());
                    }
                } else if let Some(s) = p.get("text").and_then(Value::as_str) {
                    let t = s.trim();
                    if !t.is_empty() {
                        text_parts.push(t.to_string());
                    }
                }
            }
        } else if let Some(s) = msg.pointer("/content/text").and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                text_parts.push(t.to_string());
            }
        }
        let body = text_parts.join("\n\n");
        if body.is_empty() {
            continue;
        }
        let ts = msg
            .get("create_time")
            .and_then(Value::as_f64)
            .map(|f| f.max(0.0) as u64)
            .unwrap_or(updated);
        messages.push(PersistedMessage {
            id: format!("cgpt-{native_id}-{mi}"),
            role,
            content: body,
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: ts,
        });
    }

    if messages.is_empty() {
        return None;
    }

    let preview = first_user_preview(&messages);
    Some(ExternalChatTranscript {
        summary: ExternalChatSessionSummary {
            id: format!("{}:{native_id}", ExternalHistorySource::ChatGptExport.id()),
            native_session_id: native_id,
            source: ExternalHistorySource::ChatGptExport,
            title,
            preview,
            workspace_paths: Vec::new(),
            git_branch: None,
            model: detected_model,
            updated_at_unix: updated,
            message_count_hint: messages.len(),
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::ChatGptExportFile {
                path: source_path.to_path_buf(),
                conversation_index: idx,
            },
        },
        messages,
        artifacts: Vec::new(),
        plan_steps: Vec::new(),
    })
}

fn parse_single_claude_web_conversation(
    item: &Value,
    source_path: &Path,
    idx: usize,
) -> Option<ExternalChatTranscript> {
    let raw_msgs = item.get("chat_messages")?.as_array()?;
    let native_id = item
        .get("uuid")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("claude-web-{idx}"));
    let title = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Claude Conversation")
        .to_string();
    let updated = item
        .get("updated_at")
        .or_else(|| item.get("created_at"))
        .and_then(Value::as_str)
        .and_then(parse_iso_timestamp_to_unix)
        .unwrap_or_else(|| file_mtime_unix(source_path));

    let mut messages = Vec::new();
    for (mi, m) in raw_msgs.iter().enumerate() {
        let sender = m.get("sender").and_then(Value::as_str).unwrap_or("");
        let role = match sender {
            "human" | "user" => PersistedMessageRole::User,
            "assistant" => PersistedMessageRole::Assistant,
            _ => continue,
        };
        let text = m
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        let ts = m
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_to_unix)
            .unwrap_or(updated);
        messages.push(PersistedMessage {
            id: format!("cweb-{native_id}-{mi}"),
            role,
            content: text.to_string(),
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: ts,
        });
    }
    if messages.is_empty() {
        return None;
    }
    let preview = first_user_preview(&messages);
    Some(ExternalChatTranscript {
        summary: ExternalChatSessionSummary {
            id: format!("{}:{native_id}", ExternalHistorySource::ChatGptExport.id()),
            native_session_id: native_id,
            source: ExternalHistorySource::ChatGptExport,
            title,
            preview,
            workspace_paths: Vec::new(),
            git_branch: None,
            model: None,
            updated_at_unix: updated,
            message_count_hint: messages.len(),
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::ChatGptExportFile {
                path: source_path.to_path_buf(),
                conversation_index: idx,
            },
        },
        messages,
        artifacts: Vec::new(),
        plan_steps: Vec::new(),
    })
}

fn parse_generic_messages_conversation(
    item: &Value,
    source_path: &Path,
    idx: usize,
) -> Option<ExternalChatTranscript> {
    let raw_msgs = item.get("messages")?.as_array()?;
    let native_id = item
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("generic-{idx}"));
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Imported Chat")
        .to_string();
    let updated = file_mtime_unix(source_path);
    let mut messages = Vec::new();
    for (mi, m) in raw_msgs.iter().enumerate() {
        let role_str = m
            .get("role")
            .or_else(|| m.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let role = match role_str {
            "user" | "human" => PersistedMessageRole::User,
            "assistant" | "model" | "gemini" => PersistedMessageRole::Assistant,
            _ => continue,
        };
        let text = extract_flexible_content(m.get("content"));
        if text.is_empty() {
            continue;
        }
        messages.push(PersistedMessage {
            id: format!("gen-{native_id}-{mi}"),
            role,
            content: text,
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: updated,
        });
    }
    if messages.is_empty() {
        return None;
    }
    let preview = first_user_preview(&messages);
    Some(ExternalChatTranscript {
        summary: ExternalChatSessionSummary {
            id: format!("{}:{native_id}", ExternalHistorySource::ChatGptExport.id()),
            native_session_id: native_id,
            source: ExternalHistorySource::ChatGptExport,
            title,
            preview,
            workspace_paths: Vec::new(),
            git_branch: None,
            model: None,
            updated_at_unix: updated,
            message_count_hint: messages.len(),
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::ChatGptExportFile {
                path: source_path.to_path_buf(),
                conversation_index: idx,
            },
        },
        messages,
        artifacts: Vec::new(),
        plan_steps: Vec::new(),
    })
}

/// Builds a compact, token-budgeted [`AttachedConversationContext`] from a loaded transcript.
pub fn build_attached_context(
    transcript: &ExternalChatTranscript,
    include_artifacts: bool,
    max_chars: usize,
) -> AttachedConversationContext {
    let mut body = String::new();
    let ws_label = transcript
        .summary
        .workspace_display_label()
        .map(|w| format!(" · Workspace: {w}"))
        .unwrap_or_default();
    body.push_str(&format!(
        "### [{}] {}{ws_label}\n",
        transcript.summary.source.label(),
        transcript.summary.title
    ));

    let art_budget = if include_artifacts && !transcript.artifacts.is_empty() {
        (max_chars / 3).min(5_000)
    } else {
        0
    };
    let msg_budget = max_chars.saturating_sub(art_budget + 256);

    let mut rendered_turns: Vec<String> = Vec::new();
    for msg in &transcript.messages {
        let role = match msg.role {
            PersistedMessageRole::User => "User",
            PersistedMessageRole::Assistant => "Assistant",
            PersistedMessageRole::System => "System",
            PersistedMessageRole::Tool => continue,
        };
        let text = msg.content.trim();
        if text.is_empty() {
            continue;
        }
        rendered_turns.push(format!("[{role}]: {}", truncate_chars(text, 1_400)));
    }

    // Preserve first user request (original goal) + most recent turns within `msg_budget`.
    if !rendered_turns.is_empty() {
        let mut kept_tail: Vec<String> = Vec::new();
        let mut used = 0usize;
        let first_turn = rendered_turns.first().cloned();
        let first_len = first_turn.as_ref().map(|s| s.chars().count() + 1).unwrap_or(0);
        let tail_start = if rendered_turns.len() > 1 && first_len < msg_budget / 3 {
            used += first_len;
            1
        } else {
            0
        };
        for turn in rendered_turns[tail_start..].iter().rev() {
            let len = turn.chars().count() + 1;
            if used + len > msg_budget && !kept_tail.is_empty() {
                break;
            }
            used += len;
            kept_tail.push(turn.clone());
        }
        kept_tail.reverse();

        if tail_start == 1
            && let Some(first) = first_turn
        {
            body.push_str(&first);
            body.push('\n');
            if kept_tail.len() + 1 < rendered_turns.len() {
                body.push_str("...[earlier intermediate turns omitted]...\n");
            }
        }
        for t in kept_tail {
            body.push_str(&t);
            body.push('\n');
        }
    }

    if !transcript.plan_steps.is_empty() {
        body.push_str("\n#### Plan Steps\n");
        for step in transcript.plan_steps.iter().take(20) {
            let mark = match step.status {
                PlanStepStatus::Done => "x",
                PlanStepStatus::InProgress => "/",
                PlanStepStatus::Failed => "!",
                PlanStepStatus::Skipped => "-",
                PlanStepStatus::Pending => " ",
            };
            body.push_str(&format!("- [{mark}] {}\n", step.title));
        }
    }

    let mut attached_art_count = 0usize;
    if include_artifacts && art_budget > 0 {
        let mut art_used = 0usize;
        for art in &transcript.artifacts {
            let remaining = art_budget.saturating_sub(art_used);
            if remaining < 120 {
                break;
            }
            let snippet = truncate_chars(art.content.trim(), remaining.saturating_sub(40));
            body.push_str(&format!("\n#### Artifact: {}\n{snippet}\n", art.name));
            art_used += snippet.chars().count() + art.name.len() + 20;
            attached_art_count += 1;
        }
    }

    AttachedConversationContext {
        id: transcript.summary.id.clone(),
        source: transcript.summary.source,
        title: transcript.summary.title.clone(),
        message_count: transcript.messages.len(),
        artifact_count: attached_art_count,
        formatted_body: body.trim().to_string(),
    }
}

/// Converts a loaded external conversation into a persistent [`ImportedProjectContextEntry`]
/// saved per project so every future new chat automatically inherits this context.
pub fn build_project_context_entry(
    transcript: &ExternalChatTranscript,
    include_artifacts: bool,
    max_chars: usize,
) -> ImportedProjectContextEntry {
    let built = build_attached_context(transcript, include_artifacts, max_chars);
    ImportedProjectContextEntry {
        id: transcript.summary.id.clone(),
        source_label: transcript.summary.source.label().to_string(),
        title: transcript.summary.title.clone(),
        updated_at_unix: transcript.summary.updated_at_unix,
        body: built.formatted_body,
    }
}

/// Wraps one or more attached external conversations into a structured `<referenced_conversations>`
/// prefix prepended to a user prompt for seamless cross-app/cross-agent context injection.
pub fn format_referenced_conversations_prefix(
    contexts: &[AttachedConversationContext],
    total_max_chars: usize,
) -> Option<String> {
    if contexts.is_empty() {
        return None;
    }
    let per_ctx_budget = (total_max_chars / contexts.len().max(1)).max(1_500);
    let mut header_titles = Vec::new();
    let mut sections = Vec::new();
    for ctx in contexts {
        let safe_title = ctx.title.replace(['\r', '\n', '|'], " ");
        header_titles.push(format!("{}::{}", ctx.source.label(), safe_title.trim()));
        sections.push(truncate_chars(&ctx.formatted_body, per_ctx_budget));
    }
    Some(format!(
        "<referenced_conversations titles=\"{}\">\nUse the following prior conversation(s) from the user's other AI sessions as background context for the request below:\n\n{}\n</referenced_conversations>",
        header_titles.join(" | "),
        sections.join("\n\n---\n\n")
    ))
}

/// Splits a user message that begins with `<referenced_conversations ...>...</referenced_conversations>`
/// into `(Vec<(source_label, title)>, clean_user_prompt)` so the chat UI can render compact context
/// chips instead of raw XML markup.
pub fn split_referenced_conversations_prefix(
    content: &str,
) -> (Vec<(String, String)>, &str) {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("<referenced_conversations") {
        return (Vec::new(), content);
    }
    let Some(close_tag_idx) = trimmed.find("</referenced_conversations>") else {
        return (Vec::new(), content);
    };
    let end_idx = close_tag_idx + "</referenced_conversations>".len();
    let header_end = trimmed.find('>').unwrap_or(0);
    let header = &trimmed[..header_end];

    let mut chips = Vec::new();
    if let Some(attr_start) = header.find("titles=\"") {
        let rest = &header[attr_start + "titles=\"".len()..];
        if let Some(attr_end) = rest.find('"') {
            for entry in rest[..attr_end].split(" | ") {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                if let Some((src, title)) = entry.split_once("::") {
                    chips.push((src.trim().to_string(), title.trim().to_string()));
                } else {
                    chips.push(("Context".to_string(), entry.to_string()));
                }
            }
        }
    }

    let remainder = trimmed[end_idx..].trim_start();
    (chips, remainder)
}

// =============================================================================
// Source 1: Antigravity (`~/.gemini/antigravity`)
// =============================================================================

fn scan_antigravity_sessions(home: &Path, limit: usize) -> Vec<ExternalChatSessionSummary> {
    let agy_root = home.join(".gemini").join("antigravity");
    let brain_root = agy_root.join("brain");
    let db_path = agy_root.join("conversation_summaries.db");

    let mut results = Vec::new();
    let mut seen_conv_ids: HashSet<String> = HashSet::new();

    if let Ok(conn) = open_sqlite_readonly(&db_path) {
        let sql = "SELECT conversation_id, title, preview, step_count, last_modified_time, workspace_uris, COALESCE(parent_conversation_id, '') \
                   FROM conversation_summaries \
                   WHERE COALESCE(parent_conversation_id, '') = '' \
                   ORDER BY last_modified_time DESC \
                   LIMIT ?1";
        if let Ok(mut stmt) = conn.prepare(sql)
            && let Ok(rows) = stmt.query_map([limit as i64], |row| {
                let conv_id: String = row.get(0)?;
                let title: String = row.get(1)?;
                let preview: String = row.get(2)?;
                let step_count: i64 = row.get(3).unwrap_or(0);
                let last_mod: String = row.get(4).unwrap_or_default();
                let ws_uris: String = row.get(5).unwrap_or_default();
                Ok((conv_id, title, preview, step_count, last_mod, ws_uris))
            })
        {
            for row in rows.flatten() {
                let (conv_id, title, preview, step_count, last_mod, ws_uris) = row;
                let brain_dir = brain_root.join(&conv_id);
                let has_transcript = resolve_antigravity_transcript_path(&brain_dir).is_some();
                let artifacts = collect_antigravity_brain_artifacts(&brain_dir);
                if !has_transcript && artifacts.is_empty() && preview.trim().is_empty() {
                    continue;
                }
                let workspace_paths = expand_workspace_paths(parse_uri_json_array(&ws_uris));
                let updated_at_unix = parse_iso_timestamp_to_unix(&last_mod)
                    .unwrap_or_else(|| file_mtime_unix(&brain_dir));
                let clean_title = if !title.trim().is_empty() {
                    title.trim().to_string()
                } else if !preview.trim().is_empty() {
                    truncate_chars(preview.trim(), 72)
                } else {
                    format!("Antigravity {}", &conv_id[..conv_id.len().min(8)])
                };
                seen_conv_ids.insert(conv_id.clone());
                results.push(ExternalChatSessionSummary {
                    id: format!("{}:{conv_id}", ExternalHistorySource::Antigravity.id()),
                    native_session_id: conv_id.clone(),
                    source: ExternalHistorySource::Antigravity,
                    title: clean_title,
                    preview: truncate_chars(preview.trim(), 160),
                    workspace_paths,
                    git_branch: None,
                    model: None,
                    updated_at_unix,
                    message_count_hint: (step_count.max(1) as usize / 6).max(1),
                    artifact_paths: artifacts,
                    locator: ExternalSessionLocator::Antigravity {
                        brain_dir,
                        conversation_id: conv_id,
                    },
                });
            }
        }
    }

    // Merge any `brain/<uuid>` transcripts not yet indexed in `conversation_summaries.db`.
    if results.len() < limit
        && let Ok(entries) = fs::read_dir(&brain_root)
    {
        let mut dirs_with_mtime: Vec<(u64, PathBuf, String)> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if seen_conv_ids.contains(&name) {
                continue;
            }
            if let Some(tfile) = resolve_antigravity_transcript_path(&p) {
                dirs_with_mtime.push((file_mtime_unix(&tfile), p, name));
            }
        }
        dirs_with_mtime.sort_by(|a, b| b.0.cmp(&a.0));
        let remaining = limit.saturating_sub(results.len());
        for (mtime, brain_dir, conv_id) in dirs_with_mtime.into_iter().take(remaining) {
            let first_prompt = resolve_antigravity_transcript_path(&brain_dir)
                .and_then(|tfile| peek_first_antigravity_user_prompt(&tfile))
                .unwrap_or_default();
            let title = if first_prompt.is_empty() {
                format!("Antigravity {}", &conv_id[..conv_id.len().min(8)])
            } else {
                truncate_chars(&first_prompt, 72)
            };
            let artifacts = collect_antigravity_brain_artifacts(&brain_dir);
            results.push(ExternalChatSessionSummary {
                id: format!("{}:{conv_id}", ExternalHistorySource::Antigravity.id()),
                native_session_id: conv_id.clone(),
                source: ExternalHistorySource::Antigravity,
                title,
                preview: truncate_chars(&first_prompt, 160),
                workspace_paths: Vec::new(),
                git_branch: None,
                model: None,
                updated_at_unix: mtime,
                message_count_hint: 2,
                artifact_paths: artifacts,
                locator: ExternalSessionLocator::Antigravity {
                    brain_dir,
                    conversation_id: conv_id,
                },
            });
        }
    }
    results.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
    results.truncate(limit);
    results
}

fn collect_antigravity_brain_artifacts(brain_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(brain_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md") && !name.contains(".resolved") {
            out.push(p);
        }
    }
    sort_artifact_paths_by_priority(&mut out);
    out
}

/// Prefers Antigravity's untruncated `transcript_full.jsonl` over the compact truncated `transcript.jsonl`.
fn resolve_antigravity_transcript_path(brain_dir: &Path) -> Option<PathBuf> {
    let logs_dir = brain_dir.join(".system_generated").join("logs");
    let full = logs_dir.join("transcript_full.jsonl");
    if full.is_file()
        && fs::metadata(&full)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    {
        return Some(full);
    }
    let compact = logs_dir.join("transcript.jsonl");
    if compact.is_file() {
        return Some(compact);
    }
    None
}

fn peek_first_antigravity_user_prompt(transcript_path: &Path) -> Option<String> {
    let file = fs::File::open(transcript_path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(30).flatten() {
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) == Some("USER_INPUT")
            && let Some(raw) = val.get("content").and_then(Value::as_str)
        {
            let clean = extract_antigravity_user_request(raw);
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn load_antigravity_transcript_data(
    brain_dir: &Path,
) -> Result<(Vec<PersistedMessage>, Vec<PlanStep>)> {
    let Some(tfile) = resolve_antigravity_transcript_path(brain_dir) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let raw = fs::read_to_string(&tfile)
        .with_context(|| format!("failed to read Antigravity transcript '{}'", tfile.display()))?;
    Ok(parse_antigravity_transcript_with_plan(&raw))
}

/// Parses Antigravity `transcript_full.jsonl` / `transcript.jsonl` lines into clean [`PersistedMessage`] turns.
pub fn parse_antigravity_transcript_str(raw: &str) -> Vec<PersistedMessage> {
    parse_antigravity_transcript_with_plan(raw).0
}

/// Parses Antigravity transcript lines into `(messages, latest_plan_steps)`.
pub fn parse_antigravity_transcript_with_plan(raw: &str) -> (Vec<PersistedMessage>, Vec<PlanStep>) {
    let mut messages: Vec<PersistedMessage> = Vec::new();
    let mut latest_plan_steps: Vec<PlanStep> = Vec::new();
    let mut seq = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let step_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = val
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_to_unix)
            .unwrap_or(0);

        match step_type {
            "USER_INPUT" => {
                let raw_content = val
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                // Preserve compacted prior session summaries (if present) as a leading System recap
                // so long Antigravity conversations never lose their earlier context on import.
                if let Some(ctx_summary) = extract_antigravity_context_summary(raw_content) {
                    let already_present = messages.iter().any(|m| {
                        m.role == PersistedMessageRole::System && m.content.contains(&ctx_summary)
                    });
                    if !already_present {
                        seq += 1;
                        messages.push(PersistedMessage {
                            id: format!("agy-ctx-{seq}"),
                            role: PersistedMessageRole::System,
                            content: format!(
                                "Prior compacted Antigravity session summary:\n{}",
                                truncate_chars(&ctx_summary, MAX_IMPORTED_CONTEXT_SUMMARY_CHARS)
                            ),
                            thinking: None,
                            tool_calls: Vec::new(),
                            attachments: Vec::new(),
                            timestamp_unix: ts,
                        });
                    }
                }
                let clean = extract_antigravity_user_request(raw_content);
                if clean.is_empty() {
                    continue;
                }
                seq += 1;
                messages.push(PersistedMessage {
                    id: format!("agy-u-{seq}"),
                    role: PersistedMessageRole::User,
                    content: clean,
                    thinking: None,
                    tool_calls: Vec::new(),
                    attachments: Vec::new(),
                    timestamp_unix: ts,
                });
            }
            "PLANNER_RESPONSE" => {
                let text = val
                    .get("content")
                    .or_else(|| val.get("response"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let thinking = val
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let mut tool_calls = Vec::new();
                if let Some(tcs) = val.get("tool_calls").and_then(Value::as_array) {
                    for (ti, tc) in tcs.iter().enumerate() {
                        let name = tc
                            .get("name")
                            .or_else(|| tc.get("tool_name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let raw_args_val = tc.get("arguments").or_else(|| tc.get("args"));

                        // Extract live structured plan checklist updates (`update_steps`).
                        if name == "update_steps"
                            && let Some(parsed_steps) =
                                extract_plan_steps_from_tool_args(raw_args_val)
                        {
                            latest_plan_steps = parsed_steps;
                        }

                        let args_json = raw_args_val
                            .map(|a| {
                                if let Some(s) = a.as_str() {
                                    s.to_string()
                                } else {
                                    a.to_string()
                                }
                            })
                            .unwrap_or_default();
                        tool_calls.push(PersistedToolCall {
                            id: tc
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("agy-tc-{seq}-{ti}")),
                            name,
                            arguments_json: truncate_chars(&args_json, MAX_IMPORTED_TOOL_ARGS_CHARS),
                            status: "completed".to_string(),
                            output: None,
                        });
                    }
                }

                if text.is_empty() && tool_calls.is_empty() {
                    continue;
                }

                // Coalesce consecutive planner steps within the same assistant turn!
                if let Some(last) = messages.last_mut()
                    && last.role == PersistedMessageRole::Assistant
                {
                    if !text.is_empty() {
                        if !last.content.is_empty() {
                            last.content.push_str("\n\n");
                        }
                        last.content.push_str(text);
                    }
                    if let Some(th) = thinking {
                        append_thinking_bounded(&mut last.thinking, th);
                    }
                    last.tool_calls.extend(tool_calls);
                    if ts > 0 {
                        last.timestamp_unix = ts;
                    }
                } else {
                    seq += 1;
                    messages.push(PersistedMessage {
                        id: format!("agy-a-{seq}"),
                        role: PersistedMessageRole::Assistant,
                        content: text.to_string(),
                        thinking: thinking.map(|t| truncate_chars(t, MAX_IMPORTED_THINKING_CHARS)),
                        tool_calls,
                        attachments: Vec::new(),
                        timestamp_unix: ts,
                    });
                }
            }
            _ => {}
        }
    }

    messages.retain(|m| !m.content.trim().is_empty() || !m.tool_calls.is_empty());
    (messages, latest_plan_steps)
}

fn extract_antigravity_context_summary(raw: &str) -> Option<String> {
    let start = raw.find("<CONTEXT_SUMMARY>")?;
    let rest = &raw[start + "<CONTEXT_SUMMARY>".len()..];
    let end = rest.find("</CONTEXT_SUMMARY>")?;
    let inner = rest[..end].trim();
    // Skip trivial placeholders or tiny stubs (< 32 chars).
    if inner.chars().count() < 32 {
        return None;
    }
    Some(inner.to_string())
}

fn extract_antigravity_user_request(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let rest = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = rest.find("</USER_REQUEST>") {
            return rest[..end].trim().to_string();
        }
        return rest.trim().to_string();
    }
    // Strip leading <CONTEXT_SUMMARY>...</CONTEXT_SUMMARY> or <ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>
    let mut s = raw.trim();
    if let Some(cs_end) = s.find("</CONTEXT_SUMMARY>") {
        s = s[cs_end + "</CONTEXT_SUMMARY>".len()..].trim();
    }
    if let Some(meta_start) = s.find("<ADDITIONAL_METADATA>") {
        s = s[..meta_start].trim();
    }
    s.to_string()
}

// =============================================================================
// Source 2: OpenAI Codex / ChatGPT Desktop & CLI (`~/.codex`)
// =============================================================================

fn scan_codex_sessions(home: &Path, limit: usize) -> Vec<ExternalChatSessionSummary> {
    let codex_root = home.join(".codex");
    if !codex_root.is_dir() {
        return Vec::new();
    }

    // Load optional friendly titles from `session_index.jsonl`.
    let mut title_by_id: HashMap<String, String> = HashMap::new();
    let idx_path = codex_root.join("session_index.jsonl");
    if let Ok(file) = fs::File::open(&idx_path) {
        for line in BufReader::new(file).lines().flatten() {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && let (Some(id), Some(name)) = (
                    v.get("id").and_then(Value::as_str),
                    v.get("thread_name").and_then(Value::as_str),
                )
                && !name.trim().is_empty()
            {
                title_by_id.insert(id.to_string(), name.trim().to_string());
            }
        }
    }

    // Prefer `state_5.sqlite` (instant indexed query across all threads).
    let state_db = codex_root.join("state_5.sqlite");
    if let Ok(conn) = open_sqlite_readonly(&state_db) {
        let mut results = Vec::new();
        let sql = "SELECT id, title, cwd, updated_at, rollout_path, git_branch, source, model_provider \
                   FROM threads \
                   ORDER BY updated_at DESC \
                   LIMIT ?1";
        if let Ok(mut stmt) = conn.prepare(sql)
            && let Ok(rows) = stmt.query_map([(limit * 2) as i64], |row| {
                let id: String = row.get(0)?;
                let title: String = row.get(1).unwrap_or_default();
                let cwd: String = row.get(2).unwrap_or_default();
                let updated_at: i64 = row.get(3).unwrap_or(0);
                let rollout_path: String = row.get(4).unwrap_or_default();
                let git_branch: Option<String> = row.get(5).ok().flatten();
                let source: String = row.get(6).unwrap_or_default();
                let provider: String = row.get(7).unwrap_or_default();
                Ok((
                    id,
                    title,
                    cwd,
                    updated_at,
                    rollout_path,
                    git_branch,
                    source,
                    provider,
                ))
            })
        {
            for row in rows.flatten() {
                let (id, title, cwd, updated_at, rollout_path, git_branch, source, provider) = row;
                // Skip internal subagent/guardian helper threads.
                if source.contains("\"subagent\"") {
                    continue;
                }
                let rpath = PathBuf::from(&rollout_path);
                if !rpath.is_file() {
                    continue;
                }
                let best_title = title_by_id
                    .get(&id)
                    .cloned()
                    .or_else(|| {
                        let t = title.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    })
                    .unwrap_or_else(|| format!("Codex {}", &id[..id.len().min(8)]));
                let ws_paths = if cwd.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![PathBuf::from(cwd.trim())]
                };
                let updated_unix = normalize_unix_secs(updated_at.max(0) as u64);
                results.push(ExternalChatSessionSummary {
                    id: format!("{}:{id}", ExternalHistorySource::Codex.id()),
                    native_session_id: id,
                    source: ExternalHistorySource::Codex,
                    title: truncate_chars(&best_title, 90),
                    preview: truncate_chars(&best_title, 160),
                    workspace_paths: ws_paths,
                    git_branch: git_branch.filter(|b| !b.trim().is_empty()),
                    model: if provider.trim().is_empty() {
                        None
                    } else {
                        Some(provider)
                    },
                    updated_at_unix: updated_unix,
                    message_count_hint: 4,
                    artifact_paths: Vec::new(),
                    locator: ExternalSessionLocator::CodexRollout { path: rpath },
                });
                if results.len() >= limit {
                    break;
                }
            }
        }
        if !results.is_empty() {
            return results;
        }
    }

    // Fallback: walk `~/.codex/sessions/**/rollout-*.jsonl`.
    let sessions_dir = codex_root.join("sessions");
    let mut files = Vec::new();
    collect_files_recursive(&sessions_dir, "jsonl", 5, &mut files);
    files.sort_by(|a, b| b.0.cmp(&a.0));

    let mut results = Vec::new();
    for (mtime, path) in files.into_iter().take(limit) {
        if let Some(summary) = peek_codex_rollout_summary(&path, mtime, &title_by_id) {
            results.push(summary);
        }
    }
    results
}

fn peek_codex_rollout_summary(
    path: &Path,
    mtime: u64,
    title_by_id: &HashMap<String, String>,
) -> Option<ExternalChatSessionSummary> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut session_id = String::new();
    let mut cwd = None;
    let mut branch = None;
    let mut model = None;
    let mut first_user = String::new();

    for line in reader.lines().take(35).flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let top_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        if top_type == "session_meta"
            && let Some(p) = v.get("payload")
        {
            if session_id.is_empty() {
                session_id = p
                    .get("id")
                    .or_else(|| p.get("session_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            if cwd.is_none() {
                cwd = p
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(PathBuf::from);
            }
            if branch.is_none() {
                branch = p
                    .pointer("/git/branch")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if model.is_none() {
                model = p
                    .get("model_provider")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        } else if top_type == "event_msg"
            && first_user.is_empty()
            && v.pointer("/payload/type").and_then(Value::as_str) == Some("user_message")
            && let Some(m) = v.pointer("/payload/message").and_then(Value::as_str)
        {
            first_user = m.trim().to_string();
        }
    }

    if session_id.is_empty() {
        session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("codex")
            .to_string();
    }
    let title = title_by_id
        .get(&session_id)
        .cloned()
        .or_else(|| {
            if first_user.is_empty() {
                None
            } else {
                Some(truncate_chars(&first_user, 76))
            }
        })
        .unwrap_or_else(|| format!("Codex {}", &session_id[..session_id.len().min(8)]));

    Some(ExternalChatSessionSummary {
        id: format!("{}:{session_id}", ExternalHistorySource::Codex.id()),
        native_session_id: session_id,
        source: ExternalHistorySource::Codex,
        title,
        preview: truncate_chars(&first_user, 160),
        workspace_paths: cwd.into_iter().collect(),
        git_branch: branch,
        model,
        updated_at_unix: mtime,
        message_count_hint: 2,
        artifact_paths: Vec::new(),
        locator: ExternalSessionLocator::CodexRollout {
            path: path.to_path_buf(),
        },
    })
}

#[cfg(test)]
fn load_codex_rollout_messages(path: &Path) -> Result<Vec<PersistedMessage>> {
    Ok(load_codex_rollout_data(path)?.0)
}

fn load_codex_rollout_data(path: &Path) -> Result<(Vec<PersistedMessage>, Vec<PlanStep>)> {
    let file = fs::File::open(path)
        .with_context(|| format!("failed to open Codex rollout '{}'", path.display()))?;
    let reader = BufReader::new(file);
    let mut event_msgs: Vec<PersistedMessage> = Vec::new();
    let mut response_msgs: Vec<PersistedMessage> = Vec::new();
    let mut latest_plan_steps: Vec<PlanStep> = Vec::new();
    let mut pending_thinking: Option<String> = None;
    let mut pending_tool_calls: Vec<PersistedToolCall> = Vec::new();
    let mut seq = 0usize;

    for line in reader.lines().flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_to_unix)
            .unwrap_or(0);
        let top_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(payload) = v.get("payload") else {
            continue;
        };

        if top_type == "event_msg" {
            let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
            match ptype {
                "user_message" => {
                    pending_thinking = None;
                    pending_tool_calls.clear();
                    let msg = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !msg.is_empty() {
                        seq += 1;
                        event_msgs.push(PersistedMessage {
                            id: format!("codex-u-{seq}"),
                            role: PersistedMessageRole::User,
                            content: msg.to_string(),
                            thinking: None,
                            tool_calls: Vec::new(),
                            attachments: Vec::new(),
                            timestamp_unix: ts,
                        });
                    }
                }
                "agent_reasoning" => {
                    let text = payload
                        .get("text")
                        .or_else(|| payload.get("message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !text.is_empty() {
                        append_thinking_bounded(&mut pending_thinking, text);
                    }
                }
                "plan_update" | "update_plan" => {
                    if let Some(steps) = extract_plan_steps_from_tool_args(Some(payload)) {
                        latest_plan_steps = steps;
                    }
                }
                "agent_message" => {
                    let msg = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !msg.is_empty() {
                        let th = pending_thinking.take();
                        let tcs = std::mem::take(&mut pending_tool_calls);
                        append_or_coalesce_assistant_with_tools(
                            &mut event_msgs,
                            msg,
                            th.as_deref(),
                            tcs,
                            ts,
                            &mut seq,
                            "codex",
                        );
                    }
                }
                "task_complete" => {
                    let last_msg = payload
                        .get("last_agent_message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if !last_msg.is_empty() {
                        let already_at_tail = event_msgs
                            .last()
                            .filter(|m| m.role == PersistedMessageRole::Assistant)
                            .is_some_and(|m| m.content.trim().ends_with(last_msg));
                        if !already_at_tail {
                            let th = pending_thinking.take();
                            let tcs = std::mem::take(&mut pending_tool_calls);
                            append_or_coalesce_assistant_with_tools(
                                &mut event_msgs,
                                last_msg,
                                th.as_deref(),
                                tcs,
                                ts,
                                &mut seq,
                                "codex",
                            );
                        }
                    }
                }
                _ => {}
            }
        } else if top_type == "response_item" {
            let rtype = payload.get("type").and_then(Value::as_str).unwrap_or("");
            match rtype {
                "message" => {
                    let role = match payload.get("role").and_then(Value::as_str).unwrap_or("") {
                        "user" => PersistedMessageRole::User,
                        "assistant" => PersistedMessageRole::Assistant,
                        _ => continue,
                    };
                    let text = extract_flexible_content(payload.get("content"));
                    let clean = text.trim();
                    if clean.is_empty()
                        || clean.starts_with("<environment_context>")
                        || clean.starts_with("<permissions instructions>")
                        || clean.starts_with("# AGENTS.md instructions")
                    {
                        continue;
                    }
                    if role == PersistedMessageRole::Assistant {
                        append_or_coalesce_assistant(
                            &mut response_msgs,
                            clean,
                            None,
                            ts,
                            &mut seq,
                            "codex-r",
                        );
                    } else {
                        seq += 1;
                        response_msgs.push(PersistedMessage {
                            id: format!("codex-ru-{seq}"),
                            role,
                            content: clean.to_string(),
                            thinking: None,
                            tool_calls: Vec::new(),
                            attachments: Vec::new(),
                            timestamp_unix: ts,
                        });
                    }
                }
                "function_call" | "custom_tool_call" => {
                    let name = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let raw_args = payload
                        .get("arguments")
                        .or_else(|| payload.get("input"));
                    if matches!(name.as_str(), "update_plan" | "update_steps")
                        && let Some(steps) = extract_plan_steps_from_tool_args(raw_args)
                    {
                        latest_plan_steps = steps;
                    }
                    let args_str = raw_args
                        .map(|a| {
                            if let Some(s) = a.as_str() {
                                s.to_string()
                            } else {
                                a.to_string()
                            }
                        })
                        .unwrap_or_default();
                    let tc = PersistedToolCall {
                        id: payload
                            .get("call_id")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("codex-tc-{seq}")),
                        name,
                        arguments_json: truncate_chars(&args_str, MAX_IMPORTED_TOOL_ARGS_CHARS),
                        status: "completed".to_string(),
                        output: None,
                    };
                    if let Some(last) = event_msgs.last_mut()
                        && last.role == PersistedMessageRole::Assistant
                    {
                        last.tool_calls.push(tc);
                    } else {
                        pending_tool_calls.push(tc);
                    }
                }
                "reasoning" => {
                    if let Some(summary_arr) = payload.get("summary").and_then(Value::as_array) {
                        for item in summary_arr {
                            if let Some(t) = item.get("text").and_then(Value::as_str)
                                && !t.trim().is_empty()
                            {
                                append_thinking_bounded(&mut pending_thinking, t.trim());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Prefer clean `event_msg` stream when present (Codex logs both `event_msg` and duplicate `response_item`).
    let msgs = if !event_msgs.is_empty() {
        event_msgs
    } else {
        response_msgs
    };
    Ok((msgs, latest_plan_steps))
}

// =============================================================================
// Source 3: Claude Code (`~/.claude/projects/*/*.jsonl`)
// =============================================================================

fn scan_claude_code_sessions(home: &Path, limit: usize) -> Vec<ExternalChatSessionSummary> {
    let projects_dir = home.join(".claude").join("projects");
    if !projects_dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_files_recursive(&projects_dir, "jsonl", 3, &mut files);
    files.sort_by(|a, b| b.0.cmp(&a.0));

    let mut results = Vec::new();
    let mut covered_project_dirs: HashSet<PathBuf> = HashSet::new();
    for (mtime, path) in files.into_iter().take(limit) {
        if let Some(summary) = peek_claude_jsonl_summary(&path, mtime) {
            if let Some(parent) = path.parent() {
                covered_project_dirs.insert(parent.to_path_buf());
            }
            results.push(summary);
        }
    }

    // Also discover Claude project `memory/*.md` directories even when older `.jsonl` chat logs were pruned.
    if let Ok(proj_entries) = fs::read_dir(&projects_dir) {
        for entry in proj_entries.flatten() {
            let proj_dir = entry.path();
            if !proj_dir.is_dir() || covered_project_dirs.contains(&proj_dir) {
                continue;
            }
            let mem_files = collect_claude_memory_files(&proj_dir);
            if mem_files.is_empty() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            let decoded_ws = decode_claude_project_dir_name(&dir_name);
            let label = decoded_ws
                .as_ref()
                .and_then(|p| p.file_name().and_then(|n| n.to_str()))
                .unwrap_or(&dir_name)
                .to_string();
            let latest_mtime = mem_files
                .iter()
                .map(|p| file_mtime_unix(p))
                .max()
                .unwrap_or_else(|| file_mtime_unix(&proj_dir));
            let preview = mem_files
                .first()
                .and_then(|p| fs::read_to_string(p).ok())
                .map(|s| truncate_chars(s.trim(), 160))
                .unwrap_or_default();
            let native_id = format!("mem-{}", fnv1a_hex(&dir_name));
            results.push(ExternalChatSessionSummary {
                id: format!("{}:{native_id}", ExternalHistorySource::ClaudeCode.id()),
                native_session_id: native_id,
                source: ExternalHistorySource::ClaudeCode,
                title: format!("Claude Memory: {label}"),
                preview,
                workspace_paths: decoded_ws.into_iter().collect(),
                git_branch: None,
                model: None,
                updated_at_unix: latest_mtime,
                message_count_hint: mem_files.len(),
                artifact_paths: mem_files.clone(),
                locator: ExternalSessionLocator::ClaudeProjectMemory { files: mem_files },
            });
        }
    }

    results.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
    results.truncate(limit);
    results
}

fn collect_claude_memory_files(project_dir: &Path) -> Vec<PathBuf> {
    let mem_dir = project_dir.join("memory");
    let Ok(entries) = fs::read_dir(&mem_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            out.push(p);
        }
    }
    out.sort_by(|a, b| {
        let a_is_mem = a
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("MEMORY.md"));
        let b_is_mem = b
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("MEMORY.md"));
        b_is_mem.cmp(&a_is_mem).then_with(|| a.cmp(b))
    });
    out
}

fn decode_claude_project_dir_name(encoded: &str) -> Option<PathBuf> {
    // Claude encodes `D:\VAA\Source\vaa-portal-be` as `d--VAA-Source-vaa-portal-be` on Windows
    // or `/Users/foo/bar` as `-Users-foo-bar` on Unix. Walk real directory entries greedily to
    // recover exact folder names containing hyphens.
    let (mut cur, rest) = if encoded.len() >= 3
        && encoded.as_bytes()[0].is_ascii_alphabetic()
        && encoded[1..].starts_with("--")
    {
        let drive = (encoded.as_bytes()[0] as char).to_ascii_uppercase();
        (PathBuf::from(format!("{drive}:\\")), &encoded[3..])
    } else if let Some(after) = encoded.strip_prefix('-') {
        (PathBuf::from("/"), after)
    } else {
        return None;
    };

    let mut remaining = rest;
    while !remaining.is_empty() {
        let Ok(entries) = fs::read_dir(&cur) else {
            return None;
        };
        let mut best_match: Option<(PathBuf, usize)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let enc_name: String = name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            if remaining.len() >= enc_name.len()
                && remaining[..enc_name.len()].eq_ignore_ascii_case(&enc_name)
                && (remaining.len() == enc_name.len()
                    || remaining.as_bytes()[enc_name.len()] == b'-')
                && best_match
                    .as_ref()
                    .is_none_or(|(_, len)| enc_name.len() > *len)
            {
                best_match = Some((path, enc_name.len()));
            }
        }
        let Some((next_dir, matched_len)) = best_match else {
            return None;
        };
        cur = next_dir;
        remaining = remaining[matched_len..].strip_prefix('-').unwrap_or("");
    }
    if cur.is_dir() { Some(cur) } else { None }
}

fn load_claude_memory_files_messages(files: &[PathBuf]) -> Result<Vec<PersistedMessage>> {
    let mut messages = Vec::new();
    for (i, path) in files.iter().enumerate() {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("MEMORY.md");
        messages.push(PersistedMessage {
            id: format!("cld-mem-{i}"),
            role: PersistedMessageRole::System,
            content: format!("### Claude Code Memory: {name}\n{}", truncate_chars(trimmed, 64_000)),
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: file_mtime_unix(path),
        });
    }
    Ok(messages)
}

fn peek_claude_jsonl_summary(path: &Path, mtime: u64) -> Option<ExternalChatSessionSummary> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut session_id = String::new();
    let mut cwd: Option<PathBuf> = None;
    let mut model: Option<String> = None;
    let mut first_user = String::new();
    let mut msg_count = 0usize;

    for line in reader.lines().take(150).flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if session_id.is_empty()
            && let Some(sid) = v.get("sessionId").and_then(Value::as_str)
        {
            session_id = sid.to_string();
        }
        if cwd.is_none()
            && let Some(c) = v.get("cwd").and_then(Value::as_str)
            && !c.trim().is_empty()
        {
            cwd = Some(PathBuf::from(c.trim()));
        }
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "user" || kind == "assistant" {
            msg_count += 1;
            if kind == "user" && first_user.is_empty() {
                let txt = strip_claude_ide_tags(&extract_flexible_content(
                    v.pointer("/message/content"),
                ));
                let clean = txt.trim();
                if !clean.is_empty() && !clean.starts_with("<local-command") {
                    first_user = clean.to_string();
                }
            }
            if kind == "assistant" && model.is_none() {
                model = v
                    .pointer("/message/model")
                    .and_then(Value::as_str)
                    .filter(|m| *m != "<synthetic>")
                    .map(str::to_string);
            }
        }
    }

    if msg_count == 0 {
        return None;
    }
    if session_id.is_empty() {
        session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("claude")
            .to_string();
    }

    // Discover all sibling `memory/*.md` artifacts if present.
    let artifacts = path
        .parent()
        .map(collect_claude_memory_files)
        .unwrap_or_default();
    if cwd.is_none()
        && let Some(dir_name) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
    {
        cwd = decode_claude_project_dir_name(dir_name);
    }

    let title = if first_user.is_empty() {
        format!("Claude Code {}", &session_id[..session_id.len().min(8)])
    } else {
        truncate_chars(&first_user, 76)
    };

    Some(ExternalChatSessionSummary {
        id: format!("{}:{session_id}", ExternalHistorySource::ClaudeCode.id()),
        native_session_id: session_id,
        source: ExternalHistorySource::ClaudeCode,
        title,
        preview: truncate_chars(&first_user, 160),
        workspace_paths: cwd.into_iter().collect(),
        git_branch: None,
        model,
        updated_at_unix: mtime,
        message_count_hint: msg_count,
        artifact_paths: artifacts,
        locator: ExternalSessionLocator::ClaudeJsonl {
            path: path.to_path_buf(),
        },
    })
}

fn load_claude_jsonl_data(
    path: &Path,
) -> Result<(Vec<PersistedMessage>, Vec<PlanStep>, Vec<PathBuf>)> {
    let file = fs::File::open(path)
        .with_context(|| format!("failed to open Claude transcript '{}'", path.display()))?;
    let reader = BufReader::new(file);
    let mut messages = Vec::new();
    let mut latest_plan_steps = Vec::new();
    let mut extra_artifacts = Vec::new();
    let mut seq = 0usize;

    for line in reader.lines().flatten() {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "user" && kind != "assistant" {
            continue;
        }
        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_to_unix)
            .unwrap_or(0);
        let content_val = v.pointer("/message/content");
        let raw_text = extract_flexible_content(content_val);
        let text = if kind == "user" {
            strip_claude_ide_tags(&raw_text)
        } else {
            raw_text
        };
        let thinking = extract_thinking_block(content_val);
        let mut tool_calls = Vec::new();

        if kind == "assistant"
            && let Some(arr) = content_val.and_then(Value::as_array)
        {
            for (ti, item) in arr.iter().enumerate() {
                if item.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input_val = item.get("input");
                if matches!(name.as_str(), "TodoWrite" | "todo_write" | "update_plan" | "update_steps")
                    && let Some(steps) = extract_plan_steps_from_tool_args(input_val)
                {
                    latest_plan_steps = steps;
                }
                // Detect Claude plan markdown files written to `~/.claude/plans/*.md`.
                if matches!(name.as_str(), "Write" | "Edit" | "write_file")
                    && let Some(fp) = input_val
                        .and_then(|inp| inp.get("file_path").or_else(|| inp.get("path")))
                        .and_then(Value::as_str)
                {
                    let candidate = PathBuf::from(fp);
                    let lower = fp.to_ascii_lowercase().replace('\\', "/");
                    if candidate.is_file()
                        && lower.ends_with(".md")
                        && (lower.contains("/.claude/plans/") || lower.ends_with(".plan.md"))
                    {
                        extra_artifacts.push(candidate);
                    }
                }
                let args_str = input_val.map(Value::to_string).unwrap_or_default();
                tool_calls.push(PersistedToolCall {
                    id: item
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("cld-tc-{seq}-{ti}")),
                    name,
                    arguments_json: truncate_chars(&args_str, MAX_IMPORTED_TOOL_ARGS_CHARS),
                    status: "completed".to_string(),
                    output: None,
                });
            }
        }

        let clean = text.trim();
        if clean.is_empty() && tool_calls.is_empty() {
            continue;
        }
        if kind == "user" {
            if clean.is_empty() {
                continue;
            }
            seq += 1;
            messages.push(PersistedMessage {
                id: format!("cld-u-{seq}"),
                role: PersistedMessageRole::User,
                content: clean.to_string(),
                thinking: None,
                tool_calls: Vec::new(),
                attachments: Vec::new(),
                timestamp_unix: ts,
            });
        } else {
            append_or_coalesce_assistant_with_tools(
                &mut messages,
                clean,
                thinking.as_deref(),
                tool_calls,
                ts,
                &mut seq,
                "cld",
            );
        }
    }
    Ok((messages, latest_plan_steps, extra_artifacts))
}

fn strip_claude_ide_tags(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for tag in ["ide_opened_file", "ide_selection", "system-reminder"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(start) = s.find(&open) {
            if let Some(rel_end) = s[start..].find(&close) {
                let end = start + rel_end + close.len();
                s.replace_range(start..end, "");
            } else {
                break;
            }
        }
    }
    s.trim().to_string()
}

// =============================================================================
// Source 4: Cursor (`%APPDATA%/Cursor/User/globalStorage/state.vscdb`)
// =============================================================================

fn scan_cursor_sessions(config_dir: &Path, limit: usize) -> Vec<ExternalChatSessionSummary> {
    let db_path = config_dir
        .join("Cursor")
        .join("User")
        .join("globalStorage")
        .join("state.vscdb");
    let Ok(conn) = open_sqlite_readonly(&db_path) else {
        return Vec::new();
    };

    // Build authoritative `composerId -> workspace folder(s)` index from Cursor `workspaceStorage`.
    let ws_index = build_cursor_composer_workspace_index(config_dir);

    // Fast B-tree primary-key range scan on `cursorDiskKV` (`composerData:*`) skipping empty stubs.
    let sql = "SELECT key, value FROM cursorDiskKV \
               WHERE key >= 'composerData:' AND key < 'composerData;' AND length(value) > 450";
    let mut results = Vec::new();
    if let Ok(mut stmt) = conn.prepare(sql)
        && let Ok(rows) = stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let val: String = row.get(1)?;
            Ok((key, val))
        })
    {
        for row in rows.flatten() {
            let (_key, raw) = row;
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let hdr_count = v
                .get("fullConversationHeadersOnly")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            if hdr_count == 0 {
                continue;
            }
            let cid = v
                .get("composerId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if cid.is_empty() {
                continue;
            }
            let updated_ms = v
                .get("lastUpdatedAt")
                .or_else(|| v.get("createdAt"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let updated_unix = normalize_unix_secs(updated_ms);
            let name = v
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Cursor Chat {}", &cid[..cid.len().min(8)]));
            let subtitle = v
                .get("subtitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let mut ws_paths = ws_index.get(&cid).cloned().unwrap_or_default();
            if ws_paths.is_empty() {
                ws_paths = extract_cursor_workspace_hints(&v);
            } else {
                for hint in extract_cursor_workspace_hints(&v) {
                    if !ws_paths.contains(&hint) {
                        ws_paths.push(hint);
                    }
                }
            }
            results.push(ExternalChatSessionSummary {
                id: format!("{}:{cid}", ExternalHistorySource::Cursor.id()),
                native_session_id: cid.clone(),
                source: ExternalHistorySource::Cursor,
                title: truncate_chars(&name, 90),
                preview: truncate_chars(subtitle, 160),
                workspace_paths: ws_paths,
                git_branch: None,
                model: v
                    .pointer("/modelConfig/modelName")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                updated_at_unix: updated_unix,
                message_count_hint: (hdr_count / 2).max(1),
                artifact_paths: Vec::new(),
                locator: ExternalSessionLocator::CursorGlobalDb {
                    db_path: db_path.clone(),
                    composer_id: cid,
                },
            });
        }
    }

    results.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
    results.truncate(limit);
    results
}

fn build_cursor_composer_workspace_index(config_dir: &Path) -> HashMap<String, Vec<PathBuf>> {
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let ws_storage = config_dir.join("Cursor").join("User").join("workspaceStorage");
    let Ok(entries) = fs::read_dir(&ws_storage) else {
        return index;
    };

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let ws_json_path = dir.join("workspace.json");
        let state_db_path = dir.join("state.vscdb");
        if !ws_json_path.is_file() || !state_db_path.is_file() {
            continue;
        }
        let Ok(ws_raw) = fs::read_to_string(&ws_json_path) else {
            continue;
        };
        let Ok(ws_val) = serde_json::from_str::<Value>(&ws_raw) else {
            continue;
        };
        let mut roots = Vec::new();
        if let Some(folder_uri) = ws_val.get("folder").and_then(Value::as_str) {
            let p = decode_file_uri_or_path(folder_uri);
            if !p.as_os_str().is_empty() {
                roots.push(p);
            }
        }
        if let Some(ws_uri) = ws_val.get("workspace").and_then(Value::as_str) {
            let p = decode_file_uri_or_path(ws_uri);
            if !p.as_os_str().is_empty() {
                roots.push(p);
            }
        }
        let expanded = expand_workspace_paths(roots);
        if expanded.is_empty() {
            continue;
        }

        let Ok(conn) = open_sqlite_readonly(&state_db_path) else {
            continue;
        };
        let raw_comp: Option<String> = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = 'composer.composerData'",
                [],
                |r| r.get(0),
            )
            .ok();
        let Some(raw_comp) = raw_comp else {
            continue;
        };
        let Ok(comp_val) = serde_json::from_str::<Value>(&raw_comp) else {
            continue;
        };
        let Some(composers) = comp_val.get("allComposers").and_then(Value::as_array) else {
            continue;
        };
        for item in composers {
            if let Some(cid) = item.get("composerId").and_then(Value::as_str)
                && !cid.is_empty()
            {
                let target = index.entry(cid.to_string()).or_default();
                for root in &expanded {
                    if !target.contains(root) {
                        target.push(root.clone());
                    }
                }
            }
        }
    }
    index
}

fn extract_cursor_workspace_hints(v: &Value) -> Vec<PathBuf> {
    let mut dirs_seen = Vec::new();
    if let Some(arr) = v.pointer("/context/folderSelections").and_then(Value::as_array) {
        for f in arr {
            if let Some(uri) = f.pointer("/uri/fsPath").or_else(|| f.pointer("/uri/path")).and_then(Value::as_str) {
                let p = decode_file_uri_or_path(uri);
                if !p.as_os_str().is_empty() && !dirs_seen.contains(&p) {
                    dirs_seen.push(p);
                }
            }
        }
    }
    if dirs_seen.is_empty()
        && let Some(arr) = v.pointer("/context/fileSelections").and_then(Value::as_array)
    {
        for f in arr.iter().take(4) {
            if let Some(uri) = f.pointer("/uri/fsPath").or_else(|| f.pointer("/uri/path")).and_then(Value::as_str) {
                let p = decode_file_uri_or_path(uri);
                if let Some(parent) = p.parent()
                    && !dirs_seen.iter().any(|existing| existing == parent)
                {
                    dirs_seen.push(parent.to_path_buf());
                }
            }
        }
    }
    if dirs_seen.is_empty()
        && let Some(arr) = v.get("newlyCreatedFiles").and_then(Value::as_array)
    {
        for f in arr.iter().take(3) {
            if let Some(uri) = f.pointer("/uri/fsPath").or_else(|| f.pointer("/uri/path")).and_then(Value::as_str) {
                let p = decode_file_uri_or_path(uri);
                if let Some(parent) = p.parent()
                    && !dirs_seen.iter().any(|existing| existing == parent)
                {
                    dirs_seen.push(parent.to_path_buf());
                }
            }
        }
    }
    dirs_seen
}

fn load_cursor_composer_data(
    db_path: &Path,
    composer_id: &str,
) -> Result<(Vec<PersistedMessage>, Vec<PlanStep>, Vec<PathBuf>)> {
    let conn = open_sqlite_readonly(db_path)
        .with_context(|| format!("failed to open Cursor DB '{}'", db_path.display()))?;
    let key = format!("composerData:{composer_id}");
    let raw: String = conn
        .query_row(
            "SELECT value FROM cursorDiskKV WHERE key = ?1",
            [&key],
            |r| r.get(0),
        )
        .context("Cursor composer entry not found")?;
    let val: Value = serde_json::from_str(&raw)?;
    let headers = val
        .get("fullConversationHeadersOnly")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let base_ts = normalize_unix_secs(
        val.get("createdAt")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );

    let mut latest_plan_steps = extract_plan_steps_from_tool_args(Some(&val)).unwrap_or_default();
    let mut extra_artifacts: Vec<PathBuf> = Vec::new();
    collect_cursor_plan_paths_from_value(&val, &mut extra_artifacts);

    let mut stmt = conn.prepare("SELECT value FROM cursorDiskKV WHERE key = ?1")?;
    let mut messages = Vec::new();
    let mut seq = 0usize;

    for hdr in headers {
        let Some(bid) = hdr.get("bubbleId").and_then(Value::as_str) else {
            continue;
        };
        let bkey = format!("bubbleId:{composer_id}:{bid}");
        let Ok(braw) = stmt.query_row([&bkey], |r| r.get::<_, String>(0)) else {
            continue;
        };
        let Ok(bv) = serde_json::from_str::<Value>(&braw) else {
            continue;
        };
        let btype = bv.get("type").and_then(Value::as_i64).unwrap_or(0);
        let mut text = bv
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if text.is_empty()
            && let Some(rt) = bv.get("richText")
        {
            text = extract_cursor_richtext_plain(rt);
        }
        let thinking = bv
            .pointer("/thinking/text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut tool_calls = Vec::new();
        if let Some(tfd) = bv.get("toolFormerData").filter(|v| v.is_object()) {
            let tname = tfd
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let raw_args = tfd.get("rawArgs").or_else(|| tfd.get("params"));
            if matches!(
                tname.as_str(),
                "todo_write" | "update_todos" | "TodoWrite" | "update_plan" | "create_plan"
            ) && let Some(steps) = extract_plan_steps_from_tool_args(raw_args)
            {
                latest_plan_steps = steps;
            }
            collect_cursor_plan_paths_from_value(tfd, &mut extra_artifacts);
            let args_str = raw_args
                .map(|a| {
                    if let Some(s) = a.as_str() {
                        s.to_string()
                    } else {
                        a.to_string()
                    }
                })
                .unwrap_or_default();
            tool_calls.push(PersistedToolCall {
                id: tfd
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("cur-tc-{seq}")),
                name: tname,
                arguments_json: truncate_chars(&args_str, MAX_IMPORTED_TOOL_ARGS_CHARS),
                status: tfd
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
                    .to_string(),
                output: None,
            });
        }

        if text.is_empty() && tool_calls.is_empty() {
            continue;
        }
        let ts = bv
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_to_unix)
            .unwrap_or(base_ts);
        if btype == 1 {
            if text.is_empty() {
                continue;
            }
            seq += 1;
            messages.push(PersistedMessage {
                id: format!("cur-u-{seq}"),
                role: PersistedMessageRole::User,
                content: text,
                thinking: None,
                tool_calls: Vec::new(),
                attachments: Vec::new(),
                timestamp_unix: ts,
            });
        } else if btype == 2 {
            append_or_coalesce_assistant_with_tools(
                &mut messages,
                &text,
                thinking,
                tool_calls,
                ts,
                &mut seq,
                "cur",
            );
        }
    }
    Ok((messages, latest_plan_steps, extra_artifacts))
}

// =============================================================================
// Source 5: OpenCode (`~/.local/share/opencode/opencode.db`)
// =============================================================================

fn scan_opencode_sessions(home: &Path, limit: usize) -> Vec<ExternalChatSessionSummary> {
    let db_path = home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    let Ok(conn) = open_sqlite_readonly(&db_path) else {
        return Vec::new();
    };
    let sql = "SELECT id, title, directory, model, time_updated \
               FROM session \
               WHERE time_archived IS NULL AND COALESCE(parent_id, '') = '' \
               ORDER BY time_updated DESC \
               LIMIT ?1";
    let mut results = Vec::new();
    if let Ok(mut stmt) = conn.prepare(sql)
        && let Ok(rows) = stmt.query_map([limit as i64], |row| {
            let id: String = row.get(0)?;
            let title: String = row.get(1).unwrap_or_default();
            let directory: String = row.get(2).unwrap_or_default();
            let model: Option<String> = row.get(3).ok().flatten();
            let time_updated: i64 = row.get(4).unwrap_or(0);
            Ok((id, title, directory, model, time_updated))
        })
    {
        for row in rows.flatten() {
            let (id, title, directory, model, time_updated) = row;
            let clean_title = if title.trim().is_empty() {
                format!("OpenCode {}", &id[..id.len().min(10)])
            } else {
                title.trim().to_string()
            };
            let ws_paths = if directory.trim().is_empty() {
                Vec::new()
            } else {
                vec![PathBuf::from(directory.trim())]
            };
            results.push(ExternalChatSessionSummary {
                id: format!("{}:{id}", ExternalHistorySource::OpenCode.id()),
                native_session_id: id.clone(),
                source: ExternalHistorySource::OpenCode,
                title: truncate_chars(&clean_title, 90),
                preview: truncate_chars(&clean_title, 160),
                workspace_paths: ws_paths,
                git_branch: None,
                model: model.filter(|m| !m.trim().is_empty()),
                updated_at_unix: normalize_unix_secs(time_updated.max(0) as u64),
                message_count_hint: 4,
                artifact_paths: Vec::new(),
                locator: ExternalSessionLocator::OpenCodeDb {
                    db_path: db_path.clone(),
                    session_id: id,
                },
            });
        }
    }
    results
}

fn load_opencode_session_data(
    db_path: &Path,
    session_id: &str,
) -> Result<(Vec<PersistedMessage>, Vec<PlanStep>)> {
    let conn = open_sqlite_readonly(db_path)
        .with_context(|| format!("failed to open OpenCode DB '{}'", db_path.display()))?;

    let mut msg_roles: Vec<(String, PersistedMessageRole, u64)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, data, time_created FROM message WHERE session_id = ?1 ORDER BY time_created ASC",
        )?;
        let rows = stmt.query_map([session_id], |row| {
            let id: String = row.get(0)?;
            let data: String = row.get(1)?;
            let tc: i64 = row.get(2).unwrap_or(0);
            Ok((id, data, tc))
        })?;
        for row in rows.flatten() {
            let (mid, data, tc) = row;
            let Ok(v) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            let role = match v.get("role").and_then(Value::as_str).unwrap_or("") {
                "user" => PersistedMessageRole::User,
                "assistant" => PersistedMessageRole::Assistant,
                _ => continue,
            };
            msg_roles.push((mid, role, normalize_unix_secs(tc.max(0) as u64)));
        }
    }

    let mut parts_by_msg: HashMap<String, Vec<String>> = HashMap::new();
    let mut reasoning_by_msg: HashMap<String, Vec<String>> = HashMap::new();
    let mut tools_by_msg: HashMap<String, Vec<PersistedToolCall>> = HashMap::new();
    let mut latest_plan_steps: Vec<PlanStep> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY time_created ASC",
        )?;
        let rows = stmt.query_map([session_id], |row| {
            let mid: String = row.get(0)?;
            let data: String = row.get(1)?;
            Ok((mid, data))
        })?;
        for (pi, row) in rows.flatten().enumerate() {
            let (mid, data) = row;
            let Ok(v) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            match v.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = v.get("text").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        parts_by_msg
                            .entry(mid)
                            .or_default()
                            .push(t.trim().to_string());
                    }
                }
                "reasoning" => {
                    if let Some(t) = v
                        .get("text")
                        .or_else(|| v.get("reasoning"))
                        .and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        reasoning_by_msg
                            .entry(mid)
                            .or_default()
                            .push(t.trim().to_string());
                    }
                }
                "tool" | "tool-invocation" => {
                    let tname = v
                        .get("tool")
                        .or_else(|| v.get("toolName"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let raw_input = v.pointer("/state/input").or_else(|| v.get("args"));
                    if matches!(tname.as_str(), "todowrite" | "todo_write" | "update_plan")
                        && let Some(steps) = extract_plan_steps_from_tool_args(raw_input)
                    {
                        latest_plan_steps = steps;
                    }
                    let args_str = raw_input.map(Value::to_string).unwrap_or_default();
                    tools_by_msg
                        .entry(mid)
                        .or_default()
                        .push(PersistedToolCall {
                            id: v
                                .get("callID")
                                .or_else(|| v.get("toolCallId"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("oc-tc-{pi}")),
                            name: tname,
                            arguments_json: truncate_chars(&args_str, MAX_IMPORTED_TOOL_ARGS_CHARS),
                            status: "completed".to_string(),
                            output: None,
                        });
                }
                _ => {}
            }
        }
    }

    let mut messages = Vec::new();
    let mut seq = 0usize;
    for (mid, role, ts) in msg_roles {
        let parts = parts_by_msg.remove(&mid).unwrap_or_default();
        let reasoning = reasoning_by_msg.remove(&mid).unwrap_or_default();
        let tools = tools_by_msg.remove(&mid).unwrap_or_default();
        let text = parts.join("\n\n");
        let thinking = (!reasoning.is_empty()).then(|| reasoning.join("\n\n"));
        if text.trim().is_empty() && tools.is_empty() {
            continue;
        }
        if role == PersistedMessageRole::Assistant {
            append_or_coalesce_assistant_with_tools(
                &mut messages,
                &text,
                thinking.as_deref(),
                tools,
                ts,
                &mut seq,
                "oc",
            );
        } else if !text.trim().is_empty() {
            seq += 1;
            messages.push(PersistedMessage {
                id: format!("oc-u-{seq}"),
                role,
                content: text,
                thinking: None,
                tool_calls: Vec::new(),
                attachments: Vec::new(),
                timestamp_unix: ts,
            });
        }
    }
    Ok((messages, latest_plan_steps))
}

// =============================================================================
// Source 6: Gemini CLI (`~/.gemini/tmp/*/chats/session-*.json` + `logs.json`)
// =============================================================================

fn scan_gemini_cli_sessions(home: &Path, limit: usize) -> Vec<ExternalChatSessionSummary> {
    let tmp_root = home.join(".gemini").join("tmp");
    let Ok(proj_dirs) = fs::read_dir(&tmp_root) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for entry in proj_dirs.flatten() {
        let proj_dir = entry.path();
        if !proj_dir.is_dir() {
            continue;
        }
        let proj_root = fs::read_to_string(proj_dir.join(".project_root"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let chats_dir = proj_dir.join("chats");
        if let Ok(chat_files) = fs::read_dir(&chats_dir) {
            for cf in chat_files.flatten() {
                let p = cf.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(msgs) = load_gemini_session_messages(&p)
                    && !msgs.is_empty()
                {
                    let native_id = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gemini")
                        .to_string();
                    let preview = first_user_preview(&msgs);
                    let title = if preview.is_empty() {
                        format!("Gemini CLI {native_id}")
                    } else {
                        truncate_chars(&preview, 76)
                    };
                    results.push(ExternalChatSessionSummary {
                        id: format!("{}:{native_id}", ExternalHistorySource::GeminiCli.id()),
                        native_session_id: native_id,
                        source: ExternalHistorySource::GeminiCli,
                        title,
                        preview: truncate_chars(&preview, 160),
                        workspace_paths: proj_root.clone().into_iter().collect(),
                        git_branch: None,
                        model: None,
                        updated_at_unix: file_mtime_unix(&p),
                        message_count_hint: msgs.len(),
                        artifact_paths: Vec::new(),
                        locator: ExternalSessionLocator::GeminiSession { path: p },
                    });
                }
            }
        }
    }
    results.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
    results.truncate(limit);
    results
}

fn load_gemini_session_messages(path: &Path) -> Result<Vec<PersistedMessage>> {
    let raw = fs::read_to_string(path)?;
    let val: Value = serde_json::from_str(&raw)?;
    let arr = val
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(items) = arr else {
        return Ok(Vec::new());
    };
    let mtime = file_mtime_unix(path);
    let mut messages = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let kind = item
            .get("type")
            .or_else(|| item.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let role = match kind {
            "user" => PersistedMessageRole::User,
            "gemini" | "model" | "assistant" => PersistedMessageRole::Assistant,
            _ => continue,
        };
        let text = extract_flexible_content(item.get("content").or_else(|| item.get("message")));
        let thinking = item.get("thoughts").and_then(|th| {
            if let Some(s) = th.as_str() {
                let t = s.trim();
                (!t.is_empty()).then(|| truncate_chars(t, MAX_IMPORTED_THINKING_CHARS))
            } else if let Some(arr) = th.as_array() {
                let parts: Vec<String> = arr
                    .iter()
                    .filter_map(|x| {
                        x.as_str()
                            .or_else(|| x.get("description").and_then(Value::as_str))
                            .or_else(|| x.get("text").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .collect();
                (!parts.is_empty())
                    .then(|| truncate_chars(&parts.join("\n"), MAX_IMPORTED_THINKING_CHARS))
            } else {
                None
            }
        });
        let mut tool_calls = Vec::new();
        if let Some(tcs) = item.get("toolCalls").and_then(Value::as_array) {
            for (ti, tc) in tcs.iter().enumerate() {
                let tname = tc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let args_str = tc
                    .get("args")
                    .or_else(|| tc.get("arguments"))
                    .map(Value::to_string)
                    .unwrap_or_default();
                tool_calls.push(PersistedToolCall {
                    id: tc
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("gem-tc-{i}-{ti}")),
                    name: tname,
                    arguments_json: truncate_chars(&args_str, MAX_IMPORTED_TOOL_ARGS_CHARS),
                    status: "completed".to_string(),
                    output: None,
                });
            }
        }
        if text.trim().is_empty() && tool_calls.is_empty() {
            continue;
        }
        let ts = item
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_to_unix)
            .unwrap_or(mtime);
        messages.push(PersistedMessage {
            id: format!("gem-{i}"),
            role,
            content: text.trim().to_string(),
            thinking,
            tool_calls,
            attachments: Vec::new(),
            timestamp_unix: ts,
        });
    }
    Ok(messages)
}

fn load_markdown_file_messages(path: &Path) -> Result<Vec<PersistedMessage>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read markdown file '{}'", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![PersistedMessage {
        id: "md-0".to_string(),
        role: PersistedMessageRole::User,
        content: truncate_chars(trimmed, 128_000),
        thinking: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        timestamp_unix: file_mtime_unix(path),
    }])
}

// =============================================================================
// Shared Utilities
// =============================================================================

fn open_sqlite_readonly(path: &Path) -> Result<Connection> {
    if !path.is_file() {
        bail!("sqlite file does not exist");
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(Duration::from_millis(200));
    Ok(conn)
}

fn append_thinking_bounded(slot: &mut Option<String>, addition: &str) {
    let clean = addition.trim();
    if clean.is_empty() {
        return;
    }
    match slot {
        Some(existing) => {
            if existing.chars().count() >= MAX_IMPORTED_THINKING_CHARS {
                return;
            }
            if !existing.is_empty() {
                existing.push_str("\n\n");
            }
            let remaining = MAX_IMPORTED_THINKING_CHARS.saturating_sub(existing.chars().count());
            if remaining > 0 {
                existing.push_str(&truncate_chars(clean, remaining));
            }
        }
        None => {
            *slot = Some(truncate_chars(clean, MAX_IMPORTED_THINKING_CHARS));
        }
    }
}

fn append_or_coalesce_assistant(
    messages: &mut Vec<PersistedMessage>,
    text: &str,
    thinking: Option<&str>,
    ts: u64,
    seq: &mut usize,
    prefix: &str,
) {
    append_or_coalesce_assistant_with_tools(messages, text, thinking, Vec::new(), ts, seq, prefix);
}

fn append_or_coalesce_assistant_with_tools(
    messages: &mut Vec<PersistedMessage>,
    text: &str,
    thinking: Option<&str>,
    tool_calls: Vec<PersistedToolCall>,
    ts: u64,
    seq: &mut usize,
    prefix: &str,
) {
    if let Some(last) = messages.last_mut()
        && last.role == PersistedMessageRole::Assistant
    {
        if !text.is_empty() {
            if !last.content.is_empty() {
                last.content.push_str("\n\n");
            }
            last.content.push_str(text);
        }
        if let Some(th) = thinking {
            append_thinking_bounded(&mut last.thinking, th);
        }
        last.tool_calls.extend(tool_calls);
        if ts > 0 {
            last.timestamp_unix = ts;
        }
        return;
    }
    *seq += 1;
    messages.push(PersistedMessage {
        id: format!("{prefix}-a-{seq}"),
        role: PersistedMessageRole::Assistant,
        content: text.to_string(),
        thinking: thinking.map(|t| truncate_chars(t, MAX_IMPORTED_THINKING_CHARS)),
        tool_calls,
        attachments: Vec::new(),
        timestamp_unix: ts,
    });
}

fn sort_artifact_paths_by_priority(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| {
        let rank = |p: &Path| -> u8 {
            let lower = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if lower.contains("plan") {
                0
            } else if lower.contains("walkthrough") {
                1
            } else if lower.contains("task") {
                2
            } else if lower.contains("audit") || lower.contains("report") || lower.contains("review") {
                3
            } else {
                4
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
}

fn load_external_artifact_from_path(art_path: &Path) -> Option<ExternalChatArtifact> {
    let raw = fs::read_to_string(art_path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = art_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact.md")
        .to_string();
    let (kind, title) = infer_artifact_kind_and_title(&name, trimmed);
    let (summary, request_feedback, meta_ts) = read_artifact_companion_metadata(art_path);
    let content = if trimmed.chars().count() > MAX_IMPORTED_ARTIFACT_CHARS {
        truncate_chars(trimmed, MAX_IMPORTED_ARTIFACT_CHARS)
    } else {
        trimmed.to_string()
    };
    let updated_at_unix = meta_ts.unwrap_or_else(|| file_mtime_unix(art_path));
    Some(ExternalChatArtifact {
        name,
        title,
        kind,
        content,
        path: Some(art_path.to_path_buf()),
        summary,
        request_feedback,
        updated_at_unix,
    })
}

fn infer_artifact_kind_and_title(name: &str, content: &str) -> (TaskArtifactKind, String) {
    let lower = name.to_ascii_lowercase();
    let kind = if lower.contains("plan") || lower.ends_with(".plan.md") {
        TaskArtifactKind::Plan
    } else if lower.contains("diff") {
        TaskArtifactKind::DiffSummary
    } else if lower.contains("test") || lower.contains("verify") || lower.contains("log") {
        TaskArtifactKind::TestLog
    } else if lower.contains("walkthrough")
        || lower.contains("audit")
        || lower.contains("report")
        || lower.contains("review")
        || lower.contains("summary")
    {
        TaskArtifactKind::Report
    } else {
        TaskArtifactKind::Custom
    };

    // Extract optional Markdown H1 heading (skipping YAML frontmatter if present).
    let mut lines = content.lines().peekable();
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        for l in lines.by_ref() {
            if l.trim() == "---" {
                break;
            }
        }
    }
    let h1 = lines.take(15).find_map(|line| {
        let t = line.trim();
        t.strip_prefix("# ")
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(|h| truncate_chars(h, 80))
    });

    let title = match h1 {
        Some(heading) if !heading.eq_ignore_ascii_case(name) => format!("{name} — {heading}"),
        _ => name.to_string(),
    };
    (kind, title)
}

fn read_artifact_companion_metadata(art_path: &Path) -> (Option<String>, bool, Option<u64>) {
    let meta_path = PathBuf::from(format!("{}.metadata.json", art_path.display()));
    let Ok(raw) = fs::read_to_string(&meta_path) else {
        return (None, false, None);
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (None, false, None);
    };
    let summary = val
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let request_feedback = val
        .get("requestFeedback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let updated_at = val
        .get("updatedAt")
        .and_then(Value::as_str)
        .and_then(parse_iso_timestamp_to_unix);
    (summary, request_feedback, updated_at)
}

fn extract_plan_steps_from_tool_args(raw: Option<&Value>) -> Option<Vec<PlanStep>> {
    let val = raw?;
    let owned: Value;
    let obj_val = if let Some(s) = val.as_str() {
        owned = serde_json::from_str(s).ok()?;
        &owned
    } else {
        val
    };

    let arr = obj_val
        .get("steps")
        .or_else(|| obj_val.get("plan"))
        .or_else(|| obj_val.get("todos"))
        .and_then(Value::as_array)
        .or_else(|| obj_val.as_array())?;

    let mut out = Vec::new();
    for (ix, item) in arr.iter().take(48).enumerate() {
        let title = item
            .get("title")
            .or_else(|| item.get("step"))
            .or_else(|| item.get("content"))
            .or_else(|| item.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(title) = title else {
            continue;
        };
        let status_raw = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .to_ascii_lowercase();
        let status = match status_raw.as_str() {
            "done" | "completed" | "complete" => PlanStepStatus::Done,
            "in_progress" | "in-progress" | "running" | "active" => PlanStepStatus::InProgress,
            "failed" | "error" => PlanStepStatus::Failed,
            "skipped" | "cancelled" | "canceled" => PlanStepStatus::Skipped,
            _ => PlanStepStatus::Pending,
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("step-{}", ix + 1));
        out.push(PlanStep {
            id,
            title: title.to_string(),
            status,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

fn parse_markdown_checklist_steps(md: &str) -> Vec<PlanStep> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in md.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let rest = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .map(str::trim_start);
        let Some(after_bullet) = rest else {
            continue;
        };
        let (status, body) = if let Some(b) = after_bullet
            .strip_prefix("[x] ")
            .or_else(|| after_bullet.strip_prefix("[X] "))
        {
            (PlanStepStatus::Done, b)
        } else if let Some(b) = after_bullet.strip_prefix("[/] ") {
            (PlanStepStatus::InProgress, b)
        } else if let Some(b) = after_bullet.strip_prefix("[-] ") {
            (PlanStepStatus::Skipped, b)
        } else if let Some(b) = after_bullet.strip_prefix("[ ] ") {
            (PlanStepStatus::Pending, b)
        } else {
            continue;
        };
        let clean = body.trim();
        if !clean.is_empty() {
            out.push(PlanStep {
                id: format!("md-step-{}", out.len() + 1),
                title: clean.to_string(),
                status,
            });
            if out.len() >= 40 {
                break;
            }
        }
    }
    out
}

fn extract_cursor_richtext_plain(val: &Value) -> String {
    fn collect_text(v: &Value, parts: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                    collect_text(&parsed, parts);
                } else if !s.trim().is_empty() {
                    parts.push(s.trim().to_string());
                }
            }
            Value::Object(map) => {
                if let Some(t) = map.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    parts.push(t.to_string());
                }
                if let Some(root) = map.get("root") {
                    collect_text(root, parts);
                }
                if let Some(children) = map.get("children").and_then(Value::as_array) {
                    for child in children {
                        collect_text(child, parts);
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_text(item, parts);
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    collect_text(val, &mut parts);
    parts.join(" ").trim().to_string()
}

fn collect_cursor_plan_paths_from_value(val: &Value, out: &mut Vec<PathBuf>) {
    fn maybe_push_plan_path(raw: &str, out: &mut Vec<PathBuf>) {
        let p = decode_file_uri_or_path(raw);
        let lower = p.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
        if (lower.ends_with(".plan.md") || lower.contains("/.cursor/plans/"))
            && p.is_file()
            && !out.contains(&p)
        {
            out.push(p);
        }
    }

    for ptr in ["/planUri", "/planFilePath", "/planPath", "/uri/fsPath", "/uri/path"] {
        if let Some(s) = val.pointer(ptr).and_then(Value::as_str) {
            maybe_push_plan_path(s, out);
        }
    }
    if let Some(arr) = val.get("newlyCreatedFiles").and_then(Value::as_array) {
        for f in arr {
            if let Some(uri) = f
                .pointer("/uri/fsPath")
                .or_else(|| f.pointer("/uri/path"))
                .and_then(Value::as_str)
            {
                maybe_push_plan_path(uri, out);
            }
        }
    }
    if let Some(raw_args) = val
        .get("rawArgs")
        .or_else(|| val.get("params"))
        .or_else(|| val.get("result"))
        .and_then(Value::as_str)
        && let Ok(parsed) = serde_json::from_str::<Value>(raw_args)
    {
        for key in ["planFilePath", "filePath", "path", "planUri", "uri"] {
            if let Some(s) = parsed.get(key).and_then(Value::as_str) {
                maybe_push_plan_path(s, out);
            }
        }
    }
}

fn extract_flexible_content(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    parts.push(s.trim().to_string());
                }
                continue;
            }
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                item_type,
                "" | "text" | "input_text" | "output_text" | "markdown"
            ) && let Some(t) = item.get("text").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                parts.push(t.trim().to_string());
            }
        }
        return parts.join("\n\n");
    }
    String::new()
}

fn extract_thinking_block(val: Option<&Value>) -> Option<String> {
    let arr = val?.as_array()?;
    let mut parts = Vec::new();
    for item in arr {
        if item.get("type").and_then(Value::as_str) == Some("thinking")
            && let Some(t) = item
                .get("thinking")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
            && !t.trim().is_empty()
        {
            parts.push(t.trim().to_string());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn parse_uri_json_array(raw: &str) -> Vec<PathBuf> {
    let Ok(arr) = serde_json::from_str::<Vec<String>>(raw) else {
        return Vec::new();
    };
    arr.into_iter()
        .map(|s| decode_file_uri_or_path(&s))
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

/// Expands `.code-workspace` / `.tylos-workspace` manifest paths into their constituent folder
/// roots so sessions opened via a multi-root workspace match both the workspace and its folders.
fn expand_workspace_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |p: PathBuf| {
        let key = normalize_path_key(&p);
        if !key.is_empty() && seen.insert(key) {
            out.push(p);
        }
    };

    for path in paths {
        let is_ws_file = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                e.eq_ignore_ascii_case("code-workspace")
                    || e.eq_ignore_ascii_case("tylos-workspace")
            });
        if is_ws_file && path.is_file() {
            let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
            let mut expanded_any = false;
            if let Ok(raw) = fs::read_to_string(&path) {
                let clean = strip_jsonc_comments_and_trailing_commas(&raw);
                if let Ok(val) = serde_json::from_str::<Value>(&clean)
                    && let Some(folders) = val.get("folders").and_then(Value::as_array)
                {
                    for f in folders {
                        if let Some(rel) = f.get("path").and_then(Value::as_str) {
                            let resolved = {
                                let candidate = PathBuf::from(rel);
                                if candidate.is_absolute() {
                                    candidate
                                } else {
                                    base_dir.join(candidate)
                                }
                            };
                            push_unique(resolved);
                            expanded_any = true;
                        }
                    }
                }
            }
            if !expanded_any {
                push_unique(base_dir.to_path_buf());
            }
        } else {
            push_unique(path);
        }
    }
    out
}

fn decode_file_uri_or_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("file:///") {
        let decoded = percent_decode_utf8(rest);
        // On Windows `file:///d%3A/Foo` -> `d:/Foo`; on Unix preserve leading `/`.
        #[cfg(windows)]
        {
            return PathBuf::from(decoded.replace('/', "\\"));
        }
        #[cfg(not(windows))]
        {
            return PathBuf::from(format!("/{decoded}"));
        }
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        return PathBuf::from(percent_decode_utf8(rest));
    }
    PathBuf::from(trimmed)
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Pure in-memory lexical path normalization (ZERO filesystem syscalls).
/// Strips Windows verbatim prefixes (`\\?\`, `\\?\UNC\`), normalizes slashes,
/// resolves `.` / `..` segments, trims trailing `/`, and lowercases on Windows.
fn normalize_path_key(path: &Path) -> String {
    let raw_cow = path.to_string_lossy();
    let mut raw = raw_cow.as_ref().trim();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        let normalized = format!("//{}", unc.replace('\\', "/"));
        let trimmed = normalized.trim_end_matches('/');
        #[cfg(windows)]
        return trimmed.to_ascii_lowercase();
        #[cfg(not(windows))]
        return trimmed.to_string();
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        raw = stripped;
    }
    let replaced = raw.replace('\\', "/");
    let has_leading_slash = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(last) = parts.last()
                && !last.ends_with(':')
                && *last != ".."
            {
                parts.pop();
                continue;
            }
        }
        parts.push(seg);
    }
    let mut joined = if has_leading_slash {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    };
    while joined.len() > 1 && joined.ends_with('/') {
        joined.pop();
    }
    #[cfg(windows)]
    {
        joined.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        joined
    }
}

fn paths_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_prefix = format!("{a}/");
    let b_prefix = format!("{b}/");
    a.starts_with(&b_prefix) || b.starts_with(&a_prefix)
}

fn collect_files_recursive(
    dir: &Path,
    ext_filter: &str,
    max_depth: usize,
    out: &mut Vec<(u64, PathBuf)>,
) {
    if max_depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_recursive(&p, ext_filter, max_depth - 1, out);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(ext_filter))
        {
            out.push((file_mtime_unix(&p), p));
        }
    }
}

fn file_mtime_unix(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn normalize_unix_secs(raw: u64) -> u64 {
    if raw > 10_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

/// Lightweight ISO-8601 / SQLite UTC timestamp parser (`YYYY-MM-DD[T ]HH:MM:SS...`) -> Unix seconds.
pub fn parse_iso_timestamp_to_unix(s: &str) -> Option<u64> {
    let bytes = s.trim().as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year: i64 = std::str::from_utf8(&bytes[0..4]).ok()?.parse().ok()?;
    let month: i64 = std::str::from_utf8(&bytes[5..7]).ok()?.parse().ok()?;
    let day: i64 = std::str::from_utf8(&bytes[8..10]).ok()?.parse().ok()?;
    let hour: i64 = std::str::from_utf8(&bytes[11..13]).ok()?.parse().ok()?;
    let min: i64 = std::str::from_utf8(&bytes[14..16]).ok()?.parse().ok()?;
    let sec: i64 = std::str::from_utf8(&bytes[17..19]).ok()?.parse().ok()?;
    if !(1970..=2200).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let total = days * 86_400 + hour * 3_600 + min * 60 + sec;
    if total >= 0 { Some(total as u64) } else { None }
}

// Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn first_user_preview(messages: &[PersistedMessage]) -> String {
    let text = messages
        .iter()
        .find(|m| m.role == PersistedMessageRole::User && !m.content.trim().is_empty())
        .or_else(|| messages.first())
        .map(|m| m.content.trim())
        .unwrap_or("");
    truncate_chars(text, 160)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn fnv1a_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_antigravity_transcript_and_preserves_compacted_context_summary() {
        let sample = r#"{"type":"USER_INPUT","created_at":"2026-12-13T10:00:00Z","content":"<CONTEXT_SUMMARY>\nPrevious session designed the OAuth2 refresh middleware and added unit tests for token rotation.\n</CONTEXT_SUMMARY>\n<USER_REQUEST>\nFix login timeout bug\n</USER_REQUEST>\n<ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA>"}
{"type":"PLANNER_RESPONSE","created_at":"2026-12-13T10:00:05Z","thinking":"Check auth middleware","tool_calls":[{"id":"t1","name":"read_file","arguments":{"Path":"src/auth.rs"}}]}
{"type":"PLANNER_RESPONSE","created_at":"2026-12-13T10:00:10Z","content":"Fixed the timeout by raising token refresh leeway to 60s."}"#;
        let msgs = parse_antigravity_transcript_str(sample);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, PersistedMessageRole::System);
        assert!(msgs[0].content.contains("OAuth2 refresh middleware"));
        assert_eq!(msgs[1].role, PersistedMessageRole::User);
        assert_eq!(msgs[1].content, "Fix login timeout bug");
        assert_eq!(msgs[2].role, PersistedMessageRole::Assistant);
        assert!(msgs[2].content.contains("Fixed the timeout"));
        assert_eq!(msgs[2].thinking.as_deref(), Some("Check auth middleware"));
        assert_eq!(msgs[2].tool_calls.len(), 1);
        assert_eq!(msgs[2].tool_calls[0].name, "read_file");
    }

    #[test]
    fn groups_external_sessions_by_project_and_prioritizes_active_workspace() {
        let make = |id: &str, src: ExternalHistorySource, ws: &str, ts: u64| ExternalChatSessionSummary {
            id: id.into(),
            native_session_id: id.into(),
            source: src,
            title: id.into(),
            preview: String::new(),
            workspace_paths: vec![PathBuf::from(ws)],
            git_branch: None,
            model: None,
            updated_at_unix: ts,
            message_count_hint: 2,
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::MarkdownFile {
                path: PathBuf::from("x.md"),
            },
        };
        let sessions = vec![
            make("a1", ExternalHistorySource::Antigravity, "/repo/alpha", 100),
            make("c1", ExternalHistorySource::Cursor, "/repo/alpha", 200),
            make("b1", ExternalHistorySource::Codex, "/repo/beta", 500),
        ];
        let groups = group_sessions_by_project(&sessions, &[PathBuf::from("/repo/alpha")]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label, "alpha");
        assert!(groups[0].matches_active_workspace);
        assert_eq!(groups[0].session_count, 2);
        assert_eq!(groups[0].sources.len(), 2);
        assert_eq!(groups[1].label, "beta");
        assert!(!groups[1].matches_active_workspace);
        assert!(sessions[0].matches_project_key(&groups[0].key));
        assert!(!sessions[2].matches_project_key(&groups[0].key));
    }

    #[test]
    fn parses_chatgpt_web_conversations_json_export() {
        let json = r#"[
            {
                "id": "conv-abc",
                "title": "Design Tylos Sync",
                "create_time": 1734000000.0,
                "update_time": 1734000100.0,
                "current_node": "n3",
                "mapping": {
                    "root": { "id": "root", "parent": null, "children": ["n1"], "message": null },
                    "n1": {
                        "id": "n1", "parent": "root", "children": ["n2"],
                        "message": { "author": { "role": "user" }, "create_time": 1734000010.0, "content": { "parts": ["How should we sync chat context?"] } }
                    },
                    "n2": {
                        "id": "n2", "parent": "n1", "children": ["n3"],
                        "message": { "author": { "role": "assistant" }, "create_time": 1734000020.0, "metadata": { "model_slug": "gpt-4o" }, "content": { "parts": ["Use read-only SQLite + lazy loading."] } }
                    },
                    "n3": {
                        "id": "n3", "parent": "n2", "children": [],
                        "message": { "author": { "role": "user" }, "create_time": 1734000030.0, "content": { "parts": ["Great, add cross-agent chips too."] } }
                    }
                }
            }
        ]"#;
        let transcripts =
            parse_chatgpt_or_claude_export_json(json, Path::new("conversations.json")).unwrap();
        assert_eq!(transcripts.len(), 1);
        let t = &transcripts[0];
        assert_eq!(t.summary.title, "Design Tylos Sync");
        assert_eq!(t.summary.model.as_deref(), Some("gpt-4o"));
        assert_eq!(t.messages.len(), 3);
        assert_eq!(t.messages[0].content, "How should we sync chat context?");
        assert_eq!(t.messages[1].content, "Use read-only SQLite + lazy loading.");
        assert_eq!(t.messages[2].content, "Great, add cross-agent chips too.");
    }

    #[test]
    fn formats_and_splits_referenced_conversations_cleanly() {
        let ctx = AttachedConversationContext {
            id: "antigravity:123".into(),
            source: ExternalHistorySource::Antigravity,
            title: "Auth Refactor".into(),
            message_count: 6,
            artifact_count: 1,
            formatted_body: "### [Antigravity] Auth Refactor\n[User]: Fix JWT".into(),
        };
        let prefix = format_referenced_conversations_prefix(&[ctx], 8_000).unwrap();
        let full = format!("{prefix}\n\nNow implement refresh rotation.");
        let (chips, clean_prompt) = split_referenced_conversations_prefix(&full);
        assert_eq!(chips, vec![("Antigravity".to_string(), "Auth Refactor".to_string())]);
        assert_eq!(clean_prompt, "Now implement refresh rotation.");
    }

    #[test]
    fn workspace_matching_decodes_windows_file_uris() {
        let uris = r#"["file:///d%3A/VAA/Source/vaa-portal-fe","file:///d%3A/VAA/Source/vaa-portal-be"]"#;
        let paths = parse_uri_json_array(uris);
        assert_eq!(paths.len(), 2);
        let summary = ExternalChatSessionSummary {
            id: "antigravity:1".into(),
            native_session_id: "1".into(),
            source: ExternalHistorySource::Antigravity,
            title: "Test".into(),
            preview: String::new(),
            workspace_paths: paths,
            git_branch: None,
            model: None,
            updated_at_unix: 100,
            message_count_hint: 2,
            artifact_paths: Vec::new(),
            locator: ExternalSessionLocator::MarkdownFile {
                path: PathBuf::from("test.md"),
            },
        };
        assert_eq!(summary.workspace_paths.len(), 2);
        #[cfg(windows)]
        {
            assert!(summary.matches_workspace_roots(&[PathBuf::from(r"D:\VAA\Source\vaa-portal-be")]));
            assert!(!summary.matches_workspace_roots(&[PathBuf::from(r"D:\Other\Project")]));
        }
    }

    #[test]
    fn parses_codex_rollout_without_duplicating_event_and_response_items() {
        let tmp = std::env::temp_dir().join(format!(
            "tylos_codex_rollout_test_{}.jsonl",
            std::process::id()
        ));
        let sample = r#"{"timestamp":"2026-12-10T06:35:10Z","type":"session_meta","payload":{"id":"codex-1","cwd":"D:/Work"}}
{"timestamp":"2026-12-10T06:35:11Z","type":"event_msg","payload":{"type":"user_message","message":"Explain the bug"}}
{"timestamp":"2026-12-10T06:35:11Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Explain the bug"}]}}
{"timestamp":"2026-12-10T06:35:15Z","type":"event_msg","payload":{"type":"agent_message","message":"The race condition occurs on line 42."}}
{"timestamp":"2026-12-10T06:35:15Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"The race condition occurs on line 42."}]}}"#;
        let _ = fs::write(&tmp, sample);
        let msgs = load_codex_rollout_messages(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content, "Explain the bug");
        assert_eq!(msgs[1].content, "The race condition occurs on line 42.");
    }

    #[test]
    fn native_profile_ids_match_builtin_agent_registry() {
        let reg = crate::AgentRegistry::default();
        for src in ExternalHistorySource::ALL_LOCAL {
            for pid in src.native_profile_ids() {
                assert!(
                    reg.get(pid).is_some(),
                    "ExternalHistorySource::{src:?} native profile '{pid}' missing from AgentRegistry"
                );
            }
        }
    }

    #[test]
    fn smoke_discovers_and_loads_real_local_sessions_if_present() {
        let t0 = std::time::Instant::now();
        let sessions = discover_all_external_sessions();
        let elapsed = t0.elapsed();
        let mut by_source: HashMap<ExternalHistorySource, usize> = HashMap::new();
        for s in &sessions {
            *by_source.entry(s.source).or_insert(0) += 1;
        }
        eprintln!(
            "Discovered {} external sessions in {:?}: {:?}",
            sessions.len(),
            elapsed,
            by_source
        );
        // Verify we can lazy-load at least 1 real transcript per discovered source cleanly.
        for src in ExternalHistorySource::ALL_LOCAL {
            if let Some(sample) = sessions.iter().find(|s| s.source == *src) {
                let loaded = load_external_transcript(sample)
                    .unwrap_or_else(|e| panic!("failed loading {:?} sample '{}': {e}", src, sample.title));
                eprintln!(
                    "  [{:?}] '{}' -> {} msgs, {} artifacts, {} plan steps",
                    src,
                    loaded.summary.title,
                    loaded.messages.len(),
                    loaded.artifacts.len(),
                    loaded.plan_steps.len()
                );
            }
        }
    }

    #[test]
    fn antigravity_prefers_transcript_full_extracts_plan_steps_and_preserves_large_artifacts() {
        let root = std::env::temp_dir().join(format!(
            "tylos_agy_full_test_{}",
            std::process::id()
        ));
        let logs = root.join(".system_generated").join("logs");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&logs).unwrap();

        let long_reply = format!("Start of detailed response.\n{}\nEND_MARKER_UNTRUNCATED", "A".repeat(12_000));
        let truncated_reply = "Start of detailed response... [truncated]";

        let compact_jsonl = format!(
            "{{\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-14T10:00:00Z\",\"content\":\"<USER_REQUEST>Build diploma module</USER_REQUEST>\"}}\n\
             {{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-14T10:00:10Z\",\"content\":{},\"truncated_fields\":[\"content\"]}}\n",
            serde_json::to_string(truncated_reply).unwrap()
        );
        let full_jsonl = format!(
            "{{\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-14T10:00:00Z\",\"content\":\"<USER_REQUEST>Build diploma module</USER_REQUEST>\"}}\n\
             {{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-14T10:00:05Z\",\"thinking\":\"Inspecting schema\",\"tool_calls\":[{{\"id\":\"tc1\",\"name\":\"update_steps\",\"args\":{{\"steps\":[{{\"title\":\"Design DB tables\",\"status\":\"done\"}},{{\"title\":\"Implement API\",\"status\":\"in_progress\"}}]}}}}]}}\n\
             {{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-14T10:00:10Z\",\"thinking\":\"Finalizing response\",\"content\":{}}}\n",
            serde_json::to_string(&long_reply).unwrap()
        );
        fs::write(logs.join("transcript.jsonl"), compact_jsonl).unwrap();
        fs::write(logs.join("transcript_full.jsonl"), full_jsonl).unwrap();

        let big_plan = format!(
            "# Diploma Implementation Plan\n\n{}\n\nFINAL_TABLE_ROW_UNTRUNCATED",
            "| `Col` | `INT UNSIGNED NOT NULL DEFAULT 0` | Desc |\n".repeat(450)
        );
        assert!(big_plan.chars().count() > 20_000);
        let plan_path = root.join("implementation_plan.md");
        fs::write(&plan_path, &big_plan).unwrap();
        fs::write(
            root.join("implementation_plan.md.metadata.json"),
            r#"{"summary":"Full DB and API plan","requestFeedback":true,"updatedAt":"2026-12-14T10:01:00Z"}"#,
        )
        .unwrap();

        let summary = ExternalChatSessionSummary {
            id: "antigravity:test-conv".into(),
            native_session_id: "test-conv".into(),
            source: ExternalHistorySource::Antigravity,
            title: "Build diploma module".into(),
            preview: "Build diploma module".into(),
            workspace_paths: Vec::new(),
            git_branch: None,
            model: None,
            updated_at_unix: 1_700_000_000,
            message_count_hint: 2,
            artifact_paths: vec![plan_path.clone()],
            locator: ExternalSessionLocator::Antigravity {
                brain_dir: root.clone(),
                conversation_id: "test-conv".into(),
            },
        };

        let loaded = load_external_transcript(&summary).unwrap();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(loaded.messages.len(), 2);
        assert!(loaded.messages[1].content.contains("END_MARKER_UNTRUNCATED"));
        assert!(loaded.messages[1].content.chars().count() > 12_000);
        let th = loaded.messages[1].thinking.as_deref().unwrap_or("");
        assert!(th.contains("Inspecting schema"));
        assert!(th.contains("Finalizing response"));

        assert_eq!(loaded.plan_steps.len(), 2);
        assert_eq!(loaded.plan_steps[0].title, "Design DB tables");
        assert_eq!(loaded.plan_steps[0].status, PlanStepStatus::Done);
        assert_eq!(loaded.plan_steps[1].status, PlanStepStatus::InProgress);

        assert_eq!(loaded.artifacts.len(), 1);
        let art = &loaded.artifacts[0];
        assert_eq!(art.name, "implementation_plan.md");
        assert_eq!(art.kind, TaskArtifactKind::Plan);
        assert!(art.title.contains("Diploma Implementation Plan"));
        assert!(art.request_feedback);
        assert!(art.content.contains("FINAL_TABLE_ROW_UNTRUNCATED"));
        assert!(art.content.chars().count() > 20_000);
    }

    #[test]
    fn codex_rollout_extracts_plan_reasoning_and_task_complete_final_message() {
        let tmp = std::env::temp_dir().join(format!(
            "tylos_codex_plan_test_{}.jsonl",
            std::process::id()
        ));
        let sample = r#"{"timestamp":"2026-12-10T06:35:10Z","type":"session_meta","payload":{"id":"codex-2","cwd":"D:/Work"}}
{"timestamp":"2026-12-10T06:35:11Z","type":"event_msg","payload":{"type":"user_message","message":"Refactor parser"}}
{"timestamp":"2026-12-10T06:35:12Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"Checking edge cases"}}
{"timestamp":"2026-12-10T06:35:13Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"update_plan","arguments":"{\"plan\":[{\"step\":\"Audit parser\",\"status\":\"completed\"},{\"step\":\"Add tests\",\"status\":\"in_progress\"}]}"}}
{"timestamp":"2026-12-10T06:35:15Z","type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Finished refactoring parser cleanly."}}"#;
        fs::write(&tmp, sample).unwrap();
        let (msgs, steps) = load_codex_rollout_data(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);

        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content, "Finished refactoring parser cleanly.");
        assert_eq!(msgs[1].thinking.as_deref(), Some("Checking edge cases"));
        assert_eq!(msgs[1].tool_calls.len(), 1);
        assert_eq!(msgs[1].tool_calls[0].name, "update_plan");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].status, PlanStepStatus::Done);
        assert_eq!(steps[1].status, PlanStepStatus::InProgress);
    }

    #[test]
    fn claude_jsonl_extracts_todowrite_plan_steps_and_tool_calls() {
        let tmp = std::env::temp_dir().join(format!(
            "tylos_claude_todo_test_{}.jsonl",
            std::process::id()
        ));
        let sample = r#"{"type":"user","timestamp":"2026-12-10T07:00:00Z","message":{"content":"Audit history loader"}}
{"type":"assistant","timestamp":"2026-12-10T07:00:05Z","message":{"content":[{"type":"thinking","thinking":"Inspecting TodoWrite"},{"type":"tool_use","id":"tu1","name":"TodoWrite","input":{"todos":[{"id":"1","content":"Read parser","status":"completed"},{"id":"2","content":"Fix cutoff","status":"pending"}]}},{"type":"text","text":"Audit complete."}]}}"#;
        fs::write(&tmp, sample).unwrap();
        let (msgs, steps, _) = load_claude_jsonl_data(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);

        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content, "Audit complete.");
        assert_eq!(msgs[1].thinking.as_deref(), Some("Inspecting TodoWrite"));
        assert_eq!(msgs[1].tool_calls.len(), 1);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].title, "Read parser");
        assert_eq!(steps[0].status, PlanStepStatus::Done);
        assert_eq!(steps[1].status, PlanStepStatus::Pending);
    }

    #[test]
    fn parses_markdown_checklist_fallback_from_task_doc() {
        let md = "# Task\n- [x] Done item\n- [/] Working item\n- [ ] Pending item\n```md\n- [x] Ignored in code fence\n```\n";
        let steps = parse_markdown_checklist_steps(md);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].status, PlanStepStatus::Done);
        assert_eq!(steps[1].status, PlanStepStatus::InProgress);
        assert_eq!(steps[2].status, PlanStepStatus::Pending);
    }
}
