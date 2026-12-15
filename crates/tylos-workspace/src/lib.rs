//! Multi-repo workspace discovery, JSONC manifest loading, directory tree listing,
//! persistent settings/session storage, project/task/thread registry, and project rules for Tylos.

pub mod agent_store;
pub mod hooks;
pub mod os_runtime;
pub mod rules;
pub mod secrets;
pub mod shell_integration;
pub mod skills;
pub mod sqlite_store;
pub mod updater;

pub use agent_store::{
    AgentTaskRecord, AgentTaskStore, AgentThreadMode, AgentThreadRecord, AnnotationSide,
    GitCheckpoint, HookDefinition, HookEventKind, PermissionPolicyConfig, PermissionPolicyMode,
    PersistedAttachment, PersistedMessage, PersistedMessageRole, PersistedTaskStatus,
    PersistedToolCall, PlanStep, PlanStepStatus, ProjectConfig, ProjectEntry, ProjectRegistry,
    ReviewAnnotation, ScheduledTaskRecord, TaskArtifact, TaskArtifactKind, TaskWorkspaceKind,
    TokenUsageSummary, VerificationSummary, WorktreeSetupSettings, attachments_dir,
    common_workspace_ancestor, compute_next_schedule_run_unix, next_cron_match_unix,
};
pub use hooks::{HookExecutionResult, load_project_hooks, run_lifecycle_hooks};
pub use os_runtime::{
    is_keep_awake_active, query_disk_space_bytes, send_os_notification, set_keep_awake,
};
pub use rules::{
    ImportedProjectContextEntry, LoadedRuleFile, MAX_PROJECT_RULES_BYTES, ProjectRules,
    append_memory_entry, clear_project_imported_context, global_memory_path,
    load_effective_rules, load_project_imported_context_entries, load_project_rules,
    project_imported_context_dir, project_imported_context_path, project_memory_path,
    read_memories, remove_project_imported_context_entry, search_memories,
    upsert_project_imported_context_entries,
};
pub use secrets::{is_protected_secret, protect_secret_string, unprotect_secret_string};
pub use shell_integration::{
    TYLOS_WINDOWS_AUMID, WindowsContextMenuStatus, WindowsDesktopAppStatus,
    install_windows_context_menu, install_windows_desktop_app, is_workspace_manifest_file,
    resolve_tylos_gui_exe, sanitize_explorer_launch_path, uninstall_windows_context_menu,
    uninstall_windows_desktop_app, windows_context_menu_status, windows_desktop_app_status,
};
pub use skills::{
    SkillMetadata, SkillScope, discover_skills, discover_skills_with_global,
    format_skills_catalog_prompt,
};
pub use sqlite_store::TylosDatabase;
pub use updater::{
    BUILTIN_DOWNLOAD_PAGE_URL, BUILTIN_UPDATE_MANIFEST_URL, ReleaseAssetInfo, ReleaseManifest,
    UpdateCheckResult, check_for_updates, host_platform_id, is_newer_version,
    parse_release_payload, resolve_update_manifest_url, select_best_asset,
};

use anyhow::{Context, Result};
use futures_channel::mpsc;
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

/// Directory names excluded by default from the file explorer and search index.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    "node_modules",
    ".next",
    ".nuxt",
    "dist",
    "build",
    "out",
    "target",
    "bin",
    "obj",
    ".git",
    ".vs",
    ".idea",
    "__pycache__",
    ".venv",
    ".cache",
    ".turbo",
];

/// Supported workspace manifest formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceFormat {
    Folder,
    CodeWorkspace,
    SublimeProject,
    TylosWorkspace,
}

/// A single root folder belonging to an open workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRoot {
    pub name: String,
    pub path: PathBuf,
    pub is_git_repo: bool,
}

/// Normalized workspace definition loaded from disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceManifest {
    pub name: String,
    pub source_path: PathBuf,
    pub format: WorkspaceFormat,
    pub roots: Vec<WorkspaceRoot>,
}

/// Single directory child item used for lazy-loading the explorer tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_ignored: bool,
}

#[derive(Debug, Deserialize)]
struct RawWorkspaceManifest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    folders: Vec<RawWorkspaceFolder>,
}

#[derive(Debug, Deserialize)]
struct RawWorkspaceFolder {
    path: String,
    #[serde(default)]
    name: Option<String>,
}

