//! Mission Control (`AgentHubView`) coordinating the 3-tier `Project -> AgentTask/Worktree -> Thread/Review`
//! hierarchy, Unified Inbox, Rich Agent Chat, Diff Review / Fan-out Compare, Right AI Drawer,
//! and `tylosd` IPC + in-process `tylos-agent` fallback runtime.

use crate::agent_chat::{
    AgentChatView, ChatChangedFileItem, ChatProfileChoice, ChatRecentTaskItem,
    PendingPermissionPrompt,
};
use crate::agent_inbox::{AgentInboxView, InboxBucket, InboxItem};
use crate::agent_review::{AgentReviewView, ReviewSubTab};
use crate::theme::*;
use futures_channel::mpsc;
use futures_util::StreamExt as _;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::runtime::Runtime;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};
use tylos_agent::{
    AgentEvent, AgentEventBus, AgentRegistry, AgentSessionContext, AgentSessionHandle, AgentStatus,
    AgentTier, ExternalChatTranscript, ExternalHistorySource, FanOutLaunchOptions, FanOutRun,
    HandoffContextMode, ListeningPortInfo, PermissionDecision,
    build_artifacts_and_plan_handoff_message, build_attached_context,
    build_cross_agent_handoff_messages, build_project_context_entry, compare_fan_out_diffs,
    detect_rate_limit_error, launch_fan_out, match_ports_for_workspace, pick_fan_out_winner,
    pick_next_failover_account, reload_external_transcript_by_import_id,
    split_referenced_conversations_prefix, start_agent_session,
};
use tylos_ai::{
    AiCommitRequest, AiStreamEvent, ChatMessage, CommitLanguage, CommitStyle, DiagnosticsCache,
    HardwareProfile, ManagedSidecar, generate_commit_streaming, stream_llm_chat,
};
use tylos_git::{
    ChangedFile, MergeStrategy, WorktreeDiffSummary, WorktreeSetupOptions, collect_diff_for_ai,
    create_worktree, default_worktree_path, diff_worktree_vs_base, local_worktree_path,
    merge_worktree_branch, prune_worktrees, remove_worktree, worktree_status_summary,
};
use tylos_ipc::{
    DaemonEvent, DaemonRequest, DaemonResponse, IpcClient, MergeTaskParams, StartTaskParams,
    TaskSummary,
};
use tylos_lsp::LspManager;
use tylos_search::FileEntry;
use tylos_terminal::{TerminalSession, read_persisted_log};
use tylos_workspace::agent_store::unix_timestamp_secs;
use tylos_workspace::{
    AgentAccountProvider, AgentTaskRecord, AgentTaskStore, AgentThreadMode, AgentThreadRecord,
    ImportedProjectContextEntry, PersistedMessage, PersistedMessageRole, PersistedTaskStatus,
    PersistedToolCall, ProjectConfig, ProjectEntry, ProjectRegistry, ReviewAnnotation,
    TaskArtifact, TaskArtifactKind, TaskWorkspaceKind, TylosSettings, WorktreeRootMode,
    clear_project_imported_context, dunce_canonicalize, load_project_imported_context_entries,
    remove_project_imported_context_entry, send_os_notification, set_keep_awake,
    upsert_project_imported_context_entries,
};

static UI_TASK_SEQ: AtomicU64 = AtomicU64::new(1);

/// Active center tab inside Mission Control (`AgentHubView`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentHubCenterTab {
    Inbox,
    Chat,
    Review,
}

/// Top-level Mission Control layout switcher (`Focus` 3-pane, `LiveGrid`, `Kanban`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissionControlLayoutMode {
    #[default]
    Focus,
    LiveGrid,
    Kanban,
}

/// Active tab inside the right-hand Antigravity-style Auxiliary Pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuxPaneTab {
    #[default]
    Files,
    PlanArtifacts,
    Checkpoints,
    Worktree,
}

/// Pure Dual Workspace mode state helper (tested independently of GPUI windowing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DualWorkspaceModeState {
    pub agent_hub_active: bool,
    pub ai_drawer_visible: bool,
}

impl DualWorkspaceModeState {
    pub fn new(agent_hub_active: bool) -> Self {
        Self {
            agent_hub_active,
            ai_drawer_visible: false,
        }
    }

    pub fn toggle_agent_hub(&mut self) -> bool {
        self.agent_hub_active = !self.agent_hub_active;
        self.agent_hub_active
    }

    pub fn toggle_ai_drawer(&mut self) -> bool {
        if self.agent_hub_active {
            self.agent_hub_active = false;
            self.ai_drawer_visible = true;
        } else {
            self.ai_drawer_visible = !self.ai_drawer_visible;
        }
        self.ai_drawer_visible
    }
}

enum RuntimeHubEvent {
    Agent(AgentEvent),
    DaemonConnected(bool, String),
    DaemonTaskStarted(TaskSummary),
    DaemonTaskUpdated(TaskSummary),
    DaemonTaskHydrated {
        task: Box<AgentTaskRecord>,
        live_status: Option<AgentStatus>,
        pending_permissions: Vec<tylos_ipc::PendingPermissionInfo>,
    },
    InProcessTaskReady(AgentTaskRecord),
    StartTaskFailed(String),
    SessionAttached {
        task_id: String,
        pty_session: Option<Arc<TerminalSession>>,
        external_session_id: Option<String>,
    },
    TaskDiffLoaded {
        task_id: String,
        diff: WorktreeDiffSummary,
    },
    CommitMessageGenerated {
        task_id: String,
        message: String,
    },
    WorktreeMerged {
        task_id: String,
        sha: String,
        target_branch: String,
        archived: bool,
    },
    WorktreeArchived {
        task_id: String,
    },
    FanOutLaunched {
        group_id: String,
        branches: Vec<tylos_agent::FanOutBranchInfo>,
    },
    FanOutDiffsCompared(Vec<tylos_agent::FanOutDiffEntry>),
    FanOutWinnerMerged {
        winner_branch: String,
        sha: String,
    },
    VerificationFinished {
        task_id: String,
        summary: tylos_workspace::VerificationSummary,
    },
    PrCreated {
        task_id: String,
        url: String,
    },
    CheckpointRestored {
        task_id: String,
    },
    PrChecksResult {
        task_id: String,
        output: String,
    },
    CompactFallbackPrompt {
        task_id: String,
    },
    ProfilesRefreshed(Vec<ChatProfileChoice>),
    ExternalTranscriptResynced {
        project_id: String,
        task_id: String,
        transcript: Box<ExternalChatTranscript>,
        silent: bool,
    },
    SideChatReplied(String),
    Notice(String, bool),
}

pub type OpenWorktreeCallback = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type SwitchToIdeCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type NoticeCallback = Rc<dyn Fn(String, bool, &mut App)>;
pub type BadgeCallback = Rc<dyn Fn(usize, usize, &mut App)>;
pub type OpenAccountsCallback =
    Rc<dyn Fn(Option<tylos_workspace::AgentAccountProvider>, &mut Window, &mut App)>;
pub type SwitchAccountCallback =
    Rc<dyn Fn(tylos_workspace::AgentAccountProvider, Option<String>, &mut App)>;
pub type RefreshQuotasCallback = Rc<dyn Fn(&mut App)>;
pub type SelectModelCallback = Rc<dyn Fn(String, Option<String>, &mut App)>;
pub type DefaultProfileChangedCallback = Rc<dyn Fn(String, &mut App)>;
pub type OpenFileInEditorCallback = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type OpenFileAtInEditorCallback = Rc<dyn Fn(PathBuf, Option<usize>, &mut Window, &mut App)>;
pub type OpenSourceControlCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type OpenExternalHistoryCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type InsertCodeInEditorCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type RunSnippetInTerminalCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type RevertChangedFileCallback = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type ResolveIdeContextCallback = Rc<dyn Fn(&str, &App) -> Option<String>>;

/// Mission Control coordinator entity isolating agent streaming from Editor tabs.
pub struct AgentHubView {
    pub tokio_rt: Arc<Runtime>,
    pub settings: TylosSettings,
    pub hardware: HardwareProfile,
    pub sidecar: ManagedSidecar,
    pub lsp_manager: Arc<LspManager>,
    pub diagnostics_cache: DiagnosticsCache,

    pub registry: ProjectRegistry,
    pub stores: HashMap<String, AgentTaskStore>,
    pub selected_project_id: Option<String>,
    pub selected_task_id: Option<String>,
    pub center_tab: AgentHubCenterTab,
    pub layout_mode: MissionControlLayoutMode,
    pub aux_tab: AuxPaneTab,

    pub agent_registry: AgentRegistry,
    pub event_bus: AgentEventBus,
    pub in_process_sessions: Arc<TokioRwLock<HashMap<String, Arc<dyn AgentSessionHandle>>>>,
    pub live_statuses: HashMap<String, AgentStatus>,
    pub pending_permissions_by_task: HashMap<String, Vec<PendingPermissionPrompt>>,
    pub active_editor_roots: Vec<PathBuf>,
    pub fan_out_run: Arc<TokioMutex<Option<FanOutRun>>>,

    pub ipc_client: IpcClient,
    pub daemon_connected: bool,
    pub daemon_status_label: String,
    pub cached_diffs: HashMap<String, WorktreeDiffSummary>,

    pub chat_view: Entity<AgentChatView>,
    pub inbox_view: Entity<AgentInboxView>,
    pub review_view: Entity<AgentReviewView>,

    event_tx: mpsc::UnboundedSender<RuntimeHubEvent>,
    store_save_tx: tokio::sync::mpsc::UnboundedSender<AgentTaskStore>,
    pending_archive_confirm: Option<(String, String, PathBuf)>,
    on_open_worktree: Option<OpenWorktreeCallback>,
    on_switch_to_ide: Option<SwitchToIdeCallback>,
    on_notice: Option<NoticeCallback>,
    on_badge_changed: Option<BadgeCallback>,
    on_open_accounts: Option<OpenAccountsCallback>,
    on_switch_account: Option<SwitchAccountCallback>,
    on_refresh_quotas: Option<RefreshQuotasCallback>,
    on_select_model: Option<SelectModelCallback>,
    on_default_profile_changed: Option<DefaultProfileChangedCallback>,
    on_open_file_in_editor: Option<OpenFileInEditorCallback>,
    on_open_file_at_in_editor: Option<OpenFileAtInEditorCallback>,
    on_open_source_control: Option<OpenSourceControlCallback>,
    on_open_external_history: Option<OpenExternalHistoryCallback>,
    on_open_jobs: Option<OpenExternalHistoryCallback>,
    on_insert_code_in_editor: Option<InsertCodeInEditorCallback>,
    on_run_snippet_in_terminal: Option<RunSnippetInTerminalCallback>,
    on_revert_changed_file: Option<RevertChangedFileCallback>,
    on_resolve_context: Option<ResolveIdeContextCallback>,
    pub account_quotas: Vec<tylos_agent::AccountQuotaSnapshot>,
    cached_project_context_entries: Vec<ImportedProjectContextEntry>,
    cached_project_context_pid: Option<String>,
    auto_resynced_external_tasks: HashSet<String>,
    listening_ports: Vec<ListeningPortInfo>,
    last_badge: (usize, usize),
}

