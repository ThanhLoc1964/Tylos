//! Persistent 3-tier Project -> AgentTask -> Thread/Review store,
//! global `ProjectRegistry`, per-project `.tylos/project.toml` configuration,
//! atomic persistence, and startup crash reconciliation.

use crate::{McpServerConfig, dunce_canonicalize, tylos_config_dir};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns current UNIX timestamp in seconds.
pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Atomically writes `bytes` to `path` by writing and syncing a temporary file
/// in the same directory and renaming it over `path`.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");
    let pid = std::process::id();
    let seq = TEMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // On Windows, transient PermissionDenied errors can occur if an AV scanner or
    // concurrent reader briefly holds the target file open; retry briefly before failing.
    let mut last_err = None;
    for attempt in 0..5u32 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(15 * u64::from(attempt + 1)));
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }
    if let Some(err) = last_err {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to atomically rename {} -> {}",
                tmp_path.display(),
                path.display()
            )
        });
    }

    Ok(())
}

fn sanitize_id_component(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn fnv1a_64_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn normalize_path_for_id(path: &Path) -> String {
    let canonical = dunce_canonicalize(path);
    let raw = canonical.to_string_lossy().to_string();
    #[cfg(windows)]
    {
        raw.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        raw
    }
}

/// Returns `%APPDATA%\Tylos\attachments` (or platform config dir equivalent) for persisted chat images.
pub fn attachments_dir() -> PathBuf {
    tylos_config_dir().join("attachments")
}

/// Computes the deepest non-root common ancestor directory for multi-root workspaces.
/// Returns `None` if `roots` is empty or their only shared prefix is a filesystem/drive root.
pub fn common_workspace_ancestor(roots: &[PathBuf]) -> Option<PathBuf> {
    if roots.is_empty() {
        return None;
    }
    let canonical: Vec<PathBuf> = roots.iter().map(|p| dunce_canonicalize(p)).collect();
    if canonical.len() == 1 {
        return Some(canonical[0].clone());
    }
    let mut prefix: Vec<std::path::Component<'_>> = canonical[0].components().collect();
    for path in &canonical[1..] {
        let comps: Vec<std::path::Component<'_>> = path.components().collect();
        let mut common_len = 0usize;
        while common_len < prefix.len() && common_len < comps.len() {
            let eq = {
                #[cfg(windows)]
                {
                    prefix[common_len]
                        .as_os_str()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&comps[common_len].as_os_str().to_string_lossy())
                }
                #[cfg(not(windows))]
                {
                    prefix[common_len] == comps[common_len]
                }
            };
            if eq {
                common_len += 1;
            } else {
                break;
            }
        }
        prefix.truncate(common_len);
    }
    let has_normal_segment = prefix
        .iter()
        .any(|c| matches!(c, std::path::Component::Normal(_)));
    if !has_normal_segment {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in prefix {
        out.push(comp.as_os_str());
    }
    if out.is_dir() { Some(out) } else { None }
}

/// Tier 1: A registered project (Git repo or multi-root `.code-workspace` / `.tylos-workspace`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProjectEntry {
    pub id: String,
    pub name: String,
    pub root_path: PathBuf,
    pub workspace_file: Option<PathBuf>,
    /// All root directories belonging to this workspace (1 entry for single folder, N entries for `.code-workspace`).
    pub workspace_roots: Vec<PathBuf>,
    pub last_opened_unix: u64,
}

impl ProjectEntry {
    /// Returns all effective root folders for this project (never empty when `root_path` is non-empty).
    pub fn effective_roots(&self) -> Vec<PathBuf> {
        if !self.workspace_roots.is_empty() {
            self.workspace_roots.clone()
        } else if !self.root_path.as_os_str().is_empty() {
            vec![self.root_path.clone()]
        } else {
            Vec::new()
        }
    }

    /// Returns the preferred local-mode working directory:
    /// for multi-root workspaces, prefers the shared ancestor (or workspace file parent) when all
    /// roots sit beneath it, otherwise falls back to `root_path`.
    pub fn local_working_dir(&self) -> PathBuf {
        let roots = self.effective_roots();
        if roots.len() > 1 {
            if let Some(ancestor) = common_workspace_ancestor(&roots) {
                return ancestor;
            }
            if let Some(parent) = self
                .workspace_file
                .as_deref()
                .and_then(Path::parent)
                .filter(|p| p.is_dir())
            {
                return dunce_canonicalize(parent);
            }
        }
        self.root_path.clone()
    }
}

/// Global registry of known projects persisted at `%APPDATA%\Tylos\projects.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProjectRegistry {
    pub projects: Vec<ProjectEntry>,
}

impl ProjectRegistry {
    /// Returns `%APPDATA%\Tylos\projects.json` (or platform config dir equivalent).
    pub fn default_path() -> PathBuf {
        tylos_config_dir().join("projects.json")
    }

