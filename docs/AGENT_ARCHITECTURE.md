# Tylos Multi-Agent Orchestration & Worktree IDE Architecture

> **Tylos** combines a native Rust + GPUI (`gpui-kit`) IDE with a 3-tier hybrid multi-agent orchestration engine, isolated Git worktree workflows, a Mission Control / Dual Workspace UI, and a persistent background daemon (`tylosd`).

---

## 1. System Overview & Crate Topology

The Cargo workspace comprises **14 crates**:

- **Core IDE & Editing**: `tylos-app` (`tylos.exe` / `Tylos.exe`), `tylos-ui`, `tylos-editor`, `tylos-workspace`, `tylos-git`, `tylos-search`, `tylos-terminal`, `tylos-lsp`, `tylos-debug`, `tylos-ai`
- **Multi-Agent Runtime & Background Orchestration**:
  - `crates/tylos-agent`: Unified `AgentDriver` / `AgentSessionHandle` abstractions, `AgentRegistry` (built-in + BYOS profiles), `AgentEventBus`, Tier 1 ACP client, Tier 2 Managed PTY driver, Tier 3 Native AI driver + MCP client, and Fan-out / Review orchestrator.
  - `crates/tylos-ipc`: Cross-platform NDJSON IPC protocol (`DaemonRequest`, `DaemonResponse`, `DaemonEvent`) over Windows Named Pipes (`\\.\pipe\tylosd-<username>`) and Unix Domain Sockets (`$XDG_RUNTIME_DIR/tylosd.sock` / `/tmp/tylosd-<uid>.sock`).
  - `crates/tylos-daemon` (`tylosd`): Headless multi-client background server hosting `AgentManager`, `AgentTaskStore`, `ProjectRegistry`, and live session handles across UI restarts.
  - `crates/tylos-cli` (`tylos-cli` library & binary, also dispatched via `tylos task ...` and `tylos daemon ...` from `tylos-app`).

---

## 2. Three-Tier Hybrid Agent Runtime (`tylos-agent`, `tylos-terminal`, `tylos-ai`)

All agent tiers normalize into a common `AgentEvent` stream (`StatusChanged`, `ThinkingDelta`, `MarkdownDelta`, `ToolCallUpdate`, `PermissionRequired`, `PtyOutputUpdated`, `TurnCompleted`, `Error`) and `AgentStatus` lifecycle (`Working`, `WaitingForInput`, `Idle`, `Exited`, `Failed`):

1. **Tier 1 — ACP (`crates/tylos-agent/src/acp.rs`)**:
   - Newline-delimited JSON-RPC 2.0 over stdio (`initialize`, `session/new`, `session/prompt`, `session/cancel`).
   - Built-in profiles: `agy-acp` (`agy acp`), `gemini-acp` (`gemini --acp`), `claude-acp` (`claude-code-acp`), `codex-acp` (`codex-acp`), `opencode-acp` (`opencode acp`), plus custom BYOS ACP profiles in `settings.toml`.
   - Handles `session/update` streaming (`agent_thought_chunk`, `agent_message_chunk`, `tool_call`, `tool_call_update`), interactive `session/request_permission` (`ApproveOnce`, `ApproveAlways`, `Reject`), workspace-confined `fs/*`, and `terminal/*` backed by `tylos-terminal`.

2. **Tier 2 — Managed Agent PTY (`crates/tylos-agent/src/pty_driver.rs`, `crates/tylos-terminal`)**:
   - Spawns interactive CLI agents (`claude`, `codex`, `agy`, `opencode`, `aider`, custom BYOS PTY profiles) inside `TerminalSession::spawn_command` using ConPTY (`portable-pty`) + `vt100`.
   - **Windows Shim Resolution**: `resolve_command_for_spawn` enforces `PATHEXT` priority (`.exe`, `.com`, `.cmd`, `.bat`, `.ps1` checked before extensionless POSIX shims) and wraps `.cmd`/`.bat` via `cmd.exe /C` and `.ps1` via `pwsh.exe`/`powershell.exe -NoProfile -ExecutionPolicy Bypass -File` with `CREATE_NO_WINDOW`.
   - **Status Detection & Scrollback Persistence**: A cancellable background watchdog polls output cadence and prompt cues (`?`, `(y/n)`, `Allow`, `Approve`, `❯`, etc.) to transition `Working` -> `WaitingForInput` / `Idle` -> `Exited`. ANSI-stripped UTF-8 lines persist to `%LOCALAPPDATA%\Tylos\sessions\<id>.log` (2 MB ring cap).
   - Supports live toggling between **Chat View** (incremental sanitized text) and **Raw PTY View** (`TerminalSession::snapshot()` + raw keystroke forwarding).