impl AgentHubView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tokio_rt: Arc<Runtime>,
        settings: TylosSettings,
        hardware: HardwareProfile,
        sidecar: ManagedSidecar,
        lsp_manager: Arc<LspManager>,
        diagnostics_cache: DiagnosticsCache,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let agent_registry = AgentRegistry::from_settings(&settings);
        let profiles_with_avail = Self::build_profile_choices(&agent_registry);
        let default_profile = resolve_preferred_default_profile(
            &settings.default_agent_profile,
            &profiles_with_avail,
            &agent_registry,
        );

        let mut registry = ProjectRegistry::load().unwrap_or_default();
        let mut stores = HashMap::new();
        let empty_live = HashSet::new();
        for proj in &registry.projects {
            let mut store = AgentTaskStore::load_for_project(&proj.id).unwrap_or_else(|_| {
                AgentTaskStore {
                    project_id: proj.id.clone(),
                    tasks: Vec::new(),
                }
            });
            let mut dirty = false;
            if !settings.daemon_auto_start && store.reconcile_stale_tasks(&empty_live) {
                dirty = true;
            }
            // Upgrade legacy imported Chat conversations stamped with a `*-pty` profile
            // (e.g. `agy-pty`) to their ready ACP sibling (`agy-acp`) so resuming them never
            // opens an interactive CLI terminal unexpectedly.
            for task in &mut store.tasks {
                if task.external_import_id.is_some()
                    && task
                        .threads
                        .last()
                        .is_some_and(|th| th.mode == AgentThreadMode::Chat)
                    && let Some(upgraded) =
                        upgrade_pty_sibling_to_ready_acp(&task.agent_profile_id, &profiles_with_avail)
                {
                    task.agent_profile_id = upgraded;
                    dirty = true;
                }
            }
            if dirty {
                let _ = store.save();
            }
            stores.insert(proj.id.clone(), store);
        }

        // Prune empty sort artifacts if needed
        registry
            .projects
            .sort_by(|a, b| b.last_opened_unix.cmp(&a.last_opened_unix));

        let selected_project_id = registry.projects.first().map(|p| p.id.clone());
        // Always start on a fresh "New chat" (configured with `default_profile`, e.g. `agy-acp`)
        // instead of auto-opening an old/imported/PTY conversation that could poison the first prompt.
        let selected_task_id = None;

        let initial_selected_models = settings.selected_agent_models.clone();
        let chat_view = cx.new(|cx| {
            let mut chat = AgentChatView::new(
                default_profile,
                profiles_with_avail,
                false,
                window,
                cx,
            );
            chat.selected_models = initial_selected_models;
            chat
        });
        let inbox_view = cx.new(|cx| AgentInboxView::new(window, cx));
        let review_view =
            cx.new(|cx| AgentReviewView::new(agent_registry.profiles().to_vec(), window, cx));

        let (event_tx, mut event_rx) = mpsc::unbounded::<RuntimeHubEvent>();
        let (store_save_tx, mut store_save_rx) =
            tokio::sync::mpsc::unbounded_channel::<AgentTaskStore>();
        tokio_rt.spawn(async move {
            while let Some(store) = store_save_rx.recv().await {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(err) = store.save() {
                        tracing::warn!(
                            project_id = %store.project_id,
                            error = %err,
                            "background AgentTaskStore save failed"
                        );
                    }
                })
                .await;
            }
        });
        let event_bus = AgentEventBus::new(1024);

        // Forward in-process AgentEventBus events to GPUI UI loop
        let bus_sub = event_bus.subscribe();
        let tx_bus = event_tx.clone();
        tokio_rt.spawn(async move {
            let mut rx = bus_sub;
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let _ = tx_bus.unbounded_send(RuntimeHubEvent::Agent(ev));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Consume RuntimeHubEvents on GPUI foreground loop
        cx.spawn_in(window, async move |this, cx| {
            while let Some(ev) = event_rx.next().await {
                let res = this.update_in(cx, |hub, window, cx| {
                    hub.handle_runtime_event(ev, window, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        })
        .detach();

        let mut hub = Self {
            tokio_rt,
            settings: settings.clone(),
            hardware,
            sidecar,
            lsp_manager,
            diagnostics_cache,
            registry,
            stores,
            selected_project_id,
            selected_task_id,
            center_tab: AgentHubCenterTab::Inbox,
            layout_mode: MissionControlLayoutMode::Focus,
            aux_tab: AuxPaneTab::Files,
            agent_registry,
            event_bus,
            in_process_sessions: Arc::new(TokioRwLock::new(HashMap::new())),
            live_statuses: HashMap::new(),
            pending_permissions_by_task: HashMap::new(),
            active_editor_roots: Vec::new(),
            fan_out_run: Arc::new(TokioMutex::new(None)),
            ipc_client: IpcClient::default(),
            daemon_connected: false,
            daemon_status_label: "In-Process".to_string(),
            cached_diffs: HashMap::new(),
            chat_view,
            inbox_view,
            review_view,
            event_tx,
            store_save_tx,
            pending_archive_confirm: None,
            on_open_worktree: None,
            on_switch_to_ide: None,
            on_notice: None,
            on_badge_changed: None,
            on_open_accounts: None,
            on_switch_account: None,
            on_refresh_quotas: None,
            on_select_model: None,
            on_default_profile_changed: None,
            on_open_file_in_editor: None,
            on_open_file_at_in_editor: None,
            on_open_source_control: None,
            on_open_external_history: None,
            on_open_jobs: None,
            on_insert_code_in_editor: None,
            on_run_snippet_in_terminal: None,
            on_revert_changed_file: None,
            on_resolve_context: None,
            account_quotas: Vec::new(),
            cached_project_context_entries: Vec::new(),
            cached_project_context_pid: None,
            auto_resynced_external_tasks: HashSet::new(),
            listening_ports: Vec::new(),
            last_badge: (0, 0),
        };

        hub.wire_child_callbacks(cx);
        hub.refresh_cached_project_context(cx);
        hub.refresh_inbox(cx);
        hub.sync_recent_tasks_to_chat(cx);
        hub.sync_selected_task_to_children(window, cx);

        if settings.daemon_auto_start {
            hub.connect_daemon(true, cx);
        }

        hub
    }

    fn build_profile_choices(registry: &AgentRegistry) -> Vec<ChatProfileChoice> {
        let detected = registry.detect_available();
        registry
            .profiles()
            .iter()
            .map(|p| {
                let avail = detected
                    .iter()
                    .find(|d| d.profile_id == p.id)
                    .cloned()
                    .unwrap_or_else(|| registry.is_profile_available(p));
                ChatProfileChoice {
                    profile: p.clone(),
                    availability: avail,
                }
            })
            .collect()
    }

    pub fn set_host_callbacks(
        &mut self,
        on_open_worktree: OpenWorktreeCallback,
        on_switch_to_ide: SwitchToIdeCallback,
        on_notice: NoticeCallback,
        on_badge_changed: BadgeCallback,
    ) {
        self.on_open_worktree = Some(on_open_worktree);
        self.on_switch_to_ide = Some(on_switch_to_ide);
        self.on_notice = Some(on_notice);
        self.on_badge_changed = Some(on_badge_changed);
    }

    pub fn set_account_callbacks(
        &mut self,
        on_open_accounts: OpenAccountsCallback,
        on_switch_account: SwitchAccountCallback,
        on_refresh_quotas: RefreshQuotasCallback,
    ) {
        self.on_open_accounts = Some(on_open_accounts);
        self.on_switch_account = Some(on_switch_account);
        self.on_refresh_quotas = Some(on_refresh_quotas);
    }

    pub fn set_on_select_model(&mut self, cb: SelectModelCallback) {
        self.on_select_model = Some(cb);
    }

    pub fn set_on_default_profile_changed(&mut self, cb: DefaultProfileChangedCallback) {
        self.on_default_profile_changed = Some(cb);
    }

    pub fn set_editor_bridge_callbacks(
        &mut self,
        on_open_file: OpenFileInEditorCallback,
        on_open_source_control: OpenSourceControlCallback,
    ) {
        self.on_open_file_in_editor = Some(on_open_file);
        self.on_open_source_control = Some(on_open_source_control);
    }

    pub fn set_on_open_external_history(&mut self, cb: OpenExternalHistoryCallback) {
        self.on_open_external_history = Some(cb);
    }

    pub fn set_on_open_jobs(&mut self, cb: OpenExternalHistoryCallback) {
        self.on_open_jobs = Some(cb);
    }

    pub fn set_rich_chat_callbacks(
        &mut self,
        on_open_file_at: OpenFileAtInEditorCallback,
        on_insert_code: InsertCodeInEditorCallback,
        on_run_snippet: RunSnippetInTerminalCallback,
        on_revert_file: RevertChangedFileCallback,
    ) {
        self.on_open_file_at_in_editor = Some(on_open_file_at);
        self.on_insert_code_in_editor = Some(on_insert_code);
        self.on_run_snippet_in_terminal = Some(on_run_snippet);
        self.on_revert_changed_file = Some(on_revert_file);
    }

    /// Executes `/compact` on an active task: uses native message compaction when supported,
    /// or sends a concise handoff summary turn on ACP/PTY sessions.
    pub fn compact_task_context(
        &mut self,
        task_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.daemon_connected {
            let sessions = Arc::clone(&self.in_process_sessions);
            let tx = self.event_tx.clone();
            let tid_c = task_id.clone();
            let weak = cx.entity().downgrade();
            self.tokio_rt.spawn(async move {
                let handle_opt = sessions.read().await.get(&tid_c).cloned();
                if let Some(handle) = handle_opt
                    && let Ok(Some(summary)) = handle.compact_context().await
                {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(summary, false));
                    return;
                }
                let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                    "Requesting compact progress summary from agent...".to_string(),
                    false,
                ));
            });
            // If no native compaction handle exists (ACP/PTY), send a crisp summary turn.
            let is_native = self.find_task(&task_id).is_some_and(|(_, t)| {
                self.agent_registry
                    .get(&t.agent_profile_id)
                    .is_some_and(|p| p.tier == tylos_agent::AgentTier::NativeAi)
            });
            if !is_native {
                let tid_send = task_id.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        let profile = hub
                            .find_task(&tid_send)
                            .map(|(_, t)| t.agent_profile_id.clone())
                            .unwrap_or_else(|| hub.settings.default_agent_profile.clone());
                        hub.send_prompt_to_existing_task(
                            tid_send,
                            "Produce a crisp summary of everything accomplished so far, remaining work, and key file paths so the session context stays compact.".to_string(),
                            Vec::new(),
                            profile,
                            window,
                            cx,
                        );
                    });
                });
            }
            return;
        }

        // Daemon mode: invoke native/daemon CompactContext first; if session does not support
        // direct in-memory compaction (e.g. ACP/PTY), fall back to a concise summary turn.
        let client = self.ipc_client.clone();
        let tx = self.event_tx.clone();
        let tid_c = task_id.clone();
        self.tokio_rt.spawn(async move {
            match client
                .request(DaemonRequest::CompactContext {
                    task_id: tid_c.clone(),
                })
                .await
            {
                Ok(DaemonResponse::Ok {
                    message: Some(summary),
                }) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(summary, false));
                }
                Ok(DaemonResponse::Ok { message: None }) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::CompactFallbackPrompt {
                        task_id: tid_c,
                    });
                }
                Ok(DaemonResponse::Error { message }) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                }
                Err(_) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::CompactFallbackPrompt {
                        task_id: tid_c,
                    });
                }
                _ => {}
            }
        });
    }

    pub fn set_context_resolver(&mut self, cb: ResolveIdeContextCallback, cx: &mut Context<Self>) {
        self.on_resolve_context = Some(cb.clone());
        self.chat_view.update(cx, |chat, _| {
            chat.set_on_resolve_context(cb);
        });
    }

    pub fn sync_discovered_skills(&mut self, root: &Path, cx: &mut Context<Self>) {
        let skills = tylos_workspace::discover_skills(root);
        self.chat_view.update(cx, |chat, cx| {
            chat.set_discovered_skills(skills, cx);
        });
    }

    pub fn refresh_selected_task_diff(&mut self, cx: &mut Context<Self>) {
        if let Some(tid) = self.selected_task_id.clone() {
            self.refresh_task_diff(tid, cx);
        }
    }

    pub fn has_attached_external_context(&self, id: &str, cx: &App) -> bool {
        self.chat_view.read(cx).has_attached_context(id)
    }

    /// Returns external history IDs already imported into the active project's task history.
    pub fn imported_external_ids_for_selected_project(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        let pid = self
            .selected_project_id
            .as_deref()
            .or_else(|| self.registry.projects.first().map(|p| p.id.as_str()));
        if let Some(pid) = pid
            && let Some(store) = self.stores.get(pid)
        {
            for t in &store.tasks {
                if let Some(ref ext_id) = t.external_import_id {
                    ids.insert(ext_id.clone());
                }
            }
        }
        ids
    }

    /// Returns cached persistent imported chat context entries for the selected project (O(1), ZERO disk I/O).
    pub fn cached_project_context_entries(&self) -> &[ImportedProjectContextEntry] {
        &self.cached_project_context_entries
    }

    /// Refreshes the in-memory cached project context entries from disk only when the active
    /// project changed or entries were modified (never called during GPUI render frames).
    fn refresh_cached_project_context(&mut self, cx: &mut Context<Self>) {
        let proj = self
            .selected_project()
            .or_else(|| self.registry.projects.first());
        let next_pid = proj.map(|p| p.id.clone());
        let entries = proj
            .map(|p| load_project_imported_context_entries(&p.local_working_dir()))
            .unwrap_or_default();
        let count = entries.len();
        self.cached_project_context_pid = next_pid;
        self.cached_project_context_entries = entries;
        self.chat_view.update(cx, |chat, cx| {
            chat.set_project_context_count(count, cx);
        });
    }

    /// Returns persistent imported chat context entries saved for the currently selected project.
    pub fn selected_project_imported_context_entries(&self) -> Vec<ImportedProjectContextEntry> {
        let Some(proj) = self
            .selected_project()
            .or_else(|| self.registry.projects.first())
        else {
            return Vec::new();
        };
        load_project_imported_context_entries(&proj.local_working_dir())
    }

    pub fn save_transcripts_to_project_context(
        &mut self,
        transcripts: &[ExternalChatTranscript],
        include_artifacts: bool,
        cx: &mut Context<Self>,
    ) -> usize {
        let Some(proj) = self
            .selected_project()
            .cloned()
            .or_else(|| self.registry.projects.first().cloned())
        else {
            if let Some(ref cb) = self.on_notice {
                cb(
                    "Open a workspace folder before saving project chat context.".to_string(),
                    true,
                    cx,
                );
            }
            return 0;
        };
        if transcripts.is_empty() {
            return 0;
        }
        let entries: Vec<ImportedProjectContextEntry> = transcripts
            .iter()
            .map(|t| build_project_context_entry(t, include_artifacts, 6_000))
            .collect();
        let incoming_count = entries.len();
        match upsert_project_imported_context_entries(&proj.local_working_dir(), entries) {
            Ok(saved) => {
                let total = saved.len();
                self.cached_project_context_pid = Some(proj.id.clone());
                self.cached_project_context_entries = saved;
                self.chat_view.update(cx, |chat, cx| {
                    chat.set_project_context_count(total, cx);
                });
                if let Some(ref cb) = self.on_notice {
                    cb(
                        format!(
                            "Saved {incoming_count} conversation(s) to '{}' project context ({total} active for all new chats)",
                            proj.name
                        ),
                        false,
                        cx,
                    );
                }
                cx.notify();
                incoming_count
            }
            Err(err) => {
                if let Some(ref cb) = self.on_notice {
                    cb(format!("Failed saving project context: {err}"), true, cx);
                }
                0
            }
        }
    }

    pub fn remove_project_imported_context_item(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(proj) = self
            .selected_project()
            .cloned()
            .or_else(|| self.registry.projects.first().cloned())
        else {
            return;
        };
        if let Ok(remaining) = remove_project_imported_context_entry(&proj.local_working_dir(), id)
        {
            let count = remaining.len();
            self.cached_project_context_pid = Some(proj.id.clone());
            self.cached_project_context_entries = remaining;
            self.chat_view.update(cx, |chat, cx| {
                chat.set_project_context_count(count, cx);
            });
            cx.notify();
        }
    }

    pub fn clear_selected_project_imported_context(&mut self, cx: &mut Context<Self>) {
        let Some(proj) = self
            .selected_project()
            .cloned()
            .or_else(|| self.registry.projects.first().cloned())
        else {
            return;
        };
        if clear_project_imported_context(&proj.local_working_dir()).is_ok() {
            self.cached_project_context_pid = Some(proj.id.clone());
            self.cached_project_context_entries.clear();
            self.chat_view.update(cx, |chat, cx| {
                chat.set_project_context_count(0, cx);
            });
            if let Some(ref cb) = self.on_notice {
                cb(
                    format!("Cleared saved imported chat context for '{}'", proj.name),
                    false,
                    cx,
                );
            }
            cx.notify();
        }
    }

    pub fn attach_external_transcript_as_context(
        &mut self,
        transcript: &ExternalChatTranscript,
        include_artifacts: bool,
        cx: &mut Context<Self>,
    ) {
        let ctx_item = build_attached_context(transcript, include_artifacts, 14_000);
        let title = ctx_item.title.clone();
        self.chat_view.update(cx, |chat, cx| {
            chat.attach_external_context(ctx_item, cx);
        });
        if let Some(ref cb) = self.on_notice {
            cb(format!("Attached context: {title}"), false, cx);
        }
        cx.notify();
    }

    fn upsert_external_transcript_record(
        &mut self,
        proj: &ProjectEntry,
        transcript: ExternalChatTranscript,
        include_artifacts: bool,
        active_profile_id: &str,
    ) -> (String, bool, usize, String) {
        let now = unix_timestamp_secs();
        let choices = Self::build_profile_choices(&self.agent_registry);
        let default_profile = resolve_preferred_default_profile(
            &self.settings.default_agent_profile,
            &choices,
            &self.agent_registry,
        );
        let resolved_profile_id = resolve_profile_for_external_import(
            transcript.summary.source,
            active_profile_id,
            &default_profile,
            &choices,
        );
        let can_native_resume = transcript
            .summary
            .source
            .matches_profile_id(&resolved_profile_id);
        let external_sid = if can_native_resume {
            Some(transcript.summary.native_session_id.clone())
        } else {
            None
        };

        let messages = transcript.messages;
        let imported_plan_steps = transcript.plan_steps;
        let imported_artifacts: Vec<TaskArtifact> = if include_artifacts {
            transcript
                .artifacts
                .iter()
                .enumerate()
                .map(|(ix, art)| TaskArtifact {
                    id: format!("ext-art-{}-{ix}", transcript.summary.native_session_id),
                    kind: art.kind,
                    title: art.title.clone(),
                    content_markdown: art.content.clone(),
                    file_path: art.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    approved: None,
                    created_at_unix: art
                        .updated_at_unix
                        .max(transcript.summary.updated_at_unix)
                        .max(1),
                })
                .collect()
        } else {
            Vec::new()
        };

        let msg_count = messages.len();
        let title = transcript.summary.title.clone();
        let ext_import_id = transcript.summary.id.clone();

        let store = self
            .stores
            .entry(proj.id.clone())
            .or_insert_with(|| AgentTaskStore {
                project_id: proj.id.clone(),
                tasks: Vec::new(),
            });

        // Deduplicate by `external_import_id` so re-importing opens/refreshes instead of duplicating.
        if let Some(existing) = store
            .tasks
            .iter_mut()
            .find(|t| t.external_import_id.as_deref() == Some(ext_import_id.as_str()))
        {
            let existing_id = existing.id.clone();
            let mut changed = false;

            if let Some(th) = existing.threads.last_mut() {
                let (merged_msgs, msgs_changed) =
                    merge_refreshed_external_messages(&th.messages, messages);
                if msgs_changed {
                    th.messages = merged_msgs;
                    th.updated_at_unix = now;
                    changed = true;
                }
                if th.external_session_id.is_none() && external_sid.is_some() {
                    th.external_session_id = external_sid;
                    changed = true;
                }
            }

            if include_artifacts && !imported_artifacts.is_empty() {
                let local_arts: Vec<TaskArtifact> = existing
                    .artifacts
                    .iter()
                    .filter(|a| !a.id.starts_with("ext-art-"))
                    .cloned()
                    .collect();
                let mut merged_arts = imported_artifacts;
                merged_arts.extend(local_arts);
                if existing.artifacts != merged_arts {
                    existing.artifacts = merged_arts;
                    changed = true;
                }
            }

            if !imported_plan_steps.is_empty() && existing.plan_steps != imported_plan_steps {
                let has_local_turns = existing.threads.last().is_some_and(|th| {
                    th.messages
                        .iter()
                        .any(|m| !is_imported_message_id(&m.id))
                });
                if existing.plan_steps.is_empty() || !has_local_turns {
                    existing.plan_steps = imported_plan_steps;
                    changed = true;
                }
            }

            if existing.title != title {
                existing.title = title.clone();
                changed = true;
            }
            if changed {
                existing.updated_at_unix = now;
            }
            let final_count = existing
                .threads
                .last()
                .map(|th| th.messages.len())
                .unwrap_or(msg_count);
            return (existing_id, true, final_count, title);
        }

        let seq = UI_TASK_SEQ.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("task-ext-{now}-{seq}");
        let thread_id = format!("th-ext-{now}-{seq}");
        let first_prompt = messages
            .iter()
            .find(|m| m.role == PersistedMessageRole::User)
            .map(|m| m.content.clone())
            .unwrap_or_else(|| title.clone());
        let status_note = if can_native_resume {
            format!(
                "Imported from {} (native resume ready)",
                transcript.summary.source.label()
            )
        } else {
            format!(
                "Imported from {} (cross-agent handoff ready)",
                transcript.summary.source.label()
            )
        };

        let record = AgentTaskRecord {
            id: task_id.clone(),
            project_id: proj.id.clone(),
            repo_root: proj.root_path.clone(),
            title: title.clone(),
            prompt: first_prompt,
            agent_profile_id: resolved_profile_id,
            workspace_kind: TaskWorkspaceKind::CurrentTree,
            status: PersistedTaskStatus::Idle,
            status_note: Some(status_note),
            external_import_id: Some(ext_import_id),
            fan_out_group_id: None,
            threads: vec![AgentThreadRecord {
                id: thread_id.clone(),
                title: format!("Imported ({})", transcript.summary.source.label()),
                mode: AgentThreadMode::Chat,
                session_log_id: Some(thread_id),
                external_session_id: external_sid,
                messages,
                created_at_unix: transcript.summary.updated_at_unix.max(1),
                updated_at_unix: now,
            }],
            plan_steps: imported_plan_steps,
            artifacts: imported_artifacts,
            review_annotations: Vec::new(),
            diff_additions: 0,
            diff_deletions: 0,
            created_at_unix: transcript.summary.updated_at_unix.max(1),
            updated_at_unix: now,
            ..Default::default()
        };
        store.upsert_task(record);
        (task_id, false, msg_count, title)
    }

    /// Re-syncs an imported external conversation directly from disk on a background thread
    /// (upgrades legacy truncated transcripts, extracts full artifacts and plan steps).
    pub fn resync_external_task(&mut self, task_id: String, silent: bool) {
        let Some((project_id, ext_import_id)) = self.stores.iter().find_map(|(pid, st)| {
            st.tasks.iter().find(|t| t.id == task_id).and_then(|t| {
                t.external_import_id
                    .as_ref()
                    .map(|ext| (pid.clone(), ext.clone()))
            })
        }) else {
            return;
        };

        let tx = self.event_tx.clone();
        self.tokio_rt.spawn_blocking(move || {
            match reload_external_transcript_by_import_id(&ext_import_id) {
                Ok(transcript) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::ExternalTranscriptResynced {
                        project_id,
                        task_id,
                        transcript: Box::new(transcript),
                        silent,
                    });
                }
                Err(err) if !silent => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Could not re-sync external chat: {err}"),
                        true,
                    ));
                }
                Err(_) => {}
            }
        });
    }

    fn maybe_auto_resync_external_task(&mut self, task: &AgentTaskRecord) {
        let Some(ref ext_id) = task.external_import_id else {
            return;
        };
        if !self.auto_resynced_external_tasks.insert(task.id.clone()) {
            return;
        }
        let has_legacy_ext_art = task.threads.last().is_some_and(|th| {
            th.messages.iter().any(|m| m.id.starts_with("ext-art-"))
        });
        let should_upgrade = has_legacy_ext_art
            || (task.artifacts.is_empty() && task.plan_steps.is_empty())
            || ext_id.starts_with("antigravity:");
        if should_upgrade {
            self.resync_external_task(task.id.clone(), true);
        }
    }

    pub fn import_external_transcript_as_task(
        &mut self,
        transcript: ExternalChatTranscript,
        include_artifacts: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let proj = self
            .selected_project()
            .cloned()
            .or_else(|| self.registry.projects.first().cloned());
        let Some(proj) = proj else {
            if let Some(ref cb) = self.on_notice {
                cb(
                    "Open a workspace folder before importing a conversation.".to_string(),
                    true,
                    cx,
                );
            }
            return false;
        };

        let active_profile_id = self.chat_view.read(cx).selected_profile_id.clone();
        let (task_id, was_existing, msg_count, title) =
            self.upsert_external_transcript_record(&proj, transcript, include_artifacts, &active_profile_id);
        self.persist_project_store(&proj.id);

        self.selected_project_id = Some(proj.id);
        self.selected_task_id = Some(task_id);
        self.center_tab = AgentHubCenterTab::Chat;
        self.sync_selected_task_to_children(window, cx);
        self.sync_recent_tasks_to_chat(cx);
        self.refresh_inbox(cx);
        self.focus_composer(window, cx);
        if let Some(ref cb) = self.on_notice {
            let msg = if was_existing {
                format!("Opened imported chat '{title}' — ready to continue")
            } else {
                format!("Imported '{title}' ({msg_count} messages) — ready to continue")
            };
            cb(msg, false, cx);
        }
        cx.notify();
        true
    }

    /// Batch-imports multiple external conversations into the active Tylos project (deduplicated)
    /// and optionally saves them as persistent project context for all future chats.
    pub fn import_multiple_external_transcripts(
        &mut self,
        transcripts: Vec<ExternalChatTranscript>,
        include_artifacts: bool,
        also_save_project_context: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (usize, usize) {
        let proj = self
            .selected_project()
            .cloned()
            .or_else(|| self.registry.projects.first().cloned());
        let Some(proj) = proj else {
            if let Some(ref cb) = self.on_notice {
                cb(
                    "Open a workspace folder before importing project history.".to_string(),
                    true,
                    cx,
                );
            }
            return (0, 0);
        };
        if transcripts.is_empty() {
            return (0, 0);
        }

        if also_save_project_context {
            let ctx_entries: Vec<ImportedProjectContextEntry> = transcripts
                .iter()
                .map(|t| build_project_context_entry(t, include_artifacts, 6_000))
                .collect();
            if let Ok(saved) =
                upsert_project_imported_context_entries(&proj.local_working_dir(), ctx_entries)
            {
                self.cached_project_context_pid = Some(proj.id.clone());
                self.cached_project_context_entries = saved;
            }
        }

        let active_profile_id = self.chat_view.read(cx).selected_profile_id.clone();
        let mut newly_imported = 0usize;
        let mut updated_existing = 0usize;
        let mut last_task_id: Option<String> = None;

        for transcript in transcripts {
            let (tid, was_existing, _, _) = self.upsert_external_transcript_record(
                &proj,
                transcript,
                include_artifacts,
                &active_profile_id,
            );
            if was_existing {
                updated_existing += 1;
            } else {
                newly_imported += 1;
            }
            if last_task_id.is_none() {
                last_task_id = Some(tid);
            }
        }

        self.persist_project_store(&proj.id);
        self.selected_project_id = Some(proj.id);
        if self.selected_task_id.is_none()
            && let Some(tid) = last_task_id
        {
            self.selected_task_id = Some(tid);
            self.sync_selected_task_to_children(window, cx);
        }
        self.sync_recent_tasks_to_chat(cx);
        self.refresh_inbox(cx);

        if let Some(ref cb) = self.on_notice {
            let ctx_suffix = if also_save_project_context {
                " & synced to persistent Project Context"
            } else {
                ""
            };
            let summary_msg = if updated_existing > 0 {
                format!(
                    "Imported {newly_imported} new, refreshed {updated_existing} existing chat(s) into '{}'{}",
                    proj.name, ctx_suffix
                )
            } else {
                format!(
                    "Imported {newly_imported} chat(s) into '{}'{}",
                    proj.name, ctx_suffix
                )
            };
            cb(summary_msg, false, cx);
        }
        cx.notify();
        (newly_imported, updated_existing)
    }

    /// Updates cached listening dev ports so Inbox task cards show live `:port` badges.
    pub fn set_listening_ports(&mut self, ports: Vec<ListeningPortInfo>, cx: &mut Context<Self>) {
        self.listening_ports = ports;
        self.refresh_inbox(cx);
        cx.notify();
    }

    /// Returns a snapshot of all non-archived tasks across registered projects (used by Ctrl+J Jump Palette & Floating Dashboard).
    pub fn snapshot_inbox_items(&self) -> Vec<InboxItem> {
        let mut items = Vec::new();
        for proj in &self.registry.projects {
            if let Some(store) = self.stores.get(&proj.id) {
                for task in &store.tasks {
                    if task.status == PersistedTaskStatus::Archived {
                        continue;
                    }
                    let live = self.live_statuses.get(&task.id).copied();
                    let mut item = InboxItem::from_record(proj, task, live);
                    let wd = task.working_dir();
                    item.active_ports = match_ports_for_workspace(&self.listening_ports, wd)
                        .into_iter()
                        .map(|p| p.port)
                        .collect();
                    items.push(item);
                }
            }
        }
        items
    }

    /// Jumps directly to a specific project task and focuses its chat view.
    pub fn select_task_by_id(
        &mut self,
        project_id: String,
        task_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_project_id = Some(project_id);
        self.selected_task_id = Some(task_id);
        self.center_tab = AgentHubCenterTab::Chat;
        self.sync_selected_task_to_children(window, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Starts a brand-new worktree agent task directly from a GitHub Issue or Jump Palette request.
    pub fn launch_task_from_prompt(
        &mut self,
        prompt: String,
        use_worktree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_task_id = None;
        self.center_tab = AgentHubCenterTab::Chat;
        // Clear any previously loaded chat task & restore default agent profile so
        // `send_or_start_prompt` starts a genuinely fresh task instead of hijacking an old chat.
        self.chat_view
            .update(cx, |chat, cx| chat.prepare_new_task(window, cx));
        let profile_id = self.chat_view.read(cx).selected_profile_id.clone();
        self.send_or_start_prompt(prompt, Vec::new(), profile_id, use_worktree, window, cx);
    }

    /// Live-steers an actively running session mid-turn without interrupting it.
    pub fn steer_task_prompt(&mut self, task_id: String, prompt: String, cx: &mut Context<Self>) {
        let sessions = Arc::clone(&self.in_process_sessions);
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            let handle_opt = sessions.read().await.get(&task_id).cloned();
            if let Some(h) = handle_opt {
                match h.steer_prompt(&prompt).await {
                    Ok(true) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                            "Steering instruction injected into live agent turn".to_string(),
                            false,
                        ));
                    }
                    Ok(false) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                            "Active agent tier does not support mid-turn steering; use Interrupt instead".to_string(),
                            false,
                        ));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                            format!("Steer failed: {err}"),
                            true,
                        ));
                    }
                }
            }
        });
        cx.notify();
    }

    /// Forks a new sibling chat task branching from `msg_ix` (inclusive), preserving original intact.
    pub fn fork_task_from_message(
        &mut self,
        task_id: String,
        msg_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pid, src_task)) = self
            .find_task(&task_id)
            .map(|(p, t)| (p, t.clone()))
        else {
            return;
        };
        let now = unix_timestamp_secs();
        let seq = UI_TASK_SEQ.fetch_add(1, Ordering::Relaxed);
        let new_task_id = format!("task-fork-{now}-{seq}");
        let new_thread_id = format!("th-fork-{now}-{seq}");

        let forked_msgs: Vec<PersistedMessage> = src_task
            .threads
            .last()
            .map(|th| {
                let end = (msg_ix + 1).min(th.messages.len());
                th.messages[..end].to_vec()
            })
            .unwrap_or_default();

        let new_title = if src_task.title.ends_with("(Fork)") {
            src_task.title.clone()
        } else {
            format!("{} (Fork)", src_task.title)
        };

        let forked_record = AgentTaskRecord {
            id: new_task_id.clone(),
            project_id: pid.clone(),
            repo_root: src_task.repo_root.clone(),
            title: new_title.clone(),
            prompt: src_task.prompt.clone(),
            agent_profile_id: src_task.agent_profile_id.clone(),
            workspace_kind: src_task.workspace_kind.clone(),
            status: PersistedTaskStatus::Idle,
            status_note: Some(format!("Forked from '{}'", src_task.title)),
            threads: vec![AgentThreadRecord {
                id: new_thread_id.clone(),
                title: "Forked thread".to_string(),
                mode: AgentThreadMode::Chat,
                session_log_id: Some(new_thread_id),
                external_session_id: None,
                messages: forked_msgs,
                created_at_unix: now,
                updated_at_unix: now,
            }],
            plan_steps: src_task.plan_steps.clone(),
            artifacts: src_task.artifacts.clone(),
            created_at_unix: now,
            updated_at_unix: now,
            ..Default::default()
        };

        if let Some(store) = self.stores.get_mut(&pid) {
            store.upsert_task(forked_record);
        }
        self.persist_project_store(&pid);
        self.selected_project_id = Some(pid);
        self.selected_task_id = Some(new_task_id);
        self.center_tab = AgentHubCenterTab::Chat;
        self.sync_selected_task_to_children(window, cx);
        self.refresh_inbox(cx);
        self.focus_composer(window, cx);
        if let Some(ref cb) = self.on_notice {
            cb(format!("Forked conversation into '{new_title}'"), false, cx);
        }
        cx.notify();
    }

    /// Hands off an active task to a different agent profile (`LatestStatus` or `FullTranscript`),
    /// preserving all artifacts and plan steps without altering the original task.
    pub fn handoff_task_to_agent(
        &mut self,
        task_id: String,
        target_profile_id: String,
        mode: HandoffContextMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pid, src_task)) = self
            .find_task(&task_id)
            .map(|(p, t)| (p, t.clone()))
        else {
            return;
        };
        let src_label = self
            .agent_registry
            .get(&src_task.agent_profile_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| src_task.agent_profile_id.clone());
        let target_label = self
            .agent_registry
            .get(&target_profile_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| target_profile_id.clone());
        let now = unix_timestamp_secs();
        let seq = UI_TASK_SEQ.fetch_add(1, Ordering::Relaxed);
        let new_task_id = format!("task-ho-{now}-{seq}");
        let new_thread_id = format!("th-ho-{now}-{seq}");
        let src_msgs = src_task
            .threads
            .last()
            .map(|th| th.messages.as_slice())
            .unwrap_or(&[]);
        let seeded_msgs = build_cross_agent_handoff_messages(
            &src_label,
            &src_task.title,
            src_msgs,
            mode,
            now,
        );
        let new_title = format!("{} ({target_label})", src_task.title);

        let record = AgentTaskRecord {
            id: new_task_id.clone(),
            project_id: pid.clone(),
            repo_root: src_task.repo_root.clone(),
            title: new_title.clone(),
            prompt: src_task.prompt.clone(),
            agent_profile_id: target_profile_id,
            workspace_kind: src_task.workspace_kind.clone(),
            status: PersistedTaskStatus::Idle,
            status_note: Some(format!("Handed off from {src_label} -> {target_label}")),
            threads: vec![AgentThreadRecord {
                id: new_thread_id.clone(),
                title: format!("Handoff -> {target_label}"),
                mode: AgentThreadMode::Chat,
                session_log_id: Some(new_thread_id),
                external_session_id: None,
                messages: seeded_msgs,
                created_at_unix: now,
                updated_at_unix: now,
            }],
            plan_steps: src_task.plan_steps.clone(),
            artifacts: src_task.artifacts.clone(),
            created_at_unix: now,
            updated_at_unix: now,
            ..Default::default()
        };

        if let Some(store) = self.stores.get_mut(&pid) {
            store.upsert_task(record);
        }
        self.persist_project_store(&pid);
        self.selected_project_id = Some(pid);
        self.selected_task_id = Some(new_task_id);
        self.center_tab = AgentHubCenterTab::Chat;
        self.sync_selected_task_to_children(window, cx);
        self.refresh_inbox(cx);
        self.focus_composer(window, cx);
        if let Some(ref cb) = self.on_notice {
            cb(
                format!("Handed off to {target_label} — ready to continue"),
                false,
                cx,
            );
        }
        cx.notify();
    }

    /// Runs an isolated one-shot Side Chat question using a configured Native AI provider
    /// seeded with a concise summary of the current task without modifying the main thread.
    pub fn ask_side_chat_question(
        &mut self,
        task_id: String,
        question: String,
        cx: &mut Context<Self>,
    ) {
        let provider_opt = self
            .agent_registry
            .profiles()
            .iter()
            .find(|p| p.tier == AgentTier::NativeAi && p.llm_config.is_some())
            .and_then(|p| p.llm_config.clone());
        let Some(provider) = provider_opt else {
            self.chat_view.update(cx, |c, cx| {
                c.receive_side_chat_reply(
                    "No Native AI provider configured yet. Add one in Settings -> Providers to use isolated Side Chat.".to_string(),
                    cx,
                );
            });
            return;
        };

        let context_recap = self
            .find_task(&task_id)
            .and_then(|(_, t)| t.threads.last())
            .and_then(|th| tylos_agent::format_conversation_history_recap(&th.messages, 4_000))
            .unwrap_or_default();
        let tx = self.event_tx.clone();
        let sidecar = self.sidecar.clone();
        let hardware = self.hardware.clone();
        self.tokio_rt.spawn(async move {
            let mut sys_prompt = "You are a concise, helpful engineering side-assistant. Answer the user's side question directly without modifying files.".to_string();
            if !context_recap.is_empty() {
                sys_prompt.push_str("\n\nBackground context from the user's main chat:\n");
                sys_prompt.push_str(&context_recap);
            }
            let msgs = vec![ChatMessage::system(sys_prompt), ChatMessage::user(question)];
            match stream_llm_chat(&provider, &msgs, &[], Some(&sidecar), Some(&hardware), |_| {}).await {
                Ok(comp) => {
                    let reply = if comp.text.trim().is_empty() {
                        "(No response text returned)".to_string()
                    } else {
                        comp.text.trim().to_string()
                    };
                    let _ = tx.unbounded_send(RuntimeHubEvent::SideChatReplied(reply));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::SideChatReplied(format!(
                        "Side chat error: {err}"
                    )));
                }
            }
        });
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_view
            .update(cx, |chat, cx| chat.focus_composer(window, cx));
    }

    pub fn set_active_editor_file(
        &mut self,
        active: Option<(String, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        self.chat_view
            .update(cx, |chat, cx| chat.set_active_editor_file(active, cx));
    }

    pub fn set_account_quotas(
        &mut self,
        quotas: Vec<tylos_agent::AccountQuotaSnapshot>,
        cx: &mut Context<Self>,
    ) {
        self.account_quotas = quotas.clone();
        self.chat_view
            .update(cx, |chat, cx| chat.set_account_quotas(quotas, cx));
        cx.notify();
    }

    pub fn set_provider_models(
        &mut self,
        models: HashMap<String, Vec<tylos_agent::AgentModelOption>>,
        cx: &mut Context<Self>,
    ) {
        self.chat_view
            .update(cx, |chat, cx| chat.set_available_models(models, cx));
        cx.notify();
    }

    pub fn handle_select_model(
        &mut self,
        profile_id: String,
        model_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.settings
            .set_selected_model_for_profile(&profile_id, model_id.clone());
        let selected_map = self.settings.selected_agent_models.clone();
        self.chat_view
            .update(cx, |c, cx| c.set_selected_models(selected_map, cx));

        if let Some(ref cb) = self.on_select_model {
            cb(profile_id.clone(), model_id.clone(), cx);
        } else {
            let settings_to_save = self.settings.clone();
            self.tokio_rt.spawn_blocking(move || {
                let _ = tylos_workspace::save_settings(&settings_to_save);
            });
        }

        // Switch the active model on a live session (both daemon & in-process ACP/Native).
        if let Some(tid) = self.selected_task_id.clone()
            && let Some(ref mid) = model_id
            && !mid.trim().is_empty()
        {
            if self.daemon_connected {
                let client = self.ipc_client.clone();
                let mid_owned = mid.clone();
                let tx = self.event_tx.clone();
                self.tokio_rt.spawn(async move {
                    match client
                        .request(DaemonRequest::SetModel {
                            task_id: tid,
                            model_id: mid_owned.clone(),
                        })
                        .await
                    {
                        Ok(DaemonResponse::Ok { .. }) => {
                            let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                                format!("Switched active model to {mid_owned}"),
                                false,
                            ));
                        }
                        Ok(DaemonResponse::Error { message }) => {
                            let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                                format!("Model saved for next session ({message})"),
                                false,
                            ));
                        }
                        _ => {}
                    }
                });
            } else {
                let sessions = Arc::clone(&self.in_process_sessions);
                let mid_owned = mid.clone();
                let tx = self.event_tx.clone();
                self.tokio_rt.spawn(async move {
                    let handle = { sessions.read().await.get(&tid).cloned() };
                    if let Some(h) = handle {
                        match h.set_model(&mid_owned).await {
                            Ok(()) => {
                                let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                                    format!("Switched active model to {mid_owned}"),
                                    false,
                                ));
                            }
                            Err(err) => {
                                let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                                    format!("Model saved for next session ({err})"),
                                    false,
                                ));
                            }
                        }
                    }
                });
            }
        }
    }

    /// Aggregates persisted token usage across all loaded project task stores grouped by provider family.
    pub fn tracked_usage_by_provider(
        &self,
    ) -> HashMap<tylos_workspace::AgentAccountProvider, tylos_workspace::TokenUsageSummary> {
        let mut map: HashMap<
            tylos_workspace::AgentAccountProvider,
            tylos_workspace::TokenUsageSummary,
        > = HashMap::new();
        for store in self.stores.values() {
            for task in &store.tasks {
                if let Some(prov) =
                    tylos_workspace::AgentAccountProvider::from_profile_id(&task.agent_profile_id)
                {
                    let entry = map.entry(prov).or_default();
                    entry.input_tokens = entry
                        .input_tokens
                        .saturating_add(task.token_usage.input_tokens);
                    entry.output_tokens = entry
                        .output_tokens
                        .saturating_add(task.token_usage.output_tokens);
                    entry.cache_read_tokens = entry
                        .cache_read_tokens
                        .saturating_add(task.token_usage.cache_read_tokens);
                    entry.cache_write_tokens = entry
                        .cache_write_tokens
                        .saturating_add(task.token_usage.cache_write_tokens);
                    entry.estimated_cost_micros_usd = entry
                        .estimated_cost_micros_usd
                        .saturating_add(task.token_usage.estimated_cost_micros_usd);
                }
            }
        }
        map
    }

    fn wire_child_callbacks(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();

        // All child -> parent callbacks MUST defer via `window.defer` so the child view's
        // `cx.listener` releases its mutable GPUI entity lease before `AgentHubView` reads
        // or updates that child entity back (preventing `double_lease_panic`).

        // ChatView callbacks
        let w_send = weak.clone();
        let w_perm = weak.clone();
        let w_stop = weak.clone();
        let w_pty = weak.clone();
        let w_new = weak.clone();
        let w_mc = weak.clone();
        self.chat_view.update(cx, |chat, _| {
            chat.set_callbacks(
                Rc::new(
                    move |prompt, attachments, profile_id, use_worktree, window, cx| {
                        let weak = w_send.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = weak.update(cx, |hub, cx| {
                                hub.send_or_start_prompt(
                                    prompt,
                                    attachments,
                                    profile_id,
                                    use_worktree,
                                    window,
                                    cx,
                                );
                            });
                        });
                    },
                ),
                Rc::new(move |task_id, request_id, decision, window, cx| {
                    let weak = w_perm.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.respond_permission(task_id, request_id, decision, cx);
                        });
                    });
                }),
                Rc::new(move |task_id, window, cx| {
                    let weak = w_stop.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.stop_task(task_id, cx);
                        });
                    });
                }),
                Rc::new(move |task_id, bytes, window, cx| {
                    let weak = w_pty.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, _| {
                            hub.send_raw_pty(task_id, bytes);
                        });
                    });
                }),
            );
            chat.set_header_callbacks(
                Rc::new(move |window, cx| {
                    let weak = w_new.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.selected_task_id = None;
                            hub.chat_view.update(cx, |c, cx| {
                                c.prepare_new_task(window, cx);
                            });
                            cx.notify();
                        });
                    });
                }),
                Rc::new(move |window, cx| {
                    let weak = w_mc.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_switch_to_ide.clone())
                        {
                            cb(window, cx);
                        }
                    });
                }),
            );
            let w_prof = weak.clone();
            chat.set_on_profile_changed(Rc::new(move |profile_id, window, cx| {
                let weak = w_prof.clone();
                window.defer(cx, move |_, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        let changed = hub.settings.default_agent_profile != profile_id;
                        if changed {
                            hub.settings.default_agent_profile = profile_id.clone();
                            hub.chat_view.update(cx, |c, cx| {
                                c.set_default_profile_id(profile_id.clone(), cx);
                            });
                            if let Some(ref cb) = hub.on_default_profile_changed {
                                cb(profile_id, cx);
                            } else {
                                let settings_to_save = hub.settings.clone();
                                hub.tokio_rt.spawn_blocking(move || {
                                    let _ = tylos_workspace::save_settings(&settings_to_save);
                                });
                            }
                        }
                    });
                });
            }));
            let w_model = weak.clone();
            chat.set_on_select_model(Rc::new(move |profile_id, model_id, window, cx| {
                let weak = w_model.clone();
                window.defer(cx, move |_, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        hub.handle_select_model(profile_id, model_id, cx);
                    });
                });
            }));
            let w_mode = weak.clone();
            chat.set_on_mode_changed(Rc::new(move |mode_id, window, cx| {
                let weak = w_mode.clone();
                window.defer(cx, move |_, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        hub.handle_set_mode(mode_id, cx);
                    });
                });
            }));
            let w_cp = weak.clone();
            let w_ver = weak.clone();
            let w_sel = weak.clone();
            chat.set_action_callbacks(
                Rc::new(move |task_id, cp_id, window, cx| {
                    let weak = w_cp.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.rewind_task_checkpoint(task_id, cp_id, cx);
                        });
                    });
                }),
                Rc::new(move |task_id, window, cx| {
                    let weak = w_ver.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.run_task_verification(task_id, cx);
                        });
                    });
                }),
            );
            chat.set_on_select_task(Rc::new(move |task_id, window, cx| {
                let weak = w_sel.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        hub.selected_task_id = Some(task_id);
                        hub.sync_selected_task_to_children(window, cx);
                        cx.notify();
                    });
                });
            }));
            let w_open_acc = weak.clone();
            let w_sw_acc = weak.clone();
            chat.set_account_callbacks(
                Rc::new(move |prov, window, cx| {
                    let weak = w_open_acc.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_open_accounts.clone())
                        {
                            cb(prov, window, cx);
                        }
                    });
                }),
                Rc::new(move |prov, acc_id, window, cx| {
                    let weak = w_sw_acc.clone();
                    window.defer(cx, move |_, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_switch_account.clone())
                        {
                            cb(prov, acc_id, cx);
                        }
                    });
                }),
            );
            let w_del_task = weak.clone();
            let w_open_file = weak.clone();
            let w_open_diff = weak.clone();
            chat.set_workspace_action_callbacks(
                Rc::new(move |task_id, window, cx| {
                    let weak = w_del_task.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.delete_conversation_task(task_id, window, cx);
                        });
                    });
                }),
                Rc::new(move |path, window, cx| {
                    let weak = w_open_file.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_open_file_in_editor.clone())
                        {
                            cb(path, window, cx);
                        }
                    });
                }),
                Rc::new(move |window, cx| {
                    let weak = w_open_diff.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            let is_drawer = hub.chat_view.read(cx).is_drawer_compact;
                            if is_drawer {
                                if let Some(ref cb) = hub.on_open_source_control {
                                    cb(window, cx);
                                }
                            } else {
                                hub.center_tab = AgentHubCenterTab::Review;
                                hub.review_view.update(cx, |r, cx| {
                                    r.active_subtab = ReviewSubTab::DiffReview;
                                    cx.notify();
                                });
                                cx.notify();
                            }
                        });
                    });
                }),
            );
            let w_ext_hist = weak.clone();
            chat.set_on_open_external_history(Rc::new(move |window, cx| {
                let weak = w_ext_hist.clone();
                window.defer(cx, move |window, cx| {
                    if let Ok(Some(cb)) =
                        weak.read_with(cx, |hub, _| hub.on_open_external_history.clone())
                    {
                        cb(window, cx);
                    }
                });
            }));
            let w_open_jobs = weak.clone();
            chat.set_on_open_jobs(Rc::new(move |window, cx| {
                let weak = w_open_jobs.clone();
                window.defer(cx, move |window, cx| {
                    if let Ok(Some(cb)) = weak.read_with(cx, |hub, _| hub.on_open_jobs.clone()) {
                        cb(window, cx);
                    }
                });
            }));
            let w_resync = weak.clone();
            chat.set_on_resync_external(Rc::new(move |tid, window, cx| {
                let weak = w_resync.clone();
                window.defer(cx, move |_window, cx| {
                    let _ = weak.update(cx, |hub, _cx| {
                        hub.resync_external_task(tid, false);
                    });
                });
            }));
            let w_steer = weak.clone();
            let w_fork = weak.clone();
            let w_handoff = weak.clone();
            let w_side = weak.clone();
            chat.set_superpower_callbacks(
                Rc::new(move |tid, prompt, window, cx| {
                    let weak = w_steer.clone();
                    window.defer(cx, move |_window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.steer_task_prompt(tid, prompt, cx);
                        });
                    });
                }),
                Rc::new(move |tid, msg_ix, window, cx| {
                    let weak = w_fork.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.fork_task_from_message(tid, msg_ix, window, cx);
                        });
                    });
                }),
                Rc::new(move |tid, target_pid, mode, window, cx| {
                    let weak = w_handoff.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.handoff_task_to_agent(tid, target_pid, mode, window, cx);
                        });
                    });
                }),
                Rc::new(move |tid, question, window, cx| {
                    let weak = w_side.clone();
                    window.defer(cx, move |_window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.ask_side_chat_question(tid, question, cx);
                        });
                    });
                }),
            );
            chat.set_voice_dictation_cmd(self.settings.voice_dictation_cmd.clone());
            let w_open_at = weak.clone();
            let w_ins_code = weak.clone();
            let w_run_snip = weak.clone();
            let w_rev_file = weak.clone();
            let w_compact = weak.clone();
            chat.set_rich_action_callbacks(
                Rc::new(move |path, line_opt, window, cx| {
                    let weak = w_open_at.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_open_file_at_in_editor.clone())
                        {
                            cb(path, line_opt, window, cx);
                        }
                    });
                }),
                Rc::new(move |code, window, cx| {
                    let weak = w_ins_code.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_insert_code_in_editor.clone())
                        {
                            cb(code, window, cx);
                        }
                    });
                }),
                Rc::new(move |cmd, window, cx| {
                    let weak = w_run_snip.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_run_snippet_in_terminal.clone())
                        {
                            cb(cmd, window, cx);
                        }
                    });
                }),
                Rc::new(move |abs_path, window, cx| {
                    let weak = w_rev_file.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_revert_changed_file.clone())
                        {
                            cb(abs_path, window, cx);
                        }
                    });
                }),
                Rc::new(move |tid, window, cx| {
                    let weak = w_compact.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.compact_task_context(tid, window, cx);
                        });
                    });
                }),
            );
        });

        // InboxView callbacks
        let w_isel = weak.clone();
        let w_iref = weak.clone();
        self.inbox_view.update(cx, |inbox, _| {
            inbox.set_on_select(Rc::new(move |project_id, task_id, bucket, window, cx| {
                let weak = w_isel.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        hub.selected_project_id = Some(project_id);
                        hub.selected_task_id = Some(task_id);
                        hub.center_tab = if bucket == InboxBucket::ReadyForReview {
                            hub.review_view.update(cx, |r, cx| {
                                r.active_subtab = ReviewSubTab::DiffReview;
                                cx.notify();
                            });
                            AgentHubCenterTab::Review
                        } else {
                            AgentHubCenterTab::Chat
                        };
                        hub.sync_selected_task_to_children(window, cx);
                        cx.notify();
                    });
                });
            }));
            inbox.set_on_refresh(Rc::new(move |window, cx| {
                let weak = w_iref.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        hub.reload_all_stores(window, cx);
                    });
                });
            }));
        });

        // ReviewView callbacks
        let w_rprompt = weak.clone();
        let w_ranns = weak.clone();
        let w_ropen = weak.clone();
        let w_rai = weak.clone();
        let w_rmerge = weak.clone();
        let w_rarch = weak.clone();
        let w_rref = weak.clone();
        let w_rfl = weak.clone();
        let w_rfc = weak.clone();
        let w_rfw = weak.clone();
        self.review_view.update(cx, |rev, _| {
            rev.set_callbacks(
                Rc::new(move |task_id, prompt, window, cx| {
                    let weak = w_rprompt.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.send_prompt_to_existing_task(
                                task_id,
                                prompt,
                                Vec::new(),
                                String::new(),
                                window,
                                cx,
                            );
                            hub.center_tab = AgentHubCenterTab::Chat;
                            cx.notify();
                        });
                    });
                }),
                Rc::new(move |task_id, annotations, window, cx| {
                    let weak = w_ranns.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.save_task_annotations(task_id, annotations, cx);
                        });
                    });
                }),
                Rc::new(move |wt_path, window, cx| {
                    let weak = w_ropen.clone();
                    window.defer(cx, move |window, cx| {
                        if let Ok(Some(cb)) =
                            weak.read_with(cx, |hub, _| hub.on_open_worktree.clone())
                        {
                            cb(wt_path, window, cx);
                        }
                    });
                }),
                Rc::new(move |task_id, window, cx| {
                    let weak = w_rai.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.generate_ai_commit_for_task(task_id, cx);
                        });
                    });
                }),
                Rc::new(move |task_id, target_branch, strategy, msg, archive, window, cx| {
                    let weak = w_rmerge.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.commit_and_merge_task(
                                task_id,
                                target_branch,
                                strategy,
                                msg,
                                archive,
                                cx,
                            );
                        });
                    });
                }),
                Rc::new(move |task_id, window, cx| {
                    let weak = w_rarch.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.request_archive_worktree_confirm(task_id, cx);
                        });
                    });
                }),
                Rc::new(move |task_id, window, cx| {
                    let weak = w_rref.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.refresh_task_diff(task_id, cx);
                        });
                    });
                }),
                Rc::new(move |prompt, base_branch, profile_ids, window, cx| {
                    let weak = w_rfl.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.launch_fan_out_run(prompt, base_branch, profile_ids, cx);
                        });
                    });
                }),
                Rc::new(move |branches, window, cx| {
                    let weak = w_rfc.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, _| {
                            hub.compare_fan_out_branches(branches);
                        });
                    });
                }),
                Rc::new(move |winner_branch, strategy, target_branch, window, cx| {
                    let weak = w_rfw.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.pick_fan_out_winner_branch(
                                winner_branch,
                                strategy,
                                target_branch,
                                cx,
                            );
                        });
                    });
                }),
            );
            let w_pr = weak.clone();
            let w_rver = weak.clone();
            rev.set_extra_callbacks(
                Rc::new(move |task_id, title_or_msg, window, cx| {
                    let weak = w_pr.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.push_and_create_task_pr(task_id, title_or_msg, cx);
                        });
                    });
                }),
                Rc::new(move |task_id, window, cx| {
                    let weak = w_rver.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |hub, cx| {
                            hub.run_task_verification(task_id, cx);
                        });
                    });
                }),
            );
            let w_ci = weak.clone();
            rev.set_on_check_pr_ci(Rc::new(move |task_id, window, cx| {
                let weak = w_ci.clone();
                window.defer(cx, move |_, cx| {
                    let _ = weak.update(cx, |hub, cx| {
                        hub.inspect_task_pr_checks(task_id, cx);
                    });
                });
            }));
        });
    }

    pub fn update_settings(&mut self, settings: TylosSettings, cx: &mut Context<Self>) {
        self.settings = settings.clone();
        self.agent_registry = AgentRegistry::from_settings(&settings);
        let selected_models = settings.selected_agent_models.clone();
        let next_default = settings.default_agent_profile.clone();
        self.chat_view.update(cx, |chat, cx| {
            chat.set_selected_models(selected_models, cx);
            if !next_default.trim().is_empty() {
                chat.set_default_profile_id(next_default, cx);
            }
        });
        let profs = self.agent_registry.profiles().to_vec();
        self.review_view
            .update(cx, |r, cx| r.set_profiles(profs, cx));

        // Probe CLI availability on a background thread so Settings updates never stall GPUI.
        let reg_clone = self.agent_registry.clone();
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn_blocking(move || {
            let choices = Self::build_profile_choices(&reg_clone);
            let _ = tx.unbounded_send(RuntimeHubEvent::ProfilesRefreshed(choices));
        });
        cx.notify();
    }

    pub fn sync_workspace_root(
        &mut self,
        root_path: PathBuf,
        name: Option<String>,
        workspace_file: Option<PathBuf>,
        workspace_roots: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = self.registry.register_or_touch_workspace(
            root_path,
            name,
            workspace_file,
            workspace_roots,
        );
        let _ = self.registry.save();
        if !self.stores.contains_key(&entry.id) {
            let mut store = AgentTaskStore::load_for_project(&entry.id).unwrap_or_else(|_| {
                AgentTaskStore {
                    project_id: entry.id.clone(),
                    tasks: Vec::new(),
                }
            });
            if store.project_id.is_empty() {
                store.project_id = entry.id.clone();
            }
            self.stores.insert(entry.id.clone(), store);
        }
        let switched_project = self.selected_project_id.as_deref() != Some(entry.id.as_str());
        let ws_name = entry.name.clone();
        let root_count = entry.effective_roots().len();
        self.selected_project_id = Some(entry.id);
        if switched_project {
            // Reset active conversation when switching workspaces so history & context never leak across workspaces.
            self.selected_task_id = None;
        }
        self.chat_view.update(cx, |chat, cx| {
            chat.set_workspace_context(ws_name, root_count, cx);
            if switched_project {
                // Always default to Local workspace (user can explicitly toggle Worktree when needed).
                chat.use_worktree = false;
            }
        });
        self.refresh_inbox(cx);
        self.sync_selected_task_to_children(window, cx);
        cx.notify();
    }

    pub fn set_active_editor_roots(&mut self, roots: Vec<PathBuf>) {
        self.active_editor_roots = roots
            .into_iter()
            .map(|p| dunce_canonicalize(&p))
            .collect();
    }

    fn is_active_editor_dir(&self, working_dir: &Path) -> bool {
        let canon = dunce_canonicalize(working_dir);
        self.active_editor_roots
            .iter()
            .any(|root| same_normalized_path(root, &canon))
    }

    pub fn shutdown_all_background(&self) {
        let sessions = Arc::clone(&self.in_process_sessions);
        let fan_out = Arc::clone(&self.fan_out_run);
        self.tokio_rt.block_on(async move {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(600), async {
                let handles: Vec<Arc<dyn AgentSessionHandle>> = {
                    let mut guard = sessions.write().await;
                    guard.drain().map(|(_, h)| h).collect()
                };
                let stop_futs = handles.into_iter().map(|h| async move {
                    let _ = h.stop().await;
                });
                futures_util::future::join_all(stop_futs).await;
                if let Some(run) = fan_out.lock().await.take() {
                    run.stop_all().await;
                }
            })
            .await;
        });
    }

    pub fn sync_indexed_files(&mut self, files: Vec<FileEntry>, cx: &mut Context<Self>) {
        self.chat_view
            .update(cx, |chat, cx| chat.set_indexed_files(files, cx));
    }

    pub fn connect_daemon(&mut self, auto_spawn: bool, cx: &mut Context<Self>) {
        let client = self.ipc_client.clone();
        let tx = self.event_tx.clone();
        self.daemon_status_label = "Connecting...".to_string();
        cx.notify();

        self.tokio_rt.spawn(async move {
            let mut backoff_secs = 1u64;
            let mut last_seq: Option<u64> = None;
            let mut first_attempt = true;

            loop {
                if tx.is_closed() {
                    return;
                }
                let ready = if first_attempt && auto_spawn {
                    client.ensure_daemon_running(None).await
                } else {
                    client.ping().await.map(|_| ())
                };

                match ready {
                    Ok(()) => {
                        backoff_secs = 1;
                        first_attempt = false;
                        if tx
                            .unbounded_send(RuntimeHubEvent::DaemonConnected(
                                true,
                                "tylosd Connected".to_string(),
                            ))
                            .is_err()
                        {
                            return;
                        }
                        if let Ok(DaemonResponse::TaskList { tasks }) = client
                            .request(DaemonRequest::ListTasks { project_root: None })
                            .await
                        {
                            for summary in tasks {
                                if tx
                                    .unbounded_send(RuntimeHubEvent::DaemonTaskUpdated(summary))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }

                        if let Ok(mut sub) = client.subscribe_events_since(None, last_seq).await {
                            while let Ok(Some(ev)) = sub.next_event().await {
                                if let Some(s) = ev.seq() {
                                    last_seq = Some(s);
                                }
                                let send_res = match ev {
                                    DaemonEvent::Agent { event, .. } => {
                                        tx.unbounded_send(RuntimeHubEvent::Agent(event))
                                    }
                                    DaemonEvent::TaskUpdated { task, .. } => {
                                        tx.unbounded_send(RuntimeHubEvent::DaemonTaskUpdated(task))
                                    }
                                    DaemonEvent::Heartbeat { seq } => {
                                        last_seq = Some(seq);
                                        Ok(())
                                    }
                                    DaemonEvent::DaemonStopping => {
                                        let _ = tx.unbounded_send(RuntimeHubEvent::DaemonConnected(
                                            false,
                                            "In-Process (daemon stopped)".to_string(),
                                        ));
                                        return;
                                    }
                                };
                                if send_res.is_err() {
                                    return;
                                }
                            }
                        }
                        if tx
                            .unbounded_send(RuntimeHubEvent::DaemonConnected(
                                false,
                                "Reconnecting...".to_string(),
                            ))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(err) => {
                        if first_attempt {
                            first_attempt = false;
                            let _ = tx.unbounded_send(RuntimeHubEvent::DaemonConnected(
                                false,
                                "In-Process".to_string(),
                            ));
                            let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                                format!("tylosd unavailable ({err}); using in-process runtime"),
                                false,
                            ));
                        }
                    }
                }

                tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(30);
            }
        });
    }

    fn hydrate_task_from_daemon(&self, task_id: String) {
        if !self.daemon_connected {
            return;
        }
        let client = self.ipc_client.clone();
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            if let Ok(DaemonResponse::TaskDetail {
                task,
                live_status,
                pending_permissions,
            }) = client.request(DaemonRequest::GetTask { task_id }).await
            {
                let _ = tx.unbounded_send(RuntimeHubEvent::DaemonTaskHydrated {
                    task,
                    live_status,
                    pending_permissions,
                });
            }
        });
    }

    fn reload_all_stores(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(reg) = ProjectRegistry::load() {
            self.registry = reg;
        }
        for proj in &self.registry.projects {
            if let Ok(store) = AgentTaskStore::load_for_project(&proj.id) {
                self.stores.insert(proj.id.clone(), store);
            }
        }
        self.refresh_inbox(cx);
        self.sync_selected_task_to_children(window, cx);
        cx.notify();
    }

    fn selected_project(&self) -> Option<&ProjectEntry> {
        let pid = self.selected_project_id.as_deref()?;
        self.registry.get(pid)
    }

    fn selected_task(&self) -> Option<&AgentTaskRecord> {
        let pid = self.selected_project_id.as_deref()?;
        let tid = self.selected_task_id.as_deref()?;
        self.stores.get(pid)?.find_task(tid)
    }

    fn find_task_mut(&mut self, task_id: &str) -> Option<(String, &mut AgentTaskRecord)> {
        for (pid, store) in &mut self.stores {
            if store.find_task(task_id).is_some() {
                let p_clone = pid.clone();
                let t = store.find_task_mut(task_id)?;
                return Some((p_clone, t));
            }
        }
        None
    }

    fn find_task(&self, task_id: &str) -> Option<(String, &AgentTaskRecord)> {
        for (pid, store) in &self.stores {
            if let Some(t) = store.find_task(task_id) {
                return Some((pid.clone(), t));
            }
        }
        None
    }

    fn persist_project_store(&self, project_id: &str) {
        if let Some(store) = self.stores.get(project_id) {
            let _ = self.store_save_tx.send(store.clone());
        }
    }

    fn refresh_inbox(&mut self, cx: &mut Context<Self>) {
        let mut items = Vec::new();
        let mut attn = 0usize;
        let mut running = 0usize;

        for proj in &self.registry.projects {
            if let Some(store) = self.stores.get(&proj.id) {
                for task in &store.tasks {
                    if task.status == PersistedTaskStatus::Archived {
                        continue;
                    }
                    let live = self.live_statuses.get(&task.id).copied();
                    let mut item = InboxItem::from_record(proj, task, live);
                    item.active_ports = match_ports_for_workspace(&self.listening_ports, task.working_dir())
                        .into_iter()
                        .map(|p| p.port)
                        .collect();
                    match item.bucket() {
                        InboxBucket::NeedsAttention => attn += 1,
                        InboxBucket::Running => running += 1,
                        _ => {}
                    }
                    items.push(item);
                }
            }
        }

        // Hold OS keep-awake assertion whenever agents are actively working and setting is enabled.
        let keep_awake = self.settings.keep_awake_while_agents_run && running > 0;
        set_keep_awake(keep_awake);

        let sel = self.selected_task_id.clone();
        let card_style = self.settings.task_card_style;
        let show_branch = self.settings.task_card_show_branch;
        let show_ports = self.settings.task_card_show_ports;
        self.inbox_view.update(cx, |inbox, cx| {
            inbox.set_card_preferences(card_style, show_branch, show_ports);
            inbox.set_items(items, sel, cx);
        });

        if self.last_badge != (attn, running) {
            self.last_badge = (attn, running);
            if let Some(ref cb) = self.on_badge_changed {
                cb(attn, running, cx);
            }
        }
    }

    fn sync_recent_tasks_to_chat(&mut self, cx: &mut Context<Self>) {
        let mut items: Vec<(u64, ChatRecentTaskItem)> = Vec::new();
        if let Some(pid) = self.selected_project_id.as_ref()
            && let Some(store) = self.stores.get(pid)
        {
            for t in &store.tasks {
                if t.status == PersistedTaskStatus::Archived {
                    continue;
                }
                let live = self.live_statuses.get(&t.id).copied().unwrap_or(match t.status {
                    PersistedTaskStatus::Running => AgentStatus::Working,
                    PersistedTaskStatus::WaitingForInput => AgentStatus::WaitingForInput,
                    PersistedTaskStatus::Failed => AgentStatus::Failed,
                    PersistedTaskStatus::Exited => AgentStatus::Exited,
                    _ => AgentStatus::Idle,
                });
                let prof_name = self
                    .agent_registry
                    .get(&t.agent_profile_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| t.agent_profile_id.clone());
                let msg_count = t.threads.last().map(|th| th.messages.len()).unwrap_or(0);
                items.push((
                    t.updated_at_unix,
                    ChatRecentTaskItem {
                        id: t.id.clone(),
                        title: t.title.clone(),
                        status: live,
                        profile_name: prof_name,
                        updated_at_unix: t.updated_at_unix,
                        message_count: msg_count,
                    },
                ));
            }
        }
        items.sort_by(|a, b| b.0.cmp(&a.0));
        let recent: Vec<ChatRecentTaskItem> = items.into_iter().take(20).map(|(_, i)| i).collect();
        let active_pid = self
            .selected_project_id
            .as_deref()
            .or_else(|| self.registry.projects.first().map(|p| p.id.as_str()));
        if self.cached_project_context_pid.as_deref() != active_pid {
            self.refresh_cached_project_context(cx);
        }
        let proj_ctx_count = self.cached_project_context_entries.len();
        self.chat_view.update(cx, |chat, cx| {
            chat.set_recent_tasks(recent, cx);
            chat.set_project_context_count(proj_ctx_count, cx);
        });
    }

    pub fn delete_conversation_task(
        &mut self,
        task_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Stop any live in-process session cleanly in the background.
        let sessions = Arc::clone(&self.in_process_sessions);
        let tid_stop = task_id.clone();
        self.tokio_rt.spawn(async move {
            if let Some(h) = sessions.write().await.remove(&tid_stop) {
                let _ = h.stop().await;
            }
        });

        self.live_statuses.remove(&task_id);
        self.cached_diffs.remove(&task_id);
        self.pending_permissions_by_task.remove(&task_id);

        if self.daemon_connected {
            let client = self.ipc_client.clone();
            let tid_daemon = task_id.clone();
            self.tokio_rt.spawn(async move {
                let _ = client
                    .request(DaemonRequest::DeleteTask {
                        task_id: tid_daemon,
                    })
                    .await;
            });
        }

        let mut removed_pid: Option<String> = None;
        for (pid, store) in &mut self.stores {
            let before = store.tasks.len();
            store.tasks.retain(|t| t.id != task_id);
            if store.tasks.len() != before {
                removed_pid = Some(pid.clone());
                break;
            }
        }
        if let Some(pid) = removed_pid
            && !self.daemon_connected
        {
            let tid_db = task_id.clone();
            self.tokio_rt.spawn_blocking(move || {
                let _ = AgentTaskStore::delete_task_persisted(&tid_db);
            });
            self.persist_project_store(&pid);
        }

        if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
            self.selected_task_id = None;
            self.chat_view
                .update(cx, |chat, cx| chat.prepare_new_task(window, cx));
            self.sync_selected_task_to_children(window, cx);
        } else {
            self.sync_recent_tasks_to_chat(cx);
        }
        self.refresh_inbox(cx);
        if let Some(ref cb) = self.on_notice {
            cb("Conversation deleted".to_string(), false, cx);
        }
        cx.notify();
    }

    fn build_chat_changed_files(
        &self,
        task: &AgentTaskRecord,
        diff: &WorktreeDiffSummary,
    ) -> Vec<ChatChangedFileItem> {
        let proj_roots = self
            .registry
            .get(&task.project_id)
            .map(|p| p.effective_roots())
            .unwrap_or_default();
        let is_multi_root_local = matches!(task.workspace_kind, TaskWorkspaceKind::CurrentTree)
            && !task.repo_root.join(".git").exists()
            && proj_roots.len() > 1;
        let base_dir = task.working_dir().to_path_buf();

        diff.changed_files
            .iter()
            .map(|f| {
                let abs_path = if is_multi_root_local {
                    let mut parts = f.path.splitn(2, '/');
                    let prefix = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    if !rest.is_empty()
                        && let Some(root) = proj_roots.iter().find(|r| {
                            r.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|name| name.eq_ignore_ascii_case(prefix))
                        })
                    {
                        root.join(rest)
                    } else {
                        base_dir.join(&f.path)
                    }
                } else {
                    base_dir.join(&f.path)
                };
                ChatChangedFileItem {
                    display_path: f.path.clone(),
                    abs_path,
                    status: f.status,
                }
            })
            .collect()
    }

    fn sync_selected_task_to_children(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(proj) = self.selected_project().cloned() {
            let ws_name = proj.name.clone();
            let root_count = proj.effective_roots().len();
            self.chat_view.update(cx, |chat, cx| {
                chat.set_workspace_context(ws_name, root_count, cx);
            });
        }
        self.sync_recent_tasks_to_chat(cx);
        let task_opt = self.selected_task().cloned();
        let live_status = task_opt
            .as_ref()
            .and_then(|t| self.live_statuses.get(&t.id).copied());

        let mut pty_session = None;
        let mut pty_log_tail = Vec::new();
        if let Some(ref t) = task_opt {
            if let Ok(guard) = self.in_process_sessions.try_read()
                && let Some(h) = guard.get(&t.id)
            {
                pty_session = h.pty_session();
            }
            if pty_session.is_none()
                && let Some(log_id) = t.threads.last().and_then(|th| th.session_log_id.as_deref())
                && let Ok(raw) = read_persisted_log(log_id, 200)
            {
                pty_log_tail = raw.lines().map(|l| l.to_string()).collect();
            }
        }

        let pending_perms = task_opt
            .as_ref()
            .and_then(|t| self.pending_permissions_by_task.get(&t.id).cloned())
            .unwrap_or_default();

        let proj_wd_fallback = self.selected_project().map(|p| p.local_working_dir());
        let task_wd_hint = task_opt
            .as_ref()
            .map(|t| t.working_dir().to_path_buf())
            .or(proj_wd_fallback);
        let chat_diff_payload = task_opt.as_ref().and_then(|t| {
            self.cached_diffs.get(&t.id).map(|diff| {
                let items = self.build_chat_changed_files(t, diff);
                (items, diff.additions, diff.deletions)
            })
        });

        self.chat_view.update(cx, |chat, cx| {
            chat.set_working_dir_hint(task_wd_hint);
            chat.load_task_record(
                task_opt.as_ref(),
                live_status,
                pty_session,
                pty_log_tail,
                pending_perms,
                cx,
            );
            if let Some((files, adds, dels)) = chat_diff_payload {
                chat.set_changed_files(files, adds, dels, cx);
            } else {
                chat.set_changed_files(Vec::new(), 0, 0, cx);
            }
        });

        if let Some(t) = task_opt {
            self.maybe_auto_resync_external_task(&t);
            let (wt_path, branch, base) = match &t.workspace_kind {
                TaskWorkspaceKind::Worktree {
                    worktree_path,
                    branch,
                    base_branch,
                } => (Some(worktree_path.clone()), Some(branch.clone()), base_branch.clone()),
                TaskWorkspaceKind::CurrentTree => (Some(t.repo_root.clone()), None, "main".to_string()),
            };
            let diff_opt = if self.center_tab == AgentHubCenterTab::Review {
                self.cached_diffs.get(&t.id).cloned()
            } else {
                None
            };
            let tid = t.id.clone();
            self.review_view.update(cx, |rev, cx| {
                rev.load_task_review(
                    Some(tid.clone()),
                    t.title.clone(),
                    wt_path,
                    branch,
                    base,
                    t.review_annotations.clone(),
                    diff_opt,
                    window,
                    cx,
                );
                rev.set_task_metadata(
                    t.verification.as_ref().map(|v| v.passed),
                    t.pr_url.clone(),
                    cx,
                );
            });
            if !self.cached_diffs.contains_key(&t.id) {
                self.refresh_task_diff(t.id.clone(), cx);
            }
            if self.daemon_connected {
                self.hydrate_task_from_daemon(t.id);
            }
        } else {
            self.review_view.update(cx, |rev, cx| {
                rev.load_task_review(
                    None,
                    "No task selected".to_string(),
                    None,
                    None,
                    "main".to_string(),
                    Vec::new(),
                    None,
                    window,
                    cx,
                );
            });
        }
    }

    fn send_or_start_prompt(
        &mut self,
        prompt: String,
        attachments: Vec<tylos_workspace::PersistedAttachment>,
        profile_id: String,
        use_worktree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tid) = self.chat_view.read(cx).active_task_id.clone() {
            self.send_prompt_to_existing_task(tid, prompt, attachments, profile_id, window, cx);
            return;
        }
        let Some(proj) = self.selected_project().cloned() else {
            self.chat_view.update(cx, |chat, cx| {
                chat.mark_start_failed("Open or add a workspace before starting an agent task.", cx);
            });
            if let Some(ref cb) = self.on_notice {
                cb(
                    "Open or add a project before starting an agent task.".to_string(),
                    true,
                    cx,
                );
            }
            return;
        };

        let proj_roots = proj.effective_roots();
        let proj_ws_file = proj.workspace_file.clone();
        let proj_name = proj.name.clone();
        let local_cwd = proj.local_working_dir();

        let chosen_model_id = self
            .settings
            .selected_model_for_profile(&profile_id)
            .map(String::from);
        let initial_mode_id = self.chat_view.read(cx).interaction_mode.mode_id().to_string();
        let active_editor_file_for_start = self
            .chat_view
            .read(cx)
            .active_editor_file
            .as_ref()
            .map(|(_, p)| p.clone());
        tylos_ai::set_default_reasoning_effort(&self.settings.reasoning_effort);

        if self.daemon_connected {
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            let root = proj.root_path.clone();
            let prof_id = profile_id.clone();
            let prompt_clone = prompt.clone();
            self.tokio_rt.spawn(async move {
                let req = DaemonRequest::StartTask(StartTaskParams {
                    project_root: root,
                    workspace_file: proj_ws_file,
                    workspace_roots: proj_roots,
                    prompt: prompt_clone,
                    attachments,
                    title: None,
                    agent_profile_id: Some(prof_id),
                    model_id: chosen_model_id,
                    base_branch: None,
                    use_worktree,
                    active_file: active_editor_file_for_start,
                    initial_mode: Some(initial_mode_id),
                    ..Default::default()
                });
                match client.request(req).await {
                    Ok(DaemonResponse::TaskStarted { task }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::DaemonTaskStarted(task));
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::StartTaskFailed(message));
                    }
                    Err(err) => {
                        let _ =
                            tx.unbounded_send(RuntimeHubEvent::StartTaskFailed(err.to_string()));
                    }
                    _ => {}
                }
            });
            return;
        }

        // In-process task creation + session launch (blocking worktree git calls offloaded to spawn_blocking)
        let Some(profile) = self.agent_registry.get(&profile_id).cloned() else {
            self.chat_view.update(cx, |chat, cx| {
                chat.mark_start_failed("Selected agent profile is not available.", cx);
            });
            return;
        };
        let seq = UI_TASK_SEQ.fetch_add(1, Ordering::Relaxed);
        let now = unix_timestamp_secs();
        let task_id = format!("task-ui-{}-{seq}", std::process::id());
        let thread_id = format!("th-ui-{}-{seq}", std::process::id());
        let short_id = format!("u{seq}");

        let project_cfg = ProjectConfig::load_for_project(&proj.root_path).unwrap_or_default();
        let mut mcp_servers = Vec::new();
        for s in self
            .settings
            .mcp_servers
            .iter()
            .chain(project_cfg.mcp_servers.iter())
        {
            if s.enabled {
                mcp_servers.push(s.clone());
            }
        }

        let wt_root_mode = self.settings.worktree_root_mode;
        let setup_cfg = project_cfg.worktree_setup.clone();
        let default_base = project_cfg.default_base_branch.clone();
        let active_roots = self.active_editor_roots.clone();
        let permission_policy = self.settings.permission_policy.clone();
        let active_editor_file_opt = self
            .chat_view
            .read(cx)
            .active_editor_file
            .as_ref()
            .map(|(_, p)| p.clone());
        let lsp_enabled = self.settings.lsp_enabled;
        let lsp_mgr = Arc::clone(&self.lsp_manager);
        let diag_cache = Arc::clone(&self.diagnostics_cache);
        let sidecar = self.sidecar.clone();
        let hardware = self.hardware.clone();
        let sessions = Arc::clone(&self.in_process_sessions);
        let bus = self.event_bus.clone();
        let tx = self.event_tx.clone();
        let proj_id = proj.id.clone();
        let proj_root = proj.root_path.clone();

        self.tokio_rt.spawn(async move {
            let workspace_kind = if use_worktree {
                let repo_root_bg = proj_root.clone();
                let tid_bg = task_id.clone();
                let short_bg = short_id.clone();
                let res = tokio::task::spawn_blocking(move || -> anyhow::Result<TaskWorkspaceKind> {
                    let base_branch = default_base
                        .or_else(|| current_git_branch_sync(&repo_root_bg))
                        .unwrap_or_else(|| "main".to_string());
                    let setup = WorktreeSetupOptions {
                        copy_env_files: setup_cfg.copy_env_files,
                        junction_heavy_dirs: setup_cfg.junction_heavy_dirs,
                        heavy_dir_names: setup_cfg.heavy_dir_names,
                        custom_hook_cmd: setup_cfg.setup_command,
                    };
                    let target_dir = match wt_root_mode {
                        WorktreeRootMode::AppDataShort => {
                            default_worktree_path(&repo_root_bg, &short_bg)
                        }
                        WorktreeRootMode::RepoLocalDotTylos => {
                            local_worktree_path(&repo_root_bg, &short_bg)
                        }
                    };
                    let branch_name = format!("agent/{tid_bg}");
                    let info = create_worktree(
                        &repo_root_bg,
                        &branch_name,
                        Some(&base_branch),
                        Some(&target_dir),
                        &setup,
                    )?;
                    Ok(TaskWorkspaceKind::Worktree {
                        worktree_path: info.path,
                        branch: branch_name,
                        base_branch,
                    })
                })
                .await;

                match res {
                    Ok(Ok(wk)) => wk,
                    Ok(Err(err)) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::StartTaskFailed(format!(
                            "Failed to create worktree: {err}"
                        )));
                        return;
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::StartTaskFailed(format!(
                            "Worktree setup panicked: {err}"
                        )));
                        return;
                    }
                }
            } else {
                TaskWorkspaceKind::CurrentTree
            };

            let working_dir = match workspace_kind.worktree_path() {
                Some(wt) => wt.to_path_buf(),
                None => local_cwd.clone(),
            };

            let title = derive_short_title(&prompt);
            let thread_mode = if profile.tier == AgentTier::ManagedPty {
                AgentThreadMode::Pty
            } else {
                AgentThreadMode::Chat
            };
            let record = AgentTaskRecord {
                id: task_id.clone(),
                project_id: proj_id,
                repo_root: proj_root,
                title,
                prompt: prompt.clone(),
                agent_profile_id: profile.id.clone(),
                workspace_kind,
                status: PersistedTaskStatus::Running,
                status_note: Some("Starting agent session...".to_string()),
                fan_out_group_id: None,
                threads: vec![AgentThreadRecord {
                    id: thread_id.clone(),
                    title: "Main thread".to_string(),
                    mode: thread_mode,
                    session_log_id: Some(thread_id.clone()),
                    external_session_id: None,
                    messages: vec![PersistedMessage {
                        id: format!("msg-{now}-1"),
                        role: PersistedMessageRole::User,
                        content: prompt.clone(),
                        thinking: None,
                        tool_calls: Vec::new(),
                        attachments: attachments.clone(),
                        timestamp_unix: now,
                    }],
                    created_at_unix: now,
                    updated_at_unix: now,
                }],
                review_annotations: Vec::new(),
                diff_additions: 0,
                diff_deletions: 0,
                created_at_unix: now,
                updated_at_unix: now,
                ..Default::default()
            };

            // Deliver record before starting session so all subsequent AgentEvents map cleanly.
            if tx
                .unbounded_send(RuntimeHubEvent::InProcessTaskReady(record))
                .is_err()
            {
                return;
            }

            let cp_root_start = working_dir.clone();
            let cp_extra_start = if use_worktree {
                Vec::new()
            } else {
                proj_roots.clone()
            };
            let _ = active_roots;
            let mut ctx = AgentSessionContext::new(
                task_id.clone(),
                thread_id.clone(),
                working_dir,
                profile,
                bus.clone(),
            );
            ctx.workspace_roots = if use_worktree {
                Vec::new()
            } else {
                proj_roots
            };
            ctx.workspace_name = Some(proj_name);
            ctx.mcp_servers = mcp_servers;
            ctx.permission_policy = permission_policy;
            ctx.model_override = chosen_model_id;
            ctx.active_file = active_editor_file_opt;
            if lsp_enabled {
                ctx.lsp_manager = Some(lsp_mgr);
                ctx.diagnostics_cache = Some(diag_cache);
            }
            ctx.sidecar = Some(sidecar);
            ctx.hardware = Some(hardware);

            let is_non_native = ctx.profile.tier != tylos_agent::AgentTier::NativeAi;
            let cp_bus = bus.clone();
            let cp_tid = task_id.clone();
            let cp_thid = thread_id.clone();
            let cp_prompt = prompt.clone();
            let (session_res, _) = tokio::join!(
                start_agent_session(ctx),
                async move {
                    if is_non_native {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(4),
                            tylos_agent::capture_pre_turn_checkpoint(
                                cp_root_start,
                                cp_extra_start,
                                cp_tid,
                                cp_thid,
                                1,
                                &cp_prompt,
                                &cp_bus,
                            ),
                        )
                        .await;
                    }
                }
            );

            match session_res {
                Ok(handle) => {
                    let pty_sess = handle.pty_session();
                    let ext_sid = handle.external_session_id();
                    sessions
                        .write()
                        .await
                        .insert(task_id.clone(), Arc::clone(&handle));
                    let _ = tx.unbounded_send(RuntimeHubEvent::SessionAttached {
                        task_id: task_id.clone(),
                        pty_session: pty_sess,
                        external_session_id: ext_sid,
                    });
                    let _ = handle.set_mode(&initial_mode_id).await;
                    if let Err(err) = handle
                        .send_prompt_with_attachments(&prompt, &attachments)
                        .await
                    {
                        bus.emit(AgentEvent::Error {
                            task_id: task_id.clone(),
                            thread_id: thread_id.clone(),
                            message: format!("{err:#}"),
                        });
                        bus.set_status(
                            task_id,
                            thread_id,
                            AgentStatus::Failed,
                            Some(err.to_string()),
                        )
                        .await;
                    }
                }
                Err(err) => {
                    bus.emit(AgentEvent::Error {
                        task_id: task_id.clone(),
                        thread_id: thread_id.clone(),
                        message: format!("{err:#}"),
                    });
                    bus.set_status(
                        task_id,
                        thread_id,
                        AgentStatus::Failed,
                        Some(err.to_string()),
                    )
                    .await;
                }
            }
        });
    }

    fn send_prompt_to_existing_task(
        &mut self,
        task_id: String,
        prompt: String,
        attachments: Vec<tylos_workspace::PersistedAttachment>,
        selected_profile_id: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.daemon_connected {
            self.chat_view.update(cx, |chat, cx| {
                chat.append_user_message(&prompt, attachments.clone(), cx);
            });
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            self.tokio_rt.spawn(async move {
                match client
                    .request(DaemonRequest::SendPrompt {
                        task_id,
                        prompt,
                        attachments,
                    })
                    .await
                {
                    Ok(DaemonResponse::Error { message }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                    }
                    _ => {}
                }
            });
            return;
        }

        let now = unix_timestamp_secs();
        let has_live_session = self
            .in_process_sessions
            .try_read()
            .ok()
            .and_then(|g| g.get(&task_id).map(|h| !matches!(h.status(), AgentStatus::Exited | AgentStatus::Failed)))
            .unwrap_or(false);
        let mut updated_view_mode: Option<AgentThreadMode> = None;
        let profile_choices_for_handoff = if !has_live_session {
            Some(Self::build_profile_choices(&self.agent_registry))
        } else {
            None
        };
        let Some((project_id, task_clone, prior_history, prev_external_sid)) = ({
            if let Some((pid, task)) = self.find_task_mut(&task_id) {
                // Allow seamless cross-agent handoff when user picks a different agent before continuing
                // an imported or idle conversation, and upgrade legacy imported `*-pty` Chat tasks
                // to their ready `*-acp` sibling so they never open an unexpected CLI terminal.
                if !has_live_session {
                    let effective_target = if !selected_profile_id.is_empty()
                        && task.agent_profile_id != selected_profile_id
                    {
                        Some(selected_profile_id.clone())
                    } else if task.external_import_id.is_some()
                        && task
                            .threads
                            .last()
                            .is_some_and(|th| th.mode == AgentThreadMode::Chat)
                        && let Some(ref choices) = profile_choices_for_handoff
                    {
                        upgrade_pty_sibling_to_ready_acp(&task.agent_profile_id, choices)
                    } else {
                        None
                    };
                    if let Some(target_prof) = effective_target {
                        let next_mode = profile_choices_for_handoff
                            .as_ref()
                            .and_then(|choices| {
                                choices
                                    .iter()
                                    .find(|c| c.profile.id == target_prof)
                                    .map(|c| {
                                        if c.profile.tier == AgentTier::ManagedPty {
                                            AgentThreadMode::Pty
                                        } else {
                                            AgentThreadMode::Chat
                                        }
                                    })
                            })
                            .unwrap_or(AgentThreadMode::Chat);
                        let profile_changed = task.agent_profile_id != target_prof;
                        task.agent_profile_id = target_prof;
                        if let Some(thread) = task.threads.last_mut() {
                            thread.mode = next_mode;
                            if profile_changed {
                                thread.external_session_id = None;
                            }
                        }
                        updated_view_mode = Some(next_mode);
                    }
                }
                let prior_history = task
                    .threads
                    .last()
                    .map(|t| t.messages.clone())
                    .unwrap_or_default();
                let prev_external_sid = task
                    .threads
                    .last()
                    .and_then(|t| t.external_session_id.clone());
                if let Some(thread) = task.threads.last_mut() {
                    thread.messages.push(PersistedMessage {
                        id: format!("msg-{now}-{}", thread.messages.len() + 1),
                        role: PersistedMessageRole::User,
                        content: prompt.clone(),
                        thinking: None,
                        tool_calls: Vec::new(),
                        attachments: attachments.clone(),
                        timestamp_unix: now,
                    });
                    thread.updated_at_unix = now;
                }
                task.status = PersistedTaskStatus::Running;
                task.status_note = Some("Starting agent session...".to_string());
                task.updated_at_unix = now;
                let clone = task.clone();
                Some((pid, clone, prior_history, prev_external_sid))
            } else {
                None
            }
        }) else {
            return;
        };
        let proj_entry = self.registry.get(&project_id).cloned();
        self.persist_project_store(&project_id);
        self.live_statuses.insert(task_id.clone(), AgentStatus::Working);
        self.chat_view.update(cx, |chat, cx| {
            if let Some(mode) = updated_view_mode {
                chat.view_mode = mode;
            }
            chat.append_user_message(&prompt, attachments.clone(), cx);
            chat.set_working_status("Thinking...", cx);
        });
        self.refresh_inbox(cx);

        let sessions = Arc::clone(&self.in_process_sessions);
        let bus = self.event_bus.clone();
        let registry = self.agent_registry.clone();
        let settings = self.settings.clone();
        let sidecar = self.sidecar.clone();
        let hardware = self.hardware.clone();
        let attach_lsp = self.is_active_editor_dir(task_clone.working_dir());
        let lsp = Arc::clone(&self.lsp_manager);
        let diag = Arc::clone(&self.diagnostics_cache);
        let tx = self.event_tx.clone();

        self.tokio_rt.spawn(async move {
            let fallback_thread_id = task_clone
                .threads
                .last()
                .map(|t| t.id.clone())
                .unwrap_or_else(|| format!("th-{}", task_clone.id));
            let cp_root_turn = match task_clone.workspace_kind.worktree_path() {
                Some(wt) => wt.to_path_buf(),
                None => proj_entry
                    .as_ref()
                    .map(|p| p.local_working_dir())
                    .unwrap_or_else(|| task_clone.working_dir().to_path_buf()),
            };
            let cp_extra_turn = if task_clone.workspace_kind.worktree_path().is_some() {
                Vec::new()
            } else {
                proj_entry
                    .as_ref()
                    .map(|p| p.effective_roots())
                    .unwrap_or_default()
            };
            let next_turn_no = (task_clone.checkpoints.len() as u32).saturating_add(1);

            let existing = sessions.read().await.get(&task_id).cloned();
            let mut checkpoint_captured = false;
            let handle_res = match existing {
                Some(h) if !matches!(h.status(), AgentStatus::Exited | AgentStatus::Failed) => Ok(h),
                _ => {
                    if let Some(profile) = registry.get(&task_clone.agent_profile_id).cloned() {
                        let thread_id = fallback_thread_id.clone();
                        let working_dir = match task_clone.workspace_kind.worktree_path() {
                            Some(wt) => wt.to_path_buf(),
                            None => proj_entry
                                .as_ref()
                                .map(|p| p.local_working_dir())
                                .unwrap_or_else(|| task_clone.working_dir().to_path_buf()),
                        };
                        let is_non_native = profile.tier != tylos_agent::AgentTier::NativeAi;
                        let mut ctx = AgentSessionContext::new(
                            task_clone.id.clone(),
                            thread_id.clone(),
                            working_dir,
                            profile,
                            bus.clone(),
                        );
                        if let Some(ref proj) = proj_entry {
                            if task_clone.workspace_kind.worktree_path().is_none() {
                                ctx.workspace_roots = proj.effective_roots();
                            }
                            ctx.workspace_name = Some(proj.name.clone());
                        }
                        let mut hydrated_history = Vec::with_capacity(prior_history.len() + 1);
                        if let Some(handoff) = build_artifacts_and_plan_handoff_message(
                            &task_clone.plan_steps,
                            &task_clone.artifacts,
                            12_000,
                        ) {
                            hydrated_history.push(handoff);
                        }
                        hydrated_history.extend(prior_history);
                        ctx.initial_history = hydrated_history;
                        ctx.resume_session_id = prev_external_sid;
                        ctx.initial_checkpoint_count = task_clone.checkpoints.len();
                        ctx.permission_policy = settings.permission_policy.clone();
                        ctx.model_override = settings
                            .selected_model_for_profile(&task_clone.agent_profile_id)
                            .map(String::from);
                        ctx.mcp_servers = settings
                            .mcp_servers
                            .into_iter()
                            .filter(|s| s.enabled)
                            .collect();
                        ctx.sidecar = Some(sidecar);
                        ctx.hardware = Some(hardware);
                        if attach_lsp {
                            ctx.lsp_manager = Some(lsp);
                            ctx.diagnostics_cache = Some(diag);
                        }
                        let cp_root_bg = cp_root_turn.clone();
                        let cp_extra_bg = cp_extra_turn.clone();
                        let cp_tid_bg = task_id.clone();
                        let cp_th_bg = thread_id.clone();
                        let cp_prompt_bg = prompt.clone();
                        let cp_bus_bg = bus.clone();
                        let (started, _) = tokio::join!(
                            start_agent_session(ctx),
                            async move {
                                if is_non_native {
                                    let _ = tokio::time::timeout(
                                        std::time::Duration::from_secs(4),
                                        tylos_agent::capture_pre_turn_checkpoint(
                                            cp_root_bg,
                                            cp_extra_bg,
                                            cp_tid_bg,
                                            cp_th_bg,
                                            next_turn_no,
                                            &cp_prompt_bg,
                                            &cp_bus_bg,
                                        ),
                                    )
                                    .await;
                                }
                            }
                        );
                        checkpoint_captured = is_non_native;
                        match started {
                            Ok(h) => {
                                let pty_sess = h.pty_session();
                                let ext_sid = h.external_session_id();
                                sessions.write().await.insert(task_id.clone(), Arc::clone(&h));
                                let _ = tx.unbounded_send(RuntimeHubEvent::SessionAttached {
                                    task_id: task_id.clone(),
                                    pty_session: pty_sess,
                                    external_session_id: ext_sid,
                                });
                                Ok(h)
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Err(anyhow::anyhow!("unknown agent profile"))
                    }
                }
            };
            match handle_res {
                Ok(h) => {
                    let th_id = h.thread_id().to_string();
                    if !checkpoint_captured && h.tier() != tylos_agent::AgentTier::NativeAi {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(4),
                            tylos_agent::capture_pre_turn_checkpoint(
                                cp_root_turn,
                                cp_extra_turn,
                                task_id.clone(),
                                th_id.clone(),
                                next_turn_no,
                                &prompt,
                                &bus,
                            ),
                        )
                        .await;
                    }
                    if let Err(err) = h
                        .send_prompt_with_attachments(&prompt, &attachments)
                        .await
                    {
                        bus.emit(AgentEvent::Error {
                            task_id: task_id.clone(),
                            thread_id: th_id.clone(),
                            message: format!("{err:#}"),
                        });
                        bus.set_status(
                            task_id,
                            th_id,
                            AgentStatus::Failed,
                            Some(err.to_string()),
                        )
                        .await;
                    }
                }
                Err(err) => {
                    bus.emit(AgentEvent::Error {
                        task_id: task_id.clone(),
                        thread_id: fallback_thread_id.clone(),
                        message: format!("{err:#}"),
                    });
                    bus.set_status(
                        task_id,
                        fallback_thread_id,
                        AgentStatus::Failed,
                        Some(err.to_string()),
                    )
                    .await;
                }
            }
        });
    }

    fn respond_permission(
        &mut self,
        task_id: String,
        request_id: String,
        decision: PermissionDecision,
        _cx: &mut Context<Self>,
    ) {
        if let Some(list) = self.pending_permissions_by_task.get_mut(&task_id) {
            list.retain(|p| p.request_id != request_id);
            if list.is_empty() {
                self.pending_permissions_by_task.remove(&task_id);
            }
        }
        if self.daemon_connected {
            let client = self.ipc_client.clone();
            self.tokio_rt.spawn(async move {
                let _ = client
                    .request(DaemonRequest::RespondPermission {
                        task_id,
                        request_id,
                        decision,
                    })
                    .await;
            });
            return;
        }
        let sessions = Arc::clone(&self.in_process_sessions);
        self.tokio_rt.spawn(async move {
            if let Some(h) = sessions.read().await.get(&task_id).cloned() {
                let _ = h.respond_permission(&request_id, decision).await;
            }
        });
    }

    fn stop_task(&mut self, task_id: String, cx: &mut Context<Self>) {
        if self.daemon_connected {
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            let tid_cancel = task_id.clone();
            self.tokio_rt.spawn(async move {
                // Attempt soft turn cancel first so the live agent session stays warm for follow-ups;
                // fall back to full process stop if cancel fails.
                let cancel_ok = matches!(
                    client
                        .request(DaemonRequest::CancelTask {
                            task_id: tid_cancel,
                        })
                        .await,
                    Ok(DaemonResponse::Ok { .. })
                );
                if !cancel_ok {
                    match client.request(DaemonRequest::StopTask { task_id }).await {
                        Ok(DaemonResponse::Error { message }) => {
                            let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                        }
                        Err(err) => {
                            let _ =
                                tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                        }
                        _ => {}
                    }
                }
            });
            return;
        }
        let sessions = Arc::clone(&self.in_process_sessions);
        let bus = self.event_bus.clone();
        self.tokio_rt.spawn(async move {
            let existing = sessions.read().await.get(&task_id).cloned();
            if let Some(h) = existing {
                if h.tier() != AgentTier::ManagedPty && h.cancel().await.is_ok() {
                    bus.set_status(
                        task_id,
                        "",
                        AgentStatus::Idle,
                        Some("Cancelled by user".into()),
                    )
                    .await;
                    return;
                }
                if let Some(removed) = sessions.write().await.remove(&task_id) {
                    let _ = removed.stop().await;
                }
            }
            bus.set_status(task_id, "", AgentStatus::Exited, Some("Stopped by user".into()))
                .await;
        });
        cx.notify();
    }

    fn send_raw_pty(&self, task_id: String, bytes: Vec<u8>) {
        if self.daemon_connected {
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            self.tokio_rt.spawn(async move {
                if let Err(err) = client
                    .request(DaemonRequest::SendRawPty { task_id, bytes })
                    .await
                {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                }
            });
            return;
        }
        let sessions = Arc::clone(&self.in_process_sessions);
        self.tokio_rt.spawn(async move {
            if let Some(h) = sessions.read().await.get(&task_id).cloned() {
                let _ = h.send_raw_pty(&bytes).await;
            }
        });
    }

    fn save_task_annotations(
        &mut self,
        task_id: String,
        annotations: Vec<ReviewAnnotation>,
        cx: &mut Context<Self>,
    ) {
        if let Some((pid, task)) = self.find_task_mut(&task_id) {
            task.review_annotations = annotations.clone();
            task.updated_at_unix = unix_timestamp_secs();
            if self.daemon_connected {
                // Single writer: route annotation mutations through tylosd when connected.
                let client = self.ipc_client.clone();
                let tx = self.event_tx.clone();
                self.tokio_rt.spawn(async move {
                    if let Err(err) = client
                        .request(DaemonRequest::SaveAnnotations {
                            task_id,
                            annotations,
                        })
                        .await
                    {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                            format!("Failed to save annotations via daemon: {err}"),
                            true,
                        ));
                    }
                });
            } else {
                self.persist_project_store(&pid);
            }
            self.refresh_inbox(cx);
        }
    }

    fn refresh_task_diff(&mut self, task_id: String, _cx: &mut Context<Self>) {
        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let proj_roots = self
            .registry
            .get(&task.project_id)
            .map(|p| p.effective_roots())
            .unwrap_or_default();
        let (wt_path, base_ref, is_local_tree) = match &task.workspace_kind {
            TaskWorkspaceKind::Worktree {
                worktree_path,
                base_branch,
                ..
            } => (worktree_path.clone(), base_branch.clone(), false),
            TaskWorkspaceKind::CurrentTree => (task.repo_root.clone(), "HEAD".to_string(), true),
        };
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || -> anyhow::Result<WorktreeDiffSummary> {
                if is_local_tree && !wt_path.join(".git").exists() && proj_roots.len() > 1 {
                    let mut combined_files = Vec::new();
                    let mut total_add = 0usize;
                    let mut total_del = 0usize;
                    let mut combined_patch = String::new();
                    for root in proj_roots {
                        if !root.join(".git").exists() {
                            continue;
                        }
                        if let Ok(sub_diff) = diff_worktree_vs_base(&root, "HEAD") {
                            let prefix = root
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("repo");
                            total_add = total_add.saturating_add(sub_diff.additions);
                            total_del = total_del.saturating_add(sub_diff.deletions);
                            const MAX_COMBINED_PATCH_BYTES: usize = 256 * 1024;
                            if !sub_diff.raw_patch.is_empty()
                                && combined_patch.len() < MAX_COMBINED_PATCH_BYTES
                            {
                                if !combined_patch.is_empty() {
                                    combined_patch.push('\n');
                                }
                                let rem = MAX_COMBINED_PATCH_BYTES.saturating_sub(combined_patch.len());
                                if sub_diff.raw_patch.len() <= rem {
                                    combined_patch.push_str(&sub_diff.raw_patch);
                                } else {
                                    let mut cut = rem;
                                    while cut > 0 && !sub_diff.raw_patch.is_char_boundary(cut) {
                                        cut -= 1;
                                    }
                                    combined_patch.push_str(&sub_diff.raw_patch[..cut]);
                                }
                            }
                            for cf in sub_diff.changed_files {
                                combined_files.push(ChangedFile {
                                    path: format!("{prefix}/{}", cf.path),
                                    status: cf.status,
                                });
                            }
                        }
                    }
                    return Ok(WorktreeDiffSummary {
                        base_ref: "HEAD".to_string(),
                        files_changed: combined_files.len(),
                        additions: total_add,
                        deletions: total_del,
                        raw_patch: combined_patch,
                        changed_files: combined_files,
                    });
                }
                diff_worktree_vs_base(&wt_path, &base_ref)
            })
            .await;
            if let Ok(Ok(diff)) = res {
                let _ = tx.unbounded_send(RuntimeHubEvent::TaskDiffLoaded { task_id, diff });
            }
        });
    }

    fn generate_ai_commit_for_task(&mut self, task_id: String, cx: &mut Context<Self>) {
        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let wt_path = task.working_dir().to_path_buf();
        let fallback_msg = format!("agent: {}", task.title);
        let settings = self.settings.clone();
        let hardware = self.hardware.clone();
        let sidecar = self.sidecar.clone();
        let tx = self.event_tx.clone();

        self.review_view
            .update(cx, |r, cx| r.set_busy(Some("Generating AI commit...".into()), cx));

        self.tokio_rt.spawn(async move {
            let diff_src = match tokio::task::spawn_blocking(move || collect_diff_for_ai(&wt_path)).await {
                Ok(Ok(d)) => d,
                _ => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::CommitMessageGenerated {
                        task_id,
                        message: fallback_msg,
                    });
                    return;
                }
            };
            let req = AiCommitRequest {
                raw_diff: diff_src.raw_diff,
                untracked_files: diff_src.untracked_files,
                backend_mode: settings.backend_mode,
                ollama_url: settings.ollama_url,
                model: settings.ai_model,
                keep_alive_secs: settings.keep_alive_secs,
                style: CommitStyle::from(settings.commit_style),
                language: CommitLanguage::from(settings.commit_language),
                hardware,
            };
            let final_msg = Arc::new(std::sync::Mutex::new(None::<String>));
            let f_clone = Arc::clone(&final_msg);
            let res = generate_commit_streaming(req, &sidecar, move |ev| {
                if let AiStreamEvent::Done(msg) = ev
                    && let Ok(mut g) = f_clone.lock()
                {
                    *g = Some(msg);
                }
            })
            .await;
            let message = if res.is_ok() {
                final_msg
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(fallback_msg)
            } else {
                fallback_msg
            };
            let _ = tx.unbounded_send(RuntimeHubEvent::CommitMessageGenerated { task_id, message });
        });
    }

    fn commit_and_merge_task(
        &mut self,
        task_id: String,
        target_branch: String,
        strategy: MergeStrategy,
        commit_message: String,
        archive_after: bool,
        cx: &mut Context<Self>,
    ) {
        if self.daemon_connected {
            self.review_view
                .update(cx, |r, cx| r.set_busy(Some("Merging via daemon...".into()), cx));
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            let msg_opt = if commit_message.trim().is_empty() {
                None
            } else {
                Some(commit_message)
            };
            let target_opt = if target_branch.trim().is_empty() {
                None
            } else {
                Some(target_branch)
            };
            self.tokio_rt.spawn(async move {
                let req = DaemonRequest::MergeTask(MergeTaskParams {
                    task_id,
                    target_branch: target_opt,
                    strategy,
                    commit_message: msg_opt,
                    remove_worktree: archive_after,
                });
                match client.request(req).await {
                    Ok(DaemonResponse::TaskMerged {
                        task_id,
                        merged_sha,
                        target_branch,
                    }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::WorktreeMerged {
                            task_id,
                            sha: merged_sha,
                            target_branch,
                            archived: archive_after,
                        });
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                    }
                    _ => {}
                }
            });
            return;
        }

        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let TaskWorkspaceKind::Worktree {
            worktree_path,
            branch,
            ..
        } = &task.workspace_kind
        else {
            return;
        };
        let repo_root = task.repo_root.clone();
        let wt_path = worktree_path.clone();
        let wt_branch = branch.clone();
        let msg = if commit_message.trim().is_empty() {
            format!("agent: {}", task.title)
        } else {
            commit_message
        };

        self.review_view
            .update(cx, |r, cx| r.set_busy(Some("Committing & merging...".into()), cx));

        let tx = self.event_tx.clone();
        let sessions = Arc::clone(&self.in_process_sessions);
        let tid = task_id.clone();

        self.tokio_rt.spawn(async move {
            if let Some(h) = sessions.write().await.remove(&tid) {
                let _ = h.stop().await;
            }
            let target_clone = target_branch.clone();
            let res = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
                let status = worktree_status_summary(&wt_path, None)?;
                if status.dirty_files > 0 {
                    tylos_git::stage_all_safe_for_agent(&wt_path)?;
                    if tylos_git::has_staged_changes(&wt_path)? {
                        tylos_git::commit(&wt_path, &msg)?;
                    }
                }
                let sha = merge_worktree_branch(
                    &repo_root,
                    &wt_branch,
                    &target_clone,
                    strategy,
                    Some(&msg),
                )?;
                if archive_after {
                    remove_worktree(&repo_root, &wt_path, true, Some(&wt_branch))?;
                    let _ = prune_worktrees(&repo_root);
                }
                Ok(sha)
            })
            .await;

            match res {
                Ok(Ok(sha)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::WorktreeMerged {
                        task_id: tid,
                        sha,
                        target_branch,
                        archived: archive_after,
                    });
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Merge failed: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Merge panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    fn request_archive_worktree_confirm(&mut self, task_id: String, cx: &mut Context<Self>) {
        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let TaskWorkspaceKind::Worktree {
            worktree_path,
            branch,
            ..
        } = &task.workspace_kind
        else {
            return;
        };
        self.pending_archive_confirm = Some((task_id, branch.clone(), worktree_path.clone()));
        cx.notify();
    }

    fn archive_task_worktree(&mut self, task_id: String, cx: &mut Context<Self>) {
        if self.daemon_connected {
            self.review_view
                .update(cx, |r, cx| r.set_busy(Some("Archiving via daemon...".into()), cx));
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            let tid = task_id.clone();
            self.tokio_rt.spawn(async move {
                match client.request(DaemonRequest::ArchiveTask { task_id: tid.clone() }).await {
                    Ok(DaemonResponse::Ok { .. }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::WorktreeArchived { task_id: tid });
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                    }
                    _ => {}
                }
            });
            return;
        }

        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let TaskWorkspaceKind::Worktree {
            worktree_path,
            branch,
            ..
        } = &task.workspace_kind
        else {
            return;
        };
        let repo_root = task.repo_root.clone();
        let wt_path = worktree_path.clone();
        let wt_branch = branch.clone();
        let tx = self.event_tx.clone();
        let sessions = Arc::clone(&self.in_process_sessions);

        self.review_view
            .update(cx, |r, cx| r.set_busy(Some("Archiving worktree...".into()), cx));

        self.tokio_rt.spawn(async move {
            if let Some(h) = sessions.write().await.remove(&task_id) {
                let _ = h.stop().await;
            }
            let res = tokio::task::spawn_blocking(move || {
                remove_worktree(&repo_root, &wt_path, true, Some(&wt_branch))?;
                let _ = prune_worktrees(&repo_root);
                Ok::<(), anyhow::Error>(())
            })
            .await;
            match res {
                Ok(Ok(())) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::WorktreeArchived { task_id });
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Archive worktree failed: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Archive panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    fn launch_fan_out_run(
        &mut self,
        prompt: String,
        base_branch: String,
        profile_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.selected_project().cloned() else {
            if let Some(ref cb) = self.on_notice {
                cb("Select a project before launching Fan-out.".to_string(), true, cx);
            }
            return;
        };
        let profiles: Vec<_> = profile_ids
            .iter()
            .filter_map(|id| self.agent_registry.get(id).cloned())
            .collect();
        if profiles.is_empty() {
            return;
        }

        let project_cfg = ProjectConfig::load_for_project(&proj.root_path).unwrap_or_default();
        let opts = FanOutLaunchOptions {
            worktree_root_mode: self.settings.worktree_root_mode,
            setup: WorktreeSetupOptions {
                copy_env_files: project_cfg.worktree_setup.copy_env_files,
                junction_heavy_dirs: project_cfg.worktree_setup.junction_heavy_dirs,
                heavy_dir_names: project_cfg.worktree_setup.heavy_dir_names,
                custom_hook_cmd: project_cfg.worktree_setup.setup_command,
            },
            mcp_servers: self
                .settings
                .mcp_servers
                .iter()
                .filter(|s| s.enabled)
                .cloned()
                .collect(),
            sidecar: Some(self.sidecar.clone()),
            hardware: Some(self.hardware.clone()),
            permission_policy: self.settings.permission_policy.clone(),
            lsp_manager: if self.settings.lsp_enabled {
                Some(Arc::clone(&self.lsp_manager))
            } else {
                None
            },
            diagnostics_cache: if self.settings.lsp_enabled {
                Some(Arc::clone(&self.diagnostics_cache))
            } else {
                None
            },
            model_override: None,
        };

        let tx = self.event_tx.clone();
        let bus = self.event_bus.clone();
        let run_slot = Arc::clone(&self.fan_out_run);
        let root = proj.root_path.clone();

        self.tokio_rt.spawn(async move {
            match launch_fan_out(&root, &base_branch, &prompt, &profiles, bus, opts).await {
                Ok(run) => {
                    let gid = run.group_id.clone();
                    let infos = run.branch_infos();
                    *run_slot.lock().await = Some(run);
                    let _ = tx.unbounded_send(RuntimeHubEvent::FanOutLaunched {
                        group_id: gid,
                        branches: infos,
                    });
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Fan-out failed: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    fn compare_fan_out_branches(&self, branches: Vec<tylos_agent::FanOutBranchInfo>) {
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || compare_fan_out_diffs(&branches)).await;
            match res {
                Ok(Ok(diffs)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::FanOutDiffsCompared(diffs));
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Compare diffs failed: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Compare panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    fn pick_fan_out_winner_branch(
        &self,
        winner_branch: String,
        strategy: MergeStrategy,
        target_branch: String,
        _cx: &mut Context<Self>,
    ) {
        let run_slot = Arc::clone(&self.fan_out_run);
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            let run_opt = run_slot.lock().await.take();
            if let Some(run) = run_opt {
                run.stop_all().await;
                let infos = run.branch_infos();
                let root = run.repo_root.clone();
                let wb = winner_branch.clone();
                let tb = target_branch.clone();
                let res = tokio::task::spawn_blocking(move || {
                    pick_fan_out_winner(&root, &tb, &wb, &infos, strategy, None, true)
                })
                .await;
                match res {
                    Ok(Ok(outcome)) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::FanOutWinnerMerged {
                            winner_branch: outcome.winner_branch,
                            sha: outcome.merged_sha,
                        });
                    }
                    Ok(Err(err)) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                            format!("Winner merge failed: {err}"),
                            true,
                        ));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                            format!("Winner merge panicked: {err}"),
                            true,
                        ));
                    }
                }
            }
        });
    }

    fn handle_runtime_event(
        &mut self,
        ev: RuntimeHubEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            RuntimeHubEvent::Agent(agent_ev) => {
                let task_id = agent_ev.task_id().to_string();
                let thread_id = agent_ev.thread_id().to_string();
                let now = unix_timestamp_secs();

                // Update isolated ChatView directly when viewing this task
                self.chat_view
                    .update(cx, |chat, cx| chat.apply_agent_event(&agent_ev, cx));

                // Update persisted TaskStore & Inbox only when meaningful status/turn events happen
                let mut should_refresh_inbox = false;
                let mut should_refresh_diff = false;
                let mut persist_pid: Option<String> = None;

                match &agent_ev {
                    AgentEvent::StatusChanged { status, .. } => {
                        self.live_statuses.insert(task_id.clone(), *status);
                        if *status != AgentStatus::WaitingForInput {
                            self.pending_permissions_by_task.remove(&task_id);
                        }
                        if matches!(status, AgentStatus::Exited | AgentStatus::Failed) {
                            let sessions = Arc::clone(&self.in_process_sessions);
                            let tid_prune = task_id.clone();
                            self.tokio_rt.spawn(async move {
                                sessions.write().await.remove(&tid_prune);
                            });
                        }
                    }
                    AgentEvent::PermissionRequired {
                        request_id,
                        tool_name,
                        description,
                        arguments_json,
                        ..
                    } => {
                        self.live_statuses
                            .insert(task_id.clone(), AgentStatus::WaitingForInput);
                        let list = self
                            .pending_permissions_by_task
                            .entry(task_id.clone())
                            .or_default();
                        if !list.iter().any(|p| p.request_id == *request_id) {
                            list.push(PendingPermissionPrompt {
                                request_id: request_id.clone(),
                                tool_name: tool_name.clone(),
                                description: description.clone(),
                                arguments_json: arguments_json.clone(),
                            });
                        }
                    }
                    _ => {}
                }

                let notifications_enabled = self.settings.notifications_enabled;
                if let Some((pid, task)) = self.find_task_mut(&task_id) {
                    match &agent_ev {
                        AgentEvent::StatusChanged { status, reason, .. } => {
                            task.status = match status {
                                AgentStatus::Working => PersistedTaskStatus::Running,
                                AgentStatus::WaitingForInput => PersistedTaskStatus::WaitingForInput,
                                AgentStatus::Idle => {
                                    if task.diff_additions + task.diff_deletions > 0 {
                                        PersistedTaskStatus::ReadyForReview
                                    } else {
                                        PersistedTaskStatus::Idle
                                    }
                                }
                                AgentStatus::Exited => PersistedTaskStatus::Exited,
                                AgentStatus::Failed => PersistedTaskStatus::Failed,
                            };
                            if let Some(r) = reason {
                                task.status_note = Some(r.clone());
                            }
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                            should_refresh_inbox = true;
                        }
                        AgentEvent::ThinkingDelta { delta, .. } => {
                            if let Some(m) = ensure_last_assistant_msg(task, &thread_id, now) {
                                m.thinking.get_or_insert_with(String::new).push_str(delta);
                            }
                        }
                        AgentEvent::MarkdownDelta { delta, .. } => {
                            if let Some(m) = ensure_last_assistant_msg(task, &thread_id, now) {
                                m.content.push_str(delta);
                            }
                        }
                        AgentEvent::ToolCallUpdate {
                            tool_call_id,
                            name,
                            arguments_json,
                            status,
                            output,
                            ..
                        } => {
                            if let Some(m) = ensure_last_assistant_msg(task, &thread_id, now) {
                                let status_str = match status {
                                    tylos_agent::ToolCallStatus::Pending => "pending",
                                    tylos_agent::ToolCallStatus::Running => "running",
                                    tylos_agent::ToolCallStatus::Completed => "completed",
                                    tylos_agent::ToolCallStatus::Failed => "failed",
                                };
                                if let Some(tc) =
                                    m.tool_calls.iter_mut().find(|c| c.id == *tool_call_id)
                                {
                                    tc.status = status_str.to_string();
                                    if output.is_some() {
                                        tc.output = output.clone();
                                    }
                                } else {
                                    m.tool_calls.push(PersistedToolCall {
                                        id: tool_call_id.clone(),
                                        name: name.clone(),
                                        arguments_json: arguments_json.clone(),
                                        status: status_str.to_string(),
                                        output: output.clone(),
                                    });
                                }
                            }
                            if matches!(
                                status,
                                tylos_agent::ToolCallStatus::Completed
                                    | tylos_agent::ToolCallStatus::Failed
                            ) {
                                persist_pid = Some(pid);
                            }
                        }
                        AgentEvent::PermissionRequired { tool_name, .. } => {
                            task.status = PersistedTaskStatus::WaitingForInput;
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                            should_refresh_inbox = true;
                            crate::terminal_panel::notify_agent_attention_sound();
                            if notifications_enabled {
                                send_os_notification(
                                    &format!("Tylos: {} needs approval", task.title),
                                    &format!("Agent requested permission to run `{tool_name}`."),
                                );
                            }
                        }
                        AgentEvent::TurnCompleted { summary, .. } => {
                            if let Some(s) = summary
                                && !s.trim().is_empty()
                            {
                                task.status_note = Some(s.clone());
                            }
                            if task.status == PersistedTaskStatus::Running {
                                task.status = PersistedTaskStatus::Idle;
                            }
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                            should_refresh_inbox = true;
                            should_refresh_diff = true;
                            crate::terminal_panel::notify_agent_attention_sound();
                            if notifications_enabled {
                                send_os_notification(
                                    &format!("Tylos: {} finished", task.title),
                                    summary.as_deref().unwrap_or("Coding agent completed its turn."),
                                );
                            }
                        }
                        AgentEvent::UsageUpdated {
                            input_tokens,
                            cached_input_tokens,
                            output_tokens,
                            estimated_cost_micros_usd,
                            ..
                        } => {
                            task.token_usage.input_tokens =
                                task.token_usage.input_tokens.saturating_add(*input_tokens);
                            task.token_usage.cache_read_tokens = task
                                .token_usage
                                .cache_read_tokens
                                .saturating_add(*cached_input_tokens);
                            task.token_usage.output_tokens =
                                task.token_usage.output_tokens.saturating_add(*output_tokens);
                            task.token_usage.estimated_cost_micros_usd = task
                                .token_usage
                                .estimated_cost_micros_usd
                                .saturating_add(*estimated_cost_micros_usd);
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                        }
                        AgentEvent::PlanUpdated { steps, .. } => {
                            task.plan_steps = steps.clone();
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                            should_refresh_inbox = true;
                        }
                        AgentEvent::ArtifactCreated { artifact, .. } => {
                            task.artifacts.push(artifact.clone());
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                            should_refresh_inbox = true;
                        }
                        AgentEvent::CheckpointCreated { checkpoint, .. } => {
                            task.checkpoints.push(checkpoint.clone());
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                        }
                        AgentEvent::Error { message, .. } => {
                            task.status_note = Some(message.clone());
                            task.updated_at_unix = now;
                            persist_pid = Some(pid);
                            should_refresh_inbox = true;
                        }
                        AgentEvent::PtyOutputUpdated { .. } => {}
                    }
                }

                if !self.daemon_connected
                    && let Some(pid) = persist_pid
                {
                    self.persist_project_store(&pid);
                }
                if should_refresh_inbox {
                    self.refresh_inbox(cx);
                    cx.notify();
                }
                if should_refresh_diff {
                    self.refresh_task_diff(task_id.clone(), cx);
                }
                // Automatic Account Failover when an agent hits a rate limit / quota error.
                if let AgentEvent::Error { ref message, .. } = agent_ev
                    && detect_rate_limit_error(message).is_some()
                    && self.settings.auto_switch_accounts
                    && let Some((_, task)) = self.find_task(&task_id)
                    && let Some(prov) = AgentAccountProvider::from_profile_id(&task.agent_profile_id)
                    && let Some(next_acct_opt) =
                        pick_next_failover_account(&self.settings, &self.account_quotas, prov)
                {
                    let (next_id, next_label) = match next_acct_opt {
                        Some(a) => (Some(a.id.clone()), a.label.clone()),
                        None => (None, "System Default".to_string()),
                    };
                    if let Some(ref switch_cb) = self.on_switch_account {
                        switch_cb(prov, next_id, cx);
                    }
                    if let Some(ref notice_cb) = self.on_notice {
                        notice_cb(
                            format!(
                                "Rate limit hit — auto-switched {} to '{next_label}'. Click Retry to continue.",
                                prov.display_name()
                            ),
                            false,
                            cx,
                        );
                    }
                }
                if matches!(agent_ev, AgentEvent::TurnCompleted { .. })
                    && let Some(ref cb) = self.on_refresh_quotas
                {
                    cb(cx);
                }
                // Auto-dispatch next queued follow-up prompt once the active turn completes.
                if matches!(agent_ev, AgentEvent::TurnCompleted { .. })
                    && self.selected_task_id.as_deref() == Some(task_id.as_str())
                    && let Some((next_prompt, next_attachments, prof_id, use_wt)) = self
                        .chat_view
                        .update(cx, |c, cx| c.take_next_queued_prompt(cx))
                {
                    self.send_or_start_prompt(
                        next_prompt,
                        next_attachments,
                        prof_id,
                        use_wt,
                        window,
                        cx,
                    );
                }
            }
            RuntimeHubEvent::DaemonConnected(connected, label) => {
                self.daemon_connected = connected;
                self.daemon_status_label = label;
                if connected {
                    self.reload_all_stores(window, cx);
                }
                cx.notify();
            }
            RuntimeHubEvent::DaemonTaskStarted(summary) => {
                let pid = summary.project_id.clone();
                let tid = summary.id.clone();
                self.upsert_task_summary(&summary);
                self.selected_project_id = Some(pid);
                self.selected_task_id = Some(tid);
                self.center_tab = AgentHubCenterTab::Chat;
                self.refresh_inbox(cx);
                self.sync_selected_task_to_children(window, cx);
                cx.notify();
            }
            RuntimeHubEvent::DaemonTaskUpdated(summary) => {
                let tid = summary.id.clone();
                let prev_diff = self
                    .find_task(&tid)
                    .map(|(_, t)| (t.diff_additions, t.diff_deletions));
                self.upsert_task_summary(&summary);
                self.refresh_inbox(cx);
                if self.selected_task_id.as_deref() == Some(tid.as_str())
                    && prev_diff != Some((summary.diff_additions, summary.diff_deletions))
                {
                    self.refresh_task_diff(tid, cx);
                }
                cx.notify();
            }
            RuntimeHubEvent::DaemonTaskHydrated {
                task,
                live_status,
                pending_permissions,
            } => {
                let task_id = task.id.clone();
                let project_id = task.project_id.clone();
                if let Some(live) = live_status {
                    self.live_statuses.insert(task_id.clone(), live);
                }
                if pending_permissions.is_empty() {
                    self.pending_permissions_by_task.remove(&task_id);
                } else {
                    self.pending_permissions_by_task.insert(
                        task_id.clone(),
                        pending_permissions
                            .into_iter()
                            .map(|p| PendingPermissionPrompt {
                                request_id: p.request_id,
                                tool_name: p.tool_name,
                                description: p.description,
                                arguments_json: p.arguments_json,
                            })
                            .collect(),
                    );
                }
                let store = self
                    .stores
                    .entry(project_id.clone())
                    .or_insert_with(|| AgentTaskStore {
                        project_id,
                        tasks: Vec::new(),
                    });
                store.upsert_task(*task);
                self.refresh_inbox(cx);
                if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
                    let task_opt = self.selected_task().cloned();
                    let live = self.live_statuses.get(&task_id).copied();
                    let pending = self
                        .pending_permissions_by_task
                        .get(&task_id)
                        .cloned()
                        .unwrap_or_default();
                    self.chat_view.update(cx, |chat, cx| {
                        chat.load_task_record(
                            task_opt.as_ref(),
                            live,
                            None,
                            Vec::new(),
                            pending,
                            cx,
                        );
                    });
                    if let Some(t) = task_opt {
                        let (wt_path, branch, base) = match &t.workspace_kind {
                            TaskWorkspaceKind::Worktree {
                                worktree_path,
                                branch,
                                base_branch,
                            } => (
                                Some(worktree_path.clone()),
                                Some(branch.clone()),
                                base_branch.clone(),
                            ),
                            TaskWorkspaceKind::CurrentTree => {
                                (Some(t.repo_root.clone()), None, "main".to_string())
                            }
                        };
                        let diff_opt = self.cached_diffs.get(&t.id).cloned();
                        self.review_view.update(cx, |rev, cx| {
                            rev.load_task_review(
                                Some(t.id.clone()),
                                t.title.clone(),
                                wt_path,
                                branch,
                                base,
                                t.review_annotations.clone(),
                                diff_opt,
                                window,
                                cx,
                            );
                        });
                    }
                }
                cx.notify();
            }
            RuntimeHubEvent::InProcessTaskReady(record) => {
                let pid = record.project_id.clone();
                let tid = record.id.clone();
                let store = self
                    .stores
                    .entry(pid.clone())
                    .or_insert_with(|| AgentTaskStore {
                        project_id: pid.clone(),
                        tasks: Vec::new(),
                    });
                store.upsert_task(record);
                if !self.daemon_connected {
                    self.persist_project_store(&pid);
                }
                self.selected_project_id = Some(pid);
                self.selected_task_id = Some(tid.clone());
                self.live_statuses.insert(tid, AgentStatus::Working);
                self.refresh_inbox(cx);
                self.sync_selected_task_to_children(window, cx);
                cx.notify();
            }
            RuntimeHubEvent::StartTaskFailed(msg) => {
                self.chat_view.update(cx, |chat, cx| {
                    chat.mark_start_failed(&msg, cx);
                });
                if let Some(ref cb) = self.on_notice {
                    cb(msg, true, cx);
                }
            }
            RuntimeHubEvent::SessionAttached {
                task_id,
                pty_session,
                external_session_id,
            } => {
                if let Some(ext_sid) = external_session_id
                    && let Some((pid, task)) = self.find_task_mut(&task_id)
                {
                    if let Some(thread) = task.threads.last_mut() {
                        thread.external_session_id = Some(ext_sid);
                    }
                    if !self.daemon_connected {
                        self.persist_project_store(&pid);
                    }
                }
                self.chat_view.update(cx, |chat, cx| {
                    chat.attach_pty_session(&task_id, pty_session, cx);
                });
            }
            RuntimeHubEvent::TaskDiffLoaded { task_id, diff } => {
                self.cached_diffs.insert(task_id.clone(), diff.clone());
                if let Some((pid, task)) = self.find_task_mut(&task_id) {
                    task.diff_additions = diff.additions;
                    task.diff_deletions = diff.deletions;
                    if diff.files_changed > 0
                        && matches!(
                            task.status,
                            PersistedTaskStatus::Idle | PersistedTaskStatus::Completed
                        )
                    {
                        task.status = PersistedTaskStatus::ReadyForReview;
                    }
                    if !self.daemon_connected {
                        self.persist_project_store(&pid);
                    }
                }
                if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
                    let chat_files = self
                        .find_task(&task_id)
                        .map(|(_, t)| self.build_chat_changed_files(t, &diff))
                        .unwrap_or_default();
                    let adds = diff.additions;
                    let dels = diff.deletions;
                    self.chat_view.update(cx, |chat, cx| {
                        chat.set_changed_files(chat_files, adds, dels, cx);
                    });
                    if self.center_tab == AgentHubCenterTab::Review {
                        self.review_view
                            .update(cx, |rev, cx| rev.apply_diff_summary(Some(diff), cx));
                    }
                }
                self.refresh_inbox(cx);
                cx.notify();
            }
            RuntimeHubEvent::CommitMessageGenerated { task_id, message } => {
                self.review_view.update(cx, |rev, cx| {
                    rev.set_busy(None, cx);
                    if rev.task_id.as_deref() == Some(task_id.as_str()) {
                        rev.set_commit_message(message, window, cx);
                    }
                });
            }
            RuntimeHubEvent::WorktreeMerged {
                task_id,
                sha,
                target_branch,
                archived,
            } => {
                if let Some((pid, task)) = self.find_task_mut(&task_id) {
                    task.status = if archived {
                        PersistedTaskStatus::Merged
                    } else {
                        PersistedTaskStatus::Completed
                    };
                    task.status_note = Some(format!("Merged ({sha}) into {target_branch}"));
                    task.updated_at_unix = unix_timestamp_secs();
                    if !self.daemon_connected {
                        self.persist_project_store(&pid);
                    }
                }
                if archived {
                    self.cached_diffs.remove(&task_id);
                    self.live_statuses.remove(&task_id);
                    self.pending_permissions_by_task.remove(&task_id);
                }
                self.review_view
                    .update(cx, |rev, cx| rev.set_busy(None, cx));
                self.refresh_inbox(cx);
                if let Some(ref cb) = self.on_notice {
                    cb(
                        format!("Merged worktree ({sha}) into {target_branch}"),
                        false,
                        cx,
                    );
                }
                cx.notify();
            }
            RuntimeHubEvent::WorktreeArchived { task_id } => {
                if let Some((pid, task)) = self.find_task_mut(&task_id) {
                    task.status = PersistedTaskStatus::Archived;
                    task.status_note = Some("Worktree archived".to_string());
                    task.updated_at_unix = unix_timestamp_secs();
                    if !self.daemon_connected {
                        self.persist_project_store(&pid);
                    }
                }
                self.cached_diffs.remove(&task_id);
                self.live_statuses.remove(&task_id);
                self.pending_permissions_by_task.remove(&task_id);
                self.review_view
                    .update(cx, |rev, cx| rev.set_busy(None, cx));
                self.refresh_inbox(cx);
                if let Some(ref cb) = self.on_notice {
                    cb("Worktree archived".to_string(), false, cx);
                }
                cx.notify();
            }
            RuntimeHubEvent::FanOutLaunched { group_id, branches } => {
                self.review_view
                    .update(cx, |rev, cx| rev.set_fan_out_branches(group_id, branches, cx));
                cx.notify();
            }
            RuntimeHubEvent::FanOutDiffsCompared(diffs) => {
                self.review_view
                    .update(cx, |rev, cx| rev.set_fan_out_diffs(diffs, cx));
                cx.notify();
            }
            RuntimeHubEvent::FanOutWinnerMerged { winner_branch, sha } => {
                self.review_view
                    .update(cx, |rev, cx| rev.clear_fan_out(cx));
                if let Some(ref cb) = self.on_notice {
                    cb(
                        format!("Merged winner '{winner_branch}' ({sha}) and cleaned up loser worktrees"),
                        false,
                        cx,
                    );
                }
                self.refresh_inbox(cx);
                cx.notify();
            }
            RuntimeHubEvent::VerificationFinished { task_id, summary } => {
                let passed = summary.passed;
                if let Some((pid, task)) = self.find_task_mut(&task_id) {
                    task.verification = Some(summary.clone());
                    task.updated_at_unix = unix_timestamp_secs();
                    if !self.daemon_connected {
                        self.persist_project_store(&pid);
                    }
                }
                if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
                    let pr_url = self.selected_task().and_then(|t| t.pr_url.clone());
                    self.review_view.update(cx, |r, cx| {
                        r.set_busy(None, cx);
                        r.set_task_metadata(Some(passed), pr_url, cx);
                    });
                }
                if let Some(ref cb) = self.on_notice {
                    cb(
                        if passed {
                            format!("Verification passed (`{}`)", summary.command)
                        } else {
                            format!("Verification failed (`{}`)", summary.command)
                        },
                        !passed,
                        cx,
                    );
                }
                cx.notify();
            }
            RuntimeHubEvent::PrCreated { task_id, url } => {
                if let Some((pid, task)) = self.find_task_mut(&task_id) {
                    task.pr_url = Some(url.clone());
                    task.updated_at_unix = unix_timestamp_secs();
                    if self.daemon_connected {
                        let client = self.ipc_client.clone();
                        let tid = task_id.clone();
                        let u = url.clone();
                        self.tokio_rt.spawn(async move {
                            let _ = client
                                .request(DaemonRequest::SetPrUrl {
                                    task_id: tid,
                                    pr_url: u,
                                })
                                .await;
                        });
                    } else {
                        self.persist_project_store(&pid);
                    }
                }
                if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
                    let v = self
                        .selected_task()
                        .and_then(|t| t.verification.as_ref().map(|x| x.passed));
                    self.review_view.update(cx, |r, cx| {
                        r.set_busy(None, cx);
                        r.set_task_metadata(v, Some(url.clone()), cx);
                    });
                } else {
                    self.review_view.update(cx, |r, cx| r.set_busy(None, cx));
                }
                if let Some(ref cb) = self.on_notice {
                    cb(format!("Pull Request created: {url}"), false, cx);
                }
                cx.notify();
            }
            RuntimeHubEvent::CheckpointRestored { task_id } => {
                self.refresh_task_diff(task_id.clone(), cx);
                if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
                    if self.daemon_connected {
                        let client = self.ipc_client.clone();
                        let tx = self.event_tx.clone();
                        let tid = task_id.clone();
                        self.tokio_rt.spawn(async move {
                            if let Ok(DaemonResponse::TaskDetail {
                                task,
                                live_status,
                                pending_permissions,
                            }) = client.request(DaemonRequest::GetTask { task_id: tid }).await
                            {
                                let _ = tx.unbounded_send(RuntimeHubEvent::DaemonTaskHydrated {
                                    task,
                                    live_status,
                                    pending_permissions,
                                });
                            }
                        });
                    } else {
                        self.sync_selected_task_to_children(window, cx);
                    }
                }
                if let Some(ref cb) = self.on_notice {
                    cb("Rewound working tree & chat history to checkpoint".to_string(), false, cx);
                }
                cx.notify();
            }
            RuntimeHubEvent::PrChecksResult { task_id, output } => {
                self.review_view.update(cx, |rev, cx| {
                    rev.set_busy(None, cx);
                    if rev.task_id.as_deref() == Some(task_id.as_str()) {
                        rev.set_pr_checks_output(Some(output), cx);
                    }
                });
                cx.notify();
            }
            RuntimeHubEvent::CompactFallbackPrompt { task_id } => {
                let profile = self
                    .find_task(&task_id)
                    .map(|(_, t)| t.agent_profile_id.clone())
                    .unwrap_or_else(|| self.settings.default_agent_profile.clone());
                self.send_prompt_to_existing_task(
                    task_id,
                    "Produce a crisp summary of everything accomplished so far, remaining work, and key file paths so the session context stays compact.".to_string(),
                    Vec::new(),
                    profile,
                    window,
                    cx,
                );
            }
            RuntimeHubEvent::ProfilesRefreshed(choices) => {
                let resolved_default = resolve_preferred_default_profile(
                    &self.settings.default_agent_profile,
                    &choices,
                    &self.agent_registry,
                );
                self.chat_view.update(cx, |c, cx| {
                    c.set_profiles(choices, None, cx);
                    c.set_default_profile_id(resolved_default, cx);
                });
                cx.notify();
            }
            RuntimeHubEvent::ExternalTranscriptResynced {
                project_id,
                task_id,
                transcript,
                silent,
            } => {
                if let Some(proj) = self.registry.get(&project_id).cloned() {
                    let art_count = transcript.artifacts.len();
                    let plan_count = transcript.plan_steps.len();
                    let active_profile_id = self.chat_view.read(cx).selected_profile_id.clone();
                    let (_, _, msg_count, title) = self.upsert_external_transcript_record(
                        &proj,
                        *transcript,
                        true,
                        &active_profile_id,
                    );
                    self.persist_project_store(&project_id);
                    if self.selected_task_id.as_deref() == Some(task_id.as_str()) {
                        self.sync_selected_task_to_children(window, cx);
                    }
                    self.sync_recent_tasks_to_chat(cx);
                    self.refresh_inbox(cx);
                    if !silent
                        && let Some(ref cb) = self.on_notice
                    {
                        let mut parts = vec![format!("{msg_count} messages")];
                        if art_count > 0 {
                            parts.push(format!("{art_count} artifact(s)"));
                        }
                        if plan_count > 0 {
                            parts.push(format!("{plan_count} plan steps"));
                        }
                        cb(format!("Synced '{title}' ({})", parts.join(", ")), false, cx);
                    }
                    cx.notify();
                }
            }
            RuntimeHubEvent::SideChatReplied(reply) => {
                self.chat_view
                    .update(cx, |c, cx| c.receive_side_chat_reply(reply, cx));
                cx.notify();
            }
            RuntimeHubEvent::Notice(msg, is_err) => {
                self.review_view.update(cx, |rev, cx| {
                    rev.set_busy(None, cx);
                    if is_err {
                        rev.set_fan_out_running(false, cx);
                    }
                });
                if let Some(ref cb) = self.on_notice {
                    cb(msg, is_err, cx);
                }
            }
        }
    }

    fn upsert_task_summary(&mut self, summary: &TaskSummary) {
        if self.registry.get(&summary.project_id).is_none() {
            self.registry.projects.push(ProjectEntry {
                id: summary.project_id.clone(),
                name: summary.project_name.clone(),
                root_path: summary.repo_root.clone(),
                workspace_file: None,
                workspace_roots: vec![summary.repo_root.clone()],
                last_opened_unix: summary.updated_at_unix,
            });
        }
        if let Some(live) = summary.live_status {
            self.live_statuses.insert(summary.id.clone(), live);
        }
        if summary.status != PersistedTaskStatus::WaitingForInput
            && summary.live_status != Some(AgentStatus::WaitingForInput)
        {
            self.pending_permissions_by_task.remove(&summary.id);
        }

        let store = self
            .stores
            .entry(summary.project_id.clone())
            .or_insert_with(|| AgentTaskStore {
                project_id: summary.project_id.clone(),
                tasks: Vec::new(),
            });

        if let Some(existing) = store.find_task_mut(&summary.id) {
            existing.title = summary.title.clone();
            existing.status = summary.status;
            existing.status_note = summary.status_note.clone();
            existing.workspace_kind = summary.workspace_kind.clone();
            existing.diff_additions = summary.diff_additions;
            existing.diff_deletions = summary.diff_deletions;
            existing.updated_at_unix = summary.updated_at_unix;
            if let Some(ref th_id) = summary.active_thread_id
                && !existing.threads.iter().any(|t| t.id == *th_id)
            {
                existing.threads.push(AgentThreadRecord {
                    id: th_id.clone(),
                    title: "Main thread".to_string(),
                    mode: AgentThreadMode::Chat,
                    session_log_id: summary.session_log_id.clone(),
                    external_session_id: None,
                    messages: Vec::new(),
                    created_at_unix: summary.created_at_unix,
                    updated_at_unix: summary.updated_at_unix,
                });
            }
        } else {
            let mut threads = Vec::new();
            if let Some(ref th_id) = summary.active_thread_id {
                let mut messages = Vec::new();
                if !summary.prompt.trim().is_empty() {
                    messages.push(PersistedMessage {
                        id: format!("msg-{}-1", summary.created_at_unix),
                        role: PersistedMessageRole::User,
                        content: summary.prompt.clone(),
                        thinking: None,
                        tool_calls: Vec::new(),
                        attachments: Vec::new(),
                        timestamp_unix: summary.created_at_unix,
                    });
                }
                threads.push(AgentThreadRecord {
                    id: th_id.clone(),
                    title: "Main thread".to_string(),
                    mode: AgentThreadMode::Chat,
                    session_log_id: summary.session_log_id.clone(),
                    external_session_id: None,
                    messages,
                    created_at_unix: summary.created_at_unix,
                    updated_at_unix: summary.updated_at_unix,
                });
            }
            store.upsert_task(AgentTaskRecord {
                id: summary.id.clone(),
                project_id: summary.project_id.clone(),
                repo_root: summary.repo_root.clone(),
                title: summary.title.clone(),
                prompt: summary.prompt.clone(),
                agent_profile_id: summary.agent_profile_id.clone(),
                workspace_kind: summary.workspace_kind.clone(),
                status: summary.status,
                status_note: summary.status_note.clone(),
                fan_out_group_id: None,
                threads,
                review_annotations: Vec::new(),
                diff_additions: summary.diff_additions,
                diff_deletions: summary.diff_deletions,
                created_at_unix: summary.created_at_unix,
                updated_at_unix: summary.updated_at_unix,
                ..Default::default()
            });
        }
    }

    /// Prefills the Agent Chat composer (or sends immediately) from an IDE action
    /// such as "Add Selection to Chat", "Fix with AI", or "Resolve Conflict with AI".
    pub fn rewind_task_checkpoint(
        &mut self,
        task_id: String,
        checkpoint_id: String,
        _cx: &mut Context<Self>,
    ) {
        if self.daemon_connected {
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            let tid = task_id.clone();
            self.tokio_rt.spawn(async move {
                match client
                    .request(DaemonRequest::RewindCheckpoint {
                        task_id: tid.clone(),
                        checkpoint_id,
                    })
                    .await
                {
                    Ok(DaemonResponse::Ok { .. }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::CheckpointRestored {
                            task_id: tid,
                        });
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                    }
                    _ => {}
                }
            });
            return;
        }

        let Some((pid, task)) = self.find_task(&task_id) else {
            return;
        };
        let Some(cp) = task.checkpoints.iter().find(|c| c.id == checkpoint_id) else {
            return;
        };
        let wd = task.working_dir().to_path_buf();
        let sha = cp.tree_sha.clone();
        let cp_created = cp.created_at_unix;
        let cp_label = cp.label.clone();
        let pid_owned = pid.to_string();

        // Trim persisted conversation turns created after the checkpoint so chat matches files.
        let now = unix_timestamp_secs();
        if let Some(store) = self.stores.get_mut(&pid_owned)
            && let Some(task_mut) = store.find_task_mut(&task_id)
        {
            if let Some(thread) = task_mut.threads.first_mut() {
                if cp_created > 0 {
                    thread.messages.retain(|m| m.timestamp_unix <= cp_created);
                }
                thread.messages.push(PersistedMessage {
                    id: format!("rewind-{now}"),
                    role: PersistedMessageRole::System,
                    content: format!(
                        "[Rewound workspace files and conversation history to checkpoint '{cp_label}']"
                    ),
                    thinking: None,
                    tool_calls: Vec::new(),
                    attachments: Vec::new(),
                    timestamp_unix: now,
                });
                thread.updated_at_unix = now;
            }
            task_mut.checkpoints.retain(|c| c.created_at_unix <= cp_created);
            task_mut.updated_at_unix = now;
            self.persist_project_store(&pid_owned);
        }

        let tx = self.event_tx.clone();
        let tid_done = task_id.clone();
        self.tokio_rt.spawn(async move {
            let res =
                tokio::task::spawn_blocking(move || tylos_git::restore_checkpoint(&wd, &sha)).await;
            match res {
                Ok(Ok(())) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::CheckpointRestored {
                        task_id: tid_done,
                    });
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Rewind failed: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Rewind panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    pub fn handle_set_mode(&mut self, mode_id: String, _cx: &mut Context<Self>) {
        let Some(tid) = self.selected_task_id.clone() else {
            return;
        };
        if self.daemon_connected {
            let client = self.ipc_client.clone();
            self.tokio_rt.spawn(async move {
                let _ = client
                    .request(DaemonRequest::SetMode {
                        task_id: tid,
                        mode_id,
                    })
                    .await;
            });
        } else {
            let sessions = Arc::clone(&self.in_process_sessions);
            self.tokio_rt.spawn(async move {
                if let Some(handle) = sessions.read().await.get(&tid).cloned() {
                    let _ = handle.set_mode(&mode_id).await;
                }
            });
        }
    }

    pub fn inspect_task_pr_checks(&mut self, task_id: String, cx: &mut Context<Self>) {
        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let wd = task.working_dir().to_path_buf();
        self.review_view
            .update(cx, |r, cx| r.set_busy(Some("Checking PR CI...".into()), cx));
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            match tokio::task::spawn_blocking(move || tylos_git::inspect_pr_checks(&wd)).await {
                Ok(Ok(out)) => {
                    let output = if out.trim().is_empty() {
                        "No CI checks reported for this PR yet.".to_string()
                    } else {
                        out
                    };
                    let _ = tx.unbounded_send(RuntimeHubEvent::PrChecksResult { task_id, output });
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("PR CI check failed: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("PR CI check panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    pub fn run_task_verification(&mut self, task_id: String, cx: &mut Context<Self>) {
        self.review_view
            .update(cx, |r, cx| r.set_busy(Some("Running verification...".into()), cx));
        if self.daemon_connected {
            let client = self.ipc_client.clone();
            let tx = self.event_tx.clone();
            let tid = task_id.clone();
            self.tokio_rt.spawn(async move {
                match client
                    .request(DaemonRequest::RunVerification {
                        task_id: tid.clone(),
                    })
                    .await
                {
                    Ok(DaemonResponse::VerificationResult { summary, .. }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::VerificationFinished {
                            task_id: tid,
                            summary,
                        });
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(message, true));
                    }
                    Err(err) => {
                        let _ = tx.unbounded_send(RuntimeHubEvent::Notice(err.to_string(), true));
                    }
                    _ => {}
                }
            });
            return;
        }

        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let wd = task.working_dir().to_path_buf();
        let repo_root = task.repo_root.clone();
        let tx = self.event_tx.clone();
        self.tokio_rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || -> anyhow::Result<tylos_workspace::VerificationSummary> {
                let cfg = ProjectConfig::load_for_project(&repo_root).unwrap_or_default();
                let cmds = if !cfg.verification_commands.is_empty() {
                    cfg.verification_commands
                } else if wd.join("Cargo.toml").is_file() {
                    vec!["cargo test --no-fail-fast".to_string()]
                } else if wd.join("package.json").is_file() {
                    vec!["npm test".to_string()]
                } else {
                    anyhow::bail!("No verification_commands configured in .tylos/project.toml");
                };
                let cmd_str = cmds.join(" && ");
                let mut cmd = {
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        let mut c = std::process::Command::new("cmd.exe");
                        c.args(["/C", &cmd_str]).creation_flags(0x0800_0000);
                        c
                    }
                    #[cfg(not(windows))]
                    {
                        let mut c = std::process::Command::new("sh");
                        c.args(["-c", &cmd_str]);
                        c
                    }
                };
                cmd.current_dir(&wd)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let mut child = cmd.spawn()?;
                let mut stdout_pipe = child.stdout.take();
                let mut stderr_pipe = child.stderr.take();
                let out_t = std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(ref mut p) = stdout_pipe {
                        let _ = std::io::Read::read_to_end(p, &mut buf);
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                });
                let err_t = std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(ref mut p) = stderr_pipe {
                        let _ = std::io::Read::read_to_end(p, &mut buf);
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
                let mut timed_out = false;
                let status_opt = loop {
                    match child.try_wait()? {
                        Some(st) => break Some(st),
                        None => {
                            if std::time::Instant::now() >= deadline {
                                timed_out = true;
                                let _ = child.kill();
                                let _ = child.wait();
                                break None;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                };
                let out_str = out_t.join().unwrap_or_default();
                let err_str = err_t.join().unwrap_or_default();
                let combined = if timed_out {
                    format!("{out_str}\n{err_str}\n[Verification timed out after 180s]")
                } else {
                    format!("{out_str}\n{err_str}")
                };
                let exit_ok = !timed_out && status_opt.is_some_and(|s| s.success());
                let tail: String = combined
                    .lines()
                    .rev()
                    .take(20)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(tylos_workspace::VerificationSummary {
                    passed: exit_ok,
                    command: cmd_str,
                    summary: tail,
                    ran_at_unix: unix_timestamp_secs(),
                })
            })
            .await;
            match res {
                Ok(Ok(summary)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::VerificationFinished {
                        task_id,
                        summary,
                    });
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Verification error: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Verification panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    pub fn push_and_create_task_pr(
        &mut self,
        task_id: String,
        title_override: String,
        cx: &mut Context<Self>,
    ) {
        let Some((_, task)) = self.find_task(&task_id) else {
            return;
        };
        let TaskWorkspaceKind::Worktree {
            worktree_path,
            branch,
            base_branch,
        } = &task.workspace_kind
        else {
            if let Some(ref cb) = self.on_notice {
                cb("Push & PR requires a worktree-backed task.".to_string(), true, cx);
            }
            return;
        };
        let wt = worktree_path.clone();
        let br = branch.clone();
        let base = base_branch.clone();
        let title = if title_override.trim().is_empty() {
            task.title.clone()
        } else {
            title_override
        };
        let body = format!("Created by Tylos Agent Hub\n\nPrompt:\n> {}", task.prompt);
        let tx = self.event_tx.clone();
        self.review_view
            .update(cx, |r, cx| r.set_busy(Some("Pushing & creating PR...".into()), cx));

        self.tokio_rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let status = worktree_status_summary(&wt, None)?;
                if status.dirty_files > 0 {
                    tylos_git::stage_all_safe_for_agent(&wt)?;
                    if tylos_git::has_staged_changes(&wt)? {
                        tylos_git::commit(&wt, &title)?;
                    }
                }
                tylos_git::push_and_create_pr(
                    &wt,
                    &br,
                    &tylos_git::PrCreateOptions {
                        title,
                        body,
                        base_branch: Some(base),
                        draft: false,
                    },
                )
            })
            .await;
            match res {
                Ok(Ok(info)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::PrCreated {
                        task_id,
                        url: info.url,
                    });
                }
                Ok(Err(err)) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Push & PR failed: {err}"),
                        true,
                    ));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(RuntimeHubEvent::Notice(
                        format!("Push & PR panicked: {err}"),
                        true,
                    ));
                }
            }
        });
    }

    pub fn prefill_or_send_prompt(
        &mut self,
        prompt: String,
        auto_send: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if auto_send {
            let (profile_id, use_worktree) = {
                let chat = self.chat_view.read(cx);
                (chat.selected_profile_id.clone(), false)
            };
            self.send_or_start_prompt(prompt, Vec::new(), profile_id, use_worktree, window, cx);
        } else {
            self.chat_view.update(cx, |chat, cx| {
                let existing = chat.composer_text.trim().to_string();
                let combined = if existing.is_empty() {
                    prompt
                } else {
                    format!("{existing}\n\n{prompt}")
                };
                chat.composer_text = combined.clone();
                chat.composer_input.update(cx, |ta, cx| {
                    ta.set_value(combined, window, cx);
                    ta.focus(window, cx);
                });
                cx.notify();
            });
        }
        cx.notify();
    }

    pub fn render_ai_drawer(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.chat_view.update(cx, |c, _| {
            c.is_drawer_compact = true;
        });
        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(bg_sidebar())
            .border_l_1()
            .border_color(border_subtle())
            .child(div().flex_1().min_w_0().min_h_0().w_full().child(self.chat_view.clone()))
            .into_any_element()
    }
}