    /// Computes a deterministic, filesystem-safe project ID for `root_path`.
    pub fn project_id_for_root(root_path: &Path) -> String {
        let canonical = dunce_canonicalize(root_path);
        let slug = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| sanitize_id_component(&s.to_ascii_lowercase()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "project".to_string());
        let hash = fnv1a_64_hex(&normalize_path_for_id(&canonical));
        format!("{slug}-{}", &hash[..8])
    }

    /// Computes a deterministic project ID scoped to the exact workspace file when opened
    /// via `.code-workspace` / `.sublime-project` / `.tylos-workspace`, isolating multi-root
    /// workspace history from its individual child folders.
    pub fn project_id_for_workspace(root_path: &Path, workspace_file: Option<&Path>) -> String {
        if let Some(ws_file) = workspace_file {
            let canonical = dunce_canonicalize(ws_file);
            let slug = canonical
                .file_stem()
                .and_then(|n| n.to_str())
                .map(|s| sanitize_id_component(&s.to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "workspace".to_string());
            let hash = fnv1a_64_hex(&normalize_path_for_id(&canonical));
            return format!("{slug}-{}", &hash[..8]);
        }
        Self::project_id_for_root(root_path)
    }

    /// Loads `ProjectRegistry` from `path`. Returns an empty registry if `path` does not exist.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read project registry {}", path.display()))?;
        let parsed: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse project registry {}", path.display()))?;
        Ok(parsed)
    }

    /// Loads `ProjectRegistry` from SQLite WAL (`tylos.db`), falling back to legacy JSON.
    pub fn load() -> Result<Self> {
        if let Ok(db) = crate::sqlite_store::TylosDatabase::open_default()
            && let Ok(reg) = db.load_projects()
        {
            return Ok(reg);
        }
        Self::load_from(&Self::default_path())
    }

    /// Atomically saves `ProjectRegistry` to `path`.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize project registry")?;
        atomic_write_bytes(path, json.as_bytes())
    }

    /// Saves `ProjectRegistry` into SQLite WAL (`tylos.db`), falling back to JSON on error.
    pub fn save(&self) -> Result<()> {
        if let Ok(db) = crate::sqlite_store::TylosDatabase::open_default() {
            return db.save_projects(self);
        }
        self.save_to(&Self::default_path())
    }

    /// Registers or updates a project entry by `root_path` (single-folder convenience wrapper).
    pub fn register_or_touch(
        &mut self,
        root_path: PathBuf,
        name: Option<String>,
        workspace_file: Option<PathBuf>,
    ) -> ProjectEntry {
        self.register_or_touch_workspace(root_path, name, workspace_file, Vec::new())
    }

    /// Registers or updates a single-folder or multi-root workspace project entry.
    /// Multi-root `.code-workspace` entries are keyed by `workspace_file` so their chat history
    /// never collides with opening one of their child folders directly.
    pub fn register_or_touch_workspace(
        &mut self,
        root_path: PathBuf,
        name: Option<String>,
        workspace_file: Option<PathBuf>,
        workspace_roots: Vec<PathBuf>,
    ) -> ProjectEntry {
        let canonical_root = dunce_canonicalize(&root_path);
        let canonical_ws = workspace_file.map(|p| dunce_canonicalize(&p));
        let id = Self::project_id_for_workspace(&canonical_root, canonical_ws.as_deref());
        let now = unix_timestamp_secs();

        let mut normalized_roots: Vec<PathBuf> = Vec::new();
        let mut seen_roots: HashSet<String> = HashSet::new();
        for r in workspace_roots {
            let c = dunce_canonicalize(&r);
            let key = normalize_path_for_id(&c);
            if seen_roots.insert(key) {
                normalized_roots.push(c);
            }
        }
        if normalized_roots.is_empty() && !canonical_root.as_os_str().is_empty() {
            normalized_roots.push(canonical_root.clone());
        }

        let matched_idx = self.projects.iter().position(|p| {
            if p.id == id {
                return true;
            }
            match (&canonical_ws, &p.workspace_file) {
                (Some(ws_new), Some(ws_old)) => {
                    normalize_path_for_id(ws_new) == normalize_path_for_id(ws_old)
                }
                (None, None) => {
                    normalize_path_for_id(&p.root_path) == normalize_path_for_id(&canonical_root)
                }
                _ => false,
            }
        });

        if let Some(idx) = matched_idx {
            let existing = &mut self.projects[idx];
            existing.root_path = canonical_root;
            if let Some(custom_name) = name.filter(|n| !n.trim().is_empty()) {
                existing.name = custom_name;
            }
            if canonical_ws.is_some() {
                existing.workspace_file = canonical_ws;
            }
            if !normalized_roots.is_empty() {
                existing.workspace_roots = normalized_roots;
            }
            existing.last_opened_unix = now;
            let result = existing.clone();
            self.projects
                .sort_by(|a, b| b.last_opened_unix.cmp(&a.last_opened_unix));
            return result;
        }

        let resolved_name = name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                canonical_root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Project")
                    .to_string()
            });

        let entry = ProjectEntry {
            id,
            name: resolved_name,
            root_path: canonical_root,
            workspace_file: canonical_ws,
            workspace_roots: normalized_roots,
            last_opened_unix: now,
        };
        self.projects.push(entry.clone());
        self.projects
            .sort_by(|a, b| b.last_opened_unix.cmp(&a.last_opened_unix));
        entry
    }

    /// Finds a registered project by ID.
    pub fn get(&self, project_id: &str) -> Option<&ProjectEntry> {
        self.projects.iter().find(|p| p.id == project_id)
    }

    /// Finds a registered project by its root directory.
    pub fn get_by_root(&self, root_path: &Path) -> Option<&ProjectEntry> {
        let target = normalize_path_for_id(root_path);
        self.projects
            .iter()
            .find(|p| normalize_path_for_id(&p.root_path) == target)
    }

    /// Removes a project by ID, returning `true` if removed.
    pub fn remove(&mut self, project_id: &str) -> bool {
        let before = self.projects.len();
        self.projects.retain(|p| p.id != project_id);
        self.projects.len() != before
    }
}