impl WorkspaceManifest {
    /// Returns true if no folders are currently loaded.
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// Loads a folder, `.code-workspace`, `.sublime-project`, or `.tylos-workspace` file.
    pub fn load(path: &Path) -> Result<Self> {
        let canonical = dunce_canonicalize(path);
        if canonical.is_dir() {
            let name = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Workspace")
                .to_string();
            let is_git_repo = canonical.join(".git").exists();
            return Ok(Self {
                name: name.clone(),
                source_path: canonical.clone(),
                format: WorkspaceFormat::Folder,
                roots: vec![WorkspaceRoot {
                    name,
                    path: canonical,
                    is_git_repo,
                }],
            });
        }

        let ext = canonical
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let format = match ext.as_str() {
            "code-workspace" => WorkspaceFormat::CodeWorkspace,
            "sublime-project" => WorkspaceFormat::SublimeProject,
            "tylos-workspace" => WorkspaceFormat::TylosWorkspace,
            _ => WorkspaceFormat::CodeWorkspace,
        };

        let raw_text = fs::read_to_string(&canonical)
            .with_context(|| format!("failed to read workspace file {}", canonical.display()))?;
        let cleaned = strip_jsonc_comments_and_trailing_commas(&raw_text);
        let parsed: RawWorkspaceManifest = serde_json::from_str(&cleaned)
            .with_context(|| format!("failed to parse JSONC manifest {}", canonical.display()))?;

        let base_dir = canonical.parent().unwrap_or_else(|| Path::new("."));
        let mut roots = Vec::with_capacity(parsed.folders.len());
        for folder in parsed.folders {
            let folder_path = PathBuf::from(&folder.path);
            let resolved = if folder_path.is_absolute() {
                dunce_canonicalize(&folder_path)
            } else {
                dunce_canonicalize(&base_dir.join(folder_path))
            };
            let folder_name = folder.name.unwrap_or_else(|| {
                resolved
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("root")
                    .to_string()
            });
            let is_git_repo = resolved.join(".git").exists();
            roots.push(WorkspaceRoot {
                name: folder_name,
                path: resolved,
                is_git_repo,
            });
        }

        let ws_name = parsed.name.unwrap_or_else(|| {
            canonical
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Workspace")
                .to_string()
        });

        Ok(Self {
            name: ws_name,
            source_path: canonical,
            format,
            roots,
        })
    }

    /// Discovers all Git repository roots inside this workspace (including direct child repos
    /// when a parent umbrella folder is opened).
    pub fn discover_git_roots(&self) -> Vec<PathBuf> {
        let mut repos = Vec::new();
        for root in &self.roots {
            if !root.path.exists() {
                continue;
            }
            if root.path.join(".git").exists() {
                push_unique(&mut repos, root.path.clone());
                continue;
            }
            if let Ok(entries) = fs::read_dir(&root.path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() && p.join(".git").exists() {
                        push_unique(&mut repos, dunce_canonicalize(&p));
                    }
                }
            }
        }
        repos
    }
}

fn push_unique(vec: &mut Vec<PathBuf>, item: PathBuf) {
    if !vec.iter().any(|existing| existing == &item) {
        vec.push(item);
    }
}

/// Canonicalizes a path and strips the Windows `\\?\` verbatim prefix if present.
pub fn dunce_canonicalize(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let s = resolved.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    resolved
}

/// Returns true if a directory name belongs to the default exclusion list.
pub fn is_default_ignored_dir(name: &str) -> bool {
    DEFAULT_IGNORED_DIRS
        .iter()
        .any(|ignored| ignored.eq_ignore_ascii_case(name))
}

/// Lists direct children of `dir`, sorting directories first and then case-insensitively by name.
pub fn list_directory(dir: &Path, show_ignored: bool) -> Result<Vec<DirEntry>> {
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory {}", dir.display()))?;

    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let is_ignored = is_dir && is_default_ignored_dir(&name);
        if is_ignored && !show_ignored {
            continue;
        }
        entries.push(DirEntry {
            name,
            path,
            is_dir,
            is_ignored,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    Ok(entries)
}

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas outside JSON strings.
pub fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                no_comments.push(bytes[i]);
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            } else if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    if bytes[i] == b'\n' {
                        no_comments.push(b'\n');
                    }
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }

        no_comments.push(b);
        i += 1;
    }

    // Second pass: remove trailing commas before `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if b == b'\\' && j + 1 < no_comments.len() {
                j += 1;
                out.push(no_comments[j]);
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
            continue;
        }

        if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && (no_comments[k] == b'}' || no_comments[k] == b']') {
                j += 1;
                continue;
            }
        }

        out.push(b);
        j += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

/// Selected AI runtime mode stored in user settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AiBackendSetting {
    #[default]
    Auto,
    Ollama,
    ManagedSidecar,
    OpenAiCompatible,
}

/// Preferred commit message format stored in user settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CommitStyleSetting {
    #[default]
    Conventional,
    ConciseOneLine,
    DetailedBullets,
}

/// Preferred commit message language stored in user settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CommitLanguageSetting {
    #[default]
    English,
    Vietnamese,
}

/// Built-in IDE color theme presets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemePreset {
    #[default]
    Obsidian,
    Midnight,
    Nord,
    Light,
    Custom(String),
}

impl ThemePreset {
    pub fn label(&self) -> &str {
        match self {
            Self::Obsidian => "Obsidian",
            Self::Midnight => "Midnight",
            Self::Nord => "Nord",
            Self::Light => "Light",
            Self::Custom(name) => name.as_str(),
        }
    }
}

/// Custom LSP server command override configured in `settings.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LspServerConfig {
    pub command: String,
    pub args: Vec<String>,
    pub enabled: bool,
}

/// Where new Git worktrees for agent tasks are placed by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum WorktreeRootMode {
    /// Short deterministic path under `%LOCALAPPDATA%\Tylos\worktrees\<repo-hash-8>\<short-id>`.
    #[default]
    AppDataShort,
    /// Repo-local `<repo_root>\.tylos-worktrees\<short-id>`.
    RepoLocalDotTylos,
}

/// Supported LLM provider backends for Tier 3 Native Agent profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AiProviderKindSetting {
    #[default]
    OpenAi,
    Anthropic,
    Gemini,
    OpenAiCompatible,
    Ollama,
    ManagedSidecar,
}

/// Configured AI provider profile in `settings.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiProviderProfileConfig {
    pub id: String,
    pub name: String,
    pub kind: AiProviderKindSetting,
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub api_key: Option<String>,
    pub model: String,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub keep_alive_secs: u64,
}