impl Render for AgentHubView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.chat_view.update(cx, |c, _| {
            c.is_drawer_compact = false;
        });
        let projects: Vec<(String, String)> = self
            .registry
            .projects
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        let selected_pid = self.selected_project_id.clone();
        let selected_tid = self.selected_task_id.clone();
        let tasks: Vec<(String, String, PersistedTaskStatus, String)> = selected_pid
            .as_ref()
            .and_then(|pid| self.stores.get(pid))
            .map(|s| {
                s.tasks
                    .iter()
                    .map(|t| {
                        let branch_badge = match &t.workspace_kind {
                            TaskWorkspaceKind::Worktree { branch, .. } => branch.clone(),
                            TaskWorkspaceKind::CurrentTree => "current".to_string(),
                        };
                        (t.id.clone(), t.title.clone(), t.status, branch_badge)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active_task = self.selected_task();
        let active_diff = active_task.and_then(|t| self.cached_diffs.get(&t.id));

        v_flex()
            .relative()
            .size_full()
            .min_h_0()
            .bg(bg_canvas())
            // Agents Workspace Top Header
            .child(
                h_flex()
                    .h(gpui_kit::rems(2.625))
                    .px_3p5()
                    .bg(bg_rail())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(LucideIcon::Bot)
                                    .size(px(14.))
                                    .text_color(text_secondary()),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("Agents"),
                            )
                            .child(
                                Button::new("hub-daemon-status")
                                    .ghost()
                                    .small()
                                    .tooltip(if self.daemon_connected {
                                        "Background daemon (tylosd) connected — agent tasks survive app restarts"
                                    } else {
                                        "Running locally in-process — click to start background sync daemon (tylosd)"
                                    })
                                    .icon(
                                        Icon::new(LucideIcon::Activity)
                                            .size(icon_xs())
                                            .text_color(if self.daemon_connected {
                                                success()
                                            } else {
                                                text_muted()
                                            }),
                                    )
                                    .label(if self.daemon_connected {
                                        "Background Sync"
                                    } else {
                                        "Local Mode"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.daemon_connected {
                                            this.connect_daemon(true, cx);
                                        }
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            // Mission Control View Switcher: Focus | Live Grid | Kanban
                            .child(
                                h_flex()
                                    .p(px(2.))
                                    .gap_0p5()
                                    .rounded(px(6.))
                                    .bg(bg_canvas())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .children(
                                        [
                                            (MissionControlLayoutMode::Focus, "Focus"),
                                            (MissionControlLayoutMode::LiveGrid, "Grid"),
                                            (MissionControlLayoutMode::Kanban, "Board"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(ix, (mode, label))| {
                                            let active = self.layout_mode == mode;
                                            div()
                                                .id(("hub-layout-mode", ix))
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .cursor_pointer()
                                                .text_size(text_meta())
                                                .font_weight(if active {
                                                    gpui_kit::FontWeight::MEDIUM
                                                } else {
                                                    gpui_kit::FontWeight::NORMAL
                                                })
                                                .bg(if active { bg_elevated() } else { bg_canvas() })
                                                .text_color(if active {
                                                    text_primary()
                                                } else {
                                                    text_muted()
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.layout_mode = mode;
                                                    cx.notify();
                                                }))
                                                .child(label)
                                        }),
                                    ),
                            )
                            .when_some(self.on_open_external_history.clone(), |el, cb| {
                                let ctx_cnt = self.cached_project_context_entries.len();
                                let label = if ctx_cnt > 0 {
                                    format!("Import History ({ctx_cnt} ctx)")
                                } else {
                                    "Import History".to_string()
                                };
                                el.child(
                                    Button::new("hub-import-history-top")
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::Clock)
                                        .label(SharedString::from(label))
                                        .tooltip("Import project chat history & context from Antigravity, Cursor, Codex, Claude, OpenCode (Ctrl+Alt+H)")
                                        .on_click(move |_, window, cx| {
                                            cb(window, cx);
                                        }),
                                )
                            })
                            .when_some(self.on_open_accounts.clone(), |el, cb| {
                                el.child(
                                    Button::new("hub-accounts-quota-top")
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::Gauge)
                                        .label("Accounts & Quota")
                                        .tooltip("Switch agent accounts and inspect live token quota")
                                        .on_click(move |_, window, cx| {
                                            cb(None, window, cx);
                                        }),
                                )
                            })
                            .child(
                                Button::new("hub-new-task-top")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("New task")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.selected_task_id = None;
                                        this.layout_mode = MissionControlLayoutMode::Focus;
                                        this.center_tab = AgentHubCenterTab::Chat;
                                        this.chat_view.update(cx, |c, cx| {
                                            c.prepare_new_task(window, cx);
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Mission Control Body (Focus 3-pane, Live Grid, or Kanban Board)
            .child(if self.layout_mode == MissionControlLayoutMode::LiveGrid {
                self.render_live_grid_view(cx).into_any_element()
            } else if self.layout_mode == MissionControlLayoutMode::Kanban {
                self.render_kanban_board_view(cx).into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                    h_resizable("tylos-agent-hub-cols")
                        // Column 1: Project -> AgentTask/Worktree -> Threads/Review
                        .child(
                            resizable_panel()
                                .size(scaled_px(300.))
                                .size_range(scaled_px(240.)..scaled_px(480.))
                                .fixed()
                                .child(
                                    v_flex()
                                        .size_full()
                                        .bg(bg_sidebar())
                                        .border_r_1()
                                        .border_color(border_subtle())
                                        .child(
                                            h_flex()
                                                .px_3()
                                                .py_2()
                                                .items_center()
                                                .justify_between()
                                                .border_b_1()
                                                .border_color(border_subtle())
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(text_muted())
                                                        .child("Projects"),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            Button::new("hub-add-proj")
                                                                .ghost()
                                                                .small()
                                                                .icon(LucideIcon::FolderPlus)
                                                                .tooltip("Add Project Folder...")
                                                                .on_click(cx.listener(|_, _, window, cx| {
                                                            let rx = cx.prompt_for_paths(PathPromptOptions {
                                                                files: false,
                                                                directories: true,
                                                                multiple: false,
                                                                prompt: Some("Register Project Folder".into()),
                                                            });
                                                            cx.spawn_in(window, async move |this, cx| {
                                                                if let Ok(Ok(Some(paths))) = rx.await
                                                                    && let Some(folder) = paths.into_iter().next()
                                                                {
                                                                    let _ = this.update_in(cx, |hub, window, cx| {
                                                                        let canon = dunce_canonicalize(&folder);
                                                                        hub.sync_workspace_root(
                                                                            canon.clone(),
                                                                            None,
                                                                            None,
                                                                            vec![canon],
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            })
                                                            .detach();
                                                        })),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("hub-tree-scroll")
                                                .flex_1()
                                                .min_h_0()
                                                .overflow_y_scrollbar()
                                                .p_2()
                                                .child(
                                                    v_flex()
                                                        .gap_1()
                                                        .when(projects.is_empty(), |col| {
                                                            let weak_hub = cx.entity().downgrade();
                                                            col.child(crate::primitives::render_empty_state_box(
                                                                "hub-empty-projects",
                                                                LucideIcon::FolderPlus,
                                                                "No projects yet",
                                                                "Add a repository folder to launch isolated agent tasks.",
                                                                Some((
                                                                    "Add Project Folder",
                                                                    Rc::new(move |window, cx| {
                                                                        let rx = cx.prompt_for_paths(PathPromptOptions {
                                                                            files: false,
                                                                            directories: true,
                                                                            multiple: false,
                                                                            prompt: Some("Register Project Folder".into()),
                                                                        });
                                                                        let weak = weak_hub.clone();
                                                                        window.spawn(cx, async move |cx| {
                                                                            if let Ok(Ok(Some(paths))) = rx.await
                                                                                && let Some(folder) = paths.into_iter().next()
                                                                            {
                                                                                let _ = cx.update(|window, cx| {
                                                                                    let _ = weak.update(cx, |hub, cx| {
                                                                                        let canon = dunce_canonicalize(&folder);
                                                                                        hub.sync_workspace_root(
                                                                                            canon.clone(),
                                                                                            None,
                                                                                            None,
                                                                                            vec![canon],
                                                                                            window,
                                                                                            cx,
                                                                                        );
                                                                                    });
                                                                                });
                                                                            }
                                                                        })
                                                                        .detach();
                                                                    }),
                                                                )),
                                                            ))
                                                        })
                                                        .children(projects.into_iter().enumerate().map(|(pix, (pid, proj_name))| {
                                                            let is_proj_sel = selected_pid.as_deref() == Some(pid.as_str());
                                                            v_flex()
                                                                .gap_1()
                                                                .child(
                                                                    h_flex()
                                                                        .id(("hub-proj", pix))
                                                                        .px_2()
                                                                        .py_1p5()
                                                                        .gap_1p5()
                                                                        .rounded(px(5.))
                                                                        .items_center()
                                                                        .cursor_pointer()
                                                                        .bg(if is_proj_sel { bg_elevated() } else { bg_sidebar() })
                                                                        .hover(|s| s.bg(bg_elevated()))
                                                                        .on_click(cx.listener(move |this, _, window, cx| {
                                                                            this.selected_project_id = Some(pid.clone());
                                                                            this.selected_task_id = this
                                                                                .stores
                                                                                .get(&pid)
                                                                                .and_then(|s| s.tasks.first())
                                                                                .map(|t| t.id.clone());
                                                                            this.sync_selected_task_to_children(window, cx);
                                                                            cx.notify();
                                                                        }))
                                                                        .child(
                                                                            Icon::new(LucideIcon::FolderGit2)
                                                                                .size(px(13.))
                                                                                .text_color(if is_proj_sel { accent() } else { text_muted() }),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(text_body())
                                                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                                .text_color(text_primary())
                                                                                .truncate()
                                                                                .child(SharedString::from(proj_name)),
                                                                        ),
                                                                )
                                                                .when(is_proj_sel, |el| {
                                                                    el.child(
                                                                        v_flex()
                                                                            .pl_3()
                                                                            .gap_0p5()
                                                                            .children(tasks.iter().enumerate().map(|(tix, (task_id, task_title, task_status, branch_badge))| {
                                                                                let is_t_sel = selected_tid.as_deref() == Some(task_id.as_str());
                                                                                let tid = task_id.clone();
                                                                                let live = self.live_statuses.get(task_id).copied();
                                                                                let dot_color = match (live, *task_status) {
                                                                                    (Some(AgentStatus::WaitingForInput), _) => warning(),
                                                                                    (Some(AgentStatus::Working), _) => info(),
                                                                                    (Some(AgentStatus::Failed), _) => danger(),
                                                                                    (Some(AgentStatus::Idle), _)
                                                                                    | (Some(AgentStatus::Exited), _) => match *task_status {
                                                                                        PersistedTaskStatus::ReadyForReview => success(),
                                                                                        PersistedTaskStatus::Failed => danger(),
                                                                                        _ => text_muted(),
                                                                                    },
                                                                                    (None, PersistedTaskStatus::WaitingForInput) => warning(),
                                                                                    (None, PersistedTaskStatus::Running) => info(),
                                                                                    (None, PersistedTaskStatus::Failed) => danger(),
                                                                                    (None, PersistedTaskStatus::ReadyForReview) => success(),
                                                                                    _ => text_muted(),
                                                                                };
                                                                                let branch_badge = branch_badge.clone();
                                                                                v_flex()
                                                                                    .gap_0p5()
                                                                                    .child(
                                                                                        h_flex()
                                                                                            .id(("hub-task", tix))
                                                                                            .px_2()
                                                                                            .py_1()
                                                                                            .gap_1p5()
                                                                                            .rounded(px(5.))
                                                                                            .items_center()
                                                                                            .cursor_pointer()
                                                                                            .bg(if is_t_sel { accent_bg() } else { bg_sidebar() })
                                                                                            .hover(|s| s.bg(bg_elevated()))
                                                                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                                                                this.selected_task_id = Some(tid.clone());
                                                                                                if this.center_tab == AgentHubCenterTab::Inbox {
                                                                                                    this.center_tab = AgentHubCenterTab::Chat;
                                                                                                }
                                                                                                this.sync_selected_task_to_children(window, cx);
                                                                                                cx.notify();
                                                                                            }))
                                                                                            .child(
                                                                                                div()
                                                                                                    .w(px(7.))
                                                                                                    .h(px(7.))
                                                                                                    .rounded(px(99.))
                                                                                                    .bg(dot_color)
                                                                                                    .flex_shrink_0(),
                                                                                            )
                                                                                            .child(
                                                                                                v_flex()
                                                                                                    .min_w_0()
                                                                                                    .flex_1()
                                                                                                    .child(
                                                                                                        div()
                                                                                                            .text_size(text_body())
                                                                                                            .text_color(text_primary())
                                                                                                            .truncate()
                                                                                                            .child(SharedString::from(task_title.clone())),
                                                                                                    )
                                                                                                    .child(
                                                                                                        div()
                                                                                                            .text_size(text_badge())
                                                                                                            .text_color(text_muted())
                                                                                                            .truncate()
                                                                                                            .child(SharedString::from(branch_badge)),
                                                                                                    ),
                                                                                            ),
                                                                                    )
                                                                                    .when(is_t_sel, |el| {
                                                                                        el.child(
                                                                                            h_flex()
                                                                                                .pl_4()
                                                                                                .gap_1()
                                                                                                .child(
                                                                                                    Button::new(("t-chat-jump", tix))
                                                                                                        .ghost()
                                                                                                        .small()
                                                                                                        .label("Thread")
                                                                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                                                                            this.center_tab = AgentHubCenterTab::Chat;
                                                                                                            cx.notify();
                                                                                                        })),
                                                                                                )
                                                                                                .child(
                                                                                                    Button::new(("t-rev-jump", tix))
                                                                                                        .ghost()
                                                                                                        .small()
                                                                                                        .label("Diff Review")
                                                                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                                                                            this.center_tab = AgentHubCenterTab::Review;
                                                                                                            let cached_diff = this
                                                                                                                .selected_task_id
                                                                                                                .as_ref()
                                                                                                                .and_then(|id| this.cached_diffs.get(id).cloned());
                                                                                                            this.review_view.update(cx, |r, cx| {
                                                                                                                r.active_subtab = ReviewSubTab::DiffReview;
                                                                                                                if cached_diff.is_some() {
                                                                                                                    r.apply_diff_summary(cached_diff, cx);
                                                                                                                } else {
                                                                                                                    cx.notify();
                                                                                                                }
                                                                                                            });
                                                                                                            cx.notify();
                                                                                                        })),
                                                                                                ),
                                                                                        )
                                                                                    })
                                                                            })),
                                                                    )
                                                                })
                                                        })),
                                                ),
                                        ),
                                ),
                        )
                        // Column 2: Chat / Unified Inbox / Review & Compare
                        .child(
                            resizable_panel()
                                .size_range(px(360.)..gpui_kit::Pixels::MAX)
                                .child(
                                    v_flex()
                                        .size_full()
                                        .min_h_0()
                                        .child(
                                            h_flex()
                                                .h(gpui_kit::rems(2.5))
                                                .px_3()
                                                .bg(bg_rail())
                                                .border_b_1()
                                                .border_color(border_subtle())
                                                .items_center()
                                                .child(
                                                    h_flex()
                                                        .p(px(2.))
                                                        .gap_0p5()
                                                        .rounded(px(7.))
                                                        .bg(bg_canvas())
                                                        .border_1()
                                                        .border_color(border_subtle())
                                                        .child(
                                                            h_flex()
                                                                .id("hub-tab-inbox")
                                                                .px_2p5()
                                                                .py_1()
                                                                .gap_1p5()
                                                                .rounded(px(5.))
                                                                .items_center()
                                                                .cursor_pointer()
                                                                .bg(if self.center_tab == AgentHubCenterTab::Inbox {
                                                                    bg_elevated()
                                                                } else {
                                                                    bg_canvas()
                                                                })
                                                                .hover(|s| s.text_color(text_primary()))
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.center_tab = AgentHubCenterTab::Inbox;
                                                                    cx.notify();
                                                                }))
                                                                .child(
                                                                    Icon::new(LucideIcon::Inbox)
                                                                        .size(icon_sm())
                                                                        .text_color(if self.center_tab == AgentHubCenterTab::Inbox {
                                                                            accent()
                                                                        } else {
                                                                            text_muted()
                                                                        }),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(text_body())
                                                                        .font_weight(if self.center_tab == AgentHubCenterTab::Inbox {
                                                                            gpui_kit::FontWeight::MEDIUM
                                                                        } else {
                                                                            gpui_kit::FontWeight::NORMAL
                                                                        })
                                                                        .text_color(if self.center_tab == AgentHubCenterTab::Inbox {
                                                                            text_primary()
                                                                        } else {
                                                                            text_muted()
                                                                        })
                                                                        .child("Inbox"),
                                                                ),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .id("hub-tab-chat")
                                                                .px_2p5()
                                                                .py_1()
                                                                .gap_1p5()
                                                                .rounded(px(5.))
                                                                .items_center()
                                                                .cursor_pointer()
                                                                .bg(if self.center_tab == AgentHubCenterTab::Chat {
                                                                    bg_elevated()
                                                                } else {
                                                                    bg_canvas()
                                                                })
                                                                .hover(|s| s.text_color(text_primary()))
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.center_tab = AgentHubCenterTab::Chat;
                                                                    cx.notify();
                                                                }))
                                                                .child(
                                                                    Icon::new(LucideIcon::MessageSquare)
                                                                        .size(icon_sm())
                                                                        .text_color(if self.center_tab == AgentHubCenterTab::Chat {
                                                                            accent()
                                                                        } else {
                                                                            text_muted()
                                                                        }),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(text_body())
                                                                        .font_weight(if self.center_tab == AgentHubCenterTab::Chat {
                                                                            gpui_kit::FontWeight::MEDIUM
                                                                        } else {
                                                                            gpui_kit::FontWeight::NORMAL
                                                                        })
                                                                        .text_color(if self.center_tab == AgentHubCenterTab::Chat {
                                                                            text_primary()
                                                                        } else {
                                                                            text_muted()
                                                                        })
                                                                        .child("Agent Chat"),
                                                                ),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .id("hub-tab-review")
                                                                .px_2p5()
                                                                .py_1()
                                                                .gap_1p5()
                                                                .rounded(px(5.))
                                                                .items_center()
                                                                .cursor_pointer()
                                                                .bg(if self.center_tab == AgentHubCenterTab::Review {
                                                                    bg_elevated()
                                                                } else {
                                                                    bg_canvas()
                                                                })
                                                                .hover(|s| s.text_color(text_primary()))
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.center_tab = AgentHubCenterTab::Review;
                                                                    let cached_diff = this
                                                                        .selected_task_id
                                                                        .as_ref()
                                                                        .and_then(|id| this.cached_diffs.get(id).cloned());
                                                                    if cached_diff.is_some() {
                                                                        this.review_view.update(cx, |r, cx| {
                                                                            r.apply_diff_summary(cached_diff, cx);
                                                                        });
                                                                    }
                                                                    cx.notify();
                                                                }))
                                                                .child(
                                                                    Icon::new(LucideIcon::FileDiff)
                                                                        .size(icon_sm())
                                                                        .text_color(if self.center_tab == AgentHubCenterTab::Review {
                                                                            accent()
                                                                        } else {
                                                                            text_muted()
                                                                        }),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(text_body())
                                                                        .font_weight(if self.center_tab == AgentHubCenterTab::Review {
                                                                            gpui_kit::FontWeight::MEDIUM
                                                                        } else {
                                                                            gpui_kit::FontWeight::NORMAL
                                                                        })
                                                                        .text_color(if self.center_tab == AgentHubCenterTab::Review {
                                                                            text_primary()
                                                                        } else {
                                                                            text_muted()
                                                                        })
                                                                        .child("Review & Compare"),
                                                                ),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div().flex_1().min_h_0().w_full().child(match self.center_tab {
                                                AgentHubCenterTab::Inbox => self.inbox_view.clone().into_any_element(),
                                                AgentHubCenterTab::Chat => self.chat_view.clone().into_any_element(),
                                                AgentHubCenterTab::Review => self.review_view.clone().into_any_element(),
                                            }),
                                        ),
                                ),
                        )
                        // Column 3: Worktree Diff Summary & Open in Editor
                        .child(
                            resizable_panel()
                                .size(scaled_px(320.))
                                .size_range(scaled_px(260.)..scaled_px(520.))
                                .fixed()
                                .child(self.render_right_inspector(active_task, active_diff, cx)),
                        ),
                )
                .into_any_element()
            })
            .when_some(self.pending_archive_confirm.clone(), |el, (tid, branch, wt_path)| {
                el.child(
                    div()
                        .id("hub-archive-confirm-backdrop")
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui_kit::hsla(0., 0., 0., 0.55))
                        .child(
                            v_flex()
                                .w(gpui_kit::rems(30.))
                                .p_5()
                                .gap_3()
                                .rounded(px(8.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_strong())
                                .shadow_lg()
                                .child(
                                    div()
                                        .text_size(text_body())
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(danger())
                                        .child("ARCHIVE & DELETE WORKTREE?"),
                                )
                                .child(
                                    div()
                                        .text_size(text_body())
                                        .text_color(text_primary())
                                        .child(SharedString::from(format!(
                                            "This will stop any running agent, force-remove worktree '{}' and delete branch '{}'. Unmerged changes on this branch will be permanently lost.",
                                            wt_path.display(),
                                            branch
                                        ))),
                                )
                                .child(
                                    h_flex()
                                        .justify_end()
                                        .gap_2()
                                        .child(
                                            Button::new("hub-arch-cancel")
                                                .secondary()
                                                .small()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pending_archive_confirm = None;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("hub-arch-confirm")
                                                .danger()
                                                .small()
                                                .icon(LucideIcon::Archive)
                                                .label("Delete Worktree & Branch")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.pending_archive_confirm = None;
                                                    this.archive_task_worktree(tid.clone(), cx);
                                                })),
                                        ),
                                ),
                        ),
                )
            })
    }
}