/// Tool execution & security policy mode (global or per-project override).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionPolicyMode {
    AlwaysProceed,
    #[default]
    RequestReview,
    Strict,
}

/// Permission & terminal sandbox settings shared by global `TylosSettings` and `.tylos/project.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionPolicyConfig {
    pub mode: PermissionPolicyMode,
    pub command_allowlist: Vec<String>,
    pub command_denylist: Vec<String>,
    pub allow_non_workspace_read: bool,
    pub enable_terminal_sandbox: bool,
}

impl Default for PermissionPolicyConfig {
    fn default() -> Self {
        Self {
            mode: PermissionPolicyMode::RequestReview,
            command_allowlist: Vec::new(),
            command_denylist: vec![
                "rm -rf /".to_string(),
                "format ".to_string(),
                "git push --force".to_string(),
            ],
            allow_non_workspace_read: false,
            enable_terminal_sandbox: false,
        }
    }
}

/// Lifecycle hook event kinds configurable in `.tylos/project.toml` or `.tylos/hooks.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEventKind {
    PreToolUse,
    PostToolUse,
    PostTurn,
    PreMerge,
    WorktreeSetup,
    WorktreeTeardown,
}

/// Scriptable lifecycle hook definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HookDefinition {
    pub event: HookEventKind,
    pub matcher: Option<String>,
    pub command: String,
    pub timeout_secs: u64,
    pub blocking: bool,
}

impl Default for HookDefinition {
    fn default() -> Self {
        Self {
            event: HookEventKind::PostTurn,
            matcher: None,
            command: String::new(),
            timeout_secs: 30,
            blocking: false,
        }
    }
}

/// Worktree initialization settings stored inside `.tylos/project.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeSetupSettings {
    pub copy_env_files: bool,
    pub junction_heavy_dirs: bool,
    pub heavy_dir_names: Vec<String>,
    pub setup_command: Option<String>,
    pub teardown_command: Option<String>,
    pub copy_globs: Vec<String>,
    pub setup_timeout_secs: u64,
}

impl Default for WorktreeSetupSettings {
    fn default() -> Self {
        Self {
            copy_env_files: true,
            junction_heavy_dirs: false,
            heavy_dir_names: vec!["node_modules".to_string(), ".venv".to_string()],
            setup_command: None,
            teardown_command: None,
            copy_globs: Vec::new(),
            setup_timeout_secs: 120,
        }
    }
}

/// Per-project configuration persisted at `<project_root>/.tylos/project.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProjectConfig {
    pub default_base_branch: Option<String>,
    pub worktree_setup: WorktreeSetupSettings,
    pub preferred_agent_profile: Option<String>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub permission_policy: Option<PermissionPolicyConfig>,
    pub verification_commands: Vec<String>,
    pub hooks: Vec<HookDefinition>,
    pub default_merge_strategy: Option<String>,
}

impl ProjectConfig {
    /// Returns `<project_root>/.tylos/project.toml`.
    pub fn config_path(project_root: &Path) -> PathBuf {
        project_root.join(".tylos").join("project.toml")
    }

    /// Loads `ProjectConfig` from `path`. Returns defaults if the file is absent.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read project config {}", path.display()))?;
        let parsed: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse project config {}", path.display()))?;
        Ok(parsed)
    }

    /// Loads `<project_root>/.tylos/project.toml` (or defaults if missing).
    pub fn load_for_project(project_root: &Path) -> Result<Self> {
        Self::load_from(&Self::config_path(project_root))
    }

    /// Atomically saves `ProjectConfig` as pretty TOML to `path`.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let serialized = toml::to_string_pretty(self)
            .context("failed to serialize project config")?;
        atomic_write_bytes(path, serialized.as_bytes())
    }

    /// Atomically saves `<project_root>/.tylos/project.toml`.
    pub fn save_for_project(&self, project_root: &Path) -> Result<()> {
        self.save_to(&Self::config_path(project_root))
    }
}