3. **Tier 3 — Native Built-in AI + MCP (`crates/tylos-ai/src/{providers.rs, agent_loop.rs}`, `crates/tylos-agent/src/{native_driver.rs, mcp.rs}`)**:
   - Streaming HTTP (`reqwest` + `tokio`) across 6 backends: `OpenAi` (with multi-chunk `tool_calls` reassembly), `Anthropic` (top-level `system`, default `max_tokens=4096`, `thinking` + `tool_use`), `Gemini` (`streamGenerateContent?alt=sse`), `OpenAiCompatible`, `Ollama`, and `ManagedSidecar` (dynamic `llama-server` port resolution + 30s VRAM idle unload).
   - `BuiltinWorkspaceTools` wires workspace-confined tools from `tylos-editor` (`read_file`, `write_file`, `edit_file`), `tylos-search` (`search_text`, `find_files`), `tylos-git` (`git_status`, `git_diff`), `tylos-lsp` (`lsp_definition`, `lsp_references` with auto `did_open`, `lsp_diagnostics` from shared `diagnostics_cache`), and `tylos-terminal` (`run_command`).
   - `McpClient` (`Stdio` NDJSON + `Http` POST/SSE) exposes external MCP tools as `mcp__<server>__<tool>` inside `CompositeToolExecutor`, gated by a `tokio::select!` cancellable `PermissionGate`.
   - Automatically injects `ProjectRules` (`AGENTS.md`, `CLAUDE.md`, `.tylos/rules.md`, `.cursorrules`, `.cursor/rules/*.md`, capped at 64 KB).

---

## 3. Three-Tier Hierarchy, Git Worktrees & Project Rules

`crates/tylos-workspace/src/agent_store.rs` and `crates/tylos-git/src/worktree.rs` organize work into three persistent tiers:

1. **Tier 1 — Project (`ProjectEntry` in `%APPDATA%\Tylos\projects.json`)**:
   - Tracks registered repositories and `.tylos-workspace` roots alongside per-project `.tylos/project.toml` (`default_base_branch`, `preferred_agent_profile`, `worktree_setup`, `mcp_servers`).