impl Default for AiProviderProfileConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: AiProviderKindSetting::OpenAi,
            base_url: String::new(),
            api_key_env: None,
            api_key: None,
            model: String::new(),
            temperature: None,
            max_tokens: None,
            keep_alive_secs: 30,
        }
    }
}

/// Transport kind for an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum McpTransportKind {
    #[default]
    Stdio,
    Http,
}

/// MCP server configuration stored in `settings.toml` or `.tylos/project.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransportKind,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub url: Option<String>,
    pub headers: HashMap<String, String>,
    pub enabled: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            transport: McpTransportKind::Stdio,
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
            enabled: true,
        }
    }
}

/// Execution tier for a user-defined custom BYOS agent profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CustomAgentTier {
    #[default]
    Acp,
    ManagedPty,
}

/// Supported external CLI agent families for multi-account switching and live quota inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentAccountProvider {
    Antigravity,
    Codex,
    Claude,
    Gemini,
}

impl AgentAccountProvider {
    pub fn all() -> &'static [Self] {
        &[Self::Antigravity, Self::Codex, Self::Claude, Self::Gemini]
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Gemini => "Gemini CLI",
        }
    }

    pub fn from_profile_id(profile_id: &str) -> Option<Self> {
        let lower = profile_id.to_ascii_lowercase();
        if lower.starts_with("agy") || lower.contains("antigravity") {
            Some(Self::Antigravity)
        } else if lower.starts_with("codex") {
            Some(Self::Codex)
        } else if lower.starts_with("claude") {
            Some(Self::Claude)
        } else if lower.starts_with("gemini") {
            Some(Self::Gemini)
        } else {
            None
        }
    }

    pub fn config_dir_env_var(self) -> Option<&'static str> {
        match self {
            Self::Codex => Some("CODEX_HOME"),
            Self::Claude => Some("CLAUDE_CONFIG_DIR"),
            Self::Gemini => Some("GEMINI_CLI_HOME"),
            Self::Antigravity => None,
        }
    }

    pub fn api_key_env_var(self) -> &'static str {
        match self {
            Self::Antigravity | Self::Gemini => "GEMINI_API_KEY",
            Self::Codex => "OPENAI_API_KEY",
            Self::Claude => "ANTHROPIC_API_KEY",
        }
    }

    pub fn supports_isolated_home(self) -> bool {
        self.config_dir_env_var().is_some()
    }
}

/// Authentication/isolation mechanism for a configured agent account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AgentAccountAuthKind {
    /// Built-in default CLI login on the host machine.
    #[default]
    SystemDefault,
    /// Isolated per-account CLI home directory (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `GEMINI_CLI_HOME`).
    IsolatedCliHome,
    /// Dedicated API key (DPAPI-protected on Windows) injected into the agent process environment.
    ApiKey,
}

/// Persistent multi-account configuration for an external CLI agent family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentAccountConfig {
    pub id: String,
    pub provider: AgentAccountProvider,
    pub label: String,
    pub auth_kind: AgentAccountAuthKind,
    pub config_dir: Option<PathBuf>,
    /// Optional DPAPI-protected API key secret (`dpapi:...`) injected via `provider.api_key_env_var()`.
    pub api_key_secret: Option<String>,
    pub env_overrides: HashMap<String, String>,
}

impl Default for AgentAccountConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            provider: AgentAccountProvider::Codex,
            label: String::new(),
            auth_kind: AgentAccountAuthKind::IsolatedCliHome,
            config_dir: None,
            api_key_secret: None,
            env_overrides: HashMap::new(),
        }
    }
}

/// Root directory storing isolated per-account CLI config homes (`%APPDATA%\Tylos\agent_accounts`).
pub fn agent_accounts_dir() -> PathBuf {
    tylos_config_dir().join("agent_accounts")
}

/// Custom BYOS agent profile (ACP adapter or Managed PTY CLI) stored in `settings.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomAgentProfileConfig {
    pub id: String,
    pub name: String,
    pub tier: CustomAgentTier,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub enabled: bool,
}

impl Default for CustomAgentProfileConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            tier: CustomAgentTier::Acp,
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            enabled: true,
        }
    }
}

fn default_agent_profile_value() -> String {
    "tylos-native".to_string()
}

/// Supported UI zoom / scaling bounds (`85%` to `150%`).
pub const MIN_UI_SCALE: f32 = 0.85;
pub const MAX_UI_SCALE: f32 = 1.50;
pub const DEFAULT_UI_SCALE: f32 = 1.0;

fn default_ui_scale() -> f32 {
    DEFAULT_UI_SCALE
}

fn default_mono_font_family() -> String {
    if cfg!(target_os = "macos") {
        "Menlo".to_string()
    } else if cfg!(target_os = "windows") {
        "Cascadia Mono".to_string()
    } else {
        "DejaVu Sans Mono".to_string()
    }
}

/// Visual density preset for task cards in Mission Control / Agent Inbox (Orca-style).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskCardStyle {
    #[default]
    Classic,
    Minimal,
    PrFocused,
}

impl TaskCardStyle {
    pub fn label(self) -> &'static str {
        match self {
            Self::Classic => "Classic",
            Self::Minimal => "Minimal",
            Self::PrFocused => "PR Focused",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::Classic => Self::Minimal,
            Self::Minimal => Self::PrFocused,
            Self::PrFocused => Self::Classic,
        }
    }
}

/// Git hosting forge kind for CI/CD Pipelines & MR/PR integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GitForgeKind {
    #[default]
    GitLab,
    GitHub,
}