/// Workspace isolation mode for an agent task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskWorkspaceKind {
    Worktree {
        worktree_path: PathBuf,
        branch: String,
        base_branch: String,
    },
    #[default]
    CurrentTree,
}

impl TaskWorkspaceKind {
    /// Returns the working directory path if isolated in a worktree.
    pub fn worktree_path(&self) -> Option<&Path> {
        match self {
            Self::Worktree { worktree_path, .. } => Some(worktree_path.as_path()),
            Self::CurrentTree => None,
        }
    }
}

/// Lifecycle status persisted for an `AgentTaskRecord`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PersistedTaskStatus {
    Running,
    WaitingForInput,
    ReadyForReview,
    #[default]
    Idle,
    Completed,
    Merged,
    Failed,
    Exited,
    Archived,
}

impl PersistedTaskStatus {
    /// Returns `true` if the task represents an active/live session.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Running | Self::WaitingForInput)
    }
}

/// Display/execution mode of an agent thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AgentThreadMode {
    #[default]
    Chat,
    Pty,
}

/// Author role of a persisted chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PersistedMessageRole {
    User,
    #[default]
    Assistant,
    System,
    Tool,
}

/// Tool call record persisted inside an assistant chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PersistedToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
    pub status: String,
    pub output: Option<String>,
}

/// Persisted media attachment (such as a pasted screenshot or picked image) on a chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PersistedAttachment {
    pub path: PathBuf,
    pub mime_type: String,
    pub label: String,
}

/// Single persisted message inside an `AgentThreadRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PersistedMessage {
    pub id: String,
    pub role: PersistedMessageRole,
    pub content: String,
    pub thinking: Option<String>,
    pub tool_calls: Vec<PersistedToolCall>,
    pub attachments: Vec<PersistedAttachment>,
    pub timestamp_unix: u64,
}

/// Tier 3a: Conversation or PTY thread within an `AgentTaskRecord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AgentThreadRecord {
    pub id: String,
    pub title: String,
    pub mode: AgentThreadMode,
    pub session_log_id: Option<String>,
    /// External protocol session ID (e.g. ACP `sessionId`) used to resume conversation context across restarts.
    pub external_session_id: Option<String>,
    pub messages: Vec<PersistedMessage>,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

/// Which side of a diff hunk an inline review annotation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AnnotationSide {
    Old,
    #[default]
    New,
}

/// Structured artifact deliverable created by an agent (Antigravity-style plan/report).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskArtifactKind {
    #[default]
    Plan,
    Report,
    DiffSummary,
    TestLog,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TaskArtifact {
    pub id: String,
    pub kind: TaskArtifactKind,
    pub title: String,
    pub content_markdown: String,
    pub file_path: Option<String>,
    pub approved: Option<bool>,
    pub created_at_unix: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    #[default]
    Pending,
    InProgress,
    Done,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PlanStep {
    pub id: String,
    pub title: String,
    pub status: PlanStepStatus,
}

/// Shadow-git checkpoint captured before mutating agent turns for 1-click Rewind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GitCheckpoint {
    pub id: String,
    pub turn_index: usize,
    pub tree_sha: String,
    pub ref_name: String,
    pub label: String,
    pub created_at_unix: u64,
}

/// Cumulative token & cost telemetry persisted per task (cost stored in micro-USD for `Eq`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TokenUsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_cost_micros_usd: u64,
}

impl TokenUsageSummary {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    pub fn estimated_cost_usd(&self) -> f64 {
        self.estimated_cost_micros_usd as f64 / 1_000_000.0
    }
}

/// Latest verification gate (`test`/`lint`/`build`) result for a task or fan-out branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VerificationSummary {
    pub passed: bool,
    pub command: String,
    pub summary: String,
    pub ran_at_unix: u64,
}

/// Background scheduled automation persisted in SQLite and evaluated by `tylosd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ScheduledTaskRecord {
    pub id: String,
    pub name: String,
    pub project_root: PathBuf,
    pub prompt: String,
    pub agent_profile_id: Option<String>,
    pub cron_expr: Option<String>,
    pub interval_secs: Option<u64>,
    pub use_worktree: bool,
    pub enabled: bool,
    pub last_run_unix: Option<u64>,
    pub next_run_unix: u64,
    pub last_task_id: Option<String>,
}

fn civil_from_unix_secs(unix: u64) -> (u32, u32, u32, u32, u32) {
    let total_mins = unix / 60;
    let minute = (total_mins % 60) as u32;
    let total_hours = total_mins / 60;
    let hour = (total_hours % 24) as u32;
    let days = (total_hours / 24) as i64;
    let dow = ((days + 4).rem_euclid(7)) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (minute, hour, day, month, dow)
}