2. **Tier 2 — Agent Task / Workspace (`AgentTaskRecord` in `%APPDATA%\Tylos\tasks\<project-id>.json`)**:
   - Each task runs either in an isolated Git worktree + branch (`TaskWorkspaceKind::Worktree`) or in `"Current Tree"` (`TaskWorkspaceKind::CurrentTree`).
   - **Windows Path Hygiene**: Worktree paths default to short deterministic locations `%LOCALAPPDATA%\Tylos\worktrees\<repo-hash-8>\<short-id>` (or repo-local `.tylos-worktrees/<short-id>`), stripping `\\?\` verbatim prefixes.
   - **Worktree Setup & Safe Cleanup**: Setup hooks copy `.env*` regular files and optionally create NTFS directory junctions (`cmd /C mklink /J` with `CREATE_NO_WINDOW`) for `node_modules` / `.venv` (never deep-copying `node_modules` or `target`). Removal unlinks reparse points (`std::fs::remove_dir`) prior to `git worktree remove` so base directories are never deleted recursively.
   - **Atomic Writes & Crash Reconciliation**: Both `ProjectRegistry` and `AgentTaskStore` write via temp-file + `sync_all` + atomic `rename`. On startup, `reconcile_stale_tasks` transitions orphaned `Running` / `WaitingForInput` tasks to `Failed` / `Exited` with an interruption note.
3. **Tier 3 — Threads & Review (`AgentThreadRecord` + `ReviewAnnotation`)**:
   - Stores chat/PTY history (`PersistedMessage`, `PersistedToolCall`), `session_log_id`, and line-level inline diff review annotations (`file_path`, `line`, `AnnotationSide`, `note`, `resolved`).

---

## 4. Dual Workspace UI, Unified Inbox, Review Loop & Fan-out (`tylos-ui`)

- **Dual Workspace Mode (`Ctrl+Shift+A` / `ToggleAgentHub`)**:
  - **IDE Code Mode + Right AI Drawer (`Ctrl+Shift+I` / `ToggleAiDrawer`)**: Standard multi-pane code IDE with a collapsible right-hand `AgentChatView` drawer.
  - **Agent Hub / Mission Control Mode**: Full 3-column workspace (`Projects -> Tasks/Worktrees -> Threads/Review` | `Unified Inbox / Agent Chat / Diff Review & Compare` | `Worktree Inspector & Open in Editor`).
- **Rich Agent Chat (`agent_chat.rs`)**:
  - Per-message `Entity<TextViewState>` updated incrementally via `push_str` and rendered with `TextView::new(&state).stream_fade(true)`.
  - Collapsible `Thinking` sections (`Collapsible`), `ToolCall` cards, interactive `Approve` / `Approve Always` / `Reject` buttons, tier-aware profile availability selector, `Chat` / `Raw PTY` toggle, and `@file` fuzzy attachment autocomplete (`tylos_search::fuzzy_filter_files`).
- **Unified Agent Inbox (`agent_inbox.rs`)**:
  - Aggregates tasks across all registered projects into `Needs Attention`, `Running`, `Ready for Review` (with `+N -M` counts), and `Failed / Exited`. Clicking any item jumps straight to its Project + Worktree + Chat/Diff Review.
- **Diff Review Loop, Merge Pipeline & Fan-out (`agent_review.rs`)**:
  - Uses `gpui_kit::component::diff::{Diff, DiffState, DiffAnnotation}` for inline `file:line + note` annotations persisted in `AgentTaskStore`, plus `"Send Review Comments to Agent"` (`format_review_comments_prompt`).
  - **1-Click Commit -> Merge -> Archive**: Generates AI commit messages (with deterministic fallback), merges via `Merge` / `Squash` / `Rebase` (`merge_worktree_branch`), and archives/removes the worktree (`remove_worktree` + `prune_worktrees`).
  - **Fan-out / Compare Agents**: Launches 1 prompt across 2–3 agent profiles on parallel worktrees (`launch_fan_out`), compares `merge-base` diffs (`compare_fan_out_diffs`), and merges the winner while cleaning up loser worktrees/branches (`pick_fan_out_winner`).
  - **`"Open in Editor"` Dirty-Tab Guard**: Prompts via `PendingConfirm::OpenWorktreeInEditor` if unsaved tabs exist; once clean/confirmed, closes old tabs, waits for prior-root `LspManager::shutdown_all()` before reloading the LSP registry, updates `active_editor_roots` without polluting `ProjectRegistry` with temporary worktree paths, and opens the selected worktree as the active Editor workspace.

---

## 5. Persistent Daemon (`tylosd`), CLI (`tylos task`), & GPUI Performance Design

- **Daemon & IPC (`tylos-ipc`, `tylos-daemon`)**:
  - Uses NDJSON framing over Windows Named Pipes (`\\.\pipe\tylosd-<user>`) or Unix Domain Sockets.
  - On Windows, the server pre-creates the next `ServerOptions::create(&pipe_name)` instance immediately after `connect().await` before spawning `handle_client`, preventing `ERROR_PIPE_BUSY` when long-lived `SubscribeEvents` streams run concurrently with short-lived `tylos task` commands.
  - When connected (`daemon_auto_start = true` or manual connect), `Tylos.exe` delegates `StartTask`, `SendPrompt`, `SendRawPty`, `RespondPermission`, `StopTask`, `ArchiveTask`, and `MergeTask` to `tylosd`, updating UI task metadata/inbox in-place from `TaskStarted` and `DaemonEvent::TaskUpdated` while letting `tylosd` remain the sole writer of `%APPDATA%\Tylos\tasks\<project-id>.json` (avoiding store write races). When `tylosd` is offline, `Tylos.exe` operates seamlessly with the in-process `tylos-agent` runtime and shuts down active sessions cleanly on window close.
- **CLI Subcommand Dispatch (`tylos-cli`, `tylos-app`)**:
  - `tylos task <start|list|attach|logs|stop|diff|merge>` and `tylos daemon <status|start|stop>` run via either `tylos-cli.exe` or `tylos.exe` (detected at the top of `main()` before GPUI initialization, attaching parent console on Windows only when stdout/stderr handles are absent so piped output is preserved).
- **GPUI Performance & Render Isolation**:
  - Heavy `WorkspaceWatcher` and `LspManager` servers attach **only** to the active Editor roots (`active_editor_roots`); background worktrees receive `lsp_manager = None` and `diagnostics_cache = None` and update exclusively via `AgentEvent`s and lightweight `git diff` / `git status` summaries.
  - Streaming tokens and PTY updates notify only the isolated `AgentChatView` / `AgentInboxView` / `AgentReviewView` GPUI entities, never re-rendering untouched `EditorState` tabs or re-indexing the workspace on every token.