impl AgentHubView {
    fn render_right_inspector(
        &self,
        active_task: Option<&AgentTaskRecord>,
        active_diff: Option<&WorktreeDiffSummary>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(task) = active_task else {
            return v_flex()
                .size_full()
                .bg(bg_sidebar())
                .border_l_1()
                .border_color(border_subtle())
                .p_4()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(text_body())
                        .text_color(text_muted())
                        .child("Select a task or start a new one to inspect its worktree, diff summary, and merge controls."),
                )
                .into_any_element();
        };

        let (wt_path, branch_name, is_wt) = match &task.workspace_kind {
            TaskWorkspaceKind::Worktree {
                worktree_path,
                branch,
                ..
            } => (worktree_path.clone(), branch.clone(), true),
            TaskWorkspaceKind::CurrentTree => (task.repo_root.clone(), "current tree".to_string(), false),
        };
        let open_wt = wt_path.clone();
        let on_open_wt = self.on_open_worktree.clone();
        let tid_diff = task.id.clone();
        let tid_ver = task.id.clone();
        let tid_pr = task.id.clone();
        let changed_files = active_diff
            .as_ref()
            .map(|d| d.changed_files.clone())
            .unwrap_or_default();
        let (add, del) = active_diff
            .as_ref()
            .map(|d| (d.additions, d.deletions))
            .unwrap_or((task.diff_additions, task.diff_deletions));
        let active_aux = self.aux_tab;