fn cron_field_matches(field: &str, value: u32, min: u32, max: u32, is_dow: bool) -> bool {
    let trimmed = field.trim();
    if trimmed == "*" {
        return true;
    }
    let norm = |v: u32| -> u32 { if is_dow && v == 7 { 0 } else { v } };
    let target = norm(value);
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let (range_part, step) = if let Some((lhs, rhs)) = p.split_once('/') {
            let Ok(s) = rhs.parse::<u32>() else { continue };
            if s == 0 {
                continue;
            }
            (lhs, s)
        } else {
            (p, 1)
        };
        if range_part == "*" {
            if (target.saturating_sub(min)) % step == 0 && target >= min && target <= max {
                return true;
            }
            continue;
        }
        if let Some((a_str, b_str)) = range_part.split_once('-') {
            let (Ok(a), Ok(b)) = (a_str.parse::<u32>(), b_str.parse::<u32>()) else {
                continue;
            };
            let lo = norm(a).min(max);
            let hi = norm(b).min(max);
            if lo <= hi && target >= lo && target <= hi && (target - lo) % step == 0 {
                return true;
            }
            continue;
        }
        if let Ok(single) = range_part.parse::<u32>() {
            let s_norm = norm(single);
            if step == 1 {
                if target == s_norm {
                    return true;
                }
            } else if target >= s_norm && target <= max && (target - s_norm) % step == 0 {
                return true;
            }
        }
    }
    false
}

/// Computes the next UTC Unix timestamp matching a standard 5-field cron expression
/// (`min hour dom month dow`) strictly after `from_unix`.
pub fn next_cron_match_unix(cron: &str, from_unix: u64) -> Option<u64> {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let mut candidate = ((from_unix / 60) + 1) * 60;
    const MAX_MINUTES: u64 = 366 * 24 * 60;
    for _ in 0..MAX_MINUTES {
        let (min, hour, dom, month, dow) = civil_from_unix_secs(candidate);
        let dom_wild = parts[2].trim() == "*";
        let dow_wild = parts[4].trim() == "*";
        let day_match = match (dom_wild, dow_wild) {
            (true, true) => true,
            (false, true) => cron_field_matches(parts[2], dom, 1, 31, false),
            (true, false) => cron_field_matches(parts[4], dow, 0, 6, true),
            (false, false) => {
                cron_field_matches(parts[2], dom, 1, 31, false)
                    || cron_field_matches(parts[4], dow, 0, 6, true)
            }
        };
        if cron_field_matches(parts[3], month, 1, 12, false)
            && day_match
            && cron_field_matches(parts[1], hour, 0, 23, false)
            && cron_field_matches(parts[0], min, 0, 59, false)
        {
            return Some(candidate);
        }
        candidate += 60;
    }
    None
}

/// Computes the next scheduled execution Unix timestamp strictly after `from_unix`.
pub fn compute_next_schedule_run_unix(schedule: &ScheduledTaskRecord, from_unix: u64) -> u64 {
    if let Some(interval) = schedule.interval_secs.filter(|&s| s >= 10) {
        return from_unix.saturating_add(interval);
    }
    if let Some(ref cron) = schedule.cron_expr
        && let Some(next_ts) = next_cron_match_unix(cron, from_unix)
    {
        return next_ts;
    }
    from_unix.saturating_add(3600)
}

/// Tier 3b: Inline diff review annotation (`file:line + note`) attached to a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReviewAnnotation {
    pub id: String,
    pub file_path: String,
    pub line: u32,
    pub end_line: Option<u32>,
    pub side: AnnotationSide,
    pub note: String,
    pub author: String,
    pub resolved: bool,
    pub created_at_unix: u64,
}

/// Tier 2: An agent task / workspace belonging to a `ProjectEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AgentTaskRecord {
    pub id: String,
    pub project_id: String,
    pub repo_root: PathBuf,
    pub title: String,
    pub prompt: String,
    pub agent_profile_id: String,
    pub workspace_kind: TaskWorkspaceKind,
    pub status: PersistedTaskStatus,
    pub status_note: Option<String>,
    /// Stable external history identifier (e.g. `antigravity:<id>`, `cursor:<id>`) used to
    /// prevent duplicate task creation when re-importing external project chats.
    pub external_import_id: Option<String>,
    pub fan_out_group_id: Option<String>,
    pub parent_task_id: Option<String>,
    pub tags: Vec<String>,
    pub pr_url: Option<String>,
    pub threads: Vec<AgentThreadRecord>,
    pub review_annotations: Vec<ReviewAnnotation>,
    pub artifacts: Vec<TaskArtifact>,
    pub plan_steps: Vec<PlanStep>,
    pub checkpoints: Vec<GitCheckpoint>,
    pub token_usage: TokenUsageSummary,
    pub verification: Option<VerificationSummary>,
    pub multi_repo_worktrees: Vec<(PathBuf, PathBuf, String)>,
    pub diff_additions: usize,
    pub diff_deletions: usize,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
}

impl AgentTaskRecord {
    /// Returns the effective working directory for this task (worktree path or `repo_root`).
    pub fn working_dir(&self) -> &Path {
        self.workspace_kind
            .worktree_path()
            .unwrap_or(self.repo_root.as_path())
    }
}

/// Per-project task history persisted at `%APPDATA%\Tylos\tasks\<project-id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AgentTaskStore {
    pub project_id: String,
    pub tasks: Vec<AgentTaskRecord>,
}

