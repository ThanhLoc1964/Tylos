//! Isolated GPUI `AgentChatView` entity rendering stateful streaming Markdown,
//! collapsible Thinking blocks, ToolCall cards, interactive Permission buttons,
//! Agent profile selector, Chat/Raw PTY toggle, `@file` autocomplete, and
//! Worktree vs Current Tree task creation.

use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardEntry, ClipboardItem, Context, Entity, FocusHandle,
    ImageFormat as GpuiImageFormat, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, ObjectFit, ParentElement as _, PathPromptOptions, Render, ScrollEvent,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    Subscription, Window, div, img, point, prelude::FluentBuilder as _, px, relative, rems,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tylos_agent::{
    AccountQuotaSnapshot, AgentEvent, AgentModelOption, AgentProfile, AgentStatus, AgentTier,
    AttachedConversationContext, DetectedAgentProfile, PermissionDecision, ToolCallStatus,
    builtin_models_for_provider, format_referenced_conversations_prefix,
    split_referenced_conversations_prefix,
};
use tylos_git::FileStatus;
use tylos_search::{FileEntry, fuzzy_filter_files};
use tylos_terminal::{TerminalSession, encode_terminal_key};
use tylos_workspace::{
    AgentAccountProvider, AgentTaskRecord, AgentThreadMode, GitCheckpoint, PersistedAttachment,
    PersistedMessageRole, PersistedToolCall, PlanStep, PlanStepStatus, SkillMetadata, TaskArtifact,
    TokenUsageSummary, attachments_dir,
};

static ATTACHMENT_SEQ: AtomicU64 = AtomicU64::new(1);

fn mime_and_ext_for_image_path(path: &Path) -> Option<(&'static str, &'static str, bool)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image/png", "png", false)),
        "jpg" | "jpeg" => Some(("image/jpeg", "jpg", false)),
        "webp" => Some(("image/webp", "webp", false)),
        "gif" => Some(("image/gif", "gif", false)),
        "bmp" => Some(("image/png", "png", true)),
        _ => None,
    }
}

fn next_attachment_path(prefix: &str, ext: &str) -> PathBuf {
    let dir = attachments_dir();
    let _ = std::fs::create_dir_all(&dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = ATTACHMENT_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{prefix}-{ts}-{seq}.{ext}"))
}

fn transcode_bytes_to_png(raw: &[u8]) -> Option<Vec<u8>> {
    let decoded = image::load_from_memory(raw).ok()?;
    let mut out = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn persist_clipboard_image(img_data: &gpui_kit::Image) -> Option<PersistedAttachment> {
    if img_data.bytes.is_empty() {
        return None;
    }
    let (mime, ext, bytes) = match img_data.format {
        GpuiImageFormat::Png => ("image/png", "png", img_data.bytes.clone()),
        GpuiImageFormat::Jpeg => ("image/jpeg", "jpg", img_data.bytes.clone()),
        GpuiImageFormat::Webp => ("image/webp", "webp", img_data.bytes.clone()),
        GpuiImageFormat::Gif => ("image/gif", "gif", img_data.bytes.clone()),
        GpuiImageFormat::Bmp | GpuiImageFormat::Tiff => {
            let png = transcode_bytes_to_png(&img_data.bytes)?;
            ("image/png", "png", png)
        }
        _ => {
            let png = transcode_bytes_to_png(&img_data.bytes)?;
            ("image/png", "png", png)
        }
    };
    let dest = next_attachment_path("paste", ext);
    std::fs::write(&dest, &bytes).ok()?;
    let label = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pasted-image.png")
        .to_string();
    Some(PersistedAttachment {
        path: dest,
        mime_type: mime.to_string(),
        label,
    })
}

fn persist_image_file(src: &Path) -> Option<PersistedAttachment> {
    if !src.is_file() {
        return None;
    }
    let (mime, ext, needs_png_transcode) = mime_and_ext_for_image_path(src)?;
    let raw = std::fs::read(src).ok()?;
    if raw.is_empty() || raw.len() > 20 * 1024 * 1024 {
        return None;
    }
    let final_bytes = if needs_png_transcode {
        transcode_bytes_to_png(&raw)?
    } else {
        raw
    };
    let dest = next_attachment_path("img", ext);
    std::fs::write(&dest, &final_bytes).ok()?;
    let label = src
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image.png")
        .to_string();
    Some(PersistedAttachment {
        path: dest,
        mime_type: mime.to_string(),
        label,
    })
}

/// Composer interaction mode (Cursor / Antigravity style).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentInteractionMode {
    #[default]
    Agent,
    Plan,
    Ask,
}

impl AgentInteractionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Plan => "Plan",
            Self::Ask => "Ask",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Agent => Self::Plan,
            Self::Plan => Self::Ask,
            Self::Ask => Self::Agent,
        }
    }

    pub fn wrap_prompt(self, prompt: &str) -> String {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        match self {
            Self::Agent => trimmed.to_string(),
            Self::Plan => format!(
                "[PLAN MODE — Do NOT edit files yet. Inspect the codebase, publish a concrete checklist via `todo_plan` and a structured implementation plan artifact via `create_artifact`, then wait for approval.]\n\n{trimmed}"
            ),
            Self::Ask => format!(
                "[ASK MODE — Read-only Q&A. Answer concisely with exact file references; do NOT modify files or run mutating commands.]\n\n{trimmed}"
            ),
        }
    }
}

/// Built-in slash command definition for the agent composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub template: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/plan",
        description: "Draft a step-by-step plan & checklist before coding",
        template: "Create a structured implementation plan using `todo_plan` and `create_artifact` before modifying any files:",
    },
    SlashCommandSpec {
        name: "/review",
        description: "Review uncommitted git diff for bugs, edge cases & security",
        template: "Inspect the current workspace `git_diff` thoroughly and report any bugs, regressions, edge cases, or security risks:",
    },
    SlashCommandSpec {
        name: "/test",
        description: "Run test suite and diagnose/fix failing tests",
        template: "Run the project test suite, summarize failures clearly, and fix any broken tests:",
    },
    SlashCommandSpec {
        name: "/fix",
        description: "Fix build errors, warnings, or diagnostics",
        template: "Diagnose and fix the reported compiler errors, lint warnings, or failing checks cleanly:",
    },
    SlashCommandSpec {
        name: "/verify",
        description: "Run project verification gate (build + tests)",
        template: "__TYLOS_ACTION_VERIFY__",
    },
    SlashCommandSpec {
        name: "/compact",
        description: "Compact conversation history to free up context tokens",
        template: "__TYLOS_ACTION_COMPACT__",
    },
    SlashCommandSpec {
        name: "/clear",
        description: "Start a fresh agent task thread",
        template: "__TYLOS_ACTION_CLEAR__",
    },
];

/// Extracts a leading `/query` token when the composer begins with `/` and has no space yet.
pub fn extract_slash_command_query(input: &str) -> Option<&str> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') {
        return None;
    }
    if trimmed.contains(char::is_whitespace) {
        return None;
    }
    Some(trimmed)
}

/// Unified slash-command suggestion combining built-in actions and discovered `SKILL.md` skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashSuggestionItem {
    pub name: String,
    pub description: String,
    pub is_skill: bool,
}

/// Filters built-in slash commands AND workspace/global skills matching the active `/...` prefix.
pub fn resolve_slash_suggestions(
    input: &str,
    skills: &[SkillMetadata],
) -> Option<Vec<SlashSuggestionItem>> {
    let query = extract_slash_command_query(input)?.to_ascii_lowercase();
    let mut hits: Vec<SlashSuggestionItem> = SLASH_COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(&query))
        .map(|spec| SlashSuggestionItem {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            is_skill: false,
        })
        .collect();
    for sk in skills {
        let cmd = format!("/{}", sk.name.to_ascii_lowercase());
        if cmd.starts_with(&query) && !hits.iter().any(|h| h.name == cmd) {
            hits.push(SlashSuggestionItem {
                name: cmd,
                description: format!("Skill · {}", sk.description),
                is_skill: true,
            });
        }
    }
    if hits.is_empty() { None } else { Some(hits) }
}

/// Expands a leading built-in slash command or `/skill-name` into a structured prompt.
pub fn expand_slash_command_with_skills(input: &str, skills: &[SkillMetadata]) -> String {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return trimmed.to_string();
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();
    if let Some(spec) = SLASH_COMMANDS.iter().find(|s| s.name == cmd) {
        if spec.template.starts_with("__TYLOS_ACTION_") {
            return spec.template.to_string();
        }
        return if rest.is_empty() {
            spec.template.to_string()
        } else {
            format!("{}\n\n{}", spec.template, rest)
        };
    }
    let skill_key = cmd.trim_start_matches('/');
    if let Some(skill) = skills
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(skill_key))
    {
        let base = format!(
            "Apply workspace skill `{}` (read instructions from `{}` and follow its procedure).",
            skill.name,
            skill.path.display()
        );
        return if rest.is_empty() {
            base
        } else {
            format!("{base}\n\n{rest}")
        };
    }
    trimmed.to_string()
}

/// Filters built-in slash commands matching the active `/...` prefix.
pub fn resolve_slash_commands(input: &str) -> Option<Vec<SlashCommandSpec>> {
    let query = extract_slash_command_query(input)?.to_ascii_lowercase();
    let hits: Vec<SlashCommandSpec> = SLASH_COMMANDS
        .iter()
        .copied()
        .filter(|spec| spec.name.starts_with(&query))
        .collect();
    if hits.is_empty() { None } else { Some(hits) }
}

/// Expands a leading built-in slash command (e.g. `/plan refactor auth`) into a structured prompt.
pub fn expand_slash_command(input: &str) -> String {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return trimmed.to_string();
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();
    if let Some(spec) = SLASH_COMMANDS.iter().find(|s| s.name == cmd) {
        if spec.template.starts_with("__TYLOS_ACTION_") {
            return spec.template.to_string();
        }
        if rest.is_empty() {
            spec.template.to_string()
        } else {
            format!("{}\n\n{}", spec.template, rest)
        }
    } else {
        trimmed.to_string()
    }
}

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn is_shell_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("run_command")
        || lower.contains("terminal")
        || lower.contains("bash")
        || lower.contains("shell")
        || lower.contains("exec")
        || lower.contains("job")
}

/// Single tool call displayed inside an assistant chat message.
#[derive(Debug, Clone)]
pub struct ChatToolCallItem {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
    pub summary: Option<String>,
    pub raw_file_path: Option<String>,
    pub is_shell: bool,
    pub status: ToolCallStatus,
    pub output: Option<String>,
    pub expanded: bool,
}

impl ChatToolCallItem {
    fn new(
        id: String,
        name: String,
        arguments_json: String,
        status: ToolCallStatus,
        output: Option<String>,
    ) -> Self {
        let (summary, raw_file_path) = summarize_tool_call(&name, &arguments_json);
        let is_shell = is_shell_tool_name(&name);
        Self {
            id,
            name,
            arguments_json,
            summary,
            raw_file_path,
            is_shell,
            status,
            output,
            expanded: false,
        }
    }

    fn refresh_summary(&mut self) {
        let (summary, raw_file_path) = summarize_tool_call(&self.name, &self.arguments_json);
        self.summary = summary;
        self.raw_file_path = raw_file_path;
    }

    fn from_persisted(tc: &PersistedToolCall) -> Self {
        let status = match tc.status.as_str() {
            "running" => ToolCallStatus::Running,
            "completed" => ToolCallStatus::Completed,
            "failed" => ToolCallStatus::Failed,
            _ => ToolCallStatus::Pending,
        };
        Self::new(
            tc.id.clone(),
            tc.name.clone(),
            tc.arguments_json.clone(),
            status,
            tc.output.clone(),
        )
    }
}

/// Interactive permission prompt waiting on `Approve` / `Approve Always` / `Reject`.
#[derive(Debug, Clone)]
pub struct PendingPermissionPrompt {
    pub request_id: String,
    pub tool_name: String,
    pub description: String,
    pub arguments_json: String,
}

/// Per-message chat state owning an isolated `Entity<TextViewState>` for incremental Markdown streaming.
#[derive(Clone)]
pub struct ChatMessageItem {
    pub id: String,
    pub role: PersistedMessageRole,
    pub content: String,
    pub markdown_state: Option<Entity<TextViewState>>,
    pub thinking: String,
    pub thinking_expanded: bool,
    pub tool_calls: Vec<ChatToolCallItem>,
    pub tool_calls_expanded: bool,
    pub attachments: Vec<PersistedAttachment>,
}

const DEFAULT_VISIBLE_CHAT_MESSAGES: usize = 24;
const MAX_HISTORICAL_MARKDOWN_CHARS: usize = 24_000;

fn create_bounded_markdown_state(content: &str, cx: &mut Context<AgentChatView>) -> Entity<TextViewState> {
    let display = if content.chars().count() > MAX_HISTORICAL_MARKDOWN_CHARS {
        let mut s: String = content.chars().take(MAX_HISTORICAL_MARKDOWN_CHARS).collect();
        s.push_str("\n\n*(Long message truncated for smooth display — full context is preserved for the agent.)*");
        s
    } else {
        content.to_string()
    };
    cx.new(|cx| TextViewState::markdown(&display, cx))
}

/// Profile entry rendered in the agent selector bar.
#[derive(Debug, Clone)]
pub struct ChatProfileChoice {
    pub profile: AgentProfile,
    pub availability: DetectedAgentProfile,
}

/// Extracts the trailing `@query` token at the end of a composer string if active.
pub fn extract_at_mention_query(input: &str) -> Option<&str> {
    let at_pos = input.rfind('@')?;
    if at_pos > 0 {
        let prev = input[..at_pos].chars().next_back()?;
        if !prev.is_whitespace() && prev != '(' && prev != '[' {
            return None;
        }
    }
    let after = &input[at_pos + 1..];
    if after.contains(char::is_whitespace) {
        return None;
    }
    Some(after)
}

const VIRTUAL_CONTEXT_MENTIONS: &[(&str, &str)] = &[
    ("problems", "Workspace LSP errors & warnings"),
    ("git", "Uncommitted git status & diff summary"),
    ("diff", "Active repository working-tree diff"),
    ("terminal", "Recent terminal / agent job output"),
    ("folder", "Directory file listing (@folder or @folder:src)"),
    ("symbol", "Workspace symbol lookup (@symbol:Name)"),
    ("url", "Attach reference URL (@url:https://...)"),
];

/// Resolves virtual `@context` providers (`@problems`, `@git`, `@terminal`, `@folder`, `@symbol`, `@url`)
/// together with fuzzy-matched workspace files for an active `@query` mention.
pub fn resolve_at_mentions_with_context(
    indexed_files: &[FileEntry],
    input: &str,
    limit: usize,
) -> Option<(String, Vec<FileEntry>)> {
    let query = extract_at_mention_query(input)?;
    let q_lower = query.to_ascii_lowercase();
    let mut out = Vec::new();
    for (name, desc) in VIRTUAL_CONTEXT_MENTIONS {
        if q_lower.is_empty() || name.starts_with(&q_lower) || name.contains(&q_lower) {
            out.push(FileEntry {
                root_name: format!("context · {desc}"),
                full_path: PathBuf::from(format!("__context__/{name}")),
                relative_path: PathBuf::from(name),
                display_path: (*name).to_string(),
            });
        }
    }
    let remaining = limit.saturating_sub(out.len()).max(4);
    let normalized_query = query.replace('\\', "/");
    for m in fuzzy_filter_files(indexed_files, &normalized_query, remaining) {
        out.push(m.entry);
    }
    out.truncate(limit.max(8));
    Some((query.to_string(), out))
}

/// Extracts unique virtual `@context` tokens (`@problems`, `@git`, `@diff`, `@terminal`,
/// `@folder[:path]`, `@symbol[:query]`, `@url:<http...>`) referenced in `prompt`.
pub fn extract_virtual_context_tokens(prompt: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw_word in prompt.split_whitespace() {
        let cleaned = raw_word.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ')' | ']' | '\'' | '"'));
        let Some(after_at) = cleaned.strip_prefix('@') else {
            continue;
        };
        let lower = after_at.to_ascii_lowercase();
        let is_ctx = matches!(
            lower.as_str(),
            "problems" | "git" | "diff" | "terminal" | "folder" | "symbol"
        ) || lower.starts_with("folder:")
            || lower.starts_with("symbol:")
            || lower.starts_with("url:http://")
            || lower.starts_with("url:https://");
        if is_ctx && !tokens.iter().any(|t: &String| t.eq_ignore_ascii_case(after_at)) {
            tokens.push(after_at.to_string());
        }
    }
    tokens
}

/// Resolves fuzzy-matched workspace files for an active `@query` mention in `input`.
pub fn resolve_at_file_mentions(
    indexed_files: &[FileEntry],
    input: &str,
    limit: usize,
) -> Option<(String, Vec<FileEntry>)> {
    let query = extract_at_mention_query(input)?;
    let normalized_query = query.replace('\\', "/");
    let matches = fuzzy_filter_files(indexed_files, &normalized_query, limit)
        .into_iter()
        .map(|m| m.entry)
        .collect();
    Some((query.to_string(), matches))
}

/// Replaces the trailing `@query` token with `@<selected_display_path> `.
pub fn apply_at_file_mention(input: &str, selected_display_path: &str) -> String {
    let normalized = selected_display_path.replace('\\', "/");
    if let Some(at_pos) = input.rfind('@') {
        let prefix = &input[..at_pos];
        format!("{prefix}@{normalized} ")
    } else {
        format!("{input}@{normalized} ")
    }
}

fn contains_at_mention_token(normalized_prompt: &str, normalized_path: &str) -> bool {
    let needle = format!("@{normalized_path}");
    let mut search_from = 0usize;
    while let Some(rel_idx) = normalized_prompt[search_from..].find(&needle) {
        let start = search_from + rel_idx;
        let end = start + needle.len();
        let start_ok = if start == 0 {
            true
        } else {
            normalized_prompt[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '\'' | '"'))
        };
        let end_ok = if end == normalized_prompt.len() {
            true
        } else {
            normalized_prompt[end..]
                .chars()
                .next()
                .is_some_and(|c| {
                    !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '/' | '.')
                })
        };
        if start_ok && end_ok {
            return true;
        }
        search_from = start + 1;
    }
    false
}

/// Appends attached file references to the outgoing prompt text when needed.
pub fn compose_prompt_with_attachments(prompt: &str, attachments: &[String]) -> String {
    let trimmed = prompt.trim();
    if attachments.is_empty() {
        return trimmed.to_string();
    }
    let normalized_prompt = trimmed.replace('\\', "/");
    let mut seen = std::collections::HashSet::new();
    let mut missing = Vec::new();
    for att in attachments {
        let norm_att = att.replace('\\', "/");
        if norm_att.trim().is_empty() || !seen.insert(norm_att.clone()) {
            continue;
        }
        if !contains_at_mention_token(&normalized_prompt, &norm_att) {
            missing.push(norm_att);
        }
    }
    if missing.is_empty() {
        trimmed.to_string()
    } else {
        format!(
            "{trimmed}\n\nAttached files:\n{}",
            missing
                .into_iter()
                .map(|p| format!("- `{p}`"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    }
}

/// Compact recent conversation entry shown in the sidebar history dropdown and empty state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRecentTaskItem {
    pub id: String,
    pub title: String,
    pub status: AgentStatus,
    pub profile_name: String,
    pub updated_at_unix: u64,
    pub message_count: usize,
}

/// Compact changed file entry surfaced in the sidebar's collapsible review strip above composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatChangedFileItem {
    pub display_path: String,
    pub abs_path: PathBuf,
    pub status: FileStatus,
}

/// Formats a UNIX timestamp into a concise relative age (`"now"`, `"4m"`, `"2h"`, `"3d"`).
pub fn format_relative_time_short(unix_secs: u64, now_secs: u64) -> String {
    if unix_secs == 0 || now_secs <= unix_secs {
        return "now".to_string();
    }
    let delta = now_secs - unix_secs;
    if delta < 60 {
        "now".to_string()
    } else if delta < 3600 {
        format!("{}m", delta / 60)
    } else if delta < 86_400 {
        format!("{}h", delta / 3600)
    } else if delta < 86_400 * 14 {
        format!("{}d", delta / 86_400)
    } else {
        format!("{}w", delta / (86_400 * 7))
    }
}

/// Extracts a concise human-readable target summary and optional file path from a tool call's
/// JSON arguments so developers can scan tool activity at a glance without expanding raw JSON.
pub fn summarize_tool_call(name: &str, args_json: &str) -> (Option<String>, Option<String>) {
    let trimmed = args_json.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        let preview: String = trimmed.chars().take(44).collect();
        return ((!preview.is_empty()).then_some(preview), None);
    };
    let Some(obj) = val.as_object() else {
        return (None, None);
    };

    // Prefer file path keys first (also returned as clickable open-in-editor target).
    for key in [
        "path",
        "Path",
        "file_path",
        "filePath",
        "target_file",
        "TargetFile",
        "file",
        "AbsolutePath",
    ] {
        if let Some(raw) = obj
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let norm = raw.replace('\\', "/");
            let short = norm
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(norm.as_str())
                .to_string();
            return (Some(short), Some(raw.to_string()));
        }
    }

    // Command / search / query / URL keys for shell and search tools.
    for key in [
        "command",
        "CommandLine",
        "cmd",
        "query",
        "Query",
        "pattern",
        "Pattern",
        "url",
        "directory",
        "SearchPath",
    ] {
        if let Some(raw) = obj
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let first_line = raw.lines().next().unwrap_or(raw).trim();
            let clipped: String = if first_line.chars().count() > 42 {
                format!("{}…", first_line.chars().take(41).collect::<String>())
            } else {
                first_line.to_string()
            };
            return (Some(clipped), None);
        }
    }

    let _ = name;
    (None, None)
}

pub type SendPromptCallback =
    Rc<dyn Fn(String, Vec<PersistedAttachment>, String, bool, &mut Window, &mut App)>;
pub type PermissionCallback =
    Rc<dyn Fn(String, String, PermissionDecision, &mut Window, &mut App)>;
pub type StopTaskCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type SendRawPtyCallback = Rc<dyn Fn(String, Vec<u8>, &mut Window, &mut App)>;
pub type HeaderActionCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type RewindCheckpointCallback = Rc<dyn Fn(String, String, &mut Window, &mut App)>;
pub type RunVerifyCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type SelectTaskCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type DeleteTaskCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type OpenFileCallback = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type OpenFileAtCallback = Rc<dyn Fn(PathBuf, Option<usize>, &mut Window, &mut App)>;
pub type OpenDiffCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type InsertCodeCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type RunSnippetCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type RevertFileCallback = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type CompactContextCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type ResolveContextCallback = Rc<dyn Fn(&str, &App) -> Option<String>>;
pub type ChatOpenAccountsCallback =
    Rc<dyn Fn(Option<AgentAccountProvider>, &mut Window, &mut App)>;
pub type ChatSwitchAccountCallback =
    Rc<dyn Fn(AgentAccountProvider, Option<String>, &mut Window, &mut App)>;
pub type ChatSelectModelCallback = Rc<dyn Fn(String, Option<String>, &mut Window, &mut App)>;

/// Canonical family key grouping built-in ACP + PTY variants of the same coding agent
/// so each agent appears once in the picker (auto-preferring ACP over PTY).
fn builtin_agent_family_key(profile_id: &str) -> Option<&'static str> {
    match profile_id {
        "agy-acp" | "agy-pty" => Some("antigravity"),
        "codex-acp" | "codex-pty" => Some("codex"),
        "claude-acp" | "claude-pty" => Some("claude"),
        "opencode-acp" | "opencode-pty" => Some("opencode"),
        _ => None,
    }
}