impl GitForgeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::GitLab => "GitLab",
            Self::GitHub => "GitHub",
        }
    }
}

/// Encrypted per-host Personal Access Token for GitLab (cloud/self-hosted) or GitHub CI/CD APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitForgeTokenEntry {
    /// Lowercase hostname (with optional `:port`, e.g. `gitlab.com`, `git.vaa.edu.vn`, `github.com`).
    pub host: String,
    #[serde(default)]
    pub kind: GitForgeKind,
    /// DPAPI-encrypted (on Windows) Personal Access Token (`dpapi:...`).
    pub token_secret: String,
    /// Optional custom scheme (`https` by default; `http` supported for internal LAN GitLab).
    #[serde(default)]
    pub insecure_http: bool,
}

/// Reusable Git Sparse Checkout directory preset for monorepo worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SparseCheckoutPreset {
    pub name: String,
    pub repo_root: Option<String>,
    pub directories: Vec<String>,
}

/// Persistent user preferences stored in `%APPDATA%\Tylos\settings.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TylosSettings {
    pub theme: ThemePreset,
    pub font_family: String,
    pub font_size: f32,
    /// Global interface scale multiplier (`0.85..=1.50`, default `1.0`).
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    pub tab_size: usize,
    pub hard_tabs: bool,
    pub soft_wrap: bool,
    pub auto_save: bool,
    pub format_on_save: bool,
    pub lsp_enabled: bool,
    pub show_ignored_files: bool,
    pub backend_mode: AiBackendSetting,
    pub ollama_url: String,
    pub ai_model: String,
    pub keep_alive_secs: u64,
    pub commit_style: CommitStyleSetting,
    pub commit_language: CommitLanguageSetting,
    pub custom_keybindings: HashMap<String, String>,
    pub lsp_servers: HashMap<String, LspServerConfig>,
    #[serde(default)]
    pub workspace_mode_agent_hub: bool,
    #[serde(default = "default_agent_profile_value")]
    pub default_agent_profile: String,
    #[serde(default)]
    pub agent_providers: Vec<AiProviderProfileConfig>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub custom_agent_profiles: Vec<CustomAgentProfileConfig>,
    /// Multi-account profiles for external CLI agents (Orca-style isolated homes & API keys).
    #[serde(default)]
    pub agent_accounts: Vec<AgentAccountConfig>,
    /// Active account ID per provider key (`"antigravity"`, `"codex"`, `"claude"`, `"gemini"`).
    /// Absence or `"default"` uses the system default CLI account.
    #[serde(default)]
    pub active_agent_accounts: HashMap<String, String>,
    /// Selected model override per agent provider key (e.g. `"antigravity"` -> `"gemini-4-neon-high"`)
    /// or custom profile ID.
    #[serde(default)]
    pub selected_agent_models: HashMap<String, String>,
    #[serde(default)]
    pub daemon_auto_start: bool,
    #[serde(default)]
    pub worktree_root_mode: WorktreeRootMode,
    #[serde(default)]
    pub permission_policy: PermissionPolicyConfig,
    #[serde(default)]
    pub inline_completion_enabled: bool,
    #[serde(default)]
    pub inline_completion_model: Option<String>,
    #[serde(default = "default_true")]
    pub notifications_enabled: bool,
    #[serde(default = "default_reasoning_effort")]
    pub reasoning_effort: String,
    #[serde(default)]
    pub update_manifest_url: String,
    /// Automatically failover to another healthy account for the same provider when hitting rate limits.
    #[serde(default = "default_true")]
    pub auto_switch_accounts: bool,
    /// Account IDs temporarily excluded from automatic rate-limit failover.
    #[serde(default)]
    pub paused_account_ids: Vec<String>,
    /// Keep the OS awake while any AI agent turn is running.
    #[serde(default = "default_true")]
    pub keep_awake_while_agents_run: bool,
    /// Show the optional status-bar Coding Pet companion reacting to agent states.
    #[serde(default = "default_true")]
    pub coding_pet_enabled: bool,
    /// Sidebar / Inbox task card presentation preset (`classic`, `minimal`, `pr_focused`).
    #[serde(default)]
    pub task_card_style: TaskCardStyle,
    #[serde(default = "default_true")]
    pub task_card_show_branch: bool,
    #[serde(default = "default_true")]
    pub task_card_show_ports: bool,
    #[serde(default = "default_true")]
    pub task_card_show_pr: bool,
    /// Reusable Git sparse-checkout directory presets for fast monorepo worktrees.
    #[serde(default)]
    pub sparse_checkout_presets: Vec<SparseCheckoutPreset>,
    /// Dismissed contextual onboarding / feature tip IDs.
    #[serde(default)]
    pub dismissed_feature_tips: Vec<String>,
    /// Optional local speech-to-text command (e.g. `whisper-cli -m ggml-base.bin -f {wav}`).
    #[serde(default)]
    pub voice_dictation_cmd: Option<String>,
    /// Include Windows WSL distro histories (`\\wsl.localhost\<distro>`) during external history scan.
    #[serde(default = "default_true")]
    pub wsl_history_enabled: bool,
    /// Encrypted per-host GitLab / GitHub Personal Access Tokens for native CI/CD Pipelines & MR/PR viewing.
    #[serde(default)]
    pub git_forge_tokens: Vec<GitForgeTokenEntry>,
}

fn default_true() -> bool {
    true
}

fn default_reasoning_effort() -> String {
    "medium".to_string()
}