        let aux_tabs = h_flex()
            .px_2()
            .py_1p5()
            .gap_1()
            .border_b_1()
            .border_color(border_subtle())
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .gap_0p5()
                    .children(
                        [
                            (AuxPaneTab::Files, format!("Files ({})", changed_files.len())),
                            (
                                AuxPaneTab::PlanArtifacts,
                                format!("Plan ({})", task.plan_steps.len()),
                            ),
                            (
                                AuxPaneTab::Checkpoints,
                                format!("Rewind ({})", task.checkpoints.len()),
                            ),
                            (AuxPaneTab::Worktree, "Info".to_string()),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(ix, (tab, label))| {
                            let is_sel = active_aux == tab;
                            div()
                                .id(("aux-tab", ix))
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(text_meta())
                                .font_weight(if is_sel {
                                    gpui_kit::FontWeight::SEMIBOLD
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .bg(if is_sel { bg_elevated() } else { bg_sidebar() })
                                .text_color(if is_sel { accent() } else { text_muted() })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.aux_tab = tab;
                                    cx.notify();
                                }))
                                .child(SharedString::from(label))
                        }),
                    ),
            )
            .child(
                Button::new("insp-refresh-diff")
                    .ghost()
                    .small()
                    .icon(LucideIcon::RefreshCw)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_task_diff(tid_diff.clone(), cx);
                    })),
            );

        let body_el: AnyElement = match active_aux {
            AuxPaneTab::Files => div()
                .id("insp-changed-files")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .p_2()
                .child(if changed_files.is_empty() {
                    div()
                        .p_2()
                        .text_size(text_body())
                        .text_color(text_muted())
                        .child("No changed files detected.")
                        .into_any_element()
                } else {
                    v_flex()
                        .gap_1()
                        .children(changed_files.into_iter().enumerate().map(|(ix, cf)| {
                            let file_rel = cf.path.clone();
                            let file_abs = wt_path.join(&cf.path);
                            let open_cb = self.on_open_file_in_editor.clone();
                            h_flex()
                                .id(("aux-file", ix))
                                .px_2()
                                .py_1()
                                .rounded(px(4.))
                                .bg(bg_surface())
                                .hover(|s| s.bg(bg_elevated()))
                                .cursor_pointer()
                                .gap_1p5()
                                .items_center()
                                .justify_between()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.center_tab = AgentHubCenterTab::Review;
                                    this.review_view.update(cx, |r, cx| {
                                        r.active_subtab = ReviewSubTab::DiffReview;
                                        r.focus_file_in_diff(&file_rel, cx);
                                    });
                                    cx.notify();
                                }))
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(LucideIcon::FileDiff)
                                                .size(icon_sm())
                                                .text_color(git_status_color(cf.status)),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(SharedString::from(cf.path)),
                                        ),
                                )
                                .when_some(open_cb, |r, cb| {
                                    r.child(
                                        Button::new(("aux-file-open", ix))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::ExternalLink).size(px(10.5)))
                                            .tooltip("Open file in editor")
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                cb(file_abs.clone(), window, cx);
                                            }),
                                    )
                                })
                        }))
                        .into_any_element()
                })
                .into_any_element(),
            AuxPaneTab::PlanArtifacts => div()
                .id("aux-plan-artifacts")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .p_2p5()
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_size(text_body())
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(text_muted())
                                .child("PLAN CHECKLIST"),
                        )
                        .children(if task.plan_steps.is_empty() {
                            vec![div()
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("No plan published yet (try `/plan`).")
                                .into_any_element()]
                        } else {
                            task.plan_steps
                                .iter()
                                .map(|st| {
                                    let (glyph, color) = match st.status {
                                        tylos_workspace::PlanStepStatus::Done => ("✓", success()),
                                        tylos_workspace::PlanStepStatus::InProgress => {
                                            ("●", accent())
                                        }
                                        tylos_workspace::PlanStepStatus::Failed => ("✗", danger()),
                                        tylos_workspace::PlanStepStatus::Skipped => {
                                            ("–", text_muted())
                                        }
                                        tylos_workspace::PlanStepStatus::Pending => {
                                            ("○", text_secondary())
                                        }
                                    };
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .text_color(color)
                                                .child(glyph),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .text_color(text_primary())
                                                .child(SharedString::from(st.title.clone())),
                                        )
                                        .into_any_element()
                                })
                                .collect()
                        })
                        .child(
                            div()
                                .pt_2()
                                .text_size(text_body())
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(text_muted())
                                .child(format!("ARTIFACTS ({})", task.artifacts.len())),
                        )
                        .children(task.artifacts.iter().enumerate().map(|(aix, art)| {
                            let preview: String =
                                art.content_markdown.chars().take(240).collect();
                            let kind_label = match art.kind {
                                TaskArtifactKind::Plan => "Plan",
                                TaskArtifactKind::Report => "Report",
                                TaskArtifactKind::DiffSummary => "Diff",
                                TaskArtifactKind::TestLog => "Test",
                                TaskArtifactKind::Custom => "Doc",
                            };
                            let chars_kb = (art.content_markdown.len() / 1024).max(1);
                            let file_path_opt = art
                                .file_path
                                .as_deref()
                                .map(PathBuf::from)
                                .filter(|p| p.is_file());
                            let open_cb = self.on_open_file_in_editor.clone();
                            v_flex()
                                .p_2()
                                .gap_1()
                                .rounded(px(5.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_subtle())
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .px_1()
                                                        .py_0p5()
                                                        .rounded(px(3.))
                                                        .bg(accent_bg())
                                                        .text_size(text_badge())
                                                        .text_color(accent())
                                                        .flex_shrink_0()
                                                        .child(kind_label),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(text_primary())
                                                        .truncate()
                                                        .child(SharedString::from(
                                                            art.title.clone(),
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
                                                        .child(format!("{chars_kb} KB")),
                                                )
                                                .when_some(file_path_opt, |r, fp| {
                                                    let cb_opt = open_cb.clone();
                                                    r.child(
                                                        Button::new(("aux-art-open", aix))
                                                            .ghost()
                                                            .small()
                                                            .label("Open")
                                                            .on_click(move |_, window, cx| {
                                                                if let Some(ref cb) = cb_opt {
                                                                    cb(fp.clone(), window, cx);
                                                                }
                                                            }),
                                                    )
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(text_meta())
                                        .text_color(text_secondary())
                                        .child(SharedString::from(preview)),
                                )
                        })),
                )
                .into_any_element(),
            AuxPaneTab::Checkpoints => div()
                .id("aux-checkpoints")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .p_2p5()
                .child(if task.checkpoints.is_empty() {
                    div()
                        .text_size(text_body())
                        .text_color(text_muted())
                        .child("Shadow-git checkpoints are automatically captured before each Native AI turn.")
                        .into_any_element()
                } else {
                    v_flex()
                        .gap_1p5()
                        .children(task.checkpoints.iter().rev().enumerate().map(|(ix, cp)| {
                            let tid_cp = task.id.clone();
                            let cp_id = cp.id.clone();
                            let short_sha: String = cp.tree_sha.chars().take(8).collect();
                            h_flex()
                                .p_2()
                                .rounded(px(5.))
                                .bg(bg_surface())
                                .border_1()
                                .border_color(border_subtle())
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(SharedString::from(format!(
                                                    "Turn {} · {}",
                                                    cp.turn_index, cp.label
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .child(SharedString::from(short_sha)),
                                        ),
                                )
                                .child(
                                    Button::new(("aux-cp-rewind", ix))
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::Undo2)
                                        .label("Rewind")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.rewind_task_checkpoint(
                                                tid_cp.clone(),
                                                cp_id.clone(),
                                                cx,
                                            );
                                        })),
                                )
                        }))
                        .into_any_element()
                })
                .into_any_element(),
            AuxPaneTab::Worktree => v_flex()
                .p_3()
                .gap_2()
                .child(
                    div()
                        .text_size(text_body())
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(text_primary())
                        .child(SharedString::from(task.title.clone())),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Icon::new(if is_wt {
                                LucideIcon::GitBranch
                            } else {
                                LucideIcon::Folder
                            })
                            .size(icon_sm())
                            .text_color(accent()),
                        )
                        .child(
                            div()
                                .text_size(text_meta())
                                .text_color(text_secondary())
                                .truncate()
                                .child(SharedString::from(branch_name.clone())),
                        ),
                )
                .child(
                    div()
                        .text_size(text_badge())
                        .text_color(text_muted())
                        .truncate()
                        .child(SharedString::from(wt_path.to_string_lossy().to_string())),
                )
                .when_some(task.pr_url.clone(), |el, url| {
                    let url_open = url.clone();
                    let url_copy = url.clone();
                    el.child(
                        h_flex()
                            .id("aux-pr-url-row")
                            .px_2()
                            .py_1()
                            .gap_1()
                            .rounded(px(4.))
                            .bg(accent_bg())
                            .items_center()
                            .justify_between()
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.88))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) =
                                    crate::terminal_panel::open_url_in_default_browser(&url_open)
                                    && let Some(ref cb) = this.on_notice
                                {
                                    cb(format!("Failed to open PR URL: {err}"), true, cx);
                                }
                            }))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Icon::new(LucideIcon::ExternalLink)
                                            .size(icon_xs())
                                            .text_color(accent()),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(accent())
                                            .truncate()
                                            .child(SharedString::from(format!("PR: {url}"))),
                                    ),
                            )
                            .child(
                                Button::new("aux-pr-copy")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(LucideIcon::Copy).size(px(10.5)))
                                    .tooltip("Copy PR URL")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            url_copy.clone(),
                                        ));
                                        if let Some(ref cb) = this.on_notice {
                                            cb("Copied PR URL".to_string(), false, cx);
                                        }
                                    })),
                            ),
                    )
                })
                .when_some(task.verification.as_ref(), |el, ver| {
                    el.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(4.))
                            .bg(bg_surface())
                            .text_size(text_meta())
                            .text_color(if ver.passed { success() } else { danger() })
                            .child(SharedString::from(if ver.passed {
                                format!("✓ Verified: {}", ver.command)
                            } else {
                                format!("✗ Failed: {}", ver.command)
                            })),
                    )
                })
                .child(
                    h_flex()
                        .gap_1p5()
                        .flex_wrap()
                        .child(
                            Button::new("aux-run-verify")
                                .secondary()
                                .small()
                                .icon(LucideIcon::Check)
                                .label("Run Verify")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.run_task_verification(tid_ver.clone(), cx);
                                })),
                        )
                        .when(is_wt, |el| {
                            el.child(
                                Button::new("aux-push-pr")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::GitPullRequest)
                                    .label("Push & PR")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.push_and_create_task_pr(
                                            tid_pr.clone(),
                                            String::new(),
                                            cx,
                                        );
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        };

        v_flex()
            .size_full()
            .bg(bg_sidebar())
            .border_l_1()
            .border_color(border_subtle())
            .child(aux_tabs)
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_1p5()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(SharedString::from(task.title.clone())),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(success())
                                            .child(format!("+{add}")),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(danger())
                                            .child(format!("-{del}")),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("insp-open-editor")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::ExternalLink)
                                    .label("Open in Editor")
                                    .on_click(move |_, window, cx| {
                                        if let Some(ref cb) = on_open_wt {
                                            cb(open_wt.clone(), window, cx);
                                        }
                                    }),
                            )
                            .child(
                                Button::new("insp-open-review")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::GitMerge)
                                    .label("Review & Merge")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.center_tab = AgentHubCenterTab::Review;
                                        this.review_view.update(cx, |r, cx| {
                                            r.active_subtab = ReviewSubTab::DiffReview;
                                            cx.notify();
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(body_el)
            .into_any_element()
    }

    fn all_tasks_flat(&self) -> Vec<(String, String, AgentTaskRecord)> {
        let mut list = Vec::new();
        for proj in &self.registry.projects {
            if let Some(store) = self.stores.get(&proj.id) {
                for t in &store.tasks {
                    if t.status != PersistedTaskStatus::Archived {
                        list.push((proj.id.clone(), proj.name.clone(), t.clone()));
                    }
                }
            }
        }
        list.sort_by(|a, b| b.2.updated_at_unix.cmp(&a.2.updated_at_unix));
        list
    }

    fn render_live_grid_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let all = self.all_tasks_flat();
        div()
            .id("hub-live-grid-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scrollbar()
            .p_4()
            .child(if all.is_empty() {
                div()
                    .p_6()
                    .text_size(text_body())
                    .text_color(text_muted())
                    .child("No active or recent tasks. Click `New Task` to spawn parallel worktree agents.")
                    .into_any_element()
            } else {
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .items_start()
                    .children(all.into_iter().enumerate().map(|(ix, (pid, pname, task))| {
                        let live = self.live_statuses.get(&task.id).copied();
                        let snippet = task
                            .threads
                            .last()
                            .and_then(|th| th.messages.last())
                            .map(|m| m.content.chars().take(160).collect::<String>())
                            .unwrap_or_else(|| task.prompt.chars().take(160).collect());
                        let tid = task.id.clone();
                        let tid_stop = task.id.clone();
                        let tid_del = task.id.clone();
                        let is_card_running = matches!(live, Some(AgentStatus::Working));
                        let dot_color = match live {
                            Some(AgentStatus::Working) => accent(),
                            Some(AgentStatus::WaitingForInput) => warning(),
                            Some(AgentStatus::Failed) => danger(),
                            _ => match task.status {
                                PersistedTaskStatus::ReadyForReview => success(),
                                PersistedTaskStatus::Failed => danger(),
                                _ => text_muted(),
                            },
                        };
                        v_flex()
                            .id(("grid-card", ix))
                            .w(gpui_kit::rems(25.))
                            .p_3p5()
                            .gap_2()
                            .rounded(px(8.))
                            .bg(bg_surface())
                            .border_1()
                            .border_color(border_subtle())
                            .hover(|s| s.border_color(accent()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.selected_project_id = Some(pid.clone());
                                this.selected_task_id = Some(tid.clone());
                                this.layout_mode = MissionControlLayoutMode::Focus;
                                this.center_tab = AgentHubCenterTab::Chat;
                                this.sync_selected_task_to_children(window, cx);
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .w(px(7.))
                                                    .h(px(7.))
                                                    .rounded(px(99.))
                                                    .bg(dot_color)
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .truncate()
                                                    .child(SharedString::from(task.title)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child(SharedString::from(format!(
                                                "+{} -{}",
                                                task.diff_additions, task.diff_deletions
                                            ))),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_secondary())
                                    .child(SharedString::from(snippet)),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .child(SharedString::from(format!(
                                                "{pname} · {}",
                                                task.agent_profile_id
                                            ))),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .when(is_card_running, |r| {
                                                r.child(
                                                    Button::new(("grid-card-stop", ix))
                                                        .ghost()
                                                        .small()
                                                        .icon(
                                                            Icon::new(LucideIcon::Square)
                                                                .size(icon_xs())
                                                                .text_color(danger()),
                                                        )
                                                        .tooltip("Stop task")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.stop_task(tid_stop.clone(), cx);
                                                            },
                                                        )),
                                                )
                                            })
                                            .when(!is_card_running, |r| {
                                                r.child(
                                                    Button::new(("grid-card-del", ix))
                                                        .ghost()
                                                        .small()
                                                        .icon(
                                                            Icon::new(LucideIcon::Trash)
                                                                .size(icon_xs())
                                                                .text_color(text_muted()),
                                                        )
                                                        .tooltip("Delete task")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                cx.stop_propagation();
                                                                this.delete_conversation_task(
                                                                    tid_del.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(text_badge())
                                                    .text_color(accent())
                                                    .child("Open →"),
                                            ),
                                    ),
                            )
                    }))
                    .into_any_element()
            })
    }

    fn render_kanban_board_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let all = self.all_tasks_flat();
        let mut col_idle = Vec::new();
        let mut col_working = Vec::new();
        let mut col_attention = Vec::new();
        let mut col_review = Vec::new();

        for item in all {
            // Live runtime status takes strict precedence over potentially stale persisted status.
            let live = self.live_statuses.get(&item.2.id).copied();
            match live {
                Some(AgentStatus::WaitingForInput) | Some(AgentStatus::Failed) => {
                    col_attention.push(item);
                }
                Some(AgentStatus::Working) => {
                    col_working.push(item);
                }
                Some(AgentStatus::Idle) | Some(AgentStatus::Exited) => {
                    if matches!(
                        item.2.status,
                        PersistedTaskStatus::ReadyForReview
                            | PersistedTaskStatus::Merged
                            | PersistedTaskStatus::Completed
                    ) {
                        col_review.push(item);
                    } else {
                        col_idle.push(item);
                    }
                }
                None => match item.2.status {
                    PersistedTaskStatus::WaitingForInput | PersistedTaskStatus::Failed => {
                        col_attention.push(item);
                    }
                    PersistedTaskStatus::Running => {
                        col_working.push(item);
                    }
                    PersistedTaskStatus::ReadyForReview
                    | PersistedTaskStatus::Merged
                    | PersistedTaskStatus::Completed => {
                        col_review.push(item);
                    }
                    _ => col_idle.push(item),
                },
            }
        }

        let columns = [
            ("Queued / Idle", text_muted(), col_idle),
            ("Working", accent(), col_working),
            ("Needs Attention", warning(), col_attention),
            ("Review & Merged", success(), col_review),
        ];

        h_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .p_3()
            .gap_3()
            .children(columns.into_iter().enumerate().map(|(cix, (title, color, cards))| {
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .rounded(px(8.))
                    .bg(bg_sidebar())
                    .border_1()
                    .border_color(border_subtle())
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .border_b_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(color)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .rounded(px(99.))
                                    .bg(bg_surface())
                                    .text_size(text_badge())
                                    .text_color(text_secondary())
                                    .child(cards.len().to_string()),
                            ),
                    )
                    .child(
                        div()
                            .id(("kanban-col", cix))
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .p_2()
                            .child(
                                v_flex()
                                    .gap_2()
                                    .children(cards.into_iter().enumerate().map(
                                        |(ix, (pid, pname, task))| {
                                            let tid = task.id.clone();
                                            v_flex()
                                                .id((SharedString::from(format!("kb-{cix}")), ix))
                                                .p_2p5()
                                                .gap_1()
                                                .rounded(px(6.))
                                                .bg(bg_surface())
                                                .border_1()
                                                .border_color(border_subtle())
                                                .hover(|s| s.border_color(accent()))
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.selected_project_id = Some(pid.clone());
                                                    this.selected_task_id = Some(tid.clone());
                                                    this.layout_mode = MissionControlLayoutMode::Focus;
                                                    this.center_tab = if cix == 3 {
                                                        AgentHubCenterTab::Review
                                                    } else {
                                                        AgentHubCenterTab::Chat
                                                    };
                                                    this.sync_selected_task_to_children(window, cx);
                                                    cx.notify();
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(text_primary())
                                                        .child(SharedString::from(task.title)),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .child(SharedString::from(format!(
                                                            "{pname} · {} · +{} -{}",
                                                            task.agent_profile_id,
                                                            task.diff_additions,
                                                            task.diff_deletions
                                                        ))),
                                                )
                                        },
                                    )),
                            ),
                    )
            }))
    }
}