/// Partitions and orders profile choices into `(ready_profiles, unavailable_profiles)`
/// so ready coding agents always appear first (ACP -> CLI/PTY -> configured API),
/// deduplicating built-in ACP/PTY siblings per agent family (preferring ACP).
pub fn partition_profile_choices(
    profiles: &[ChatProfileChoice],
) -> (Vec<ChatProfileChoice>, Vec<ChatProfileChoice>) {
    partition_profile_choices_for_selection(profiles, None)
}

/// Same as [`partition_profile_choices`], while keeping `selected_profile_id` visible
/// if the user currently has an existing legacy PTY task open.
pub fn partition_profile_choices_for_selection(
    profiles: &[ChatProfileChoice],
    selected_profile_id: Option<&str>,
) -> (Vec<ChatProfileChoice>, Vec<ChatProfileChoice>) {
    let tier_rank = |tier: AgentTier| -> u8 {
        match tier {
            AgentTier::Acp => 0,
            AgentTier::ManagedPty => 1,
            AgentTier::NativeAi => 2,
        }
    };
    let mut ready_raw: Vec<ChatProfileChoice> = profiles
        .iter()
        .filter(|c| c.availability.available)
        .cloned()
        .collect();
    ready_raw.sort_by_key(|c| tier_rank(c.profile.tier));

    let mut ready_families: std::collections::HashSet<&'static str> =
        std::collections::HashSet::new();
    let mut ready: Vec<ChatProfileChoice> = Vec::with_capacity(ready_raw.len());
    for choice in ready_raw {
        let is_selected = selected_profile_id == Some(choice.profile.id.as_str());
        if let Some(fam) = builtin_agent_family_key(&choice.profile.id) {
            if ready_families.contains(fam) && !is_selected {
                continue;
            }
            ready_families.insert(fam);
        }
        ready.push(choice);
    }

    let mut unavail_raw: Vec<ChatProfileChoice> = profiles
        .iter()
        .filter(|c| !c.availability.available)
        .cloned()
        .collect();
    unavail_raw.sort_by_key(|c| tier_rank(c.profile.tier));

    let mut unavail_families: std::collections::HashSet<&'static str> =
        std::collections::HashSet::new();
    let mut unavailable: Vec<ChatProfileChoice> = Vec::with_capacity(unavail_raw.len());
    for choice in unavail_raw {
        if let Some(fam) = builtin_agent_family_key(&choice.profile.id) {
            if ready_families.contains(fam) || !unavail_families.insert(fam) {
                continue;
            }
        }
        unavailable.push(choice);
    }

    (ready, unavailable)
}

/// Formats a concise, non-verbose hint for an unavailable profile in narrow sidebars.
pub fn compact_unavailable_hint(choice: &ChatProfileChoice) -> &'static str {
    match choice.profile.tier {
        AgentTier::NativeAi => "Add API in Settings",
        AgentTier::Acp | AgentTier::ManagedPty => "Not installed",
    }
}

/// Strips a redundant trailing `(<tier>)` or `[<tier>]` suffix from a profile display name
/// and returns `(clean_name, optional_tier_badge)`.
pub fn format_profile_display(name: &str, tier_label: &str) -> (String, Option<String>) {
    let trimmed = name.trim();
    let tier = tier_label.trim();
    if tier.is_empty() {
        return (trimmed.to_string(), None);
    }
    let paren_suffix = format!("({tier})");
    let bracket_suffix = format!("[{tier}]");
    let lower_name = trimmed.to_ascii_lowercase();
    let clean = if lower_name.ends_with(&paren_suffix.to_ascii_lowercase()) {
        trimmed[..trimmed.len() - paren_suffix.len()].trim_end()
    } else if lower_name.ends_with(&bracket_suffix.to_ascii_lowercase()) {
        trimmed[..trimmed.len() - bracket_suffix.len()].trim_end()
    } else {
        trimmed
    };
    (clean.to_string(), Some(tier.to_string()))
}

fn split_display_path(display_path: &str) -> (&str, &str) {
    let norm = display_path;
    match norm.rsplit_once('/') {
        Some((dir, file)) => (file, dir),
        None => (norm, ""),
    }
}

/// Isolated GPUI subview for streaming agent chat, PTY view, and prompt composition.
pub struct AgentChatView {
    pub active_task_id: Option<String>,
    pub active_thread_id: Option<String>,
    pub active_task_title: String,
    pub active_status: AgentStatus,
    pub active_status_note: Option<String>,
    pub view_mode: AgentThreadMode,
    pub messages: Vec<ChatMessageItem>,
    pub visible_message_limit: usize,
    pub pending_permissions: Vec<PendingPermissionPrompt>,
    pub pty_session: Option<Arc<TerminalSession>>,
    pub pty_log_tail: Vec<String>,
    pub pty_focus: FocusHandle,

    // Smart Auto-Scroll State
    pub messages_scroll: ScrollHandle,
    pub auto_scroll_pinned: bool,
    pub pending_scroll_to_bottom: bool,

    // Active Workspace & Editor Context
    pub workspace_name: String,
    pub workspace_root_count: usize,
    pub active_editor_file: Option<(String, PathBuf)>,
    pub working_dir_hint: Option<PathBuf>,

    // Inline Changed Files Review Strip (P2)
    pub changed_files: Vec<ChatChangedFileItem>,
    pub changed_files_additions: usize,
    pub changed_files_deletions: usize,
    pub changed_files_expanded: bool,
    pub copied_message_id: Option<String>,

    // Profile, Model & Workspace Mode
    pub profiles: Vec<ChatProfileChoice>,
    pub selected_profile_id: String,
    pub profile_picker_open: bool,
    pub show_unavailable_profiles: bool,
    pub available_models: HashMap<String, Vec<AgentModelOption>>,
    pub selected_models: HashMap<String, String>,
    pub model_picker_open: bool,
    pub use_worktree: bool,
    pub interaction_mode: AgentInteractionMode,

    // Recent Tasks Switcher & Live Quotas
    pub recent_tasks: Vec<ChatRecentTaskItem>,
    pub history_picker_open: bool,
    pub account_quotas: Vec<AccountQuotaSnapshot>,

    // Telemetry, Checkpoints, Plan, Artifacts & Prompt Queueing
    pub token_usage: TokenUsageSummary,
    pub latest_checkpoint: Option<GitCheckpoint>,
    pub checkpoints: Vec<GitCheckpoint>,
    pub checkpoints_picker_open: bool,
    pub plan_steps: Vec<PlanStep>,
    pub plan_expanded: bool,
    pub artifacts: Vec<TaskArtifact>,
    pub artifacts_expanded: bool,
    pub expanded_artifact_id: Option<String>,
    pub queued_prompts: Vec<(String, Vec<PersistedAttachment>)>,

    // Composer & @file / /slash / image attachments
    pub composer_input: Entity<TextareaState>,
    pub composer_text: String,
    pub indexed_files: Vec<FileEntry>,
    pub mention_suggestions: Vec<FileEntry>,
    pub mention_selected_index: usize,
    pub slash_suggestions: Vec<SlashSuggestionItem>,
    pub slash_selected_index: usize,
    pub discovered_skills: Vec<SkillMetadata>,
    pub attached_files: Vec<String>,
    pub attached_images: Vec<PersistedAttachment>,
    pub attached_contexts: Vec<AttachedConversationContext>,
    pub project_context_count: usize,
    pub is_drawer_compact: bool,

    on_send_prompt: Option<SendPromptCallback>,
    on_permission: Option<PermissionCallback>,
    on_stop_task: Option<StopTaskCallback>,
    on_send_raw_pty: Option<SendRawPtyCallback>,
    on_profile_changed: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    on_new_task: Option<HeaderActionCallback>,
    on_toggle_mission_control: Option<HeaderActionCallback>,
    on_rewind_checkpoint: Option<RewindCheckpointCallback>,
    on_run_verify: Option<RunVerifyCallback>,
    on_select_task: Option<SelectTaskCallback>,
    on_delete_task: Option<DeleteTaskCallback>,
    on_open_file: Option<OpenFileCallback>,
    on_open_file_at: Option<OpenFileAtCallback>,
    on_open_diff: Option<OpenDiffCallback>,
    on_open_external_history: Option<HeaderActionCallback>,
    on_open_jobs: Option<HeaderActionCallback>,
    on_insert_code: Option<InsertCodeCallback>,
    on_run_snippet: Option<RunSnippetCallback>,
    on_revert_file: Option<RevertFileCallback>,
    on_compact_context: Option<CompactContextCallback>,
    on_resolve_context: Option<ResolveContextCallback>,
    on_open_accounts: Option<ChatOpenAccountsCallback>,
    on_switch_account: Option<ChatSwitchAccountCallback>,
    on_select_model: Option<ChatSelectModelCallback>,
    _sub: Subscription,
}