impl AgentTaskStore {
    /// Returns `%APPDATA%\Tylos\tasks`.
    pub fn tasks_dir() -> PathBuf {
        tylos_config_dir().join("tasks")
    }

    /// Returns `%APPDATA%\Tylos\tasks\<project-id>.json`.
    pub fn default_path(project_id: &str) -> PathBuf {
        Self::tasks_dir().join(format!("{}.json", sanitize_id_component(project_id)))
    }

    /// Loads an `AgentTaskStore` from `path`. Returns an empty store if `path` does not exist.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read agent task store {}", path.display()))?;
        let parsed: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse agent task store {}", path.display()))?;
        Ok(parsed)
    }

    /// Loads the `AgentTaskStore` for `project_id` from SQLite WAL (`tylos.db`),
    /// falling back transparently to legacy `%APPDATA%\Tylos\tasks\<project-id>.json`.
    pub fn load_for_project(project_id: &str) -> Result<Self> {
        if let Ok(db) = crate::sqlite_store::TylosDatabase::open_default()
            && let Ok(store) = db.load_project_store(project_id)
        {
            return Ok(store);
        }
        let mut store = Self::load_from(&Self::default_path(project_id))?;
        if store.project_id.is_empty() {
            store.project_id = project_id.to_string();
        }
        Ok(store)
    }

    /// Atomically saves `AgentTaskStore` to `path`.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize agent task store")?;
        atomic_write_bytes(path, json.as_bytes())
    }

    /// Saves `AgentTaskStore` into SQLite WAL (`tylos.db`), falling back to JSON only if DB fails.
    pub fn save(&self) -> Result<()> {
        if let Ok(db) = crate::sqlite_store::TylosDatabase::open_default() {
            return db.save_project_store(self);
        }
        self.save_to(&Self::default_path(&self.project_id))
    }

    /// Permanently deletes a single task row from SQLite WAL (`tylos.db`) so it never resurrects on restart.
    pub fn delete_task_persisted(task_id: &str) -> Result<()> {
        if let Ok(db) = crate::sqlite_store::TylosDatabase::open_default() {
            db.delete_task(task_id)?;
        }
        Ok(())
    }

    /// Reconciles orphaned `Running` or `WaitingForInput` tasks after an unclean shutdown.
    /// Any active task not present in `live_task_ids` transitions cleanly to `Failed`
    /// (from `Running`) or `Exited` (from `WaitingForInput`) with an interruption note.
    /// Returns `true` if any task was modified.
    pub fn reconcile_stale_tasks(&mut self, live_task_ids: &HashSet<String>) -> bool {
        let now = unix_timestamp_secs();
        let mut changed = false;
        for task in &mut self.tasks {
            if live_task_ids.contains(&task.id) {
                continue;
            }
            match task.status {
                PersistedTaskStatus::Running => {
                    task.status = PersistedTaskStatus::Failed;
                    task.status_note = Some(
                        "Interrupted by unclean shutdown while running".to_string(),
                    );
                    task.updated_at_unix = now;
                    changed = true;
                }
                PersistedTaskStatus::WaitingForInput => {
                    task.status = PersistedTaskStatus::Exited;
                    task.status_note = Some(
                        "Interrupted by unclean shutdown while waiting for input".to_string(),
                    );
                    task.updated_at_unix = now;
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    /// Inserts or updates a task record by `id`.
    pub fn upsert_task(&mut self, record: AgentTaskRecord) {
        if let Some(existing) = self.tasks.iter_mut().find(|t| t.id == record.id) {
            *existing = record;
        } else {
            self.tasks.push(record);
        }
    }

    /// Finds a task by `task_id`.
    pub fn find_task(&self, task_id: &str) -> Option<&AgentTaskRecord> {
        self.tasks.iter().find(|t| t.id == task_id)
    }

    /// Finds a mutable task by `task_id`.
    pub fn find_task_mut(&mut self, task_id: &str) -> Option<&mut AgentTaskRecord> {
        self.tasks.iter_mut().find(|t| t.id == task_id)
    }

    /// Removes a task by `task_id`, returning `true` if removed.
    pub fn remove_task(&mut self, task_id: &str) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|t| t.id != task_id);
        self.tasks.len() != before
    }

    /// Returns all tasks belonging to a fan-out comparison group.
    pub fn tasks_in_fan_out(&self, fan_out_group_id: &str) -> Vec<&AgentTaskRecord> {
        self.tasks
            .iter()
            .filter(|t| t.fan_out_group_id.as_deref() == Some(fan_out_group_id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::McpTransportKind;
    use std::collections::HashMap;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_agent_store_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn project_registry_round_trip_and_atomic_save() {
        let base = temp_dir("registry");
        let repo_a = base.join("repo-alpha");
        let repo_b = base.join("repo-beta");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();

        let reg_path = base.join("projects.json");
        let mut reg = ProjectRegistry::load_from(&reg_path).unwrap();
        assert!(reg.projects.is_empty());

        let entry_a = reg.register_or_touch(repo_a.clone(), Some("Alpha".to_string()), None);
        let entry_b = reg.register_or_touch(repo_b.clone(), None, Some(base.join("beta.tylos-workspace")));
        assert_eq!(reg.projects.len(), 2);
        assert_eq!(entry_a.name, "Alpha");
        assert_eq!(entry_b.name, "repo-beta");
        assert!(reg.get(&entry_a.id).is_some());
        assert!(reg.get_by_root(&repo_b).is_some());

        // Atomic save leaves no leftover temp files
        reg.save_to(&reg_path).unwrap();
        reg.save_to(&reg_path).unwrap();
        let leftover_tmps: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_tmps.is_empty());

        let reloaded = ProjectRegistry::load_from(&reg_path).unwrap();
        assert_eq!(reloaded, reg);

        assert!(reg.remove(&entry_a.id));
        assert_eq!(reg.projects.len(), 1);
        assert!(!reg.remove("nonexistent"));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn project_config_toml_round_trip_and_defaults() {
        let base = temp_dir("project_cfg");
        let defaults = ProjectConfig::load_for_project(&base).unwrap();
        assert_eq!(defaults.default_base_branch, None);
        assert!(defaults.worktree_setup.copy_env_files);
        assert!(!defaults.worktree_setup.junction_heavy_dirs);
        assert_eq!(
            defaults.worktree_setup.heavy_dir_names,
            vec!["node_modules", ".venv"]
        );

        let cfg = ProjectConfig {
            default_base_branch: Some("main".to_string()),
            worktree_setup: WorktreeSetupSettings {
                copy_env_files: true,
                junction_heavy_dirs: true,
                heavy_dir_names: vec!["node_modules".to_string(), ".venv".to_string()],
                setup_command: Some("cargo check".to_string()),
                ..Default::default()
            },
            preferred_agent_profile: Some("codex-pty".to_string()),
            mcp_servers: vec![McpServerConfig {
                name: "docs".to_string(),
                transport: McpTransportKind::Http,
                command: None,
                args: vec![],
                env: HashMap::new(),
                url: Some("http://127.0.0.1:8080/mcp".to_string()),
                headers: HashMap::new(),
                enabled: true,
            }],
            ..Default::default()
        };

        cfg.save_for_project(&base).unwrap();
        assert!(ProjectConfig::config_path(&base).exists());
        let reloaded = ProjectConfig::load_for_project(&base).unwrap();
        assert_eq!(reloaded, cfg);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn agent_task_store_three_tier_round_trip_and_reconciliation() {
        let base = temp_dir("task_store");
        let repo = base.join("my-repo");
        let wt_dir = base.join("wt-1");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();

        let store_path = base.join("tasks").join("my-repo-12345678.json");
        let mut store = AgentTaskStore::load_from(&store_path).unwrap();
        store.project_id = "my-repo-12345678".to_string();

        let task_running = AgentTaskRecord {
            id: "task-1".to_string(),
            project_id: store.project_id.clone(),
            repo_root: repo.clone(),
            title: "Implement auth".to_string(),
            prompt: "Add JWT middleware".to_string(),
            agent_profile_id: "claude-acp".to_string(),
            workspace_kind: TaskWorkspaceKind::Worktree {
                worktree_path: wt_dir.clone(),
                branch: "agent/task-1".to_string(),
                base_branch: "main".to_string(),
            },
            status: PersistedTaskStatus::Running,
            status_note: None,
            fan_out_group_id: Some("fan-1".to_string()),
            threads: vec![AgentThreadRecord {
                id: "thread-1".to_string(),
                title: "Main thread".to_string(),
                mode: AgentThreadMode::Chat,
                session_log_id: Some("sess-1".to_string()),
                external_session_id: None,
                messages: vec![
                    PersistedMessage {
                        id: "m1".to_string(),
                        role: PersistedMessageRole::User,
                        content: "Add JWT middleware".to_string(),
                        thinking: None,
                        tool_calls: vec![],
                        attachments: vec![],
                        timestamp_unix: 100,
                    },
                    PersistedMessage {
                        id: "m2".to_string(),
                        role: PersistedMessageRole::Assistant,
                        content: "Working on it".to_string(),
                        thinking: Some("Inspecting router".to_string()),
                        tool_calls: vec![PersistedToolCall {
                            id: "tc-1".to_string(),
                            name: "read_file".to_string(),
                            arguments_json: r#"{"path":"src/lib.rs"}"#.to_string(),
                            status: "completed".to_string(),
                            output: Some("ok".to_string()),
                        }],
                        attachments: vec![],
                        timestamp_unix: 101,
                    },
                ],
                created_at_unix: 100,
                updated_at_unix: 101,
            }],
            review_annotations: vec![ReviewAnnotation {
                id: "ann-1".to_string(),
                file_path: "src/auth.rs".to_string(),
                line: 42,
                side: AnnotationSide::New,
                note: "Validate token expiry".to_string(),
                resolved: false,
                created_at_unix: 102,
                ..Default::default()
            }],
            diff_additions: 35,
            diff_deletions: 4,
            created_at_unix: 100,
            updated_at_unix: 102,
            ..Default::default()
        };

        let task_waiting = AgentTaskRecord {
            id: "task-2".to_string(),
            project_id: store.project_id.clone(),
            repo_root: repo.clone(),
            title: "Fix lint".to_string(),
            prompt: "Run clippy".to_string(),
            agent_profile_id: "codex-pty".to_string(),
            workspace_kind: TaskWorkspaceKind::CurrentTree,
            status: PersistedTaskStatus::WaitingForInput,
            status_note: None,
            fan_out_group_id: Some("fan-1".to_string()),
            threads: vec![],
            review_annotations: vec![],
            diff_additions: 0,
            diff_deletions: 0,
            created_at_unix: 105,
            updated_at_unix: 106,
            ..Default::default()
        };

        let task_live = AgentTaskRecord {
            id: "task-3".to_string(),
            project_id: store.project_id.clone(),
            repo_root: repo.clone(),
            title: "Live daemon task".to_string(),
            prompt: "Keep running".to_string(),
            agent_profile_id: "tylos-native".to_string(),
            workspace_kind: TaskWorkspaceKind::CurrentTree,
            status: PersistedTaskStatus::Running,
            status_note: None,
            fan_out_group_id: None,
            threads: vec![],
            review_annotations: vec![],
            diff_additions: 0,
            diff_deletions: 0,
            created_at_unix: 110,
            updated_at_unix: 110,
            ..Default::default()
        };

        let task_ready = AgentTaskRecord {
            id: "task-4".to_string(),
            project_id: store.project_id.clone(),
            repo_root: repo,
            title: "Completed review".to_string(),
            prompt: "Refactor".to_string(),
            agent_profile_id: "tylos-native".to_string(),
            workspace_kind: TaskWorkspaceKind::CurrentTree,
            status: PersistedTaskStatus::ReadyForReview,
            status_note: None,
            fan_out_group_id: None,
            threads: vec![],
            review_annotations: vec![],
            diff_additions: 10,
            diff_deletions: 2,
            created_at_unix: 90,
            updated_at_unix: 95,
            ..Default::default()
        };

        store.upsert_task(task_running);
        store.upsert_task(task_waiting);
        store.upsert_task(task_live);
        store.upsert_task(task_ready);
        store.save_to(&store_path).unwrap();

        let mut reloaded = AgentTaskStore::load_from(&store_path).unwrap();
        assert_eq!(reloaded, store);
        assert_eq!(reloaded.tasks_in_fan_out("fan-1").len(), 2);
        assert_eq!(reloaded.find_task("task-1").unwrap().working_dir(), wt_dir.as_path());

        let mut live_ids = HashSet::new();
        live_ids.insert("task-3".to_string());
        assert!(reloaded.reconcile_stale_tasks(&live_ids));
        assert!(!reloaded.reconcile_stale_tasks(&live_ids));

        let t1 = reloaded.find_task("task-1").unwrap();
        assert_eq!(t1.status, PersistedTaskStatus::Failed);
        assert!(t1.status_note.as_deref().unwrap_or("").contains("unclean shutdown"));

        let t2 = reloaded.find_task("task-2").unwrap();
        assert_eq!(t2.status, PersistedTaskStatus::Exited);
        assert!(t2.status_note.as_deref().unwrap_or("").contains("unclean shutdown"));

        let t3 = reloaded.find_task("task-3").unwrap();
        assert_eq!(t3.status, PersistedTaskStatus::Running);

        let t4 = reloaded.find_task("task-4").unwrap();
        assert_eq!(t4.status, PersistedTaskStatus::ReadyForReview);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn multi_root_workspace_has_isolated_project_id_and_common_ancestor() {
        let base = std::env::temp_dir().join(format!(
            "tylos_multi_root_ws_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root_a = base.join("vaa-portal-fe");
        let root_b = base.join("vaa-portal-be");
        let ws_file = base.join("portal-workspace.code-workspace");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        fs::write(&ws_file, "{}").unwrap();

        let mut reg = ProjectRegistry::default();
        let single_entry = reg.register_or_touch(root_a.clone(), Some("vaa-portal-fe".into()), None);
        let ws_entry = reg.register_or_touch_workspace(
            root_a.clone(),
            Some("portal-workspace".into()),
            Some(ws_file.clone()),
            vec![root_a.clone(), root_b.clone()],
        );

        assert_ne!(
            single_entry.id, ws_entry.id,
            ".code-workspace must never collide with opening its first child folder"
        );
        assert_eq!(reg.projects.len(), 2);
        assert_eq!(ws_entry.effective_roots().len(), 2);
        assert_eq!(
            ws_entry.local_working_dir(),
            dunce_canonicalize(&base)
        );
        assert_eq!(
            common_workspace_ancestor(&[root_a.clone(), root_b.clone()]),
            Some(dunce_canonicalize(&base))
        );

        let _ = fs::remove_dir_all(base);
    }
}