impl Default for TylosSettings {
    fn default() -> Self {
        Self {
            theme: ThemePreset::Obsidian,
            font_family: default_mono_font_family(),
            font_size: 15.0,
            ui_scale: DEFAULT_UI_SCALE,
            tab_size: 4,
            hard_tabs: false,
            soft_wrap: false,
            auto_save: false,
            format_on_save: false,
            lsp_enabled: true,
            show_ignored_files: false,
            backend_mode: AiBackendSetting::Auto,
            ollama_url: "http://127.0.0.1:11434".to_string(),
            ai_model: "qwen2.5-coder:1.5b".to_string(),
            keep_alive_secs: 30,
            commit_style: CommitStyleSetting::Conventional,
            commit_language: CommitLanguageSetting::English,
            custom_keybindings: HashMap::new(),
            lsp_servers: HashMap::new(),
            workspace_mode_agent_hub: false,
            default_agent_profile: default_agent_profile_value(),
            agent_providers: Vec::new(),
            mcp_servers: Vec::new(),
            custom_agent_profiles: Vec::new(),
            agent_accounts: Vec::new(),
            active_agent_accounts: HashMap::new(),
            selected_agent_models: HashMap::new(),
            daemon_auto_start: false,
            worktree_root_mode: WorktreeRootMode::AppDataShort,
            permission_policy: PermissionPolicyConfig::default(),
            inline_completion_enabled: false,
            inline_completion_model: None,
            notifications_enabled: true,
            reasoning_effort: default_reasoning_effort(),
            update_manifest_url: String::new(),
            auto_switch_accounts: true,
            paused_account_ids: Vec::new(),
            keep_awake_while_agents_run: true,
            coding_pet_enabled: true,
            task_card_style: TaskCardStyle::Classic,
            task_card_show_branch: true,
            task_card_show_ports: true,
            task_card_show_pr: true,
            sparse_checkout_presets: Vec::new(),
            dismissed_feature_tips: Vec::new(),
            voice_dictation_cmd: None,
            wsl_history_enabled: true,
            git_forge_tokens: Vec::new(),
        }
    }
}

impl TylosSettings {
    /// Returns `ui_scale` clamped into the supported `[0.85, 1.50]` range.
    pub fn clamped_ui_scale(&self) -> f32 {
        if !self.ui_scale.is_finite() {
            return DEFAULT_UI_SCALE;
        }
        self.ui_scale.clamp(MIN_UI_SCALE, MAX_UI_SCALE)
    }

    /// Returns the currently selected custom account for `provider`, or `None` when using the system default account.
    pub fn active_account_for(
        &self,
        provider: AgentAccountProvider,
    ) -> Option<&AgentAccountConfig> {
        let active_id = self.active_agent_accounts.get(provider.key())?;
        if active_id.is_empty() || active_id == "default" {
            return None;
        }
        self.agent_accounts
            .iter()
            .find(|a| a.provider == provider && a.id == *active_id)
    }

    /// Switches the active account for `provider` (`None` resets to system default).
    pub fn set_active_account(
        &mut self,
        provider: AgentAccountProvider,
        account_id: Option<String>,
    ) {
        match account_id.filter(|s| !s.trim().is_empty() && s != "default") {
            Some(id) => {
                self.active_agent_accounts
                    .insert(provider.key().to_string(), id);
            }
            None => {
                self.active_agent_accounts.remove(provider.key());
            }
        }
    }

    /// Returns the persisted model override for `profile_id` (falling back to its provider key).
    pub fn selected_model_for_profile(&self, profile_id: &str) -> Option<&str> {
        if let Some(m) = self
            .selected_agent_models
            .get(profile_id)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(m);
        }
        AgentAccountProvider::from_profile_id(profile_id).and_then(|prov| {
            self.selected_agent_models
                .get(prov.key())
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty())
        })
    }

    /// Resolves and decrypts the saved Git Forge PAT for `host` (case-insensitive).
    pub fn git_forge_token_for_host(&self, host: &str) -> Option<(String, bool)> {
        let needle = host.trim().to_ascii_lowercase();
        let entry = self
            .git_forge_tokens
            .iter()
            .find(|e| e.host.trim().to_ascii_lowercase() == needle)?;
        let token = unprotect_secret_string(&entry.token_secret).ok()?;
        let trimmed = token.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some((trimmed, entry.insecure_http))
        }
    }

    /// Saves or updates an encrypted Git Forge Personal Access Token for `host`.
    pub fn upsert_git_forge_token(
        &mut self,
        host: &str,
        kind: GitForgeKind,
        plaintext_token: &str,
        insecure_http: bool,
    ) -> anyhow::Result<()> {
        let norm_host = host.trim().to_ascii_lowercase();
        if norm_host.is_empty() {
            anyhow::bail!("Git host cannot be empty");
        }
        let encrypted = protect_secret_string(plaintext_token.trim())?;
        if let Some(existing) = self
            .git_forge_tokens
            .iter_mut()
            .find(|e| e.host.trim().to_ascii_lowercase() == norm_host)
        {
            existing.kind = kind;
            existing.token_secret = encrypted;
            existing.insecure_http = insecure_http;
        } else {
            self.git_forge_tokens.push(GitForgeTokenEntry {
                host: norm_host,
                kind,
                token_secret: encrypted,
                insecure_http,
            });
        }
        Ok(())
    }

    /// Removes the saved Git Forge token for `host`.
    pub fn remove_git_forge_token(&mut self, host: &str) {
        let needle = host.trim().to_ascii_lowercase();
        self.git_forge_tokens
            .retain(|e| e.host.trim().to_ascii_lowercase() != needle);
    }

    /// Persists the preferred model for `profile_id` (stored under its provider key for built-in CLIs).
    pub fn set_selected_model_for_profile(&mut self, profile_id: &str, model_id: Option<String>) {
        let key = AgentAccountProvider::from_profile_id(profile_id)
            .map(|p| p.key().to_string())
            .unwrap_or_else(|| profile_id.to_string());
        match model_id.filter(|m| !m.trim().is_empty()) {
            Some(m) => {
                self.selected_agent_models.insert(key, m);
            }
            None => {
                self.selected_agent_models.remove(&key);
            }
        }
    }
}