impl AgentChatView {
    pub fn new(
        default_profile_id: String,
        profiles: Vec<ChatProfileChoice>,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .submit_on_enter(true)
                .placeholder("Ask anything... (@ files, / commands)")
        });
        let pty_focus = cx.focus_handle();

        let sub = cx.subscribe_in(
            &composer_input,
            window,
            |this, entity, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    let text = entity.read(cx).value().to_string();
                    this.composer_text = text.clone();
                    if let Some(cmds) = resolve_slash_suggestions(&text, &this.discovered_skills) {
                        this.slash_suggestions = cmds;
                        this.slash_selected_index = 0;
                        this.mention_suggestions.clear();
                    } else {
                        this.slash_suggestions.clear();
                        this.slash_selected_index = 0;
                        if let Some((_, matches)) =
                            resolve_at_mentions_with_context(&this.indexed_files, &text, 10)
                        {
                            this.mention_suggestions = matches;
                            this.mention_selected_index = 0;
                        } else {
                            this.mention_suggestions.clear();
                            this.mention_selected_index = 0;
                        }
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if !this.slash_suggestions.is_empty() {
                        let len = this.slash_suggestions.len();
                        let idx = this.slash_selected_index.min(len - 1);
                        let cmd = this.slash_suggestions[idx].name.clone();
                        if cmd == "/clear" || cmd == "/verify" || cmd == "/compact" {
                            this.composer_input.update(cx, |ta, cx| {
                                ta.set_value(cmd.clone(), window, cx);
                            });
                            this.slash_suggestions.clear();
                            this.submit_prompt(window, cx);
                        } else {
                            this.accept_slash_command(&cmd, window, cx);
                        }
                    } else if !this.mention_suggestions.is_empty() {
                        let len = this.mention_suggestions.len();
                        let idx = this.mention_selected_index.min(len - 1);
                        let disp = this.mention_suggestions[idx].display_path.clone();
                        this.accept_mention(&disp, window, cx);
                    } else if *secondary || !*shift {
                        this.submit_prompt(window, cx);
                    }
                }
                _ => {}
            },
        );

        Self {
            active_task_id: None,
            active_thread_id: None,
            active_task_title: "New chat".to_string(),
            active_status: AgentStatus::Idle,
            active_status_note: None,
            view_mode: AgentThreadMode::Chat,
            messages: Vec::new(),
            visible_message_limit: DEFAULT_VISIBLE_CHAT_MESSAGES,
            pending_permissions: Vec::new(),
            pty_session: None,
            pty_log_tail: Vec::new(),
            pty_focus,
            messages_scroll: ScrollHandle::new(),
            auto_scroll_pinned: true,
            pending_scroll_to_bottom: false,
            workspace_name: String::new(),
            workspace_root_count: 0,
            active_editor_file: None,
            working_dir_hint: None,
            changed_files: Vec::new(),
            changed_files_additions: 0,
            changed_files_deletions: 0,
            changed_files_expanded: false,
            copied_message_id: None,
            profiles,
            selected_profile_id: default_profile_id,
            profile_picker_open: false,
            show_unavailable_profiles: false,
            available_models: HashMap::new(),
            selected_models: HashMap::new(),
            model_picker_open: false,
            use_worktree: false,
            interaction_mode: AgentInteractionMode::Agent,
            recent_tasks: Vec::new(),
            history_picker_open: false,
            account_quotas: Vec::new(),
            token_usage: TokenUsageSummary::default(),
            latest_checkpoint: None,
            checkpoints: Vec::new(),
            checkpoints_picker_open: false,
            plan_steps: Vec::new(),
            plan_expanded: false,
            artifacts: Vec::new(),
            artifacts_expanded: false,
            expanded_artifact_id: None,
            queued_prompts: Vec::new(),
            composer_input,
            composer_text: String::new(),
            indexed_files: Vec::new(),
            mention_suggestions: Vec::new(),
            mention_selected_index: 0,
            slash_suggestions: Vec::new(),
            slash_selected_index: 0,
            discovered_skills: Vec::new(),
            attached_files: Vec::new(),
            attached_images: Vec::new(),
            attached_contexts: Vec::new(),
            project_context_count: 0,
            is_drawer_compact: compact,
            on_send_prompt: None,
            on_permission: None,
            on_stop_task: None,
            on_send_raw_pty: None,
            on_profile_changed: None,
            on_new_task: None,
            on_toggle_mission_control: None,
            on_rewind_checkpoint: None,
            on_run_verify: None,
            on_select_task: None,
            on_delete_task: None,
            on_open_file: None,
            on_open_file_at: None,
            on_open_diff: None,
            on_open_external_history: None,
            on_open_jobs: None,
            on_insert_code: None,
            on_run_snippet: None,
            on_revert_file: None,
            on_compact_context: None,
            on_resolve_context: None,
            on_open_accounts: None,
            on_switch_account: None,
            on_select_model: None,
            _sub: sub,
        }
    }

    pub fn set_callbacks(
        &mut self,
        on_send_prompt: SendPromptCallback,
        on_permission: PermissionCallback,
        on_stop_task: StopTaskCallback,
        on_send_raw_pty: SendRawPtyCallback,
    ) {
        self.on_send_prompt = Some(on_send_prompt);
        self.on_permission = Some(on_permission);
        self.on_stop_task = Some(on_stop_task);
        self.on_send_raw_pty = Some(on_send_raw_pty);
    }

    pub fn set_header_callbacks(
        &mut self,
        on_new_task: HeaderActionCallback,
        on_toggle_mission_control: HeaderActionCallback,
    ) {
        self.on_new_task = Some(on_new_task);
        self.on_toggle_mission_control = Some(on_toggle_mission_control);
    }

    pub fn set_on_profile_changed(&mut self, cb: Rc<dyn Fn(String, &mut Window, &mut App)>) {
        self.on_profile_changed = Some(cb);
    }

    pub fn set_action_callbacks(
        &mut self,
        on_rewind_checkpoint: RewindCheckpointCallback,
        on_run_verify: RunVerifyCallback,
    ) {
        self.on_rewind_checkpoint = Some(on_rewind_checkpoint);
        self.on_run_verify = Some(on_run_verify);
    }

    pub fn set_on_select_task(&mut self, cb: SelectTaskCallback) {
        self.on_select_task = Some(cb);
    }

    pub fn set_workspace_action_callbacks(
        &mut self,
        on_delete_task: DeleteTaskCallback,
        on_open_file: OpenFileCallback,
        on_open_diff: OpenDiffCallback,
    ) {
        self.on_delete_task = Some(on_delete_task);
        self.on_open_file = Some(on_open_file);
        self.on_open_diff = Some(on_open_diff);
    }

    pub fn set_on_open_external_history(&mut self, cb: HeaderActionCallback) {
        self.on_open_external_history = Some(cb);
    }

    pub fn set_on_open_jobs(&mut self, cb: HeaderActionCallback) {
        self.on_open_jobs = Some(cb);
    }

    pub fn set_rich_action_callbacks(
        &mut self,
        on_open_file_at: OpenFileAtCallback,
        on_insert_code: InsertCodeCallback,
        on_run_snippet: RunSnippetCallback,
        on_revert_file: RevertFileCallback,
        on_compact_context: CompactContextCallback,
    ) {
        self.on_open_file_at = Some(on_open_file_at);
        self.on_insert_code = Some(on_insert_code);
        self.on_run_snippet = Some(on_run_snippet);
        self.on_revert_file = Some(on_revert_file);
        self.on_compact_context = Some(on_compact_context);
    }

    pub fn set_on_resolve_context(&mut self, cb: ResolveContextCallback) {
        self.on_resolve_context = Some(cb);
    }

    pub fn set_discovered_skills(&mut self, skills: Vec<SkillMetadata>, cx: &mut Context<Self>) {
        self.discovered_skills = skills;
        cx.notify();
    }

    fn trigger_insert_code(&self, code: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ref cb) = self.on_insert_code {
            cb(code, window, cx);
        } else {
            cx.write_to_clipboard(ClipboardItem::new_string(code));
        }
    }

    fn trigger_run_snippet(&self, code: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ref cb) = self.on_run_snippet {
            cb(code, window, cx);
        }
    }

    fn handle_markdown_link_click(
        &self,
        raw_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = raw_url.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let _ = crate::terminal_panel::open_url_in_default_browser(trimmed);
            return;
        }
        if let Some((path, line_opt)) = self.resolve_markdown_file_link(trimmed) {
            if let Some(ref cb) = self.on_open_file_at {
                cb(path, line_opt, window, cx);
            } else if let Some(ref cb) = self.on_open_file {
                cb(path, window, cx);
            }
        }
    }

    fn resolve_markdown_file_link(&self, raw: &str) -> Option<(PathBuf, Option<usize>)> {
        let mut s = raw.trim();
        let mut line_opt: Option<usize> = None;
        if let Some(rest) = s.strip_prefix("file:///") {
            let decoded = rest.replace("%20", " ").replace("%3A", ":").replace("%3a", ":");
            let owned = if decoded.len() >= 2 && decoded.as_bytes()[1] == b':' {
                decoded
            } else {
                format!("/{decoded}")
            };
            return self.parse_path_and_line(&owned);
        }
        if let Some((before, after)) = s.rsplit_once("#L") {
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>() {
                line_opt = Some(n);
                s = before;
            }
        }
        if let Some((path, parsed_line)) = self.parse_path_and_line(s) {
            return Some((path, line_opt.or(parsed_line)));
        }
        None
    }

    fn parse_path_and_line(&self, raw: &str) -> Option<(PathBuf, Option<usize>)> {
        let mut path_part = raw.trim();
        let mut line_opt: Option<usize> = None;
        if let Some((before, after)) = path_part.rsplit_once('#')
            && let Some(lnum_str) = after.strip_prefix('L').or_else(|| after.strip_prefix('l'))
        {
            let digits: String = lnum_str.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>() {
                line_opt = Some(n);
                path_part = before;
            }
        }
        if line_opt.is_none()
            && let Some((before, after)) = path_part.rsplit_once(':')
            && !after.is_empty()
            && after.chars().all(|c| c.is_ascii_digit())
            && let Ok(n) = after.parse::<usize>()
        {
            if let Some((before2, after2)) = before.rsplit_once(':')
                && !after2.is_empty()
                && after2.chars().all(|c| c.is_ascii_digit())
                && let Ok(line_n) = after2.parse::<usize>()
            {
                line_opt = Some(line_n);
                path_part = before2;
            } else {
                line_opt = Some(n);
                path_part = before;
            }
        }
        let resolved = self.resolve_tool_file_path(path_part)?;
        Some((resolved, line_opt))
    }

    pub fn attach_external_context(
        &mut self,
        ctx_item: AttachedConversationContext,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = self
            .attached_contexts
            .iter_mut()
            .find(|c| c.id == ctx_item.id)
        {
            *existing = ctx_item;
        } else {
            self.attached_contexts.push(ctx_item);
        }
        cx.notify();
    }

    pub fn remove_external_context(&mut self, id: &str, cx: &mut Context<Self>) {
        let before = self.attached_contexts.len();
        self.attached_contexts.retain(|c| c.id != id);
        if self.attached_contexts.len() != before {
            cx.notify();
        }
    }

    pub fn has_attached_context(&self, id: &str) -> bool {
        self.attached_contexts.iter().any(|c| c.id == id)
    }

    pub fn set_project_context_count(&mut self, count: usize, cx: &mut Context<Self>) {
        if self.project_context_count != count {
            self.project_context_count = count;
            cx.notify();
        }
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_input.update(cx, |ta, cx| ta.focus(window, cx));
    }

    pub fn set_active_editor_file(
        &mut self,
        active: Option<(String, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        if self.active_editor_file != active {
            self.active_editor_file = active;
            cx.notify();
        }
    }

    pub fn set_working_dir_hint(&mut self, dir: Option<PathBuf>) {
        self.working_dir_hint = dir;
    }

    pub fn set_changed_files(
        &mut self,
        files: Vec<ChatChangedFileItem>,
        additions: usize,
        deletions: usize,
        cx: &mut Context<Self>,
    ) {
        if self.changed_files != files
            || self.changed_files_additions != additions
            || self.changed_files_deletions != deletions
        {
            self.changed_files = files;
            self.changed_files_additions = additions;
            self.changed_files_deletions = deletions;
            if self.changed_files.is_empty() {
                self.changed_files_expanded = false;
            }
            cx.notify();
        }
    }

    fn request_scroll_to_bottom(&mut self, force: bool) {
        if force {
            self.auto_scroll_pinned = true;
        }
        if self.auto_scroll_pinned {
            self.pending_scroll_to_bottom = true;
        }
    }

    fn dismiss_open_popovers(&mut self, cx: &mut Context<Self>) {
        if self.profile_picker_open || self.model_picker_open || self.history_picker_open {
            self.profile_picker_open = false;
            self.model_picker_open = false;
            self.history_picker_open = false;
            cx.notify();
        }
    }

    fn copy_text_with_feedback(&mut self, msg_id: String, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_message_id = Some(msg_id.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1400))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.copied_message_id.as_deref() == Some(msg_id.as_str()) {
                    view.copied_message_id = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn resolve_tool_file_path(&self, raw: &str) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(trimmed);
        if candidate.is_absolute() && candidate.is_file() {
            return Some(candidate);
        }
        if let Some(ref wd) = self.working_dir_hint {
            let joined = wd.join(trimmed);
            if joined.is_file() {
                return Some(joined);
            }
        }
        let norm = trimmed.replace('\\', "/");
        if let Some(entry) = self.indexed_files.iter().find(|e| {
            e.display_path == norm
                || e.display_path.ends_with(&format!("/{norm}"))
                || e.full_path.to_string_lossy().replace('\\', "/").ends_with(&norm)
        }) && entry.full_path.is_file()
        {
            return Some(entry.full_path.clone());
        }
        if candidate.is_absolute() {
            Some(candidate)
        } else {
            self.working_dir_hint.as_ref().map(|wd| wd.join(trimmed))
        }
    }

    fn retry_from_assistant_index(
        &mut self,
        msg_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_status == AgentStatus::Working {
            return;
        }
        let prior_user = self.messages[..msg_ix.min(self.messages.len())]
            .iter()
            .rev()
            .find(|m| m.role == PersistedMessageRole::User)
            .map(|m| (m.content.clone(), m.attachments.clone()));
        let Some((prompt, attachments)) = prior_user else {
            return;
        };
        if prompt.trim().is_empty() && attachments.is_empty() {
            return;
        }
        self.request_scroll_to_bottom(true);
        if let Some(ref cb) = self.on_send_prompt {
            let profile_id = self.selected_profile_id.clone();
            let use_wt = self.use_worktree;
            cb(prompt, attachments, profile_id, use_wt, window, cx);
        }
        cx.notify();
    }

    pub fn set_account_callbacks(
        &mut self,
        on_open_accounts: ChatOpenAccountsCallback,
        on_switch_account: ChatSwitchAccountCallback,
    ) {
        self.on_open_accounts = Some(on_open_accounts);
        self.on_switch_account = Some(on_switch_account);
    }

    pub fn set_account_quotas(
        &mut self,
        quotas: Vec<AccountQuotaSnapshot>,
        cx: &mut Context<Self>,
    ) {
        self.account_quotas = quotas;
        cx.notify();
    }

    pub fn set_on_select_model(&mut self, cb: ChatSelectModelCallback) {
        self.on_select_model = Some(cb);
    }

    pub fn set_available_models(
        &mut self,
        models: HashMap<String, Vec<AgentModelOption>>,
        cx: &mut Context<Self>,
    ) {
        self.available_models = models;
        cx.notify();
    }

    pub fn set_selected_models(
        &mut self,
        selected: HashMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.selected_models = selected;
        cx.notify();
    }

    fn model_storage_key_for_profile(profile_id: &str) -> String {
        AgentAccountProvider::from_profile_id(profile_id)
            .map(|p| p.key().to_string())
            .unwrap_or_else(|| profile_id.to_string())
    }

    pub fn models_for_selected_profile(&self) -> Vec<AgentModelOption> {
        if let Some(list) = self.available_models.get(&self.selected_profile_id)
            && !list.is_empty()
        {
            return list.clone();
        }
        if let Some(prov) = AgentAccountProvider::from_profile_id(&self.selected_profile_id) {
            if let Some(list) = self.available_models.get(prov.key())
                && !list.is_empty()
            {
                return list.clone();
            }
            return builtin_models_for_provider(prov);
        }
        if let Some(choice) = self
            .profiles
            .iter()
            .find(|p| p.profile.id == self.selected_profile_id)
            && let Some(ref cfg) = choice.profile.llm_config
            && !cfg.model.trim().is_empty()
        {
            return vec![AgentModelOption {
                id: cfg.model.clone(),
                name: cfg.model.clone(),
                group: None,
            }];
        }
        Vec::new()
    }

    pub fn selected_model_id_for_current(&self) -> Option<String> {
        if let Some(m) = self
            .selected_models
            .get(&self.selected_profile_id)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(m.clone());
        }
        let key = Self::model_storage_key_for_profile(&self.selected_profile_id);
        self.selected_models
            .get(&key)
            .filter(|s| !s.trim().is_empty())
            .cloned()
    }

    pub fn active_model_display_label(&self) -> String {
        let models = self.models_for_selected_profile();
        if let Some(sel_id) = self.selected_model_id_for_current() {
            if let Some(found) = models.iter().find(|m| m.id == sel_id) {
                return found.name.clone();
            }
            return sel_id;
        }
        "Auto".to_string()
    }

    pub fn set_recent_tasks(&mut self, tasks: Vec<ChatRecentTaskItem>, cx: &mut Context<Self>) {
        self.recent_tasks = tasks;
        cx.notify();
    }

    pub fn set_workspace_context(
        &mut self,
        workspace_name: String,
        root_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_name != workspace_name || self.workspace_root_count != root_count {
            self.workspace_name = workspace_name;
            self.workspace_root_count = root_count;
            cx.notify();
        }
    }

    pub fn set_working_status(&mut self, note: impl Into<String>, cx: &mut Context<Self>) {
        self.active_status = AgentStatus::Working;
        self.active_status_note = Some(note.into());
        cx.notify();
    }

    pub fn mark_start_failed(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.active_status = AgentStatus::Failed;
        self.active_status_note = Some(reason.to_string());
        let text = format!("**Error:** {reason}");
        let msg = self.ensure_assistant_message(cx);
        msg.content.push_str(&text);
        if let Some(ref md) = msg.markdown_state {
            md.update(cx, |tv, cx| tv.push_str(&text, cx));
        } else {
            let initial = msg.content.clone();
            msg.markdown_state = Some(cx.new(|cx| TextViewState::markdown(&initial, cx)));
        }
        cx.notify();
    }

    fn handle_clipboard_paste(
        &mut self,
        clipboard: &ClipboardItem,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut added_any = false;
        for entry in &clipboard.entries {
            match entry {
                ClipboardEntry::Image(img_data) => {
                    if let Some(att) = persist_clipboard_image(img_data) {
                        self.attached_images.push(att);
                        added_any = true;
                    }
                }
                ClipboardEntry::ExternalPaths(ext) => {
                    for p in ext.paths() {
                        if let Some(att) = persist_image_file(p) {
                            self.attached_images.push(att);
                            added_any = true;
                        }
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if added_any {
            cx.notify();
            return true;
        }
        false
    }

    fn pick_image_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach Image(s)".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let mut saved = Vec::new();
                for path in paths {
                    if let Some(att) = persist_image_file(&path) {
                        saved.push(att);
                    }
                }
                if !saved.is_empty() {
                    let _ = this.update(cx, |chat, cx| {
                        chat.attached_images.extend(saved);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// Pops the next queued follow-up prompt (if any) for automatic dispatch when a turn finishes.
    pub fn take_next_queued_prompt(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(String, Vec<PersistedAttachment>, String, bool)> {
        if self.queued_prompts.is_empty() {
            return None;
        }
        let (next, atts) = self.queued_prompts.remove(0);
        cx.notify();
        Some((next, atts, self.selected_profile_id.clone(), self.use_worktree))
    }

    pub fn set_profiles(
        &mut self,
        profiles: Vec<ChatProfileChoice>,
        selected_profile_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.profiles = profiles;
        if let Some(id) = selected_profile_id
            && !id.trim().is_empty()
        {
            self.selected_profile_id = id;
        }
        cx.notify();
    }

    pub fn set_indexed_files(&mut self, files: Vec<FileEntry>, cx: &mut Context<Self>) {
        self.indexed_files = files;
        if let Some((_, matches)) =
            resolve_at_mentions_with_context(&self.indexed_files, &self.composer_text, 10)
        {
            self.mention_suggestions = matches;
        }
        cx.notify();
    }

    /// Loads a persisted `AgentTaskRecord` into the chat view (creating one `Entity<TextViewState>`
    /// per assistant/system message for efficient Markdown rendering).
    pub fn load_task_record(
        &mut self,
        task: Option<&AgentTaskRecord>,
        live_status: Option<AgentStatus>,
        pty_session: Option<Arc<TerminalSession>>,
        pty_log_tail: Vec<String>,
        pending_permissions: Vec<PendingPermissionPrompt>,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = task else {
            self.active_task_id = None;
            self.active_thread_id = None;
            self.active_task_title = "New chat".to_string();
            self.active_status = AgentStatus::Idle;
            self.active_status_note = None;
            self.messages.clear();
            self.pending_permissions.clear();
            self.pty_session = None;
            self.pty_log_tail.clear();
            self.token_usage = TokenUsageSummary::default();
            self.latest_checkpoint = None;
            self.checkpoints.clear();
            self.checkpoints_picker_open = false;
            self.plan_steps.clear();
            self.artifacts.clear();
            self.expanded_artifact_id = None;
            self.queued_prompts.clear();
            cx.notify();
            return;
        };

        self.active_task_id = Some(task.id.clone());
        self.active_task_title = task.title.clone();
        self.token_usage = task.token_usage.clone();
        self.checkpoints = task.checkpoints.clone();
        self.latest_checkpoint = task.checkpoints.last().cloned();
        self.plan_steps = task.plan_steps.clone();
        self.artifacts = task.artifacts.clone();
        self.active_status = live_status.unwrap_or(match task.status {
            tylos_workspace::PersistedTaskStatus::Running => AgentStatus::Working,
            tylos_workspace::PersistedTaskStatus::WaitingForInput => AgentStatus::WaitingForInput,
            tylos_workspace::PersistedTaskStatus::Failed => AgentStatus::Failed,
            tylos_workspace::PersistedTaskStatus::Exited => AgentStatus::Exited,
            _ => AgentStatus::Idle,
        });
        self.active_status_note = task.status_note.clone();
        if !task.agent_profile_id.is_empty() {
            self.selected_profile_id = task.agent_profile_id.clone();
        }
        self.pty_session = pty_session;
        self.pty_log_tail = pty_log_tail;
        self.pending_permissions = pending_permissions;

        self.visible_message_limit = DEFAULT_VISIBLE_CHAT_MESSAGES;
        if let Some(thread) = task.threads.last() {
            self.active_thread_id = Some(thread.id.clone());
            self.view_mode = thread.mode;
            let total = thread.messages.len();
            let md_start = total.saturating_sub(self.visible_message_limit);
            self.messages = thread
                .messages
                .iter()
                .enumerate()
                .map(|(ix, m)| {
                    let md_state = if ix >= md_start
                        && m.role != PersistedMessageRole::User
                        && !m.content.is_empty()
                    {
                        Some(create_bounded_markdown_state(&m.content, cx))
                    } else {
                        None
                    };
                    ChatMessageItem {
                        id: m.id.clone(),
                        role: m.role,
                        content: m.content.clone(),
                        markdown_state: md_state,
                        thinking: m.thinking.clone().unwrap_or_default(),
                        thinking_expanded: false,
                        tool_calls: m
                            .tool_calls
                            .iter()
                            .map(ChatToolCallItem::from_persisted)
                            .collect(),
                        tool_calls_expanded: false,
                        attachments: m.attachments.clone(),
                    }
                })
                .collect();
        } else {
            self.active_thread_id = None;
            self.messages.clear();
        }
        self.request_scroll_to_bottom(true);
        cx.notify();
    }

    pub fn attach_pty_session(
        &mut self,
        task_id: &str,
        pty_session: Option<Arc<TerminalSession>>,
        cx: &mut Context<Self>,
    ) {
        if self.active_task_id.as_deref() == Some(task_id) {
            self.pty_session = pty_session;
            if self.active_status == AgentStatus::Working {
                self.active_status_note = Some("Thinking...".to_string());
            }
            cx.notify();
        }
    }

    pub fn prepare_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_task_id = None;
        self.active_thread_id = None;
        self.active_task_title = "New chat".to_string();
        self.active_status = AgentStatus::Idle;
        self.active_status_note = None;
        self.messages.clear();
        self.pending_permissions.clear();
        self.pty_session = None;
        self.pty_log_tail.clear();
        self.token_usage = TokenUsageSummary::default();
        self.latest_checkpoint = None;
        self.queued_prompts.clear();
        self.attached_images.clear();
        self.changed_files.clear();
        self.changed_files_additions = 0;
        self.changed_files_deletions = 0;
        self.changed_files_expanded = false;
        self.auto_scroll_pinned = true;
        self.pending_scroll_to_bottom = false;
        self.view_mode = AgentThreadMode::Chat;
        self.composer_input.update(cx, |ta, cx| ta.focus(window, cx));
        cx.notify();
    }

    /// Incrementally applies a streaming [`AgentEvent`] without touching unrelated IDE views.
    pub fn apply_agent_event(&mut self, ev: &AgentEvent, cx: &mut Context<Self>) {
        if self.active_task_id.as_deref() != Some(ev.task_id()) {
            return;
        }
        match ev {
            AgentEvent::StatusChanged { status, reason, .. } => {
                self.active_status = *status;
                if let Some(r) = reason
                    && !r.trim().is_empty()
                {
                    self.active_status_note = Some(r.clone());
                } else if *status == AgentStatus::Idle {
                    self.active_status_note = None;
                }
                if *status != AgentStatus::WaitingForInput {
                    self.pending_permissions.clear();
                }
                cx.notify();
            }
            AgentEvent::ThinkingDelta { delta, .. } => {
                self.active_status = AgentStatus::Working;
                self.active_status_note = Some("Thinking...".to_string());
                let msg = self.ensure_assistant_message(cx);
                let was_empty = msg.thinking.is_empty();
                msg.thinking.push_str(delta);
                if was_empty && msg.content.is_empty() {
                    msg.thinking_expanded = true;
                }
                self.request_scroll_to_bottom(false);
                cx.notify();
            }
            AgentEvent::MarkdownDelta { delta, .. } => {
                self.active_status = AgentStatus::Working;
                self.active_status_note = Some("Responding...".to_string());
                let msg = self.ensure_assistant_message(cx);
                msg.content.push_str(delta);
                if let Some(ref md) = msg.markdown_state {
                    md.update(cx, |tv, cx| tv.push_str(delta, cx));
                } else {
                    let initial = msg.content.clone();
                    let ent = cx.new(|cx| TextViewState::markdown(&initial, cx));
                    msg.markdown_state = Some(ent);
                }
                self.request_scroll_to_bottom(false);
                cx.notify();
            }
            AgentEvent::ToolCallUpdate {
                tool_call_id,
                name,
                arguments_json,
                status,
                output,
                ..
            } => {
                if *status == ToolCallStatus::Running {
                    self.active_status = AgentStatus::Working;
                    self.active_status_note = Some(format!("Running {name}..."));
                }
                let msg = self.ensure_assistant_message(cx);
                if let Some(existing) = msg.tool_calls.iter_mut().find(|c| c.id == *tool_call_id) {
                    existing.status = *status;
                    if !arguments_json.is_empty() {
                        existing.arguments_json = arguments_json.clone();
                        existing.refresh_summary();
                    }
                    if output.is_some() {
                        existing.output = output.clone();
                    }
                } else {
                    msg.tool_calls.push(ChatToolCallItem::new(
                        tool_call_id.clone(),
                        name.clone(),
                        arguments_json.clone(),
                        *status,
                        output.clone(),
                    ));
                }
                self.request_scroll_to_bottom(false);
                cx.notify();
            }
            AgentEvent::PermissionRequired {
                request_id,
                tool_name,
                description,
                arguments_json,
                ..
            } => {
                self.active_status = AgentStatus::WaitingForInput;
                self.active_status_note = Some(format!("Approval needed: {tool_name}"));
                if !self
                    .pending_permissions
                    .iter()
                    .any(|p| p.request_id == *request_id)
                {
                    self.pending_permissions.push(PendingPermissionPrompt {
                        request_id: request_id.clone(),
                        tool_name: tool_name.clone(),
                        description: description.clone(),
                        arguments_json: arguments_json.clone(),
                    });
                }
                cx.notify();
            }
            AgentEvent::PtyOutputUpdated { text_delta, .. } => {
                for line in text_delta.lines() {
                    self.pty_log_tail.push(line.to_string());
                }
                if self.pty_log_tail.len() > 400 {
                    let drain = self.pty_log_tail.len() - 400;
                    self.pty_log_tail.drain(..drain);
                }
                cx.notify();
            }
            AgentEvent::TurnCompleted { .. } => {
                if self.active_status == AgentStatus::Working {
                    self.active_status = AgentStatus::Idle;
                }
                self.active_status_note = None;
                cx.notify();
            }
            AgentEvent::UsageUpdated {
                input_tokens,
                cached_input_tokens,
                output_tokens,
                estimated_cost_micros_usd,
                ..
            } => {
                self.token_usage.input_tokens = self
                    .token_usage
                    .input_tokens
                    .saturating_add(*input_tokens);
                self.token_usage.output_tokens = self
                    .token_usage
                    .output_tokens
                    .saturating_add(*output_tokens);
                self.token_usage.cache_read_tokens = self
                    .token_usage
                    .cache_read_tokens
                    .saturating_add(*cached_input_tokens);
                self.token_usage.estimated_cost_micros_usd = self
                    .token_usage
                    .estimated_cost_micros_usd
                    .saturating_add(*estimated_cost_micros_usd);
                cx.notify();
            }
            AgentEvent::CheckpointCreated { checkpoint, .. } => {
                self.latest_checkpoint = Some(checkpoint.clone());
                if !self.checkpoints.iter().any(|c| c.id == checkpoint.id) {
                    self.checkpoints.push(checkpoint.clone());
                }
                cx.notify();
            }
            AgentEvent::PlanUpdated { steps, .. } => {
                self.plan_steps = steps.clone();
                cx.notify();
            }
            AgentEvent::ArtifactCreated { artifact, .. } => {
                if let Some(existing) = self.artifacts.iter_mut().find(|a| a.id == artifact.id) {
                    *existing = artifact.clone();
                } else {
                    self.artifacts.push(artifact.clone());
                }
                cx.notify();
            }
            AgentEvent::Error { message, .. } => {
                let text = format!("\n\n**Error:** {message}");
                let msg = self.ensure_assistant_message(cx);
                msg.content.push_str(&text);
                if let Some(ref md) = msg.markdown_state {
                    md.update(cx, |tv, cx| tv.push_str(&text, cx));
                } else {
                    let initial = msg.content.clone();
                    msg.markdown_state = Some(cx.new(|cx| TextViewState::markdown(&initial, cx)));
                }
                cx.notify();
            }
        }
    }

    pub fn append_user_message(
        &mut self,
        text: &str,
        attachments: Vec<PersistedAttachment>,
        cx: &mut Context<Self>,
    ) {
        self.messages.push(ChatMessageItem {
            id: format!("user-{}", self.messages.len() + 1),
            role: PersistedMessageRole::User,
            content: text.to_string(),
            markdown_state: None,
            thinking: String::new(),
            thinking_expanded: false,
            tool_calls: Vec::new(),
            tool_calls_expanded: false,
            attachments,
        });
        self.request_scroll_to_bottom(true);
        cx.notify();
    }

    fn ensure_assistant_message(&mut self, cx: &mut Context<Self>) -> &mut ChatMessageItem {
        let need_new = self
            .messages
            .last()
            .is_none_or(|m| m.role != PersistedMessageRole::Assistant);
        if need_new {
            let md = cx.new(|cx| TextViewState::markdown("", cx));
            self.messages.push(ChatMessageItem {
                id: format!("asst-{}", self.messages.len() + 1),
                role: PersistedMessageRole::Assistant,
                content: String::new(),
                markdown_state: Some(md),
                thinking: String::new(),
                thinking_expanded: false,
                tool_calls: Vec::new(),
                tool_calls_expanded: false,
                attachments: Vec::new(),
            });
        }
        self.messages.last_mut().expect("just pushed")
    }

    fn accept_mention(&mut self, display_path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let updated = apply_at_file_mention(&self.composer_text, display_path);
        self.composer_text = updated.clone();
        if !self.attached_files.iter().any(|p| p == display_path) {
            self.attached_files.push(display_path.to_string());
        }
        self.mention_suggestions.clear();
        self.composer_input.update(cx, |ta, cx| {
            ta.set_value(updated, window, cx);
            ta.focus(window, cx);
        });
        cx.notify();
    }

    fn accept_slash_command(
        &mut self,
        cmd_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let updated = format!("{cmd_name} ");
        self.composer_text = updated.clone();
        self.slash_suggestions.clear();
        self.slash_selected_index = 0;
        self.composer_input.update(cx, |ta, cx| {
            ta.set_value(updated, window, cx);
            ta.focus(window, cx);
        });
        cx.notify();
    }

    fn submit_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.composer_input.read(cx).value().to_string();
        let expanded = expand_slash_command_with_skills(&raw, &self.discovered_skills);
        if expanded == "__TYLOS_ACTION_CLEAR__" {
            self.composer_text.clear();
            self.slash_suggestions.clear();
            self.composer_input
                .update(cx, |ta, cx| ta.set_value("", window, cx));
            if let Some(ref cb) = self.on_new_task {
                cb(window, cx);
            } else {
                self.prepare_new_task(window, cx);
            }
            return;
        }
        if expanded == "__TYLOS_ACTION_VERIFY__" {
            self.composer_text.clear();
            self.slash_suggestions.clear();
            self.composer_input
                .update(cx, |ta, cx| ta.set_value("", window, cx));
            if let (Some(tid), Some(cb)) = (&self.active_task_id, &self.on_run_verify) {
                cb(tid.clone(), window, cx);
            }
            return;
        }
        if expanded == "__TYLOS_ACTION_COMPACT__" {
            self.composer_text.clear();
            self.slash_suggestions.clear();
            self.composer_input
                .update(cx, |ta, cx| ta.set_value("", window, cx));
            if let (Some(tid), Some(cb)) = (&self.active_task_id, &self.on_compact_context) {
                cb(tid.clone(), window, cx);
            } else if let Some(ref cb) = self.on_send_prompt {
                cb(
                    "Produce a crisp summary of everything accomplished so far, remaining work, and key file paths so the session context stays compact.".to_string(),
                    Vec::new(),
                    self.selected_profile_id.clone(),
                    self.use_worktree,
                    window,
                    cx,
                );
            }
            return;
        }

        let with_mode = if raw.trim_start().starts_with('/') {
            expanded
        } else {
            self.interaction_mode.wrap_prompt(&expanded)
        };
        let mut prompt = compose_prompt_with_attachments(&with_mode, &self.attached_files);
        // Resolve live virtual `@context` tokens (`@problems`, `@git`, `@diff`, `@terminal`, `@folder`, `@symbol`, `@url`).
        let virtual_tokens = extract_virtual_context_tokens(&prompt);
        if !virtual_tokens.is_empty() {
            let mut ctx_sections = Vec::new();
            for tok in virtual_tokens {
                if let Some(ref resolver) = self.on_resolve_context
                    && let Some(resolved) = resolver(&tok, cx)
                    && !resolved.trim().is_empty()
                {
                    ctx_sections.push(format!(
                        "<ide_context source=\"@{tok}\">\n{}\n</ide_context>",
                        resolved.trim()
                    ));
                } else if tok.to_ascii_lowercase().starts_with("url:") {
                    let url = &tok[4..];
                    ctx_sections.push(format!(
                        "<ide_context source=\"@{tok}\">\nReference URL requested by user: {url}\n</ide_context>"
                    ));
                }
            }
            if !ctx_sections.is_empty() {
                prompt = format!("{}\n\n{prompt}", ctx_sections.join("\n\n"));
            }
        }
        let attachments = std::mem::take(&mut self.attached_images);
        let attached_contexts = std::mem::take(&mut self.attached_contexts);
        if prompt.is_empty() && attachments.is_empty() && attached_contexts.is_empty() {
            return;
        }
        if prompt.is_empty() && !attachments.is_empty() {
            prompt = "Analyze the attached image(s).".to_string();
        } else if prompt.is_empty() && !attached_contexts.is_empty() {
            prompt = "Continue from the referenced conversation context above.".to_string();
        }
        let clean_title_preview: String = prompt
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("New chat")
            .chars()
            .take(48)
            .collect();
        if let Some(ctx_prefix) =
            format_referenced_conversations_prefix(&attached_contexts, 18_000)
        {
            prompt = format!("{ctx_prefix}\n\n{prompt}");
        }
        self.composer_text.clear();
        self.attached_files.clear();
        self.mention_suggestions.clear();
        self.slash_suggestions.clear();
        self.composer_input
            .update(cx, |ta, cx| ta.set_value("", window, cx));

        // Queue follow-ups when an active task is currently running instead of dropping them!
        if self.active_task_id.is_some() && self.active_status == AgentStatus::Working {
            self.queued_prompts.push((prompt, attachments));
            cx.notify();
            return;
        }

        // Immediate optimistic feedback when launching a brand new conversation so the user
        // sees their message + live working/thinking status instantly (<16ms).
        if self.active_task_id.is_none() {
            self.active_task_title = clean_title_preview;
            self.active_status = AgentStatus::Working;
            self.active_status_note = Some(if self.use_worktree {
                "Creating worktree & starting agent...".to_string()
            } else {
                "Starting agent session...".to_string()
            });
            self.append_user_message(&prompt, attachments.clone(), cx);
        }

        if let Some(ref cb) = self.on_send_prompt {
            let profile_id = self.selected_profile_id.clone();
            let use_wt = self.use_worktree;
            cb(prompt, attachments, profile_id, use_wt, window, cx);
        }
        cx.notify();
    }

    fn steer_queued_prompt(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.queued_prompts.len() {
            return;
        }
        let (prompt, attachments) = self.queued_prompts.remove(index);
        if let (Some(tid), Some(stop_cb)) = (&self.active_task_id, &self.on_stop_task) {
            stop_cb(tid.clone(), window, cx);
        }
        if let Some(ref cb) = self.on_send_prompt {
            let profile_id = self.selected_profile_id.clone();
            let use_wt = self.use_worktree;
            cb(prompt, attachments, profile_id, use_wt, window, cx);
        }
        cx.notify();
    }

    fn current_profile_choice(&self) -> Option<&ChatProfileChoice> {
        self.profiles
            .iter()
            .find(|c| c.profile.id == self.selected_profile_id)
    }

    fn handle_pty_keydown(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ref task_id) = self.active_task_id else {
            return;
        };
        let Some(ref cb) = self.on_send_raw_pty else {
            return;
        };
        let ks = &event.keystroke;
        let app_cursor = self
            .pty_session
            .as_ref()
            .is_some_and(|s| s.application_cursor());
        let bytes = encode_terminal_key(
            ks.key.as_str(),
            ks.modifiers.control,
            ks.modifiers.alt,
            ks.modifiers.shift,
            app_cursor,
        )
        .or_else(|| ks.key_char.as_ref().map(|s| s.as_bytes().to_vec()));
        if let Some(b) = bytes
            && !b.is_empty()
        {
            cb(task_id.clone(), b, window, cx);
            cx.stop_propagation();
        }
    }

    fn render_message_card(
        &self,
        msg_ix: usize,
        msg: &ChatMessageItem,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        if msg.role == PersistedMessageRole::User {
            let user_msg_id = msg.id.clone();
            let (ref_chips, clean_body_ref) = split_referenced_conversations_prefix(&msg.content);
            let clean_body = clean_body_ref.to_string();
            let user_text_edit = clean_body.clone();
            let user_text_copy = clean_body.clone();
            let is_copied = self.copied_message_id.as_deref() == Some(user_msg_id.as_str());
            return v_flex()
                .w_full()
                .px_3p5()
                .py_2p5()
                .gap_2()
                .rounded(px(8.))
                .bg(bg_surface())
                .border_1()
                .border_color(border_subtle())
                .when(!ref_chips.is_empty(), |el| {
                    el.child(
                        h_flex().gap_1().flex_wrap().children(ref_chips.into_iter().map(
                            |(src, title)| {
                                h_flex()
                                    .px_1p5()
                                    .py_0p5()
                                    .gap_1()
                                    .rounded(px(4.))
                                    .bg(bg_elevated())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .items_center()
                                    .child(
                                        Icon::new(LucideIcon::Clock)
                                            .size(icon_xs())
                                            .text_color(text_muted()),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_badge())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_secondary())
                                            .child(SharedString::from(src)),
                                    )
                                    .child(
                                        div()
                                            .max_w(px(180.))
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(title)),
                                    )
                            },
                        )),
                    )
                })
                .when(!msg.attachments.is_empty(), |el| {
                    el.child(
                        h_flex().gap_1p5().flex_wrap().children(
                            msg.attachments.iter().enumerate().map(|(aix, att)| {
                                let has_file = att.path.is_file();
                                let label = att.label.clone();
                                if has_file && att.mime_type.starts_with("image/") {
                                    v_flex()
                                        .id(("msg-img", msg_ix * 100 + aix))
                                        .rounded(px(6.))
                                        .overflow_hidden()
                                        .border_1()
                                        .border_color(border_subtle())
                                        .bg(bg_canvas())
                                        .child(
                                            img(att.path.clone())
                                                .w(px(112.))
                                                .h(px(76.))
                                                .object_fit(ObjectFit::Cover),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .max_w(px(112.))
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .truncate()
                                                .child(SharedString::from(label)),
                                        )
                                        .into_any_element()
                                } else {
                                    h_flex()
                                        .px_1p5()
                                        .py_0p5()
                                        .gap_1()
                                        .rounded(px(5.))
                                        .bg(bg_elevated())
                                        .items_center()
                                        .child(
                                            Icon::new(LucideIcon::Image)
                                                .size(icon_xs())
                                                .text_color(text_secondary()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_secondary())
                                                .child(SharedString::from(label)),
                                        )
                                        .into_any_element()
                                }
                            }),
                        ),
                    )
                })
                .when(!clean_body.trim().is_empty(), |el| {
                    el.child(
                        h_flex()
                            .w_full()
                            .items_start()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(text_body())
                                    .line_height(relative(1.5))
                                    .text_color(text_primary())
                                    .child(SharedString::from(clean_body)),
                            )
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(("usr-edit", msg_ix))
                                            .ghost()
                                            .small()
                                            .icon(
                                                Icon::new(LucideIcon::Pencil)
                                                    .size(icon_xs())
                                                    .text_color(text_muted()),
                                            )
                                            .tooltip("Load into input to edit & resend")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.composer_text = user_text_edit.clone();
                                                this.composer_input.update(cx, |ta, cx| {
                                                    ta.set_value(
                                                        user_text_edit.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                    ta.focus(window, cx);
                                                });
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(("usr-copy", msg_ix))
                                            .ghost()
                                            .small()
                                            .icon(
                                                Icon::new(if is_copied {
                                                    LucideIcon::Check
                                                } else {
                                                    LucideIcon::Copy
                                                })
                                                .size(icon_xs())
                                                .text_color(if is_copied {
                                                    success()
                                                } else {
                                                    text_muted()
                                                }),
                                            )
                                            .tooltip("Copy prompt")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text_with_feedback(
                                                    user_msg_id.clone(),
                                                    user_text_copy.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                })
                .into_any_element();
        }

        let has_thinking = !msg.thinking.trim().is_empty();
        let thinking_len = msg.thinking.len();
        let thinking_expanded = msg.thinking_expanded;
        let is_actively_streaming =
            self.active_status == AgentStatus::Working && msg_ix + 1 == self.messages.len();
        let is_actively_thinking = is_actively_streaming && msg.content.trim().is_empty();

        // Open, borderless assistant prose directly on the canvas (Cursor / Zed / Claude style).
        v_flex()
            .w_full()
            .px_1()
            .py_1()
            .gap_2()
            .when(has_thinking, |el| {
                let mut col = Collapsible::new().open(thinking_expanded).child(
                    h_flex()
                        .id(("think-toggle", msg_ix))
                        .px_1p5()
                        .py_1()
                        .rounded(px(5.))
                        .gap_1p5()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(bg_elevated()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(m) = this.messages.get_mut(msg_ix) {
                                m.thinking_expanded = !m.thinking_expanded;
                                cx.notify();
                            }
                        }))
                        .child(
                            Icon::new(if thinking_expanded {
                                LucideIcon::ChevronDown
                            } else {
                                LucideIcon::ChevronRight
                            })
                            .size(icon_sm())
                            .text_color(text_muted()),
                        )
                        .child(if is_actively_thinking {
                            div()
                                .id(("think-spin", msg_ix))
                                .child(Spinner::new().small().color(accent()))
                                .into_any_element()
                        } else {
                            Icon::new(LucideIcon::Brain)
                                .size(icon_sm())
                                .text_color(text_muted())
                                .into_any_element()
                        })
                        .child(
                            div()
                                .text_size(text_meta())
                                .text_color(if is_actively_thinking {
                                    accent()
                                } else {
                                    text_muted()
                                })
                                .child(if is_actively_thinking {
                                    format!("Thinking... ({thinking_len} B)")
                                } else {
                                    format!("Thought process · {thinking_len} B")
                                }),
                        ),
                );
                if thinking_expanded {
                    col = col.content(
                        div()
                            .mt_1()
                            .ml_2()
                            .pl_2p5()
                            .pr_2()
                            .py_1p5()
                            .border_l_2()
                            .border_color(border_strong())
                            .max_h(px(220.))
                            .overflow_hidden()
                            .child(
                                div()
                                    .id(("think-scroll", msg_ix))
                                    .max_h(px(240.))
                                    .overflow_y_scrollbar()
                                    .text_size(text_meta())
                                    .line_height(relative(1.5))
                                    .text_color(text_secondary())
                                    .child(SharedString::from(msg.thinking.clone())),
                            ),
                    );
                }
                el.child(col)
            })
            .when(!msg.tool_calls.is_empty(), |el| {
                const COLLAPSE_TOOL_THRESHOLD: usize = 6;
                let total_tcs = msg.tool_calls.len();
                if total_tcs > COLLAPSE_TOOL_THRESHOLD && !msg.tool_calls_expanded {
                    return el.child(
                        h_flex()
                            .id(("tc-group-expand", msg_ix))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(bg_rail())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .cursor_pointer()
                            .hover(|s| s.bg(bg_elevated()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(m) = this.messages.get_mut(msg_ix) {
                                    m.tool_calls_expanded = true;
                                    cx.notify();
                                }
                            }))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Icon::new(LucideIcon::ChevronRight)
                                            .size(icon_sm())
                                            .text_color(text_muted()),
                                    )
                                    .child(
                                        Icon::new(LucideIcon::Wrench)
                                            .size(icon_sm())
                                            .text_color(text_muted()),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_secondary())
                                            .child(format!("{total_tcs} tool calls (click to inspect)")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(text_badge())
                                    .text_color(accent())
                                    .child("Show"),
                            ),
                    );
                }

                el.child(
                    v_flex()
                        .gap_1p5()
                        .when(total_tcs > COLLAPSE_TOOL_THRESHOLD, |v| {
                            v.child(
                                h_flex()
                                    .id(("tc-group-collapse", msg_ix))
                                    .px_2()
                                    .py_1()
                                    .gap_1()
                                    .items_center()
                                    .cursor_pointer()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .hover(|s| s.text_color(text_primary()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(m) = this.messages.get_mut(msg_ix) {
                                            m.tool_calls_expanded = false;
                                            cx.notify();
                                        }
                                    }))
                                    .child(Icon::new(LucideIcon::ChevronDown).size(icon_xs()))
                                    .child(format!("Hide {total_tcs} tool calls")),
                            )
                        })
                        .children(msg.tool_calls.iter().enumerate().map(|(tc_ix, tc)| {
                            let (status_color, status_label) = match tc.status {
                                ToolCallStatus::Pending => (text_muted(), "Pending"),
                                ToolCallStatus::Running => (info(), "Running"),
                                ToolCallStatus::Completed => (success(), "Done"),
                                ToolCallStatus::Failed => (danger(), "Failed"),
                            };
                            let tc_expanded = tc.expanded;
                            let elem_id = format!("tc-{msg_ix}-{tc_ix}");
                            let summary_opt = tc.summary.clone();
                            let raw_file_opt = tc.raw_file_path.clone();
                            let is_shell_tool = tc.is_shell;
                            let has_open_file =
                                raw_file_opt.is_some() && self.on_open_file.is_some();
                            let open_jobs_cb = if is_shell_tool {
                                self.on_open_jobs.clone()
                            } else {
                                None
                            };

                            let mut col = Collapsible::new().open(tc_expanded).child(
                                h_flex()
                                    .id(SharedString::from(elem_id))
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(6.))
                                    .bg(bg_rail())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(m) = this.messages.get_mut(msg_ix)
                                            && let Some(t) = m.tool_calls.get_mut(tc_ix)
                                        {
                                            t.expanded = !t.expanded;
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                Icon::new(if raw_file_opt.is_some() {
                                                    LucideIcon::FileCode
                                                } else if is_shell_tool {
                                                    LucideIcon::Terminal
                                                } else {
                                                    LucideIcon::Wrench
                                                })
                                                .size(icon_sm())
                                                .text_color(text_muted()),
                                            )
                                            .child(
                                                div()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(text_primary())
                                                    .flex_shrink_0()
                                                    .child(SharedString::from(tc.name.clone())),
                                            )
                                            .when_some(summary_opt, |el2, sum| {
                                                el2.child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .truncate()
                                                        .child(SharedString::from(sum)),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .flex_shrink_0()
                                            .when_some(open_jobs_cb, |el2, cb| {
                                                el2.child(
                                                    Button::new((
                                                        "tc-open-jobs",
                                                        msg_ix * 1000 + tc_ix,
                                                    ))
                                                    .ghost()
                                                    .small()
                                                    .icon(
                                                        Icon::new(LucideIcon::Terminal)
                                                            .size(icon_xs())
                                                            .text_color(text_muted()),
                                                    )
                                                    .tooltip("View in Agent Jobs")
                                                    .on_click(move |_, window, cx| {
                                                        cx.stop_propagation();
                                                        cb(window, cx);
                                                    }),
                                                )
                                            })
                                            .when(has_open_file, |el2| {
                                                let raw_for_click =
                                                    raw_file_opt.clone().unwrap_or_default();
                                                el2.child(
                                                    Button::new((
                                                        "tc-open-file",
                                                        msg_ix * 1000 + tc_ix,
                                                    ))
                                                    .ghost()
                                                    .small()
                                                    .icon(
                                                        Icon::new(LucideIcon::ExternalLink)
                                                            .size(icon_xs())
                                                            .text_color(text_muted()),
                                                    )
                                                    .tooltip("Open file in editor")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            if let (Some(path), Some(cb)) = (
                                                                this.resolve_tool_file_path(
                                                                    &raw_for_click,
                                                                ),
                                                                this.on_open_file.clone(),
                                                            ) {
                                                                cb(path, window, cx);
                                                            }
                                                        },
                                                    )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded(px(99.))
                                                    .bg(status_color),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_badge())
                                                    .text_color(status_color)
                                                    .child(status_label),
                                            ),
                                    ),
                            );

                            if tc_expanded {
                                let args_text = tc.arguments_json.clone();
                                let out_text = tc.output.clone().unwrap_or_default();
                                col = col.content(
                                    div()
                                        .mt_1()
                                        .rounded(px(6.))
                                        .bg(bg_canvas())
                                        .border_1()
                                        .border_color(border_subtle())
                                        .max_h(px(200.))
                                        .overflow_hidden()
                                        .child(
                                            v_flex()
                                                .id(("tc-scroll", msg_ix * 1000 + tc_ix))
                                                .max_h(px(196.))
                                                .overflow_y_scrollbar()
                                                .p_2()
                                                .gap_1()
                                                .when(!args_text.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .line_height(relative(1.45))
                                                            .font_family(mono_font_family())
                                                            .text_color(text_secondary())
                                                            .child(SharedString::from(format!(
                                                                "args: {args_text}"
                                                            ))),
                                                    )
                                                })
                                                .when(!out_text.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .line_height(relative(1.45))
                                                            .font_family(mono_font_family())
                                                            .text_color(text_secondary())
                                                            .child(SharedString::from(out_text)),
                                                    )
                                                }),
                                        ),
                                );
                            }
                            col
                        })),
                )
            })
            .when_some(msg.markdown_state.as_ref(), |el, md_state| {
                let weak_cb = cx.entity().downgrade();
                let weak_lnk = weak_cb.clone();
                el.child(
                    div()
                        .w_full()
                        .text_size(text_prose())
                        .line_height(relative(1.55))
                        .child(
                            TextView::new(md_state)
                                .stream_fade(is_actively_streaming)
                                .selectable(true)
                                .code_block_actions(move |cb, _window, _cx| {
                            let code = cb.code().to_string();
                            let lang = cb
                                .lang()
                                .map(|l| l.to_string().to_ascii_lowercase())
                                .unwrap_or_default();
                            let is_shell = matches!(
                                lang.as_str(),
                                "sh" | "bash"
                                    | "zsh"
                                    | "shell"
                                    | "powershell"
                                    | "pwsh"
                                    | "ps1"
                                    | "cmd"
                                    | "bat"
                                    | "console"
                            );
                            let code_copy = code.clone();
                            let code_ins = code.clone();
                            let code_run = code;
                            let weak_ins = weak_cb.clone();
                            let weak_run = weak_cb.clone();
                            let hash_id = {
                                use std::hash::{Hash as _, Hasher as _};
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                code_copy.hash(&mut h);
                                h.finish() as usize
                            };

                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new(("cb-copy", hash_id))
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::Copy).size(icon_xs()))
                                        .tooltip("Copy code")
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                code_copy.clone(),
                                            ));
                                        }),
                                )
                                .child(
                                    Button::new(("cb-insert", hash_id))
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::FileCode).size(icon_xs()))
                                        .tooltip("Insert into active editor")
                                        .on_click(move |_, window, cx| {
                                            let w = weak_ins.clone();
                                            let snippet = code_ins.clone();
                                            window.defer(cx, move |win, cx| {
                                                let _ = w.update(cx, |v, cx| {
                                                    v.trigger_insert_code(snippet, win, cx);
                                                });
                                            });
                                        }),
                                )
                                .when(is_shell, |r| {
                                    r.child(
                                        Button::new(("cb-run", hash_id))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Play).size(icon_xs()))
                                            .tooltip("Run in Agent Jobs")
                                            .on_click(move |_, window, cx| {
                                                let w = weak_run.clone();
                                                let cmd = code_run.clone();
                                                window.defer(cx, move |win, cx| {
                                                    let _ = w.update(cx, |v, cx| {
                                                        v.trigger_run_snippet(cmd, win, cx);
                                                    });
                                                });
                                            }),
                                    )
                                })
                        })
                        .on_link_click(move |url, _ev, window, cx| {
                            let target = url.to_string();
                            let w = weak_lnk.clone();
                            window.defer(cx, move |win, cx| {
                                let _ = w.update(cx, |v, cx| {
                                    v.handle_markdown_link_click(&target, win, cx);
                                });
                            });
                        })
                        .w_full(),
                        ),
                )
            })
            // Quiet post-turn utility actions (Copy + Retry on latest response)
            .when(
                !msg.content.trim().is_empty()
                    && !(self.active_status == AgentStatus::Working
                        && msg_ix + 1 == self.messages.len()),
                |el| {
                    let msg_id_copy = msg.id.clone();
                    let content_copy = msg.content.clone();
                    let is_copied =
                        self.copied_message_id.as_deref() == Some(msg_id_copy.as_str());
                    let is_last_msg = msg_ix + 1 == self.messages.len();
                    let can_retry =
                        is_last_msg && self.active_status != AgentStatus::Working;

                    el.child(
                        h_flex()
                            .gap_1()
                            .pt_0p5()
                            .items_center()
                            .child(
                                Button::new(("asst-copy", msg_ix))
                                    .ghost()
                                    .small()
                                    .icon(
                                        Icon::new(if is_copied {
                                            LucideIcon::Check
                                        } else {
                                            LucideIcon::Copy
                                        })
                                        .size(icon_xs())
                                        .text_color(if is_copied {
                                            success()
                                        } else {
                                            text_muted()
                                        }),
                                    )
                                    .label(if is_copied { "Copied" } else { "Copy" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text_with_feedback(
                                            msg_id_copy.clone(),
                                            content_copy.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .when(can_retry, |el2| {
                                el2.child(
                                    Button::new(("asst-retry", msg_ix))
                                        .ghost()
                                        .small()
                                        .icon(
                                            Icon::new(LucideIcon::RotateCcw)
                                                .size(icon_xs())
                                                .text_color(text_muted()),
                                        )
                                        .label("Retry")
                                        .tooltip("Re-run last prompt")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.retry_from_assistant_index(msg_ix, window, cx);
                                        })),
                                )
                            }),
                    )
                },
            )
            .into_any_element()
    }

    fn render_raw_pty_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lines: Vec<String> = if let Some(ref session) = self.pty_session {
            session
                .visible_plain_text()
                .lines()
                .map(|l| l.to_string())
                .collect()
        } else {
            self.pty_log_tail.clone()
        };

        v_flex()
            .id("agent-raw-pty-surface")
            .track_focus(&self.pty_focus)
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(bg_canvas())
            .p_2()
            .gap_1()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_pty_keydown(ev, window, cx);
            }))
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child(if self.pty_session.is_some() {
                                "Raw ConPTY View — click here and type to send raw keystrokes"
                            } else {
                                "Persisted Session Log Snapshot"
                            }),
                    ),
            )
            .child(
                div()
                    .id("agent-pty-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_2()
                    .rounded(px(6.))
                    .bg(bg_rail())
                    .border_1()
                    .border_color(border_subtle())
                    .font_family(mono_font_family())
                    .text_size(text_body())
                    .text_color(text_primary())
                    .children(if lines.is_empty() {
                        vec![div()
                            .text_color(text_muted())
                            .child("(No PTY output yet)")
                            .into_any_element()]
                    } else {
                        lines
                            .into_iter()
                            .map(|l| {
                                div()
                                    .min_h(rems(1.25))
                                    .child(SharedString::from(l))
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
    }
}

impl Render for AgentChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Smart post-layout auto-scroll when pinned to bottom during streaming / new messages.
        if self.pending_scroll_to_bottom && self.auto_scroll_pinned {
            self.pending_scroll_to_bottom = false;
            let handle = self.messages_scroll.clone();
            let cur_max = handle.max_offset().y;
            if cur_max > px(0.) {
                handle.set_offset(point(px(0.), -cur_max));
            }
            window.on_next_frame(move |_, _| {
                let max = handle.max_offset().y;
                if max > px(0.) {
                    handle.set_offset(point(px(0.), -max));
                }
            });
        }

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let max_scroll_y = self.messages_scroll.max_offset().y;
        let cur_scroll_y = self.messages_scroll.offset().y;
        let distance_from_bottom = (max_scroll_y + cur_scroll_y).max(px(0.));
        let show_jump_bottom = !self.auto_scroll_pinned && distance_from_bottom > px(56.);
        let on_delete_task_cb = self.on_delete_task.clone();
        let on_open_file_cb = self.on_open_file.clone();
        let on_open_diff_cb = self.on_open_diff.clone();
        let on_revert_file_cb = self.on_revert_file.clone();
        let active_choice = self.current_profile_choice().cloned();
        let (profile_name, profile_tier) = active_choice
            .as_ref()
            .map(|c| format_profile_display(&c.profile.name, c.profile.tier.label()))
            .unwrap_or_else(|| (self.selected_profile_id.clone(), None));
        let profile_available = active_choice
            .as_ref()
            .is_some_and(|c| c.availability.available);
        let is_pty_profile = active_choice
            .as_ref()
            .is_some_and(|c| c.profile.tier == AgentTier::ManagedPty);
        let is_working = self.active_status == AgentStatus::Working;
        let is_pty_mode = self.view_mode == AgentThreadMode::Pty;
        let has_task = self.active_task_id.is_some();
        let show_pty_toggle =
            !self.is_drawer_compact || is_pty_mode || self.pty_session.is_some() || is_pty_profile;
        let has_composer_text = !self.composer_text.trim().is_empty()
            || !self.attached_files.is_empty()
            || !self.attached_images.is_empty()
            || !self.attached_contexts.is_empty();
        let (ready_profiles, unavailable_profiles) = partition_profile_choices_for_selection(
            &self.profiles,
            Some(self.selected_profile_id.as_str()),
        );
        let on_select_task_cb = self.on_select_task.clone();

        // Derive live execution phase label for header pill & stream activity card.
        let active_running_tool: Option<String> = self
            .messages
            .last()
            .filter(|m| m.role == PersistedMessageRole::Assistant)
            .and_then(|m| {
                m.tool_calls
                    .iter()
                    .rev()
                    .find(|tc| tc.status == ToolCallStatus::Running)
                    .map(|tc| tc.name.clone())
            });
        let latest_asst_has_content = self
            .messages
            .last()
            .is_some_and(|m| m.role == PersistedMessageRole::Assistant && !m.content.trim().is_empty());
        let live_phase_label: String = match self.active_status {
            AgentStatus::Working => {
                if let Some(ref tname) = active_running_tool {
                    format!("Running {tname}...")
                } else if latest_asst_has_content {
                    "Responding...".to_string()
                } else if let Some(ref note) = self.active_status_note
                    && !note.trim().is_empty()
                {
                    note.clone()
                } else {
                    "Thinking...".to_string()
                }
            }
            AgentStatus::WaitingForInput => "Waiting for approval...".to_string(),
            AgentStatus::Idle => "Idle".to_string(),
            AgentStatus::Exited => "Exited".to_string(),
            AgentStatus::Failed => "Failed".to_string(),
        };

        let (status_color, status_text) = match self.active_status {
            AgentStatus::Working => (
                info(),
                if active_running_tool.is_some() {
                    "Running"
                } else if latest_asst_has_content {
                    "Streaming"
                } else {
                    "Thinking"
                },
            ),
            AgentStatus::WaitingForInput => (warning(), "Approval"),
            AgentStatus::Idle => (success(), "Idle"),
            AgentStatus::Exited => (text_muted(), "Exited"),
            AgentStatus::Failed => (danger(), "Failed"),
        };

        let hidden_msg_count = self
            .messages
            .len()
            .saturating_sub(self.visible_message_limit);
        let mut rendered_messages: Vec<gpui_kit::AnyElement> = Vec::with_capacity(
            self.messages.len().saturating_sub(hidden_msg_count) + usize::from(hidden_msg_count > 0),
        );
        if hidden_msg_count > 0 {
            rendered_messages.push(
                h_flex()
                    .w_full()
                    .justify_center()
                    .py_1()
                    .child(
                        Button::new("chat-load-earlier-msgs")
                            .secondary()
                            .small()
                            .icon(LucideIcon::ChevronUp)
                            .label(SharedString::from(format!(
                                "Load earlier messages ({hidden_msg_count} hidden)"
                            )))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let prev_start = this
                                    .messages
                                    .len()
                                    .saturating_sub(this.visible_message_limit);
                                this.visible_message_limit =
                                    this.visible_message_limit.saturating_add(DEFAULT_VISIBLE_CHAT_MESSAGES);
                                let new_start = this
                                    .messages
                                    .len()
                                    .saturating_sub(this.visible_message_limit);
                                for ix in new_start..prev_start {
                                    let needs_md = this
                                        .messages
                                        .get(ix)
                                        .is_some_and(|m| {
                                            m.role != PersistedMessageRole::User
                                                && !m.content.is_empty()
                                                && m.markdown_state.is_none()
                                        });
                                    if needs_md {
                                        let content = this.messages[ix].content.clone();
                                        let md = create_bounded_markdown_state(&content, cx);
                                        this.messages[ix].markdown_state = Some(md);
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        for ix in hidden_msg_count..self.messages.len() {
            rendered_messages.push(self.render_message_card(ix, &self.messages[ix], cx));
        }

        let on_new_task_cb = self.on_new_task.clone();
        let on_mc_cb = self.on_toggle_mission_control.clone();
        let show_mc_expand = self.is_drawer_compact && on_mc_cb.is_some();
        let selected_mention_ix = self
            .mention_selected_index
            .min(self.mention_suggestions.len().saturating_sub(1));
        let selected_slash_ix = self
            .slash_selected_index
            .min(self.slash_suggestions.len().saturating_sub(1));
        let total_tokens = self
            .token_usage
            .input_tokens
            .saturating_add(self.token_usage.output_tokens);
        let cost_usd = self.token_usage.estimated_cost_micros_usd as f64 / 1_000_000.0;
        let latest_cp = self.latest_checkpoint.clone();
        let on_rewind_cb = self.on_rewind_checkpoint.clone();
        let active_tid_hdr = self.active_task_id.clone();

        v_flex()
            .size_full()
            .min_h_0()
            .bg(bg_canvas())
            // Single 40px Header Bar
            .child(
                h_flex()
                    .h(rems(2.5))
                    .px_3()
                    .bg(bg_rail())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_2()
                            .items_center()
                            .when(is_working || has_task, |el| {
                                el.child(if is_working {
                                    div()
                                        .id("chat-hdr-spinner")
                                        .flex_shrink_0()
                                        .child(Spinner::new().small().color(status_color))
                                        .into_any_element()
                                } else {
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded(px(99.))
                                        .bg(status_color)
                                        .flex_shrink_0()
                                        .into_any_element()
                                })
                            })
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(SharedString::from(self.active_task_title.clone())),
                            )
                            .when(self.active_status != AgentStatus::Idle, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_surface())
                                        .border_1()
                                        .border_color(border_subtle())
                                        .text_size(text_badge())
                                        .text_color(status_color)
                                        .flex_shrink_0()
                                        .child(status_text),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .flex_shrink_0()
                            // Context Window % & Token / Cost Telemetry Pill (shown in both drawer & Mission Control)
                            .when(total_tokens > 0, |el| {
                                let ctx_pct = ((total_tokens as f64 / 200_000.0) * 100.0).round() as u64;
                                let pct_color = if ctx_pct >= 88 {
                                    danger()
                                } else if ctx_pct >= 70 {
                                    warning()
                                } else {
                                    text_muted()
                                };
                                let label = if self.is_drawer_compact {
                                    format!("{} · {}%", format_compact_tokens(total_tokens), ctx_pct.min(100))
                                } else if cost_usd >= 0.0005 {
                                    format!(
                                        "{} tok ({}%) · ${cost_usd:.3}",
                                        format_compact_tokens(total_tokens),
                                        ctx_pct.min(100)
                                    )
                                } else {
                                    format!(
                                        "{} tok ({}%)",
                                        format_compact_tokens(total_tokens),
                                        ctx_pct.min(100)
                                    )
                                };
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_surface())
                                        .border_1()
                                        .border_color(border_subtle())
                                        .font_family(mono_font_family())
                                        .text_size(text_badge())
                                        .text_color(pct_color)
                                        .child(SharedString::from(label)),
                                )
                            })
                            // Rewind / Checkpoint Timeline button
                            .when_some(
                                latest_cp
                                    .clone()
                                    .and_then(|cp| active_tid_hdr.clone().map(|tid| (tid, cp))),
                                |el, (tid, cp)| {
                                    let cb = on_rewind_cb.clone();
                                    let cp_id = cp.id.clone();
                                    let multi_cp = self.checkpoints.len() > 1;
                                    let cp_tip = if multi_cp {
                                        format!(
                                            "Checkpoints ({}) — click to pick turn to rewind",
                                            self.checkpoints.len()
                                        )
                                    } else {
                                        format!("Rewind workspace to checkpoint: {}", cp.label)
                                    };
                                    el.child(
                                        Button::new("chat-rewind-latest")
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::RotateCcw)
                                            .label(if self.is_drawer_compact { "" } else { "Rewind" })
                                            .tooltip(SharedString::from(cp_tip))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if multi_cp {
                                                    this.checkpoints_picker_open =
                                                        !this.checkpoints_picker_open;
                                                    this.history_picker_open = false;
                                                    cx.notify();
                                                } else if let Some(ref handler) = cb {
                                                    handler(tid.clone(), cp_id.clone(), window, cx);
                                                }
                                            })),
                                    )
                                },
                            )
                            // Segmented Chat / PTY toggle (hidden in compact drawer unless relevant)
                            .when(show_pty_toggle, |el| {
                                if self.is_drawer_compact {
                                    el.child(
                                        Button::new("compact-pty-toggle")
                                            .small()
                                            .with_variant(if is_pty_mode {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .icon(LucideIcon::Terminal)
                                            .tooltip(if is_pty_mode {
                                                "Switch to Chat View"
                                            } else {
                                                "Switch to Raw PTY Terminal"
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if is_pty_mode {
                                                    this.view_mode = AgentThreadMode::Chat;
                                                } else {
                                                    this.view_mode = AgentThreadMode::Pty;
                                                    this.pty_focus.focus(window, cx);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                } else {
                                    el.child(
                                        h_flex()
                                            .p(px(2.))
                                            .gap_0p5()
                                            .rounded(px(6.))
                                            .bg(bg_canvas())
                                            .border_1()
                                            .border_color(border_subtle())
                                            .child(
                                                div()
                                                    .id("chat-mode-toggle")
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .cursor_pointer()
                                                    .text_size(text_meta())
                                                    .font_weight(if !is_pty_mode {
                                                        gpui_kit::FontWeight::MEDIUM
                                                    } else {
                                                        gpui_kit::FontWeight::NORMAL
                                                    })
                                                    .bg(if !is_pty_mode {
                                                        bg_elevated()
                                                    } else {
                                                        bg_canvas()
                                                    })
                                                    .text_color(if !is_pty_mode {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    })
                                                    .hover(|s| s.text_color(text_secondary()))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.view_mode = AgentThreadMode::Chat;
                                                        cx.notify();
                                                    }))
                                                    .child("Chat"),
                                            )
                                            .child(
                                                div()
                                                    .id("pty-mode-toggle")
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .cursor_pointer()
                                                    .text_size(text_meta())
                                                    .font_weight(if is_pty_mode {
                                                        gpui_kit::FontWeight::MEDIUM
                                                    } else {
                                                        gpui_kit::FontWeight::NORMAL
                                                    })
                                                    .bg(if is_pty_mode {
                                                        bg_elevated()
                                                    } else {
                                                        bg_canvas()
                                                    })
                                                    .text_color(if is_pty_mode {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    })
                                                    .hover(|s| s.text_color(text_secondary()))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.view_mode = AgentThreadMode::Pty;
                                                        this.pty_focus.focus(window, cx);
                                                        cx.notify();
                                                    }))
                                                    .child("PTY"),
                                            ),
                                    )
                                }
                            })
                            // Accounts & Live Quota Shortcut
                            .when_some(self.on_open_accounts.clone(), |el, cb| {
                                let cur_prov =
                                    AgentAccountProvider::from_profile_id(&self.selected_profile_id);
                                let cur_snap = cur_prov.and_then(|p| {
                                    self.account_quotas
                                        .iter()
                                        .find(|s| s.provider == p && s.is_active)
                                });
                                let all_exh = cur_snap.is_some_and(|s| s.all_models_exhausted());
                                el.child(
                                    Button::new("chat-hdr-accounts-quota")
                                        .ghost()
                                        .small()
                                        .icon(
                                            Icon::new(if all_exh {
                                                LucideIcon::ShieldAlert
                                            } else {
                                                LucideIcon::Gauge
                                            })
                                            .size(icon_sm())
                                            .text_color(if all_exh {
                                                danger()
                                            } else {
                                                text_muted()
                                            }),
                                        )
                                        .tooltip("Switch Agent Account & View Token Quota")
                                        .on_click(move |_, window, cx| {
                                            cb(cur_prov, window, cx);
                                        }),
                                )
                            })
                            // Quick External History & Project Context Import button (always visible, even on fresh projects)
                            .when_some(self.on_open_external_history.clone(), |el, ext_cb| {
                                let pctx = self.project_context_count;
                                el.child(
                                    Button::new("drawer-import-external-history")
                                        .small()
                                        .with_variant(if pctx > 0 {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Ghost
                                        })
                                        .icon(
                                            Icon::new(LucideIcon::Clock)
                                                .size(icon_sm())
                                                .text_color(if pctx > 0 {
                                                    accent()
                                                } else {
                                                    text_muted()
                                                }),
                                        )
                                        .when(pctx > 0, |b| b.label(format!("{pctx} ctx")))
                                        .tooltip("Import chat history & project context from Antigravity, Cursor, Codex, Claude… (Ctrl+Alt+H)")
                                        .on_click(move |_, window, cx| {
                                            ext_cb(window, cx);
                                        }),
                                )
                            })
                            // Quick Recent Conversations Switcher (Sidebar)
                            .when(!self.recent_tasks.is_empty(), |el| {
                                el.child(
                                    Button::new("drawer-task-history")
                                        .small()
                                        .with_variant(if self.history_picker_open {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Ghost
                                        })
                                        .icon(LucideIcon::MessageSquare)
                                        .tooltip("Recent Conversations")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.history_picker_open = !this.history_picker_open;
                                            if this.history_picker_open {
                                                this.profile_picker_open = false;
                                                this.model_picker_open = false;
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("drawer-new-task")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .tooltip("New Conversation")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.history_picker_open = false;
                                        if let Some(ref cb) = on_new_task_cb {
                                            cb(window, cx);
                                        } else {
                                            this.prepare_new_task(window, cx);
                                        }
                                    })),
                            )
                            .when(show_mc_expand, |el| {
                                let cb = on_mc_cb.clone();
                                el.child(
                                    Button::new("drawer-expand-hub")
                                        .ghost()
                                        .small()
                                        .icon(LucideIcon::Maximize2)
                                        .tooltip("Open Mission Control (Ctrl+Shift+A)")
                                        .on_click(move |_, window, cx| {
                                            if let Some(ref handler) = cb {
                                                handler(window, cx);
                                            }
                                        }),
                                )
                            }),
                    ),
            )
            // Recent Conversations Popover (drops down neatly under header)
            .when(self.history_picker_open && !self.recent_tasks.is_empty(), |el| {
                let select_cb = on_select_task_cb.clone();
                let active_id = self.active_task_id.clone();
                el.child(
                    v_flex()
                        .mx_2()
                        .mt_1p5()
                        .rounded(px(8.))
                        .bg(bg_surface())
                        .border_1()
                        .border_color(border_strong())
                        .shadow_md()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .px_2p5()
                                .py_1p5()
                                .bg(bg_rail())
                                .border_b_1()
                                .border_color(border_subtle())
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(text_meta())
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(text_muted())
                                        .child("Recent conversations"),
                                )
                                .child(
                                    Button::new("hist-close")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.history_picker_open = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .id("chat-history-scroll")
                                .max_h(px(200.))
                                .overflow_y_scrollbar()
                                .p_1()
                                .children(self.recent_tasks.iter().enumerate().map(|(ix, item)| {
                                    let tid = item.id.clone();
                                    let tid_del = item.id.clone();
                                    let is_cur = active_id.as_deref() == Some(tid.as_str());
                                    let dot_color = match item.status {
                                        AgentStatus::Working => info(),
                                        AgentStatus::WaitingForInput => warning(),
                                        AgentStatus::Failed => danger(),
                                        AgentStatus::Idle => text_muted(),
                                        AgentStatus::Exited => text_muted(),
                                    };
                                    let cb = select_cb.clone();
                                    let del_cb = on_delete_task_cb.clone();
                                    let age = format_relative_time_short(item.updated_at_unix, now_unix);
                                    let meta = if item.message_count > 0 {
                                        format!("{age} · {}", item.message_count)
                                    } else {
                                        age
                                    };
                                    h_flex()
                                        .id(("hist-item", ix))
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(5.))
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .cursor_pointer()
                                        .bg(if is_cur { bg_elevated() } else { bg_surface() })
                                        .hover(|s| s.bg(bg_elevated()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.history_picker_open = false;
                                            if let Some(ref handler) = cb {
                                                handler(tid.clone(), window, cx);
                                            }
                                            cx.notify();
                                        }))
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .w(px(5.))
                                                        .h(px(5.))
                                                        .rounded(px(99.))
                                                        .bg(dot_color)
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .text_color(text_primary())
                                                        .truncate()
                                                        .child(SharedString::from(item.title.clone())),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .items_center()
                                                .flex_shrink_0()
                                                .child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .text_color(text_muted())
                                                        .child(SharedString::from(meta)),
                                                )
                                                .when(is_cur, |el| {
                                                    el.child(
                                                        Icon::new(LucideIcon::Check)
                                                            .size(icon_xs())
                                                            .text_color(accent()),
                                                    )
                                                })
                                                .when_some(del_cb, |el, dcb| {
                                                    el.child(
                                                        Button::new(("hist-del", ix))
                                                            .ghost()
                                                            .small()
                                                            .icon(
                                                                Icon::new(LucideIcon::Trash)
                                                                    .size(icon_xs())
                                                                    .text_color(text_muted()),
                                                            )
                                                            .tooltip("Delete conversation")
                                                            .on_click(move |_, window, cx| {
                                                                cx.stop_propagation();
                                                                dcb(tid_del.clone(), window, cx);
                                                            }),
                                                    )
                                                }),
                                        )
                                })),
                        )
                        .when_some(self.on_open_external_history.clone(), |el2, ext_cb| {
                            el2.child(
                                h_flex()
                                    .id("hist-open-external")
                                    .px_2p5()
                                    .py_1p5()
                                    .gap_1p5()
                                    .bg(bg_rail())
                                    .border_t_1()
                                    .border_color(border_subtle())
                                    .items_center()
                                    .justify_between()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.history_picker_open = false;
                                        ext_cb(window, cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                Icon::new(LucideIcon::Clock)
                                                    .size(icon_xs())
                                                    .text_color(text_muted()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_secondary())
                                                    .child("Import from Antigravity, Codex, Cursor, ChatGPT…"),
                                            ),
                                    )
                                    .child(
                                        Icon::new(LucideIcon::ChevronRight)
                                            .size(icon_xs())
                                            .text_color(text_muted()),
                                    ),
                            )
                        }),
                )
            })
            // Body: Chat Messages OR Raw PTY View
            .child(if is_pty_mode {
                self.render_raw_pty_view(cx).into_any_element()
            } else if self.messages.is_empty() {
                let model_meta = self.active_model_display_label();
                let empty_title = if has_task {
                    "Continue conversation".to_string()
                } else if !self.workspace_name.is_empty() {
                    self.workspace_name.clone()
                } else {
                    "New chat".to_string()
                };
                let empty_subtitle = if profile_available {
                    let folders_part = if self.workspace_root_count > 1 {
                        format!("{} folders · ", self.workspace_root_count)
                    } else {
                        String::new()
                    };
                    let mode_part = if self.use_worktree { "Worktree" } else { "Local" };
                    format!("{folders_part}{profile_name} · {model_meta} · {mode_part}")
                } else {
                    "Install a coding CLI (agy, claude, codex) or configure a provider in Settings."
                        .to_string()
                };
                let recent_preview: Vec<ChatRecentTaskItem> =
                    self.recent_tasks.iter().take(4).cloned().collect();
                let select_recent_cb = on_select_task_cb.clone();

                div()
                    .id("chat-empty-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.dismiss_open_popovers(cx);
                        }),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .px_4()
                            .py_5()
                            .gap_5()
                            // Left-aligned quiet workspace header (Cursor / Zed style — zero sparkle icon boxes)
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(empty_title)),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(empty_subtitle)),
                                    ),
                            )
                            // Recent conversations first (borderless hover rows)
                            .when(!has_task && !recent_preview.is_empty(), |el| {
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            div()
                                                .px_1p5()
                                                .pb_0p5()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_muted())
                                                .child("Recent"),
                                        )
                                        .children(recent_preview.into_iter().enumerate().map(
                                            |(ix, item)| {
                                                let tid = item.id.clone();
                                                let tid_del = item.id.clone();
                                                let cb = select_recent_cb.clone();
                                                let del_cb = on_delete_task_cb.clone();
                                                let age = format_relative_time_short(
                                                    item.updated_at_unix,
                                                    now_unix,
                                                );
                                                let dot_color = match item.status {
                                                    AgentStatus::Working => info(),
                                                    AgentStatus::WaitingForInput => warning(),
                                                    AgentStatus::Failed => danger(),
                                                    AgentStatus::Idle => text_muted(),
                                                    AgentStatus::Exited => text_muted(),
                                                };
                                                h_flex()
                                                    .id(("empty-recent-task", ix))
                                                    .w_full()
                                                    .px_2()
                                                    .py_1p5()
                                                    .rounded(px(6.))
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_surface()))
                                                    .on_click(cx.listener(move |_, _, window, cx| {
                                                        if let Some(ref handler) = cb {
                                                            handler(tid.clone(), window, cx);
                                                        }
                                                    }))
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .child(
                                                                div()
                                                                    .w(px(5.))
                                                                    .h(px(5.))
                                                                    .rounded(px(99.))
                                                                    .bg(dot_color)
                                                                    .flex_shrink_0(),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .text_size(text_body())
                                                                    .text_color(text_secondary())
                                                                    .truncate()
                                                                    .child(SharedString::from(
                                                                        item.title,
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_1()
                                                            .items_center()
                                                            .flex_shrink_0()
                                                            .child(
                                                                div()
                                                                    .text_size(text_badge())
                                                                    .text_color(text_muted())
                                                                    .child(SharedString::from(age)),
                                                            )
                                                            .when_some(del_cb, |el2, dcb| {
                                                                el2.child(
                                                                    Button::new((
                                                                        "empty-recent-del",
                                                                        ix,
                                                                    ))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(
                                                                        Icon::new(LucideIcon::Trash)
                                                                            .size(icon_xs())
                                                                            .text_color(
                                                                                text_muted(),
                                                                            ),
                                                                    )
                                                                    .tooltip("Delete conversation")
                                                                    .on_click(
                                                                        move |_, window, cx| {
                                                                            cx.stop_propagation();
                                                                            dcb(
                                                                                tid_del.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ),
                                                                )
                                                            }),
                                                    )
                                            },
                                        )),
                                )
                            })
                            // Understated borderless starter prompts (no stacked card chrome)
                            .when(!has_task, |el| {
                                let suggestions = [
                                    (LucideIcon::FileCode, "Summarize workspace architecture"),
                                    (LucideIcon::GitBranch, "Review uncommitted git changes"),
                                    (LucideIcon::Bug, "Find potential bugs in active file"),
                                ];
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .px_1p5()
                                                .pb_0p5()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_muted())
                                                .child("Suggestions"),
                                        )
                                        .children(suggestions.into_iter().enumerate().map(
                                            |(ix, (icon, prompt))| {
                                                h_flex()
                                                    .id(("chat-quick-prompt", ix))
                                                    .w_full()
                                                    .px_2()
                                                    .py_1p5()
                                                    .rounded(px(6.))
                                                    .gap_2()
                                                    .items_center()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_surface()))
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.composer_text = prompt.to_string();
                                                        this.composer_input.update(cx, |ta, cx| {
                                                            ta.set_value(
                                                                prompt.to_string(),
                                                                window,
                                                                cx,
                                                            );
                                                            ta.focus(window, cx);
                                                        });
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        Icon::new(icon)
                                                            .size(icon_sm())
                                                            .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .text_color(text_secondary())
                                                            .truncate()
                                                            .child(prompt),
                                                    )
                                            },
                                        )),
                                )
                            })
                            // Subtle link to pull in past chats from Antigravity / Codex / Cursor / Claude / ChatGPT
                            .when_some(
                                (!has_task)
                                    .then(|| self.on_open_external_history.clone())
                                    .flatten(),
                                |el, ext_cb| {
                                    el.child(
                                        h_flex()
                                            .id("empty-import-external-history")
                                            .w_full()
                                            .px_2()
                                            .py_1p5()
                                            .rounded(px(6.))
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(bg_surface()))
                                            .on_click(move |_, window, cx| {
                                                ext_cb(window, cx);
                                            })
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .child(
                                                        Icon::new(LucideIcon::Clock)
                                                            .size(icon_sm())
                                                            .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .text_color(text_secondary())
                                                            .truncate()
                                                            .child("Import chat history from Antigravity, ChatGPT, Cursor…"),
                                                    ),
                                            )
                                            .child(
                                                Icon::new(LucideIcon::ChevronRight)
                                                    .size(icon_xs())
                                                    .text_color(text_muted()),
                                            ),
                                    )
                                },
                            ),
                    )
                    .into_any_element()
            } else {
                let show_live_card = matches!(
                    self.active_status,
                    AgentStatus::Working | AgentStatus::WaitingForInput
                );
                let live_label_card = live_phase_label.clone();
                let is_waiting_perm = self.active_status == AgentStatus::WaitingForInput;

                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.dismiss_open_popovers(cx);
                        }),
                    )
                    .child(
                        div()
                            .id("agent-chat-messages")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.messages_scroll)
                            .vertical_scrollbar(&self.messages_scroll)
                            .on_scroll(cx.listener(
                                |this, ev: &ScrollEvent, window, cx| {
                                    let dy = ev.delta.pixel_delta(px(20.)).y;
                                    if dy > px(0.) {
                                        // User scrolled UP -> pause auto-scroll so they can read history.
                                        if this.auto_scroll_pinned {
                                            this.auto_scroll_pinned = false;
                                            cx.notify();
                                        }
                                    } else if dy < px(0.) && !this.auto_scroll_pinned {
                                        // User scrolled DOWN -> re-pin once back near bottom.
                                        let weak = cx.entity().downgrade();
                                        window.on_next_frame(move |_, cx| {
                                            let _ = weak.update(cx, |view, cx| {
                                                let max = view.messages_scroll.max_offset().y;
                                                let cur = view.messages_scroll.offset().y;
                                                if max + cur <= px(48.) {
                                                    view.auto_scroll_pinned = true;
                                                    cx.notify();
                                                }
                                            });
                                        });
                                    }
                                },
                            ))
                            .p_3()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_2p5()
                                    .children(rendered_messages)
                                    .when(show_live_card, |el| {
                                        el.child(
                                            h_flex()
                                                .id("agent-live-activity-card")
                                                .w_full()
                                                .px_3()
                                                .py_2()
                                                .gap_2()
                                                .rounded(px(8.))
                                                .bg(bg_surface())
                                                .border_1()
                                                .border_color(if is_waiting_perm {
                                                    warning()
                                                } else {
                                                    border_strong()
                                                })
                                                .items_center()
                                                .child(if is_waiting_perm {
                                                    Icon::new(LucideIcon::ShieldAlert)
                                                        .size(px(14.))
                                                        .text_color(warning())
                                                        .into_any_element()
                                                } else {
                                                    div()
                                                        .id("stream-activity-spinner")
                                                        .flex_shrink_0()
                                                        .child(
                                                            Spinner::new().small().color(accent()),
                                                        )
                                                        .into_any_element()
                                                })
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_size(text_body())
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(if is_waiting_perm {
                                                            warning()
                                                        } else {
                                                            text_secondary()
                                                        })
                                                        .truncate()
                                                        .child(SharedString::from(live_label_card)),
                                                ),
                                        )
                                    }),
                            ),
                    )
                    // Floating Jump-to-Bottom Pill when scrolled up reading history
                    .when(show_jump_bottom, |el| {
                        el.child(
                            div()
                                .absolute()
                                .right_3()
                                .bottom_2p5()
                                .child(
                                    h_flex()
                                        .id("chat-jump-bottom-btn")
                                        .h(rems(2.))
                                        .px_3()
                                        .gap_1p5()
                                        .rounded(px(99.))
                                        .bg(bg_elevated())
                                        .border_1()
                                        .border_color(border_strong())
                                        .shadow_md()
                                        .items_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(bg_surface()))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.auto_scroll_pinned = true;
                                            let max = this.messages_scroll.max_offset().y;
                                            if max > px(0.) {
                                                this.messages_scroll
                                                    .set_offset(point(px(0.), -max));
                                            }
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(LucideIcon::ArrowDown)
                                                .size(icon_xs())
                                                .text_color(text_primary()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_primary())
                                                .child("Latest"),
                                        ),
                                ),
                        )
                    })
                    .into_any_element()
            })
            // Pending Interactive Permission Prompts (strictly bounded & scrollable so Approve/Reject never clip)
            .when(!self.pending_permissions.is_empty(), |el| {
                let task_id = self.active_task_id.clone().unwrap_or_default();
                let perm_cb = self.on_permission.clone();
                el.child(
                    div()
                        .id("perm-stack-scroll")
                        .max_h(px(260.))
                        .overflow_y_scrollbar()
                        .px_3()
                        .py_2()
                        .bg(bg_elevated())
                        .border_t_1()
                        .border_color(warning())
                        .child(
                            v_flex().gap_2().children(
                                self.pending_permissions.iter().enumerate().map(|(ix, perm)| {
                                    let req_id_once = perm.request_id.clone();
                                    let req_id_always = perm.request_id.clone();
                                    let req_id_reject = perm.request_id.clone();
                                    let tid1 = task_id.clone();
                                    let tid2 = task_id.clone();
                                    let tid3 = task_id.clone();
                                    let cb1 = perm_cb.clone();
                                    let cb2 = perm_cb.clone();
                                    let cb3 = perm_cb.clone();

                                    v_flex()
                                        .p_2()
                                        .gap_1p5()
                                        .rounded(px(6.))
                                        .bg(bg_surface())
                                        .border_1()
                                        .border_color(border_strong())
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    Icon::new(LucideIcon::ShieldAlert)
                                                        .size(px(14.))
                                                        .text_color(warning()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(warning())
                                                        .truncate()
                                                        .child(SharedString::from(format!(
                                                            "Permission: {}",
                                                            perm.tool_name
                                                        ))),
                                                ),
                                        )
                                        .when(!perm.description.trim().is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_secondary())
                                                    .child(SharedString::from(
                                                        perm.description.clone(),
                                                    )),
                                            )
                                        })
                                        .when(!perm.arguments_json.trim().is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .id(("perm-args-scroll", ix))
                                                    .max_h(px(110.))
                                                    .overflow_y_scrollbar()
                                                    .p_1p5()
                                                    .rounded(px(4.))
                                                    .bg(bg_canvas())
                                                    .font_family(mono_font_family())
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .child(SharedString::from(
                                                        perm.arguments_json.clone(),
                                                    )),
                                            )
                                        })
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .justify_end()
                                                .child(
                                                    Button::new(("perm-reject", ix))
                                                        .danger()
                                                        .small()
                                                        .label("Reject")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.pending_permissions.retain(
                                                                    |p| {
                                                                        p.request_id
                                                                            != req_id_reject
                                                                    },
                                                                );
                                                                if let Some(ref h) = cb3 {
                                                                    h(
                                                                        tid3.clone(),
                                                                        req_id_reject.clone(),
                                                                        PermissionDecision::Reject,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new(("perm-always", ix))
                                                        .secondary()
                                                        .small()
                                                        .label("Always")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.pending_permissions.retain(
                                                                    |p| {
                                                                        p.request_id
                                                                            != req_id_always
                                                                    },
                                                                );
                                                                if let Some(ref h) = cb2 {
                                                                    h(
                                                                        tid2.clone(),
                                                                        req_id_always.clone(),
                                                                        PermissionDecision::ApproveAlways,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new(("perm-once", ix))
                                                        .primary()
                                                        .small()
                                                        .label("Approve")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.pending_permissions.retain(
                                                                    |p| p.request_id != req_id_once,
                                                                );
                                                                if let Some(ref h) = cb1 {
                                                                    h(
                                                                        tid1.clone(),
                                                                        req_id_once.clone(),
                                                                        PermissionDecision::ApproveOnce,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                ),
                                        )
                                }),
                            ),
                        ),
                )
            })
            // Inline Collapsible Checkpoint Timeline Popover (when user clicks Rewind with >1 checkpoints)
            .when(
                has_task && self.checkpoints_picker_open && !self.checkpoints.is_empty(),
                |el| {
                    let cps = self.checkpoints.clone();
                    let tid_opt = active_tid_hdr.clone();
                    let rcb = on_rewind_cb.clone();
                    el.child(
                        v_flex()
                            .w_full()
                            .bg(bg_surface())
                            .border_t_1()
                            .border_color(border_subtle())
                            .px_2p5()
                            .py_1p5()
                            .gap_1()
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_secondary())
                                            .child(format!(
                                                "Checkpoints ({}) — restore workspace snapshot",
                                                cps.len()
                                            )),
                                    )
                                    .child(
                                        Button::new("chat-cp-close")
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.checkpoints_picker_open = false;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .id("chat-checkpoints-scroll")
                                    .max_h(px(120.))
                                    .overflow_y_scrollbar()
                                    .child(v_flex().gap_0p5().children(
                                        cps.into_iter().rev().enumerate().map(|(cix, cp)| {
                                            let tid_c = tid_opt.clone();
                                            let rcb_c = rcb.clone();
                                            let cp_id = cp.id.clone();
                                            h_flex()
                                                .id(("chat-cp-row", cix))
                                                .px_2()
                                                .py_1()
                                                .rounded(px(5.))
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_elevated()))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.checkpoints_picker_open = false;
                                                    if let (Some(tid), Some(h)) = (&tid_c, &rcb_c) {
                                                        h(tid.clone(), cp_id.clone(), window, cx);
                                                    }
                                                    cx.notify();
                                                }))
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .child(
                                                            div()
                                                                .font_family(mono_font_family())
                                                                .text_size(text_badge())
                                                                .text_color(accent())
                                                                .child(format!("T{}", cp.turn_index)),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_primary())
                                                                .truncate()
                                                                .child(SharedString::from(cp.label)),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .text_color(text_muted())
                                                        .child("Restore"),
                                                )
                                        }),
                                    )),
                            ),
                    )
                },
            )
            // Inline Collapsible Plan Strip (when agent published structured steps)
            .when(has_task && !self.plan_steps.is_empty(), |el| {
                let done_cnt = self
                    .plan_steps
                    .iter()
                    .filter(|s| s.status == PlanStepStatus::Done)
                    .count();
                let total_cnt = self.plan_steps.len();
                let expanded = self.plan_expanded;
                let steps = self.plan_steps.clone();
                el.child(
                    v_flex()
                        .w_full()
                        .bg(bg_rail())
                        .border_t_1()
                        .border_color(border_subtle())
                        .child(
                            h_flex()
                                .id("chat-plan-bar")
                                .h(px(26.))
                                .px_2p5()
                                .gap_1p5()
                                .items_center()
                                .justify_between()
                                .cursor_pointer()
                                .hover(|s| s.bg(bg_surface()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.plan_expanded = !this.plan_expanded;
                                    cx.notify();
                                }))
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(if expanded {
                                                LucideIcon::ChevronDown
                                            } else {
                                                LucideIcon::ChevronRight
                                            })
                                            .size(icon_xs())
                                            .text_color(text_muted()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_primary())
                                                .child(SharedString::from(format!(
                                                    "Plan ({done_cnt}/{total_cnt})"
                                                ))),
                                        ),
                                ),
                        )
                        .when(expanded, |el2| {
                            el2.child(
                                div()
                                    .id("chat-plan-list")
                                    .max_h(px(124.))
                                    .overflow_y_scrollbar()
                                    .px_2p5()
                                    .pb_1p5()
                                    .child(v_flex().gap_1().children(
                                        steps.into_iter().enumerate().map(|(six, st)| {
                                            let (dot_col, text_col) = match st.status {
                                                PlanStepStatus::Done => (success(), text_muted()),
                                                PlanStepStatus::InProgress => (accent(), text_primary()),
                                                PlanStepStatus::Failed => (danger(), danger()),
                                                PlanStepStatus::Pending | PlanStepStatus::Skipped => {
                                                    (text_muted(), text_secondary())
                                                }
                                            };
                                            h_flex()
                                                .id(("chat-plan-step", six))
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .w(px(6.))
                                                        .h(px(6.))
                                                        .rounded(px(99.))
                                                        .flex_shrink_0()
                                                        .bg(dot_col),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_col)
                                                        .truncate()
                                                        .child(SharedString::from(st.title)),
                                                )
                                        }),
                                    )),
                            )
                        }),
                )
            })
            // Inline Collapsible Artifacts Strip (Plan / Walkthrough / Verification Reports)
            .when(has_task && !self.artifacts.is_empty(), |el| {
                let cnt = self.artifacts.len();
                let expanded = self.artifacts_expanded;
                let arts = self.artifacts.clone();
                let open_art_id = self.expanded_artifact_id.clone();
                el.child(
                    v_flex()
                        .w_full()
                        .bg(bg_rail())
                        .border_t_1()
                        .border_color(border_subtle())
                        .child(
                            h_flex()
                                .id("chat-artifacts-bar")
                                .h(px(26.))
                                .px_2p5()
                                .gap_1p5()
                                .items_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(bg_surface()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.artifacts_expanded = !this.artifacts_expanded;
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(if expanded {
                                        LucideIcon::ChevronDown
                                    } else {
                                        LucideIcon::ChevronRight
                                    })
                                    .size(icon_xs())
                                    .text_color(text_muted()),
                                )
                                .child(
                                    div()
                                        .text_size(text_meta())
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(text_primary())
                                        .child(SharedString::from(format!(
                                            "{cnt} {}",
                                            if cnt == 1 { "artifact" } else { "artifacts" }
                                        ))),
                                ),
                        )
                        .when(expanded, |el2| {
                            el2.child(
                                div()
                                    .id("chat-artifacts-list")
                                    .max_h(px(180.))
                                    .overflow_y_scrollbar()
                                    .px_2()
                                    .pb_1p5()
                                    .child(v_flex().gap_1().children(
                                        arts.into_iter().enumerate().map(|(aix, art)| {
                                            let aid = art.id.clone();
                                            let is_open = open_art_id.as_deref() == Some(aid.as_str());
                                            let art_content = art.content_markdown.clone();
                                            v_flex()
                                                .rounded(px(5.))
                                                .bg(bg_surface())
                                                .border_1()
                                                .border_color(border_subtle())
                                                .child(
                                                    h_flex()
                                                        .id(("chat-art-row", aix))
                                                        .px_2()
                                                        .py_1()
                                                        .items_center()
                                                        .justify_between()
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if this.expanded_artifact_id.as_deref()
                                                                == Some(aid.as_str())
                                                            {
                                                                this.expanded_artifact_id = None;
                                                            } else {
                                                                this.expanded_artifact_id =
                                                                    Some(aid.clone());
                                                            }
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(text_primary())
                                                                .truncate()
                                                                .child(SharedString::from(
                                                                    art.title,
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_badge())
                                                                .text_color(text_muted())
                                                                .child(if is_open {
                                                                    "Hide"
                                                                } else {
                                                                    "View"
                                                                }),
                                                        ),
                                                )
                                                .when(is_open, |b| {
                                                    b.child(
                                                        div()
                                                            .px_2()
                                                            .pb_2()
                                                            .pt_1()
                                                            .border_t_1()
                                                            .border_color(border_subtle())
                                                            .text_size(text_meta())
                                                            .text_color(text_secondary())
                                                            .child(SharedString::from(art_content)),
                                                    )
                                                })
                                        }),
                                    )),
                            )
                        }),
                )
            })
            // Inline Collapsible Changed Files Strip (P2 — Cursor-style Review / Diff / Rewind)
            .when(has_task && !self.changed_files.is_empty(), |el| {
                let count = self.changed_files.len();
                let adds = self.changed_files_additions;
                let dels = self.changed_files_deletions;
                let expanded = self.changed_files_expanded;
                let files_list = self.changed_files.clone();
                let open_cb = on_open_file_cb.clone();
                let diff_cb = on_open_diff_cb.clone();
                let rewind_pair = latest_cp.clone().and_then(|cp| {
                    active_tid_hdr
                        .clone()
                        .map(|tid| (tid, cp.id, on_rewind_cb.clone()))
                });

                el.child(
                    v_flex()
                        .w_full()
                        .bg(bg_rail())
                        .border_t_1()
                        .border_color(border_subtle())
                        .child(
                            h_flex()
                                .id("chat-changed-files-bar")
                                .h(px(28.))
                                .px_2p5()
                                .gap_1p5()
                                .items_center()
                                .justify_between()
                                .cursor_pointer()
                                .hover(|s| s.bg(bg_surface()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.changed_files_expanded = !this.changed_files_expanded;
                                    cx.notify();
                                }))
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .min_w_0()
                                        .child(
                                            Icon::new(if expanded {
                                                LucideIcon::ChevronDown
                                            } else {
                                                LucideIcon::ChevronRight
                                            })
                                            .size(icon_xs())
                                            .text_color(text_muted()),
                                        )
                                        .child(
                                            Icon::new(LucideIcon::FileDiff)
                                                .size(px(11.5))
                                                .text_color(text_secondary()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_primary())
                                                .child(SharedString::from(format!(
                                                    "{count} {} changed",
                                                    if count == 1 { "file" } else { "files" }
                                                ))),
                                        )
                                        .when(adds > 0, |r| {
                                            r.child(
                                                div()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_meta())
                                                    .text_color(success())
                                                    .child(format!("+{adds}")),
                                            )
                                        })
                                        .when(dels > 0, |r| {
                                            r.child(
                                                div()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_meta())
                                                    .text_color(danger())
                                                    .child(format!("-{dels}")),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .flex_shrink_0()
                                        .when_some(rewind_pair, |r, (tid, cp_id, rcb)| {
                                            r.child(
                                                Button::new("chat-changed-rewind")
                                                    .ghost()
                                                    .small()
                                                    .icon(
                                                        Icon::new(LucideIcon::RotateCcw)
                                                            .size(icon_xs()),
                                                    )
                                                    .label("Undo")
                                                    .tooltip("Rewind to checkpoint")
                                                    .on_click(move |_, window, cx| {
                                                        cx.stop_propagation();
                                                        if let Some(ref h) = rcb {
                                                            h(
                                                                tid.clone(),
                                                                cp_id.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    }),
                                            )
                                        })
                                        .when_some(diff_cb, |r, dcb| {
                                            r.child(
                                                Button::new("chat-changed-diff")
                                                    .ghost()
                                                    .small()
                                                    .label("Diff")
                                                    .tooltip("Open Source Control diff view")
                                                    .on_click(move |_, window, cx| {
                                                        cx.stop_propagation();
                                                        dcb(window, cx);
                                                    }),
                                            )
                                        }),
                                ),
                        )
                        .when(expanded, |el2| {
                            el2.child(
                                div()
                                    .id("chat-changed-files-list")
                                    .max_h(px(136.))
                                    .overflow_y_scrollbar()
                                    .px_1p5()
                                    .pb_1p5()
                                    .child(v_flex().gap_0p5().children(
                                        files_list.into_iter().enumerate().map(|(fix, f)| {
                                            let (fname, dir) = split_display_path(&f.display_path);
                                            let (ficon, fcolor) = file_icon_and_color(fname);
                                            let st_col = git_status_color(f.status);
                                            let st_let = git_status_letter(f.status);
                                            let abs = f.abs_path;
                                            let abs_rev = abs.clone();
                                            let ocb = open_cb.clone();
                                            let rev_cb = on_revert_file_cb.clone();
                                            h_flex()
                                                .id(("chat-chg-file", fix))
                                                .px_2()
                                                .py_1()
                                                .rounded(px(5.))
                                                .gap_1p5()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_surface()))
                                                .on_click(move |_, window, cx| {
                                                    if let Some(ref h) = ocb {
                                                        h(abs.clone(), window, cx);
                                                    }
                                                })
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .child(
                                                            Icon::new(ficon)
                                                                .size(px(11.5))
                                                                .text_color(fcolor),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_primary())
                                                                .flex_shrink_0()
                                                                .child(SharedString::from(
                                                                    fname.to_string(),
                                                                )),
                                                        )
                                                        .when(!dir.is_empty(), |d| {
                                                            d.child(
                                                                div()
                                                                    .text_size(text_badge())
                                                                    .text_color(text_muted())
                                                                    .truncate()
                                                                    .child(SharedString::from(
                                                                        dir.to_string(),
                                                                    )),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .flex_shrink_0()
                                                        .when_some(rev_cb, |r, rcb| {
                                                            r.child(
                                                                Button::new((
                                                                    "chat-chg-revert",
                                                                    fix,
                                                                ))
                                                                .ghost()
                                                                .small()
                                                                .icon(
                                                                    Icon::new(
                                                                        LucideIcon::RotateCcw,
                                                                    )
                                                                    .size(icon_xs())
                                                                    .text_color(text_muted()),
                                                                )
                                                                .tooltip("Undo changes to this file")
                                                                .on_click(
                                                                    move |_, window, cx| {
                                                                        cx.stop_propagation();
                                                                        rcb(
                                                                            abs_rev.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    },
                                                                ),
                                                            )
                                                        })
                                                        .child(
                                                            div()
                                                                .font_family(mono_font_family())
                                                                .text_size(text_badge())
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(st_col)
                                                                .flex_shrink_0()
                                                                .child(st_let),
                                                        ),
                                                )
                                        }),
                                    )),
                            )
                        }),
                )
            })
            // Popovers + Unified Composer Card
            .child(
                v_flex()
                    .p_2p5()
                    .gap_1p5()
                    .bg(bg_sidebar())
                    .border_t_1()
                    .border_color(border_subtle())
                    // Queued Follow-Up Prompts Strip (Steer / Remove)
                    .when(!self.queued_prompts.is_empty(), |el| {
                        el.child(
                            v_flex()
                                .px_2()
                                .py_1p5()
                                .gap_1()
                                .rounded(px(7.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_strong())
                                .child(
                                    div()
                                        .text_size(text_meta())
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(text_secondary())
                                        .child(format!(
                                            "Queued ({}) · runs after current turn",
                                            self.queued_prompts.len()
                                        )),
                                )
                                .children(self.queued_prompts.iter().enumerate().map(|(ix, (qp, qatts))| {
                                    let base_preview: String =
                                        qp.lines().next().unwrap_or("").chars().take(68).collect();
                                    let preview = if qatts.is_empty() {
                                        base_preview
                                    } else {
                                        format!("{} [{} img]", base_preview, qatts.len())
                                    };
                                    h_flex()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(5.))
                                        .bg(bg_elevated())
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(text_meta())
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(SharedString::from(preview)),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .child(
                                                    Button::new(("queue-steer", ix))
                                                        .secondary()
                                                        .small()
                                                        .label("Steer Now")
                                                        .on_click(cx.listener(move |this, _, window, cx| {
                                                            this.steer_queued_prompt(ix, window, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new(("queue-rm", ix))
                                                        .ghost()
                                                        .small()
                                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if ix < this.queued_prompts.len() {
                                                                this.queued_prompts.remove(ix);
                                                                cx.notify();
                                                            }
                                                        })),
                                                ),
                                        )
                                })),
                        )
                    })
                    // /slash Command Autocomplete Popover
                    .when(!self.slash_suggestions.is_empty(), |el| {
                        el.child(
                            v_flex()
                                .rounded(px(8.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_strong())
                                .shadow_md()
                                .overflow_hidden()
                                .p_1()
                                .children(self.slash_suggestions.iter().enumerate().map(
                                    |(ix, spec)| {
                                        let is_sel = ix == selected_slash_ix;
                                        let cmd_name = spec.name.clone();
                                        let label_name = spec.name.clone();
                                        let label_desc = spec.description.clone();
                                        h_flex()
                                            .id(("slash-cmd-item", ix))
                                            .h(rems(2.125))
                                            .px_2p5()
                                            .rounded(px(5.))
                                            .gap_2()
                                            .items_center()
                                            .cursor_pointer()
                                            .bg(if is_sel { bg_elevated() } else { bg_surface() })
                                            .hover(|s| s.bg(bg_elevated()))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.accept_slash_command(&cmd_name, window, cx);
                                            }))
                                            .child(
                                                div()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(accent())
                                                    .flex_shrink_0()
                                                    .child(SharedString::from(label_name)),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child(SharedString::from(label_desc)),
                                            )
                                    },
                                )),
                        )
                    })
                    // @file Autocomplete Popover (strictly bounded + scrollable)
                    .when(!self.mention_suggestions.is_empty(), |el| {
                        el.child(
                            v_flex()
                                .rounded(px(8.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_strong())
                                .shadow_md()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .id("at-mention-scroll")
                                        .max_h(px(176.))
                                        .overflow_y_scrollbar()
                                        .p_1()
                                        .children(self.mention_suggestions.iter().enumerate().map(
                                            |(ix, entry)| {
                                                let disp = entry.display_path.clone();
                                                let is_sel = ix == selected_mention_ix;
                                                let is_virtual = entry
                                                    .full_path
                                                    .to_string_lossy()
                                                    .starts_with("__context__");
                                                let (fname, dir, ficon, fcolor) = if is_virtual {
                                                    let desc = entry
                                                        .root_name
                                                        .strip_prefix("context · ")
                                                        .unwrap_or(&entry.root_name);
                                                    let ic = match disp.as_str() {
                                                        "problems" => LucideIcon::CircleAlert,
                                                        "git" | "diff" => LucideIcon::GitBranch,
                                                        "terminal" => LucideIcon::Terminal,
                                                        "folder" => LucideIcon::FolderOpen,
                                                        "url" => LucideIcon::ExternalLink,
                                                        _ => LucideIcon::AtSign,
                                                    };
                                                    (format!("@{disp}"), desc.to_string(), ic, accent())
                                                } else {
                                                    let (f, d) =
                                                        split_display_path(&entry.display_path);
                                                    let (ic, col) = file_icon_and_color(f);
                                                    (f.to_string(), d.to_string(), ic, col)
                                                };

                                                h_flex()
                                                    .id(("at-mention-item", ix))
                                                    .relative()
                                                    .h(rems(2.125))
                                                    .px_2p5()
                                                    .rounded(px(5.))
                                                    .gap_2()
                                                    .items_center()
                                                    .cursor_pointer()
                                                    .bg(if is_sel { bg_elevated() } else { bg_surface() })
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.accept_mention(&disp, window, cx);
                                                    }))
                                                    .when(is_sel, |el| {
                                                        el.child(
                                                            div()
                                                                .absolute()
                                                                .left_0()
                                                                .top(px(4.))
                                                                .bottom(px(4.))
                                                                .w(px(2.))
                                                                .rounded_r(px(2.))
                                                                .bg(accent()),
                                                        )
                                                    })
                                                    .child(
                                                        Icon::new(ficon)
                                                            .size(px(13.))
                                                            .text_color(fcolor),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .font_weight(if is_sel {
                                                                gpui_kit::FontWeight::MEDIUM
                                                            } else {
                                                                gpui_kit::FontWeight::NORMAL
                                                            })
                                                            .text_color(text_primary())
                                                            .flex_shrink_0()
                                                            .child(SharedString::from(fname)),
                                                    )
                                                    .when(!dir.is_empty(), |el| {
                                                        el.child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .text_size(text_meta())
                                                                .text_color(text_muted())
                                                                .truncate()
                                                                .child(SharedString::from(dir)),
                                                        )
                                                    })
                                            },
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .px_2p5()
                                        .py_1()
                                        .bg(bg_rail())
                                        .border_t_1()
                                        .border_color(border_subtle())
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .child("↑↓ navigate · Enter/Tab attach · Esc dismiss"),
                                        ),
                                ),
                        )
                    })
                    // Profile Picker Popover — ready agents first (clean names, no file paths),
                    // unavailable profiles tucked behind a collapsible footer.
                    .when(self.profile_picker_open, |el| {
                        let on_prof_cb = self.on_profile_changed.clone();
                        let unavail_count = unavailable_profiles.len();
                        let show_unavail = self.show_unavailable_profiles;

                        el.child(
                            v_flex()
                                .rounded(px(8.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_strong())
                                .shadow_md()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .id("agent-profile-list")
                                        .max_h(px(230.))
                                        .overflow_y_scrollbar()
                                        .p_1()
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                .when(ready_profiles.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .px_2()
                                                            .py_2()
                                                            .text_size(text_meta())
                                                            .text_color(text_muted())
                                                            .child("No coding agents ready. Install a CLI (agy, claude, codex) or add an API provider in Settings."),
                                                    )
                                                })
                                                .children(ready_profiles.into_iter().enumerate().map(|(ix, choice)| {
                                                    let pid = choice.profile.id.clone();
                                                    let is_sel = pid == self.selected_profile_id;
                                                    let (clean_name, tier_badge) = format_profile_display(
                                                        &choice.profile.name,
                                                        choice.profile.tier.label(),
                                                    );
                                                    let cb = on_prof_cb.clone();
                                                    let prof_quota = AgentAccountProvider::from_profile_id(&pid)
                                                        .and_then(|prov| {
                                                            self.account_quotas
                                                                .iter()
                                                                .find(|s| s.provider == prov && s.is_active)
                                                                .and_then(|s| {
                                                                    let best = s.best_available_remaining_percent()?;
                                                                    let all_exh = s.all_models_exhausted();
                                                                    let low = !all_exh && best <= 20;
                                                                    Some((best, all_exh, low))
                                                                })
                                                        });

                                                    h_flex()
                                                        .id(("prof-ready", ix))
                                                        .px_2()
                                                        .py_1p5()
                                                        .rounded(px(5.))
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .cursor_pointer()
                                                        .bg(if is_sel { bg_elevated() } else { bg_surface() })
                                                        .hover(|s| s.bg(bg_elevated()))
                                                        .on_click(cx.listener(move |this, _, window, cx| {
                                                            this.selected_profile_id = pid.clone();
                                                            this.profile_picker_open = false;
                                                            if let Some(ref handler) = cb {
                                                                handler(pid.clone(), window, cx);
                                                            }
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            h_flex()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .min_w_0()
                                                                .flex_1()
                                                                .child(
                                                                    div()
                                                                        .w(px(6.))
                                                                        .h(px(6.))
                                                                        .rounded(px(99.))
                                                                        .bg(success())
                                                                        .flex_shrink_0(),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(text_body())
                                                                        .font_weight(if is_sel {
                                                                            gpui_kit::FontWeight::MEDIUM
                                                                        } else {
                                                                            gpui_kit::FontWeight::NORMAL
                                                                        })
                                                                        .text_color(text_primary())
                                                                        .truncate()
                                                                        .child(SharedString::from(clean_name)),
                                                                ),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .flex_shrink_0()
                                                                .when_some(prof_quota, |el, (pct, exh, warn)| {
                                                                    let qc = if exh {
                                                                        danger()
                                                                    } else if warn {
                                                                        warning()
                                                                    } else {
                                                                        success()
                                                                    };
                                                                    el.child(
                                                                        div()
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded(px(4.))
                                                                            .bg(bg_rail())
                                                                            .font_family(mono_font_family())
                                                                            .text_size(text_badge())
                                                                            .text_color(qc)
                                                                            .child(format!("{pct}%")),
                                                                    )
                                                                })
                                                                .when_some(tier_badge, |el, tier| {
                                                                    el.child(
                                                                        div()
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded(px(4.))
                                                                            .bg(bg_rail())
                                                                            .text_size(text_badge())
                                                                            .text_color(text_muted())
                                                                            .child(tier),
                                                                    )
                                                                })
                                                                .when(is_sel, |el| {
                                                                    el.child(
                                                                        Icon::new(LucideIcon::Check)
                                                                            .size(icon_sm())
                                                                            .text_color(accent()),
                                                                    )
                                                                }),
                                                        )
                                                }))
                                                .when(unavail_count > 0, |el| {
                                                    el.child(
                                                        h_flex()
                                                            .id("prof-toggle-unavail")
                                                            .mt_1()
                                                            .px_2()
                                                            .py_1()
                                                            .rounded(px(5.))
                                                            .border_t_1()
                                                            .border_color(border_subtle())
                                                            .items_center()
                                                            .justify_between()
                                                            .cursor_pointer()
                                                            .hover(|s| s.bg(bg_elevated()))
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.show_unavailable_profiles =
                                                                    !this.show_unavailable_profiles;
                                                                cx.notify();
                                                            }))
                                                            .child(
                                                                div()
                                                                    .text_size(text_meta())
                                                                    .text_color(text_muted())
                                                                    .child(format!("Unavailable ({unavail_count})")),
                                                            )
                                                            .child(
                                                                Icon::new(if show_unavail {
                                                                    LucideIcon::ChevronDown
                                                                } else {
                                                                    LucideIcon::ChevronRight
                                                                })
                                                                .size(icon_xs())
                                                                .text_color(text_muted()),
                                                            ),
                                                    )
                                                })
                                                .when(show_unavail, |el| {
                                                    el.children(unavailable_profiles.into_iter().enumerate().map(
                                                        |(ix, choice)| {
                                                            let (clean_name, _) = format_profile_display(
                                                                &choice.profile.name,
                                                                choice.profile.tier.label(),
                                                            );
                                                            let hint = compact_unavailable_hint(&choice);
                                                            h_flex()
                                                                .id(("prof-unavail", ix))
                                                                .px_2()
                                                                .py_1()
                                                                .rounded(px(5.))
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_2()
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .min_w_0()
                                                                        .flex_1()
                                                                        .child(
                                                                            div()
                                                                                .w(px(6.))
                                                                                .h(px(6.))
                                                                                .rounded(px(99.))
                                                                                .bg(border_strong())
                                                                                .flex_shrink_0(),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(text_body())
                                                                                .text_color(text_muted())
                                                                                .truncate()
                                                                                .child(SharedString::from(clean_name)),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(text_badge())
                                                                        .text_color(text_muted())
                                                                        .flex_shrink_0()
                                                                        .child(hint),
                                                                )
                                                        },
                                                    ))
                                                }),
                                        ),
                                )
                                // Active Account Quick Switcher & Quota Footer inside Profile Picker
                                .child({
                                    let active_prov = AgentAccountProvider::from_profile_id(
                                        &self.selected_profile_id,
                                    );
                                    let prov_accounts: Vec<AccountQuotaSnapshot> = active_prov
                                        .map(|p| {
                                            self.account_quotas
                                                .iter()
                                                .filter(|s| s.provider == p)
                                                .cloned()
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let open_acc_cb = self.on_open_accounts.clone();
                                    let sw_acc_cb = self.on_switch_account.clone();
                                    let active_acc_name = prov_accounts
                                        .iter()
                                        .find(|s| s.is_active)
                                        .map(|s| {
                                            s.identity
                                                .clone()
                                                .unwrap_or_else(|| s.account_label.clone())
                                        })
                                        .unwrap_or_else(|| "Default".to_string());

                                    v_flex()
                                        .px_2()
                                        .py_1p5()
                                        .gap_1()
                                        .bg(bg_rail())
                                        .border_t_1()
                                        .border_color(border_subtle())
                                        .when(prov_accounts.len() > 1, |el| {
                                            let sw_cb = sw_acc_cb.clone();
                                            el.child(
                                                h_flex()
                                                    .gap_1()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .children(prov_accounts.iter().enumerate().map(
                                                        |(aix, snap)| {
                                                            let is_act = snap.is_active;
                                                            let prov = snap.provider;
                                                            let aid = snap.account_id.clone();
                                                            let lbl = snap.account_label.clone();
                                                            let cb = sw_cb.clone();
                                                            Button::new(("picker-sw-acc", aix))
                                                                .small()
                                                                .with_variant(if is_act {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Ghost
                                                                })
                                                                .label(lbl)
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.profile_picker_open = false;
                                                                        if let Some(ref h) = cb {
                                                                            let target = if aid == "default" {
                                                                                None
                                                                            } else {
                                                                                Some(aid.clone())
                                                                            };
                                                                            h(prov, target, window, cx);
                                                                        }
                                                                        cx.notify();
                                                                    },
                                                                ))
                                                        },
                                                    )),
                                            )
                                        })
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .child(
                                                            Icon::new(LucideIcon::User)
                                                                .size(icon_xs())
                                                                .text_color(text_muted()),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_secondary())
                                                                .truncate()
                                                                .child(SharedString::from(
                                                                    active_acc_name,
                                                                )),
                                                        ),
                                                )
                                                .when_some(open_acc_cb, |el, cb| {
                                                    el.child(
                                                        Button::new("picker-open-accounts")
                                                            .ghost()
                                                            .small()
                                                            .icon(LucideIcon::Gauge)
                                                            .label("Accounts & Quota")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.profile_picker_open = false;
                                                                    cb(active_prov, window, cx);
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                }),
                                        )
                                }),
                        )
                    })
                    // Model Picker Popover (shows live models + per-group quota %)
                    .when(self.model_picker_open, |el| {
                        let models = self.models_for_selected_profile();
                        let active_model_id = self.selected_model_id_for_current();
                        let cur_profile_id = self.selected_profile_id.clone();
                        let cur_prov = AgentAccountProvider::from_profile_id(&cur_profile_id);
                        let active_quota_snap = cur_prov.and_then(|prov| {
                            self.account_quotas
                                .iter()
                                .find(|s| s.provider == prov && s.is_active)
                                .cloned()
                        });
                        let on_model_cb = self.on_select_model.clone();
                        let auto_selected = active_model_id.is_none();
                        let auto_pid = cur_profile_id.clone();
                        let auto_cb = on_model_cb.clone();

                        el.child(
                            v_flex()
                                .rounded(px(8.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_strong())
                                .shadow_md()
                                .overflow_hidden()
                                .child(
                                    h_flex()
                                        .px_2p5()
                                        .py_1()
                                        .bg(bg_rail())
                                        .border_b_1()
                                        .border_color(border_subtle())
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_muted())
                                                .child("Model"),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .child(SharedString::from(format!(
                                                    "{} available",
                                                    models.len()
                                                ))),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("agent-model-list")
                                        .max_h(px(240.))
                                        .overflow_y_scrollbar()
                                        .p_1()
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                // Auto / CLI Default row
                                                .child(
                                                    h_flex()
                                                        .id("model-opt-auto")
                                                        .px_2()
                                                        .py_1p5()
                                                        .rounded(px(5.))
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .cursor_pointer()
                                                        .bg(if auto_selected {
                                                            bg_elevated()
                                                        } else {
                                                            bg_surface()
                                                        })
                                                        .hover(|s| s.bg(bg_elevated()))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                let key = Self::model_storage_key_for_profile(&auto_pid);
                                                                this.selected_models.remove(&key);
                                                                this.selected_models.remove(&auto_pid);
                                                                this.model_picker_open = false;
                                                                if let Some(ref handler) = auto_cb {
                                                                    handler(auto_pid.clone(), None, window, cx);
                                                                }
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .font_weight(if auto_selected {
                                                                    gpui_kit::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui_kit::FontWeight::MEDIUM
                                                                })
                                                                .text_color(text_primary())
                                                                .child("Auto (CLI Default)"),
                                                        )
                                                        .when(auto_selected, |row| {
                                                            row.child(
                                                                Icon::new(LucideIcon::Check)
                                                                    .size(icon_sm())
                                                                    .text_color(accent()),
                                                            )
                                                        }),
                                                )
                                                .children(models.into_iter().enumerate().map(
                                                    |(ix, opt)| {
                                                        let is_sel = active_model_id.as_deref()
                                                            == Some(opt.id.as_str());
                                                        let model_id = opt.id.clone();
                                                        let pid = cur_profile_id.clone();
                                                        let cb = on_model_cb.clone();
                                                        let quota_pct = active_quota_snap
                                                            .as_ref()
                                                            .and_then(|s| {
                                                                s.remaining_percent_for_model(&opt.id)
                                                            });
                                                        let is_depleted = quota_pct == Some(0);

                                                        h_flex()
                                                            .id(("model-opt-row", ix))
                                                            .px_2()
                                                            .py_1p5()
                                                            .rounded(px(5.))
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_2()
                                                            .cursor_pointer()
                                                            .bg(if is_sel {
                                                                bg_elevated()
                                                            } else {
                                                                bg_surface()
                                                            })
                                                            .hover(|s| s.bg(bg_elevated()))
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    let key = Self::model_storage_key_for_profile(&pid);
                                                                    this.selected_models.insert(key, model_id.clone());
                                                                    this.model_picker_open = false;
                                                                    if let Some(ref handler) = cb {
                                                                        handler(
                                                                            pid.clone(),
                                                                            Some(model_id.clone()),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            ))
                                                            .child(
                                                                div()
                                                                    .min_w_0()
                                                                    .flex_1()
                                                                    .text_size(text_body())
                                                                    .font_weight(if is_sel {
                                                                        gpui_kit::FontWeight::SEMIBOLD
                                                                    } else {
                                                                        gpui_kit::FontWeight::NORMAL
                                                                    })
                                                                    .text_color(if is_depleted {
                                                                        text_muted()
                                                                    } else {
                                                                        text_primary()
                                                                    })
                                                                    .truncate()
                                                                    .child(SharedString::from(opt.name)),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .flex_shrink_0()
                                                                    .when_some(quota_pct, |r, pct| {
                                                                        let col = if pct == 0 {
                                                                            danger()
                                                                        } else if pct <= 20 {
                                                                            warning()
                                                                        } else {
                                                                            success()
                                                                        };
                                                                        r.child(
                                                                            div()
                                                                                .px_1()
                                                                                .py_0p5()
                                                                                .rounded(px(4.))
                                                                                .bg(bg_rail())
                                                                                .font_family(mono_font_family())
                                                                                .text_size(text_badge())
                                                                                .text_color(col)
                                                                                .child(format!("{pct}%")),
                                                                        )
                                                                    })
                                                                    .when(is_sel, |r| {
                                                                        r.child(
                                                                            Icon::new(LucideIcon::Check)
                                                                                .size(icon_sm())
                                                                                .text_color(accent()),
                                                                        )
                                                                    }),
                                                            )
                                                    },
                                                )),
                                        ),
                                ),
                        )
                    })
                    // All-Models Exhausted Warning Strip — ONLY shown when EVERY model group is at 0%
                    .when_some(
                        AgentAccountProvider::from_profile_id(&self.selected_profile_id)
                            .and_then(|prov| {
                                self.account_quotas
                                    .iter()
                                    .find(|s| {
                                        s.provider == prov
                                            && s.is_active
                                            && s.all_models_exhausted()
                                    })
                                    .cloned()
                            }),
                        |el, snap| {
                            let prov = snap.provider;
                            let reset_hint = snap
                                .buckets
                                .iter()
                                .filter(|b| !b.disabled && b.remaining_percent == Some(0))
                                .find_map(|b| b.reset_label.as_deref());
                            let banner_text = match reset_hint {
                                Some(rst) => format!(
                                    "All {} models exhausted (0% left) · resets in {rst}",
                                    prov.display_name()
                                ),
                                None => format!(
                                    "All {} models exhausted (0% left)",
                                    prov.display_name()
                                ),
                            };
                            let open_cb = self.on_open_accounts.clone();

                            el.child(
                                h_flex()
                                    .px_2p5()
                                    .py_1()
                                    .gap_2()
                                    .rounded(px(7.))
                                    .bg(bg_surface())
                                    .border_1()
                                    .border_color(danger())
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                Icon::new(LucideIcon::ShieldAlert)
                                                    .size(icon_sm())
                                                    .text_color(danger()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(danger())
                                                    .truncate()
                                                    .child(SharedString::from(banner_text)),
                                            ),
                                    )
                                    .when_some(open_cb, |el2, cb| {
                                        el2.child(
                                            Button::new("chat-quota-switch-btn")
                                                .secondary()
                                                .small()
                                                .label("Switch")
                                                .on_click(move |_, window, cx| {
                                                    cb(Some(prov), window, cx);
                                                }),
                                        )
                                    }),
                            )
                        },
                    )
                    // Unified Composer Card
                    .child(
                        v_flex()
                            .rounded(px(10.))
                            .bg(bg_surface())
                            .border_1()
                            .border_color(border_strong())
                            .px_2p5()
                            .pt_2()
                            .pb_1p5()
                            .gap_1p5()
                            // Active persistent project imported context pill (auto-injected into every new chat)
                            .when(self.project_context_count > 0, |el| {
                                let cnt = self.project_context_count;
                                let ext_cb = self.on_open_external_history.clone();
                                el.child(
                                    h_flex()
                                        .id("composer-proj-ctx-pill")
                                        .px_2()
                                        .py_1()
                                        .gap_1p5()
                                        .rounded(px(5.))
                                        .bg(accent_bg())
                                        .border_1()
                                        .border_color(border_strong())
                                        .items_center()
                                        .justify_between()
                                        .cursor_pointer()
                                        .on_click(move |_, window, cx| {
                                            if let Some(ref cb) = ext_cb {
                                                cb(window, cx);
                                            }
                                        })
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .min_w_0()
                                                .child(
                                                    Icon::new(LucideIcon::BookOpen)
                                                        .size(icon_xs())
                                                        .text_color(accent()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_primary())
                                                        .truncate()
                                                        .child(format!(
                                                            "Project Context active: {cnt} imported chat{} (auto-loaded)",
                                                            if cnt == 1 { "" } else { "s" }
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_badge())
                                                .text_color(accent())
                                                .flex_shrink_0()
                                                .child("Manage"),
                                        ),
                                )
                            })
                            // Attached external conversation context chips inside composer card
                            .when(!self.attached_contexts.is_empty(), |el| {
                                el.child(
                                    h_flex().gap_1().flex_wrap().children(
                                        self.attached_contexts.iter().enumerate().map(|(ix, ctx_item)| {
                                            let badge = ctx_item.source.short_badge();
                                            let title = ctx_item.title.clone();
                                            let cid = ctx_item.id.clone();
                                            let meta = if ctx_item.artifact_count > 0 {
                                                format!("{}m · {}a", ctx_item.message_count, ctx_item.artifact_count)
                                            } else {
                                                format!("{}m", ctx_item.message_count)
                                            };
                                            h_flex()
                                                .id(("att-ctx-chip", ix))
                                                .px_1p5()
                                                .py_0p5()
                                                .gap_1()
                                                .rounded(px(5.))
                                                .bg(bg_elevated())
                                                .border_1()
                                                .border_color(border_strong())
                                                .items_center()
                                                .child(
                                                    Icon::new(LucideIcon::Clock)
                                                        .size(icon_xs())
                                                        .text_color(accent()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(text_secondary())
                                                        .child(badge),
                                                )
                                                .child(
                                                    div()
                                                        .max_w(px(145.))
                                                        .text_size(text_meta())
                                                        .text_color(text_primary())
                                                        .truncate()
                                                        .child(SharedString::from(title)),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .text_color(text_muted())
                                                        .child(SharedString::from(meta)),
                                                )
                                                .child(
                                                    Button::new(("rm-ctx-att", ix))
                                                        .ghost()
                                                        .small()
                                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.remove_external_context(&cid, cx);
                                                        })),
                                                )
                                        }),
                                    ),
                                )
                            })
                            // Attached image thumbnails inside composer card
                            .when(!self.attached_images.is_empty(), |el| {
                                el.child(
                                    h_flex().gap_1p5().flex_wrap().children(
                                        self.attached_images.iter().enumerate().map(|(ix, att)| {
                                            let label = att.label.clone();
                                            let has_file = att.path.is_file();
                                            h_flex()
                                                .id(("att-img-chip", ix))
                                                .p_1()
                                                .gap_1p5()
                                                .rounded(px(6.))
                                                .bg(bg_elevated())
                                                .border_1()
                                                .border_color(border_strong())
                                                .items_center()
                                                .child(if has_file {
                                                    img(att.path.clone())
                                                        .w(px(28.))
                                                        .h(px(28.))
                                                        .rounded(px(4.))
                                                        .object_fit(ObjectFit::Cover)
                                                        .into_any_element()
                                                } else {
                                                    Icon::new(LucideIcon::Image)
                                                        .size(px(14.))
                                                        .text_color(accent())
                                                        .into_any_element()
                                                })
                                                .child(
                                                    div()
                                                        .max_w(px(120.))
                                                        .text_size(text_meta())
                                                        .text_color(text_primary())
                                                        .truncate()
                                                        .child(SharedString::from(label)),
                                                )
                                                .child(
                                                    Button::new(("rm-img-att", ix))
                                                        .ghost()
                                                        .small()
                                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if ix < this.attached_images.len() {
                                                                this.attached_images.remove(ix);
                                                                cx.notify();
                                                            }
                                                        })),
                                                )
                                        }),
                                    ),
                                )
                            })
                            // Active Editor File 1-Click Attach Chip (P1 — Cursor/Zed context bridge)
                            .when_some(
                                self.active_editor_file.as_ref().and_then(|(rel, _)| {
                                    (!self.attached_files.iter().any(|p| p == rel))
                                        .then(|| rel.clone())
                                }),
                                |el, active_rel| {
                                    let (fname, _) = split_display_path(&active_rel);
                                    let (ficon, fcolor) = file_icon_and_color(fname);
                                    let label = fname.to_string();
                                    let rel_to_add = active_rel.clone();
                                    el.child(
                                        h_flex().gap_1().items_center().child(
                                            h_flex()
                                                .id("composer-attach-active-file")
                                                .px_1p5()
                                                .py_0p5()
                                                .gap_1()
                                                .rounded(px(5.))
                                                .bg(bg_canvas())
                                                .border_1()
                                                .border_color(border_subtle())
                                                .hover(|s| {
                                                    s.bg(bg_elevated())
                                                        .border_color(border_strong())
                                                })
                                                .items_center()
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    if !this
                                                        .attached_files
                                                        .iter()
                                                        .any(|p| p == &rel_to_add)
                                                    {
                                                        this.attached_files
                                                            .push(rel_to_add.clone());
                                                    }
                                                    this.composer_input
                                                        .update(cx, |ta, cx| ta.focus(window, cx));
                                                    cx.notify();
                                                }))
                                                .child(
                                                    Icon::new(LucideIcon::Plus)
                                                        .size(icon_xs())
                                                        .text_color(text_muted()),
                                                )
                                                .child(
                                                    Icon::new(ficon)
                                                        .size(icon_xs())
                                                        .text_color(fcolor),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_secondary())
                                                        .max_w(px(160.))
                                                        .truncate()
                                                        .child(SharedString::from(label)),
                                                ),
                                        ),
                                    )
                                },
                            )
                            // Attached file chips inside composer card
                            .when(!self.attached_files.is_empty(), |el| {
                                el.child(
                                    h_flex().gap_1().flex_wrap().children(
                                        self.attached_files.iter().enumerate().map(|(ix, path)| {
                                            let (fname, _) = split_display_path(path);
                                            let (ficon, fcolor) = file_icon_and_color(fname);
                                            let label = fname.to_string();
                                            h_flex()
                                                .px_1p5()
                                                .py_0p5()
                                                .gap_1()
                                                .rounded(px(5.))
                                                .bg(bg_elevated())
                                                .border_1()
                                                .border_color(border_subtle())
                                                .items_center()
                                                .child(
                                                    Icon::new(ficon)
                                                        .size(icon_xs())
                                                        .text_color(fcolor),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_primary())
                                                        .child(SharedString::from(label)),
                                                )
                                                .child(
                                                    Button::new(("rm-att", ix))
                                                        .ghost()
                                                        .small()
                                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if ix < this.attached_files.len() {
                                                                this.attached_files.remove(ix);
                                                                cx.notify();
                                                            }
                                                        })),
                                                )
                                        }),
                                    ),
                                )
                            })
                            // Seamless Textarea with Enter-to-send, Shift+Enter newline, and Ctrl+V image paste
                            .child({
                                let weak_paste = cx.entity().downgrade();
                                div()
                                    .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                                        let key = ev.keystroke.key.as_str();
                                        if !this.slash_suggestions.is_empty() {
                                            let len = this.slash_suggestions.len();
                                            match key {
                                                "down" => {
                                                    this.slash_selected_index =
                                                        (this.slash_selected_index + 1) % len;
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                                "up" => {
                                                    this.slash_selected_index =
                                                        if this.slash_selected_index == 0 {
                                                            len - 1
                                                        } else {
                                                            this.slash_selected_index - 1
                                                        };
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                                "tab" => {
                                                    let idx = this.slash_selected_index.min(len - 1);
                                                    let cmd = this.slash_suggestions[idx].name.clone();
                                                    this.accept_slash_command(&cmd, window, cx);
                                                    cx.stop_propagation();
                                                }
                                                "escape" => {
                                                    this.slash_suggestions.clear();
                                                    this.slash_selected_index = 0;
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                                _ => {}
                                            }
                                        } else if !this.mention_suggestions.is_empty() {
                                            let len = this.mention_suggestions.len();
                                            match key {
                                                "down" => {
                                                    this.mention_selected_index =
                                                        (this.mention_selected_index + 1) % len;
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                                "up" => {
                                                    this.mention_selected_index =
                                                        if this.mention_selected_index == 0 {
                                                            len - 1
                                                        } else {
                                                            this.mention_selected_index - 1
                                                        };
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                                "tab" => {
                                                    let idx = this.mention_selected_index.min(len - 1);
                                                    let disp =
                                                        this.mention_suggestions[idx].display_path.clone();
                                                    this.accept_mention(&disp, window, cx);
                                                    cx.stop_propagation();
                                                }
                                                "escape" => {
                                                    this.mention_suggestions.clear();
                                                    this.mention_selected_index = 0;
                                                    cx.notify();
                                                    cx.stop_propagation();
                                                }
                                                _ => {}
                                            }
                                        } else if key == "escape"
                                            && (this.profile_picker_open
                                                || this.history_picker_open
                                                || this.model_picker_open)
                                        {
                                            this.profile_picker_open = false;
                                            this.history_picker_open = false;
                                            this.model_picker_open = false;
                                            cx.notify();
                                            cx.stop_propagation();
                                        }
                                    }))
                                    .child(
                                        Textarea::new(&self.composer_input)
                                            .appearance(false)
                                            .bordered(false)
                                            .on_paste(move |clip, _, cx| {
                                                weak_paste
                                                    .update(cx, |this, cx| {
                                                        this.handle_clipboard_paste(clip, cx)
                                                    })
                                                    .unwrap_or(false)
                                            }),
                                    )
                            })
                            // Integrated Composer Toolbar
                            .child(
                                h_flex()
                                    .items_end()
                                    .justify_between()
                                    .gap_1p5()
                                    .pt_1()
                                    .border_t_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .flex_1()
                                            .flex_wrap()
                                            .min_w_0()
                                            // Agent / Plan / Ask Mode Cycle (borderless inline trigger)
                                            .child(
                                                h_flex()
                                                    .id("agent-mode-pill")
                                                    .h(rems(1.875))
                                                    .px_2p5()
                                                    .gap_1p5()
                                                    .rounded(px(6.))
                                                    .bg(if self.interaction_mode == AgentInteractionMode::Agent {
                                                        bg_surface()
                                                    } else {
                                                        bg_elevated()
                                                    })
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .items_center()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.interaction_mode =
                                                            this.interaction_mode.next();
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                            .text_color(match self.interaction_mode {
                                                                AgentInteractionMode::Agent => text_secondary(),
                                                                AgentInteractionMode::Plan => text_primary(),
                                                                AgentInteractionMode::Ask => text_primary(),
                                                            })
                                                            .child(self.interaction_mode.label()),
                                                    ),
                                            )
                                            // Profile Selector Trigger (clean inline pill — no heavy box chrome)
                                            .child(
                                                h_flex()
                                                    .id("agent-profile-btn")
                                                    .h(rems(1.875))
                                                    .max_w(if self.is_drawer_compact {
                                                        rems(11.)
                                                    } else {
                                                        rems(15.)
                                                    })
                                                    .px_2p5()
                                                    .gap_1p5()
                                                    .rounded(px(6.))
                                                    .bg(if self.profile_picker_open {
                                                        bg_elevated()
                                                    } else {
                                                        bg_surface()
                                                    })
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .items_center()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.profile_picker_open = !this.profile_picker_open;
                                                        if this.profile_picker_open {
                                                            this.history_picker_open = false;
                                                            this.model_picker_open = false;
                                                        }
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .w(px(5.))
                                                            .h(px(5.))
                                                            .rounded(px(99.))
                                                            .bg(if profile_available {
                                                                success()
                                                            } else {
                                                                warning()
                                                            })
                                                            .flex_shrink_0(),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .text_size(text_meta())
                                                            .text_color(text_primary())
                                                            .truncate()
                                                            .child(SharedString::from(profile_name)),
                                                    )
                                                    .when(!self.is_drawer_compact, |el| {
                                                        el.when_some(profile_tier, |el, tier| {
                                                            el.child(
                                                                div()
                                                                    .text_size(text_badge())
                                                                    .text_color(text_muted())
                                                                    .flex_shrink_0()
                                                                    .child(tier),
                                                            )
                                                        })
                                                    })
                                                    .child(
                                                        Icon::new(LucideIcon::ChevronDown)
                                                            .size(icon_xs())
                                                            .text_color(text_muted()),
                                                    ),
                                            )
                                            // Model Selector Trigger (clean text + chevron, zero AI sparkle icon)
                                            .when(!self.models_for_selected_profile().is_empty(), |el| {
                                                let model_label = self.active_model_display_label();
                                                el.child(
                                                    h_flex()
                                                        .id("agent-model-btn")
                                                        .h(rems(1.875))
                                                        .max_w(if self.is_drawer_compact {
                                                            rems(11.)
                                                        } else {
                                                            rems(14.)
                                                        })
                                                        .px_2p5()
                                                        .gap_1p5()
                                                        .rounded(px(6.))
                                                        .bg(if self.model_picker_open {
                                                            bg_elevated()
                                                        } else {
                                                            bg_surface()
                                                        })
                                                        .hover(|s| s.bg(bg_elevated()))
                                                        .items_center()
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.model_picker_open =
                                                                !this.model_picker_open;
                                                            if this.model_picker_open {
                                                                this.profile_picker_open = false;
                                                                this.history_picker_open = false;
                                                            }
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .flex_1()
                                                                .text_size(text_meta())
                                                                .text_color(text_secondary())
                                                                .truncate()
                                                                .child(SharedString::from(model_label)),
                                                        )
                                                        .child(
                                                            Icon::new(LucideIcon::ChevronDown)
                                                                .size(icon_xs())
                                                                .text_color(text_muted()),
                                                        ),
                                                )
                                            })
                                            // Single Compact Worktree / Local Toggle Pill (when starting new task)
                                            .when(!has_task, |el| {
                                                let wt_on = self.use_worktree;
                                                let wt_label = if wt_on {
                                                    if self.is_drawer_compact {
                                                        "WT"
                                                    } else {
                                                        "Worktree"
                                                    }
                                                } else {
                                                    "Local"
                                                };
                                                el.child(
                                                    Button::new("mode-worktree-toggle")
                                                        .small()
                                                        .with_variant(if wt_on {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Ghost
                                                        })
                                                        .icon(
                                                            Icon::new(if wt_on {
                                                                LucideIcon::GitBranch
                                                            } else {
                                                                LucideIcon::Folder
                                                            })
                                                            .size(icon_xs())
                                                            .text_color(if wt_on {
                                                                accent()
                                                            } else {
                                                                text_muted()
                                                            }),
                                                        )
                                                        .label(wt_label)
                                                        .tooltip(if wt_on {
                                                            "Isolated Git Worktree (click for Local workspace)"
                                                        } else {
                                                            "Local Workspace (click for Isolated Git Worktree)"
                                                        })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.use_worktree = !this.use_worktree;
                                                            cx.notify();
                                                        })),
                                                )
                                            })
                                            // Quick @ Mention Trigger
                                            .child(
                                                Button::new("composer-at-btn")
                                                    .ghost()
                                                    .small()
                                                    .icon(Icon::new(LucideIcon::AtSign).size(icon_sm()).text_color(text_muted()))
                                                    .tooltip("Reference workspace file (@)")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        let cur = this.composer_input.read(cx).value().to_string();
                                                        let next = if cur.is_empty() || cur.ends_with(char::is_whitespace) {
                                                            format!("{cur}@")
                                                        } else {
                                                            format!("{cur} @")
                                                        };
                                                        this.composer_text = next.clone();
                                                        if let Some((_, matches)) =
                                                            resolve_at_mentions_with_context(&this.indexed_files, &next, 10)
                                                        {
                                                            this.mention_suggestions = matches;
                                                            this.mention_selected_index = 0;
                                                        }
                                                        this.composer_input.update(cx, |ta, cx| {
                                                            ta.set_value(next, window, cx);
                                                            ta.focus(window, cx);
                                                        });
                                                        cx.notify();
                                                    })),
                                            )
                                            // Attach Image Button (also supports Ctrl+V paste)
                                            .child(
                                                Button::new("composer-image-btn")
                                                    .ghost()
                                                    .small()
                                                    .icon(Icon::new(LucideIcon::ImagePlus).size(icon_sm()).text_color(text_muted()))
                                                    .tooltip("Attach image (or Ctrl+V screenshot)")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.pick_image_attachments(window, cx);
                                                    })),
                                            )
                                            // External Chat History & Context Browser Trigger
                                            .when_some(self.on_open_external_history.clone(), |el, ext_cb| {
                                                let has_ctx = !self.attached_contexts.is_empty()
                                                    || self.project_context_count > 0;
                                                let total_ctx = self.attached_contexts.len()
                                                    + self.project_context_count;
                                                el.child(
                                                    Button::new("composer-ext-history-btn")
                                                        .small()
                                                        .with_variant(if has_ctx {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Ghost
                                                        })
                                                        .icon(
                                                            Icon::new(LucideIcon::Clock)
                                                                .size(icon_sm())
                                                                .text_color(if has_ctx {
                                                                    accent()
                                                                } else {
                                                                    text_muted()
                                                                }),
                                                        )
                                                        .when(!self.is_drawer_compact, |b| {
                                                            if total_ctx > 0 {
                                                                b.label(format!("History ({total_ctx})"))
                                                            } else {
                                                                b.label("Import History")
                                                            }
                                                        })
                                                        .tooltip("Import project chat history & context from Antigravity, Cursor, Codex, Claude… (Ctrl+Alt+H)")
                                                        .on_click(move |_, window, cx| {
                                                            ext_cb(window, cx);
                                                        }),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .flex_shrink_0()
                                            .when(is_working && has_task, |el| {
                                                let tid = self.active_task_id.clone().unwrap_or_default();
                                                let stop_cb = self.on_stop_task.clone();
                                                el.child(
                                                    Button::new("agent-stop-btn")
                                                        .danger()
                                                        .small()
                                                        .icon(LucideIcon::Square)
                                                        .when(!self.is_drawer_compact, |b| b.label("Stop"))
                                                        .tooltip("Stop task")
                                                        .on_click(move |_, window, cx| {
                                                            if let Some(ref h) = stop_cb {
                                                                h(tid.clone(), window, cx);
                                                            }
                                                        }),
                                                )
                                            })
                                            .child({
                                                let send_btn = Button::new("agent-send-btn")
                                                    .small()
                                                    .with_variant(if has_composer_text {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    })
                                                    .icon(LucideIcon::ArrowUp)
                                                    .tooltip(if is_working && has_task {
                                                        "Queue follow-up (Enter)"
                                                    } else {
                                                        "Send (Enter)"
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.submit_prompt(window, cx);
                                                    }));
                                                if self.is_drawer_compact {
                                                    send_btn
                                                } else {
                                                    send_btn.label(if is_working && has_task {
                                                        "Queue"
                                                    } else if has_task {
                                                        "Send"
                                                    } else {
                                                        "Run"
                                                    })
                                                }
                                            }),
                                    ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_files() -> Vec<FileEntry> {
        vec![
            FileEntry {
                root_name: "repo".to_string(),
                full_path: PathBuf::from("d:/repo/src/main.rs"),
                relative_path: PathBuf::from("src/main.rs"),
                display_path: "src/main.rs".to_string(),
            },
            FileEntry {
                root_name: "repo".to_string(),
                full_path: PathBuf::from("d:/repo/src/agent_hub.rs"),
                relative_path: PathBuf::from("src/agent_hub.rs"),
                display_path: "src/agent_hub.rs".to_string(),
            },
            FileEntry {
                root_name: "repo".to_string(),
                full_path: PathBuf::from("d:/repo/Cargo.toml"),
                relative_path: PathBuf::from("Cargo.toml"),
                display_path: "Cargo.toml".to_string(),
            },
        ]
    }

    #[test]
    fn resolves_and_applies_at_file_mentions() {
        let files = sample_files();
        assert_eq!(extract_at_mention_query("Check @hub"), Some("hub"));
        assert_eq!(extract_at_mention_query("user@example.com"), None);
        assert_eq!(extract_at_mention_query("@src/main.rs next word"), None);

        let (q, hits) = resolve_at_file_mentions(&files, "Inspect @agent_hub", 5).unwrap();
        assert_eq!(q, "agent_hub");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].display_path, "src/agent_hub.rs");

        let applied = apply_at_file_mention("Inspect @hub", "src/agent_hub.rs");
        assert_eq!(applied, "Inspect @src/agent_hub.rs ");

        let composed = compose_prompt_with_attachments(
            "Inspect @src/agent_hub.rs and fix warnings",
            &[
                "src/agent_hub.rs".to_string(),
                "src/main.rs".to_string(),
            ],
        );
        assert!(composed.contains("Attached files:"));
        assert!(composed.contains("- `src/main.rs`"));
        assert!(!composed.contains("- `src/agent_hub.rs`"));
    }

    #[test]
    fn deduplicates_profile_tier_suffix() {
        assert_eq!(
            format_profile_display("Antigravity (PTY)", "PTY"),
            ("Antigravity".to_string(), Some("PTY".to_string()))
        );
        assert_eq!(
            format_profile_display("Tylos Native", "Native"),
            ("Tylos Native".to_string(), Some("Native".to_string()))
        );
        assert_eq!(
            format_profile_display("Codex [CLI]", "cli"),
            ("Codex".to_string(), Some("cli".to_string()))
        );
    }

    #[test]
    fn expands_slash_commands_and_modes() {
        assert_eq!(extract_slash_command_query("/pl"), Some("/pl"));
        assert_eq!(extract_slash_command_query("/plan extra"), None);
        assert!(resolve_slash_commands("/re").unwrap().iter().any(|s| s.name == "/review"));

        let expanded = expand_slash_command("/plan migrate sqlite");
        assert!(expanded.contains("todo_plan"));
        assert!(expanded.contains("migrate sqlite"));
        assert_eq!(expand_slash_command("/verify"), "__TYLOS_ACTION_VERIFY__");
        assert_eq!(expand_slash_command("/clear"), "__TYLOS_ACTION_CLEAR__");

        assert!(AgentInteractionMode::Plan.wrap_prompt("refactor").contains("[PLAN MODE"));
        assert!(AgentInteractionMode::Ask.wrap_prompt("why?").contains("[ASK MODE"));
        assert_eq!(AgentInteractionMode::Agent.wrap_prompt("fix bug"), "fix bug");
    }

    #[test]
    fn partitions_ready_and_unavailable_profiles_by_tier() {
        let mk = |id: &str, tier: AgentTier, avail: bool| ChatProfileChoice {
            profile: AgentProfile {
                id: id.to_string(),
                name: id.to_string(),
                tier,
                command: None,
                args: Vec::new(),
                env: std::collections::HashMap::new(),
                llm_config: None,
                is_builtin: true,
                available_hint: None,
            },
            availability: DetectedAgentProfile {
                profile_id: id.to_string(),
                available: avail,
                resolved_program: None,
                reason: String::new(),
            },
        };
        let list = vec![
            mk("native-offline", AgentTier::NativeAi, false),
            mk("codex-pty", AgentTier::ManagedPty, true),
            mk("codex-acp", AgentTier::Acp, false),
            mk("agy-acp", AgentTier::Acp, true),
            mk("agy-pty", AgentTier::ManagedPty, true),
            mk("claude-acp", AgentTier::Acp, false),
            mk("claude-pty", AgentTier::ManagedPty, false),
        ];
        let (ready, unavail) = partition_profile_choices(&list);
        // Antigravity ACP suppresses duplicate Antigravity PTY; Codex PTY suppresses unavailable Codex ACP;
        // Claude shows only one unavailable entry instead of duplicating ACP + PTY.
        assert_eq!(
            ready.iter().map(|c| c.profile.id.as_str()).collect::<Vec<_>>(),
            vec!["agy-acp", "codex-pty"]
        );
        assert_eq!(
            unavail.iter().map(|c| c.profile.id.as_str()).collect::<Vec<_>>(),
            vec!["claude-acp", "native-offline"]
        );
        // If a legacy PTY session is explicitly selected, keep it visible in the picker.
        let (ready_with_sel, _) = partition_profile_choices_for_selection(&list, Some("agy-pty"));
        assert_eq!(
            ready_with_sel.iter().map(|c| c.profile.id.as_str()).collect::<Vec<_>>(),
            vec!["agy-acp", "codex-pty", "agy-pty"]
        );
    }

    #[test]
    fn summarizes_tool_calls_and_formats_relative_time() {
        let (sum, path) = summarize_tool_call(
            "read_file",
            r#"{"path":"crates/tylos-ui/src/agent_chat.rs","start":1}"#,
        );
        assert_eq!(sum.as_deref(), Some("agent_chat.rs"));
        assert_eq!(path.as_deref(), Some("crates/tylos-ui/src/agent_chat.rs"));

        let (cmd_sum, cmd_path) = summarize_tool_call(
            "run_command",
            r#"{"command":"cargo test --workspace"}"#,
        );
        assert_eq!(cmd_sum.as_deref(), Some("cargo test --workspace"));
        assert!(cmd_path.is_none());

        assert_eq!(format_relative_time_short(1000, 1020), "now");
        assert_eq!(format_relative_time_short(1000, 1300), "5m");
        assert_eq!(format_relative_time_short(1000, 8200), "2h");
        assert_eq!(format_relative_time_short(1000, 1000 + 3 * 86_400), "3d");
    }
}