fn same_normalized_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn ensure_last_assistant_msg<'a>(
    task: &'a mut AgentTaskRecord,
    thread_id: &str,
    now: u64,
) -> Option<&'a mut PersistedMessage> {
    let idx = task
        .threads
        .iter()
        .position(|t| t.id == thread_id)
        .or_else(|| task.threads.len().checked_sub(1))?;
    let thread = task.threads.get_mut(idx)?;
    let need_new = thread
        .messages
        .last()
        .is_none_or(|m| m.role != PersistedMessageRole::Assistant);
    if need_new {
        thread.messages.push(PersistedMessage {
            id: format!("msg-{now}-{}", thread.messages.len() + 1),
            role: PersistedMessageRole::Assistant,
            content: String::new(),
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: now,
        });
    }
    thread.messages.last_mut()
}

fn current_git_branch_sync(repo_root: &Path) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(repo_root)
        .args(["symbolic-ref", "--short", "HEAD"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn derive_short_title(prompt: &str) -> String {
    let (_, clean) = split_referenced_conversations_prefix(prompt);
    let first = clean
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Agent Task");
    let mut out: String = first.chars().take(52).collect();
    if first.chars().count() > 52 {
        out.push_str("...");
    }
    out
}

fn acp_sibling_for_pty_profile(profile_id: &str) -> Option<&'static str> {
    match profile_id {
        "agy-pty" => Some("agy-acp"),
        "codex-pty" => Some("codex-acp"),
        "claude-pty" => Some("claude-acp"),
        "opencode-pty" => Some("opencode-acp"),
        _ => None,
    }
}

/// Returns the ready ACP sibling profile ID (e.g. `"agy-acp"`) when `profile_id` is a legacy
/// `*-pty` profile (e.g. `"agy-pty"`) and the ACP adapter is available.
fn upgrade_pty_sibling_to_ready_acp(
    profile_id: &str,
    choices: &[ChatProfileChoice],
) -> Option<String> {
    let acp_id = acp_sibling_for_pty_profile(profile_id)?;
    choices
        .iter()
        .find(|c| c.profile.id == acp_id && c.availability.available)
        .map(|c| c.profile.id.clone())
}

/// Resolves the startup/default profile ID, preferring the user's configured default when ready,
/// then any ready ACP profile before Native AI or Managed PTY CLI fallbacks.
fn resolve_preferred_default_profile(
    configured: &str,
    choices: &[ChatProfileChoice],
    registry: &AgentRegistry,
) -> String {
    let configured_ready = choices
        .iter()
        .find(|c| c.profile.id == configured && c.availability.available)
        .map(|c| c.profile.id.clone());
    if let Some(id) = configured_ready {
        return id;
    }
    if let Some(upgraded) = upgrade_pty_sibling_to_ready_acp(configured, choices) {
        return upgraded;
    }
    let tier_rank = |tier: AgentTier| -> u8 {
        match tier {
            AgentTier::Acp => 0,
            AgentTier::NativeAi => 1,
            AgentTier::ManagedPty => 2,
        }
    };
    let first_ready = choices
        .iter()
        .filter(|c| c.availability.available)
        .min_by_key(|c| tier_rank(c.profile.tier))
        .map(|c| c.profile.id.clone());
    first_ready
        .or_else(|| registry.get(configured).map(|p| p.id.clone()))
        .unwrap_or_else(|| "tylos-native".to_string())
}

/// Resolves the best agent profile to stamp onto an imported external conversation,
/// always preferring a matching ready ACP profile (e.g. `agy-acp`) over a `*-pty` CLI profile.
fn resolve_profile_for_external_import(
    source: ExternalHistorySource,
    active_profile_id: &str,
    default_profile_id: &str,
    choices: &[ChatProfileChoice],
) -> String {
    // 1. Prefer a ready ACP adapter that natively matches the imported source.
    if let Some(acp_match) = choices.iter().find(|c| {
        c.availability.available
            && c.profile.tier == AgentTier::Acp
            && source.matches_profile_id(&c.profile.id)
    }) {
        return acp_match.profile.id.clone();
    }
    // 2. If active profile is a `*-pty` whose `*-acp` sibling is ready, upgrade it.
    if let Some(upgraded) = upgrade_pty_sibling_to_ready_acp(active_profile_id, choices) {
        return upgraded;
    }
    // 3. Otherwise keep active profile if ready, or fall back to preferred default.
    if !active_profile_id.trim().is_empty()
        && choices
            .iter()
            .any(|c| c.profile.id == active_profile_id && c.availability.available)
    {
        return active_profile_id.to_string();
    }
    default_profile_id.to_string()
}

fn is_imported_message_id(id: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "agy-", "codex-", "cur-", "cld-", "oc-", "gem-", "cgpt-", "cweb-", "gen-", "md-", "ext-",
    ];
    PREFIXES.iter().any(|p| id.starts_with(p))
}