/// Persistent workspace & tab session stored in `%APPDATA%\Tylos\session.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionState {
    pub last_workspace: Option<PathBuf>,
    pub recent_workspaces: Vec<PathBuf>,
    pub open_files: Vec<PathBuf>,
    pub active_file: Option<PathBuf>,
}

impl SessionState {
    /// Records a workspace path as most-recently-used (capped at 10 entries).
    pub fn record_workspace(&mut self, path: PathBuf) {
        self.last_workspace = Some(path.clone());
        self.recent_workspaces.retain(|p| p != &path);
        self.recent_workspaces.insert(0, path);
        self.recent_workspaces.truncate(10);
    }
}

/// Returns the user config directory for Tylos (`%APPDATA%\Tylos` on Windows).
pub fn tylos_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Tylos")
}

/// Loads user settings from `path`, falling back to defaults if missing.
/// If an existing file fails to parse, logs a warning and backs up the corrupt file
/// to `<path>.corrupt.bak` before returning defaults so user data is never silently lost.
pub fn load_settings_from(path: &Path) -> TylosSettings {
    match fs::read_to_string(path) {
        Ok(raw) => match toml::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to parse settings.toml; preserving backup and falling back to defaults"
                );
                let backup = path.with_extension("toml.corrupt.bak");
                if !backup.exists() {
                    let _ = fs::write(&backup, &raw);
                }
                TylosSettings::default()
            }
        },
        Err(_) => TylosSettings::default(),
    }
}

/// Saves user settings atomically to `path` as pretty TOML.
pub fn save_settings_to(path: &Path, settings: &TylosSettings) -> Result<()> {
    let serialized = toml::to_string_pretty(settings)?;
    crate::agent_store::atomic_write_bytes(path, serialized.as_bytes())
}

/// Loads default user settings from `%APPDATA%\Tylos\settings.toml`.
pub fn load_settings() -> TylosSettings {
    load_settings_from(&tylos_config_dir().join("settings.toml"))
}

/// Saves default user settings to `%APPDATA%\Tylos\settings.toml`.
pub fn save_settings(settings: &TylosSettings) -> Result<()> {
    save_settings_to(&tylos_config_dir().join("settings.toml"), settings)
}

/// Loads session state from `path`, returning default if missing or invalid.
pub fn load_session_from(path: &Path) -> SessionState {
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to parse session.json; falling back to defaults"
                );
                SessionState::default()
            }
        },
        Err(_) => SessionState::default(),
    }
}

/// Saves session state atomically to `path`.
pub fn save_session_to(path: &Path, session: &SessionState) -> Result<()> {
    let serialized = serde_json::to_string_pretty(session)?;
    crate::agent_store::atomic_write_bytes(path, serialized.as_bytes())
}

/// Loads default session state from `%APPDATA%\Tylos\session.json`.
pub fn load_session() -> SessionState {
    load_session_from(&tylos_config_dir().join("session.json"))
}

/// Saves default session state to `%APPDATA%\Tylos\session.json`.
pub fn save_session(session: &SessionState) -> Result<()> {
    save_session_to(&tylos_config_dir().join("session.json"), session)
}

/// Returns true if a filesystem watch path belongs to noisy build/VCS internals
/// that should not trigger UI reloads.
pub fn should_ignore_watch_path(path: &Path) -> bool {
    let mut in_git = false;
    for comp in path.components() {
        let name = comp.as_os_str().to_string_lossy();
        if in_git {
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".lock")
                || lower.ends_with(".tmp")
                || matches!(
                    lower.as_str(),
                    "index"
                        | "objects"
                        | "logs"
                        | "hooks"
                        | "fsmonitor--daemon"
                        | "fetch_head"
                        | "commit_editmsg"
                        | "orig_head"
                        | "info"
                        | "rr-cache"
                )
            {
                return true;
            }
            continue;
        }
        if name.eq_ignore_ascii_case(".git") {
            in_git = true;
            continue;
        }
        if name.eq_ignore_ascii_case("node_modules")
            || name.eq_ignore_ascii_case("target")
            || name.eq_ignore_ascii_case(".next")
            || name.eq_ignore_ascii_case(".nuxt")
            || name.eq_ignore_ascii_case("dist")
            || name.eq_ignore_ascii_case("build")
            || name.eq_ignore_ascii_case("out")
            || name.eq_ignore_ascii_case("bin")
            || name.eq_ignore_ascii_case("obj")
            || name.eq_ignore_ascii_case(".vs")
            || name.eq_ignore_ascii_case(".idea")
            || name.eq_ignore_ascii_case("__pycache__")
            || name.eq_ignore_ascii_case(".venv")
            || name.eq_ignore_ascii_case(".cache")
            || name.eq_ignore_ascii_case(".turbo")
            || name.eq_ignore_ascii_case(".dart_tool")
            || name.eq_ignore_ascii_case(".gradle")
            || name.eq_ignore_ascii_case(".pub-cache")
            || name.eq_ignore_ascii_case("pods")
            || name.eq_ignore_ascii_case("deriveddata")
        {
            return true;
        }
    }
    false
}

/// Debounced multi-root recursive filesystem watcher for live workspace sync.
pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
    stop_tx: Option<std_mpsc::Sender<()>>,
}

impl WorkspaceWatcher {
    /// Starts watching `roots` recursively and emits debounced batches of changed paths.
    pub fn start(roots: &[PathBuf]) -> Result<(Self, mpsc::UnboundedReceiver<Vec<PathBuf>>)> {
        let (raw_tx, raw_rx) = std_mpsc::channel::<PathBuf>();
        let (batch_tx, batch_rx) = mpsc::unbounded::<Vec<PathBuf>>();
        let (stop_tx, stop_rx) = std_mpsc::channel::<()>();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                if matches!(
                    ev.kind,
                    EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
                ) {
                    return;
                }
                for path in ev.paths {
                    if !should_ignore_watch_path(&path) {
                        let _ = raw_tx.send(path);
                    }
                }
            }
        })
        .context("failed to initialize filesystem watcher")?;

        for root in roots {
            if root.exists() {
                let _ = watcher.watch(root, RecursiveMode::Recursive);
            }
        }

        std::thread::Builder::new()
            .name("tylos-fs-watcher".to_string())
            .spawn(move || {
                let debounce = Duration::from_millis(250);
                let mut pending: HashSet<PathBuf> = HashSet::new();
                let mut last_event: Option<Instant> = None;

                loop {
                    if stop_rx.try_recv().is_ok() {
                        break;
                    }
                    let timeout = if pending.is_empty() {
                        Duration::from_millis(250)
                    } else {
                        Duration::from_millis(60)
                    };
                    match raw_rx.recv_timeout(timeout) {
                        Ok(path) => {
                            pending.insert(path);
                            last_event = Some(Instant::now());
                        }
                        Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    while let Ok(path) = raw_rx.try_recv() {
                        pending.insert(path);
                        last_event = Some(Instant::now());
                    }

                    if !pending.is_empty()
                        && last_event.is_some_and(|t| t.elapsed() >= debounce)
                    {
                        let batch: Vec<PathBuf> = pending.drain().collect();
                        last_event = None;
                        if batch_tx.unbounded_send(batch).is_err() {
                            break;
                        }
                    }
                }
            })
            .context("failed to spawn watcher debouncer thread")?;

        Ok((
            Self {
                _watcher: watcher,
                stop_tx: Some(stop_tx),
            },
            batch_rx,
        ))
    }
}

impl Drop for WorkspaceWatcher {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_ws_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_jsonc_code_workspace_and_sublime_project() {
        let base = temp_dir("manifests");
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(&repo_b).unwrap();

        let code_ws = base.join("sample.code-workspace");
        fs::write(
            &code_ws,
            r#"{
                // JSONC comment
                "folders": [
                    { "path": "repo-a" },
                    { "path": "repo-b", "name": "Service B" },
                ],
                "settings": {}
            }"#,
        )
        .unwrap();

        let loaded = WorkspaceManifest::load(&code_ws).unwrap();
        assert_eq!(loaded.format, WorkspaceFormat::CodeWorkspace);
        assert_eq!(loaded.roots.len(), 2);
        assert!(loaded.roots[0].is_git_repo);
        assert_eq!(loaded.roots[1].name, "Service B");
        assert!(!loaded.roots[1].is_git_repo);