/// Merges freshly reloaded external transcript messages into an existing thread while:
/// 1. Removing legacy `ext-art-*` synthetic System artifact messages created by older Tylos versions,
/// 2. Upgrading truncated turns whenever the refreshed source has more turns or richer content, and
/// 3. Preserving any local follow-up messages the user has already sent inside Tylos.
fn merge_refreshed_external_messages(
    existing: &[PersistedMessage],
    refreshed: Vec<PersistedMessage>,
) -> (Vec<PersistedMessage>, bool) {
    if refreshed.is_empty() {
        return (existing.to_vec(), false);
    }
    let had_legacy_ext_art = existing.iter().any(|m| m.id.starts_with("ext-art-"));
    let existing_imported: Vec<&PersistedMessage> = existing
        .iter()
        .filter(|m| is_imported_message_id(&m.id))
        .collect();
    let local_tail: Vec<PersistedMessage> = existing
        .iter()
        .filter(|m| !is_imported_message_id(&m.id))
        .cloned()
        .collect();

    let existing_non_legacy_count = existing_imported
        .iter()
        .filter(|m| !m.id.starts_with("ext-art-"))
        .count();
    let existing_non_legacy_chars: usize = existing_imported
        .iter()
        .filter(|m| !m.id.starts_with("ext-art-"))
        .map(|m| m.content.len() + m.thinking.as_ref().map_or(0, String::len))
        .sum();
    let refreshed_chars: usize = refreshed
        .iter()
        .map(|m| m.content.len() + m.thinking.as_ref().map_or(0, String::len))
        .sum();

    let should_upgrade = had_legacy_ext_art
        || refreshed.len() > existing_non_legacy_count
        || refreshed_chars > existing_non_legacy_chars;

    if !should_upgrade {
        return (existing.to_vec(), false);
    }

    let mut merged = refreshed;
    merged.extend(local_tail);
    let changed = merged != existing;
    (merged, changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_workspace_mode_toggles_cleanly() {
        let mut mode = DualWorkspaceModeState::new(false);
        assert!(!mode.agent_hub_active);
        assert!(!mode.ai_drawer_visible);

        // Toggle AI drawer on in IDE mode
        assert!(mode.toggle_ai_drawer());
        assert!(mode.ai_drawer_visible);
        assert!(!mode.agent_hub_active);

        // Switch to Agent Hub (Mission Control)
        assert!(mode.toggle_agent_hub());
        assert!(mode.agent_hub_active);

        // Toggle AI drawer from Agent Hub switches back to IDE mode + drawer open
        assert!(mode.toggle_ai_drawer());
        assert!(!mode.agent_hub_active);
        assert!(mode.ai_drawer_visible);

        // Toggle AI drawer off
        assert!(!mode.toggle_ai_drawer());
        assert!(!mode.ai_drawer_visible);
    }

    #[test]
    fn merge_refreshed_external_messages_upgrades_legacy_truncated_and_keeps_local_turns() {
        let mk = |id: &str, role: PersistedMessageRole, content: &str| PersistedMessage {
            id: id.to_string(),
            role,
            content: content.to_string(),
            thinking: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            timestamp_unix: 1,
        };
        let existing = vec![
            mk("agy-u-1", PersistedMessageRole::User, "Design module"),
            mk("agy-a-2", PersistedMessageRole::Assistant, "Truncated reply..."),
            mk("ext-art-999", PersistedMessageRole::System, "Cut off plan..."),
            mk("msg-u-1", PersistedMessageRole::User, "Local follow-up in Tylos"),
        ];
        let refreshed = vec![
            mk("agy-u-1", PersistedMessageRole::User, "Design module"),
            mk(
                "agy-a-2",
                PersistedMessageRole::Assistant,
                "Full untruncated reply with complete details and tables.",
            ),
        ];

        let (merged, changed) = merge_refreshed_external_messages(&existing, refreshed);
        assert!(changed);
        assert_eq!(merged.len(), 3);
        assert!(merged.iter().all(|m| !m.id.starts_with("ext-art-")));
        assert!(merged[1].content.contains("Full untruncated reply"));
        assert_eq!(merged[2].id, "msg-u-1");
        assert_eq!(merged[2].content, "Local follow-up in Tylos");
    }

    #[test]
    fn preferred_default_and_external_import_prefer_acp_over_pty() {
        let mk = |id: &str, tier: AgentTier, avail: bool| ChatProfileChoice {
            profile: tylos_agent::AgentProfile {
                id: id.to_string(),
                name: id.to_string(),
                tier,
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
                llm_config: None,
                is_builtin: true,
                available_hint: None,
            },
            availability: tylos_agent::DetectedAgentProfile {
                profile_id: id.to_string(),
                available: avail,
                resolved_program: None,
                reason: String::new(),
            },
        };
        let registry = AgentRegistry::default();
        // Even if PTY profiles appear before ACP in the list, ACP must win over PTY when
        // configured default (`tylos-native`) is unavailable.
        let choices = vec![
            mk("tylos-native", AgentTier::NativeAi, false),
            mk("codex-pty", AgentTier::ManagedPty, true),
            mk("agy-pty", AgentTier::ManagedPty, true),
            mk("agy-acp", AgentTier::Acp, true),
        ];
        assert_eq!(
            resolve_preferred_default_profile("tylos-native", &choices, &registry),
            "agy-acp"
        );
        assert_eq!(
            resolve_preferred_default_profile("agy-acp", &choices, &registry),
            "agy-acp"
        );
        // Importing an Antigravity conversation while `agy-pty` was accidentally selected
        // must stamp `agy-acp`, never `agy-pty`.
        assert_eq!(
            resolve_profile_for_external_import(
                ExternalHistorySource::Antigravity,
                "agy-pty",
                "agy-acp",
                &choices,
            ),
            "agy-acp"
        );
        assert_eq!(
            upgrade_pty_sibling_to_ready_acp("agy-pty", &choices).as_deref(),
            Some("agy-acp")
        );
        // Codex has no ready `codex-acp` in this list, so `codex-pty` does not falsely upgrade.
        assert_eq!(upgrade_pty_sibling_to_ready_acp("codex-pty", &choices), None);
    }
}