        let sublime = base.join("sample.sublime-project");
        fs::write(
            &sublime,
            r#"{
                /* block comment */
                "folders": [
                    { "path": "repo-a", "folder_exclude_patterns": ["node_modules"] },
                ],
            }"#,
        )
        .unwrap();

        let loaded_sub = WorkspaceManifest::load(&sublime).unwrap();
        assert_eq!(loaded_sub.format, WorkspaceFormat::SublimeProject);
        assert_eq!(loaded_sub.roots.len(), 1);
        assert_eq!(loaded_sub.discover_git_roots().len(), 1);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn directory_listing_excludes_ignored_by_default() {
        let base = temp_dir("listing");
        fs::create_dir_all(base.join("node_modules")).unwrap();
        fs::create_dir_all(base.join(".next")).unwrap();
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(base.join("Cargo.toml"), "").unwrap();

        let hidden = list_directory(&base, false).unwrap();
        let names: Vec<_> = hidden.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["src", "Cargo.toml"]);

        let shown = list_directory(&base, true).unwrap();
        assert_eq!(shown.len(), 4);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn settings_and_session_round_trip() {
        let base = temp_dir("config");
        let settings_path = base.join("settings.toml");
        let mut settings = TylosSettings::default();
        settings.font_size = 15.5;
        settings.ai_model = "qwen2.5-coder:3b".to_string();
        save_settings_to(&settings_path, &settings).unwrap();

        let reloaded = load_settings_from(&settings_path);
        assert_eq!(reloaded, settings);

        let session_path = base.join("session.json");
        let mut session = SessionState::default();
        session.record_workspace(base.join("a"));
        session.record_workspace(base.join("b"));
        session.record_workspace(base.join("a"));
        save_session_to(&session_path, &session).unwrap();

        let loaded_session = load_session_from(&session_path);
        assert_eq!(loaded_session.recent_workspaces.len(), 2);
        assert_eq!(loaded_session.last_workspace, Some(base.join("a")));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn legacy_settings_toml_deserializes_with_new_defaults() {
        let base = temp_dir("legacy_settings");
        let settings_path = base.join("settings.toml");
        fs::write(
            &settings_path,
            r#"
theme = "Nord"
font_family = "Cascadia Code"
font_size = 13.5
tab_size = 2
hard_tabs = true
auto_save = true
backend_mode = "Ollama"
ollama_url = "http://127.0.0.1:11434"
ai_model = "qwen2.5-coder:7b"
keep_alive_secs = 60

[custom_keybindings]
"save" = "ctrl-s"

[lsp_servers.rust]
command = "rust-analyzer"
args = []
enabled = true
"#,
        )
        .unwrap();

        let loaded = load_settings_from(&settings_path);
        assert_eq!(loaded.theme, ThemePreset::Nord);
        assert_eq!(loaded.font_family, "Cascadia Code");
        assert_eq!(loaded.font_size, 13.5);
        assert_eq!(loaded.tab_size, 2);
        assert!(loaded.hard_tabs);
        assert!(loaded.auto_save);
        assert_eq!(loaded.backend_mode, AiBackendSetting::Ollama);
        assert_eq!(loaded.ai_model, "qwen2.5-coder:7b");
        assert_eq!(loaded.keep_alive_secs, 60);
        assert_eq!(loaded.custom_keybindings.get("save").map(String::as_str), Some("ctrl-s"));
        assert!(loaded.lsp_servers.get("rust").is_some_and(|s| s.enabled));

        // New fields default cleanly
        assert!((loaded.ui_scale - DEFAULT_UI_SCALE).abs() < f32::EPSILON);
        assert!((loaded.clamped_ui_scale() - DEFAULT_UI_SCALE).abs() < f32::EPSILON);
        assert!(!loaded.workspace_mode_agent_hub);
        assert_eq!(loaded.default_agent_profile, "tylos-native");
        assert!(loaded.agent_providers.is_empty());
        assert!(loaded.mcp_servers.is_empty());
        assert!(loaded.custom_agent_profiles.is_empty());
        assert!(!loaded.daemon_auto_start);
        assert_eq!(loaded.worktree_root_mode, WorktreeRootMode::AppDataShort);

        // Round-trip with new fields populated
        let mut extended = loaded.clone();
        extended.workspace_mode_agent_hub = true;
        extended.default_agent_profile = "claude-acp".to_string();
        extended.daemon_auto_start = true;
        extended.worktree_root_mode = WorktreeRootMode::RepoLocalDotTylos;
        extended.agent_providers.push(AiProviderProfileConfig {
            id: "openai-main".to_string(),
            name: "OpenAI".to_string(),
            kind: AiProviderKindSetting::OpenAi,
            base_url: "https://api.openai.com".to_string(),
            api_key_env: Some("OPENAI_API_KEY".to_string()),
            api_key: None,
            model: "gpt-4.1".to_string(),
            temperature: Some(0.2),
            max_tokens: Some(4096),
            keep_alive_secs: 0,
        });
        extended.mcp_servers.push(McpServerConfig {
            name: "filesystem".to_string(),
            transport: McpTransportKind::Stdio,
            command: Some("npx".to_string()),
            args: vec!["-y".to_string(), "@modelcontextprotocol/server-filesystem".to_string()],
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
            enabled: true,
        });
        extended.custom_agent_profiles.push(CustomAgentProfileConfig {
            id: "custom-acp".to_string(),
            name: "Custom ACP".to_string(),
            tier: CustomAgentTier::Acp,
            command: "my-agent".to_string(),
            args: vec!["--acp".to_string()],
            env: HashMap::new(),
            enabled: true,
        });
        save_settings_to(&settings_path, &extended).unwrap();
        let reloaded = load_settings_from(&settings_path);
        assert_eq!(reloaded, extended);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn filters_noisy_watch_paths() {
        assert!(should_ignore_watch_path(Path::new("repo/node_modules/pkg/index.js")));
        assert!(should_ignore_watch_path(Path::new("repo/target/debug/tylos.exe")));
        assert!(should_ignore_watch_path(Path::new("repo/.git/objects/ab/123")));
        assert!(should_ignore_watch_path(Path::new("repo/.git/index")));
        assert!(should_ignore_watch_path(Path::new("repo/.git/index.lock")));
        assert!(should_ignore_watch_path(Path::new("repo/.git/refs/heads/main.lock")));
        assert!(should_ignore_watch_path(Path::new("repo/.dart_tool/package_config.json")));
        assert!(should_ignore_watch_path(Path::new("repo/android/.gradle/build.bin")));
        assert!(!should_ignore_watch_path(Path::new("repo/.git/HEAD")));
        assert!(!should_ignore_watch_path(Path::new("repo/src/main.rs")));
    }

    #[test]
    fn smoke_loads_real_portal_workspace_if_present() {
        let path = Path::new(r"D:\VAA\Source\portal-workspace.code-workspace");
        if !path.exists() {
            return;
        }
        let manifest = WorkspaceManifest::load(path).unwrap();
        assert_eq!(manifest.roots.len(), 11);
        let git_roots = manifest.discover_git_roots();
        assert!(!git_roots.is_empty());
        println!(
            "Loaded portal-workspace: {} roots, {} git repos",
            manifest.roots.len(),
            git_roots.len()
        );
    }
}
