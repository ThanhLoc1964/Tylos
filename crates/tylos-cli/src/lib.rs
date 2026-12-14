//! Command-line interface for `tylos task|daemon|worktree|pr|schedule|projects|profiles|skill`,
//! shared by the standalone `tylos-cli` binary and `tylos` (`Tylos.exe`) dispatch.

pub mod mcp_serve;

use anyhow::{Context, Result, bail};
use clap::error::ErrorKind;
use clap::{Parser, Subcommand, ValueEnum};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tylos_agent::{AgentEvent, AgentRegistry, PermissionDecision, ToolCallStatus};
use tylos_git::{
    MergeStrategy, PrCreateOptions, WorktreeSetupOptions, create_worktree, inspect_pr_checks,
    list_worktrees, prune_worktrees, push_and_create_pr, remove_worktree,
};
use tylos_ipc::{
    DaemonEvent, DaemonRequest, DaemonResponse, IpcClient, IpcEndpoint, MergeTaskParams,
    StartTaskParams, TaskSummary,
};
use tylos_workspace::{
    PersistedTaskStatus, ProjectRegistry, ScheduledTaskRecord, TaskWorkspaceKind,
    check_for_updates, install_windows_context_menu, install_windows_desktop_app, load_settings,
    resolve_tylos_gui_exe, resolve_update_manifest_url, uninstall_windows_context_menu,
    uninstall_windows_desktop_app, windows_context_menu_status, windows_desktop_app_status,
};

const HELP_TEMPLATE: &str = "\
{about-with-newline}
USAGE:
  {usage}

SUBCOMMANDS:
{subcommands}

OPTIONS:
{options}
";

const BUILTIN_SELF_DRIVING_SKILL: &str = r#"---
name: tylos-cli
description: Orchestrate isolated git worktrees, background AI agent tasks, verification gates, checkpoints, schedules, and PRs via the Tylos daemon CLI.
---

# Tylos Self-Driving CLI Guide

Use `tylos` (or `tylos-cli`) to spawn and orchestrate parallel worktree-isolated agent tasks backed by `tylosd`.

## Core Workflow
1. Check daemon & profiles:
   - `tylos daemon status --json`
   - `tylos profiles --json`
2. Start a task in an isolated git worktree (reads prompt from stdin when `-` is passed):
   - `tylos task start --project <PATH> --profile <ID> --base main --json "Implement feature X"`
   - `tylos task start --attach --ndjson "Fix failing tests"`
3. Observe, wait, steer, and approve permissions:
   - `tylos task list --json`
   - `tylos task show <TASK_ID> --json`
   - `tylos task send <TASK_ID> "Also add unit tests"`
   - `tylos task wait <TASK_ID> --timeout 300 --json`
   - `tylos task approve <TASK_ID> <REQ_ID> [--always]`
   - `tylos task deny <TASK_ID> <REQ_ID>`
4. Verify, rewind, diff, merge, or open a GitHub PR:
   - `tylos task verify <TASK_ID> --json`
   - `tylos task diff <TASK_ID> --patch`
   - `tylos task rewind <TASK_ID> <CHECKPOINT_ID>`
   - `tylos task merge <TASK_ID> --strategy squash --message "feat: ..."`
   - `tylos pr create <TASK_ID> --title "feat: ..." [--draft]`
   - `tylos pr checks <TASK_ID>`
5. Worktrees & background schedules:
   - `tylos worktree create <BRANCH> --project <PATH> --base main`
   - `tylos worktree list --project <PATH> --json`
   - `tylos schedule create "nightly-audit" --project <PATH> --interval 86400 --prompt "Run cargo test and report"`
"#;

#[derive(Debug, Parser)]
#[command(
    name = "tylos",
    version,
    about = "Tylos Multi-Agent IDE & Worktree Orchestrator CLI",
    help_template = HELP_TEMPLATE,
    subcommand_help_heading = "SUBCOMMANDS"
)]
struct Cli {
    /// Override IPC endpoint (Named Pipe or Unix socket path)
    #[arg(long, global = true, value_name = "PIPE_OR_SOCK")]
    endpoint: Option<String>,

    /// Format output as pretty JSON
    #[arg(long, global = true)]
    json: bool,

    /// Stream live events as newline-delimited JSON (NDJSON)
    #[arg(long, global = true)]
    ndjson: bool,

    #[command(subcommand)]
    command: Option<TopCommand>,
}

#[derive(Debug, Subcommand)]
enum TopCommand {
    /// Run a one-shot headless agent prompt (CI / automation friendly)
    Run {
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
        #[arg(long, alias = "agent", value_name = "ID")]
        profile: Option<String>,
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        #[arg(long = "current-tree", alias = "no-worktree")]
        current_tree: bool,
        /// Automatically approve tool permission requests during headless execution
        #[arg(long)]
        auto_approve: bool,
        /// Fail immediately with non-zero exit code if the agent requests permission
        #[arg(long)]
        fail_on_permission: bool,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Prompt text (pass `-` to read from stdin)
        #[arg(value_name = "PROMPT")]
        prompt: Vec<String>,
    },
    /// Run the Embedded Tylos IDE MCP Server over stdio (exposes LSP, search, symbols, Git, memory, tasks & jobs)
    McpServe {
        #[arg(long, short = 'w', alias = "project", value_name = "PATH")]
        workspace: Option<PathBuf>,
    },
    /// Manage Tylos agent tasks via tylosd
    #[command(help_template = HELP_TEMPLATE)]
    Task {
        #[command(subcommand)]
        sub: Option<TaskCommand>,
    },
    /// Manage the Tylos background agent daemon (tylosd)
    #[command(help_template = HELP_TEMPLATE)]
    Daemon {
        #[command(subcommand)]
        sub: Option<DaemonCommand>,
    },
    /// Manage isolated Git worktrees directly
    #[command(help_template = HELP_TEMPLATE)]
    Worktree {
        #[command(subcommand)]
        sub: Option<WorktreeCommand>,
    },
    /// Push task branches and create/inspect GitHub Pull Requests via `gh`
    #[command(help_template = HELP_TEMPLATE)]
    Pr {
        #[command(subcommand)]
        sub: Option<PrCommand>,
    },
    /// Manage recurring background agent schedules in tylosd
    #[command(help_template = HELP_TEMPLATE)]
    Schedule {
        #[command(subcommand)]
        sub: Option<ScheduleCommand>,
    },
    /// List registered Tylos projects
    Projects,
    /// List configured and detected agent profiles
    Profiles,
    /// Print the built-in self-driving SKILL.md guide for external agents
    Skill,
    /// Manage Windows Explorer right-click 'Open with Tylos' shell integration
    #[command(name = "shell-integration", help_template = HELP_TEMPLATE)]
    ShellIntegration {
        #[command(subcommand)]
        sub: Option<ShellIntegrationCommand>,
    },
    /// Check GitHub Releases or latest.json for a newer Tylos version
    Update {
        /// Optional manifest or GitHub Releases API URL (overrides settings.toml / TYLOS_UPDATE_URL)
        #[arg(long, value_name = "URL")]
        url: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ShellIntegrationCommand {
    /// Show whether 'Open with Tylos' is registered in Windows Explorer
    Status,
    /// Register 'Open with Tylos' in Windows Explorer (folders, folder backgrounds & files; no admin required)
    Install {
        /// Optional explicit path to tylos.exe (defaults to the GUI executable next to this binary)
        #[arg(long, value_name = "PATH")]
        exe: Option<PathBuf>,
    },
    /// Remove 'Open with Tylos' from Windows Explorer right-click menus
    Uninstall,
    /// Register Tylos as a full Windows desktop app (Start Menu shortcut, Desktop shortcut, Win+R, Open with & Installed Apps)
    #[command(name = "install-app")]
    InstallApp {
        /// Optional explicit path to tylos.exe (defaults to the GUI executable next to this binary)
        #[arg(long, value_name = "PATH")]
        exe: Option<PathBuf>,
        /// Skip creating the Desktop shortcut (still creates Start Menu shortcut & OS registration)
        #[arg(long)]
        no_desktop: bool,
    },
    /// Remove Tylos Start Menu/Desktop shortcuts, App Paths, Installed Apps entry, and Explorer context menu
    #[command(name = "uninstall-app")]
    UninstallApp,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMergeStrategy {
    Merge,
    Squash,
    Rebase,
}

impl From<CliMergeStrategy> for MergeStrategy {
    fn from(value: CliMergeStrategy) -> Self {
        match value {
            CliMergeStrategy::Merge => MergeStrategy::Merge,
            CliMergeStrategy::Squash => MergeStrategy::Squash,
            CliMergeStrategy::Rebase => MergeStrategy::Rebase,
        }
    }
}

#[derive(Debug, Subcommand)]
enum TaskCommand {
    /// Start a new agent task (in an isolated git worktree by default)
    Start {
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
        #[arg(long, alias = "agent", value_name = "ID")]
        profile: Option<String>,
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        #[arg(long = "current-tree", alias = "no-worktree")]
        current_tree: bool,
        #[arg(long, short = 'a')]
        attach: bool,
        /// Prompt text (pass `-` to read prompt from stdin)
        #[arg(value_name = "PROMPT")]
        prompt: Vec<String>,
    },
    /// List tasks managed by tylosd
    List {
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Show full persisted task detail, threads, checkpoints, and pending permissions
    Show { task_id: String },
    /// Send a follow-up prompt to an existing task
    Send {
        task_id: String,
        #[arg(long, short = 'a')]
        attach: bool,
        /// Follow-up prompt text (pass `-` to read from stdin)
        #[arg(value_name = "PROMPT")]
        prompt: Vec<String>,
    },
    /// Stream live events for a task until completion or detach
    Attach { task_id: String },
    /// Wait for a task to finish its current turn or exit (with optional timeout)
    Wait {
        task_id: String,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Automatically approve any permission prompts while waiting
        #[arg(long)]
        auto_approve: bool,
        /// Fail with exit code 2 if the task pauses on a permission prompt
        #[arg(long)]
        fail_on_permission: bool,
    },
    /// Print recent logs/messages for a task
    Logs {
        task_id: String,
        #[arg(long, short = 'n', default_value_t = 100)]
        tail: usize,
    },
    /// Soft-cancel the currently running turn on a task (keeps session alive)
    Cancel { task_id: String },
    /// Stop a running task
    Stop { task_id: String },
    /// Permanently delete a task record and stop any running session
    Delete { task_id: String },
    /// Show diff summary or patch for a task
    Diff {
        task_id: String,
        #[arg(long, short = 'p')]
        patch: bool,
    },
    /// Merge a completed worktree task branch back into base/target branch
    Merge {
        task_id: String,
        #[arg(long, value_name = "BRANCH")]
        target: Option<String>,
        #[arg(long, value_enum, default_value_t = CliMergeStrategy::Merge)]
        strategy: CliMergeStrategy,
        #[arg(long, short = 'm', value_name = "MSG")]
        message: Option<String>,
        #[arg(long)]
        keep_worktree: bool,
    },
    /// Approve a pending permission prompt for a task
    Approve {
        task_id: String,
        request_id: String,
        #[arg(long)]
        always: bool,
    },
    /// Deny/reject a pending permission prompt for a task
    Deny {
        task_id: String,
        request_id: String,
    },
    /// Archive a task and clean up its worktree/session
    Archive { task_id: String },
    /// Run the project verification gate (build/test) inside the task workspace
    Verify { task_id: String },
    /// Rewind a task workspace back to a captured shadow-git checkpoint
    Rewind {
        task_id: String,
        checkpoint_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Check whether tylosd is running
    Status,
    /// Start tylosd in the background if not already running
    Start,
    /// Shut down tylosd gracefully
    Stop,
}

#[derive(Debug, Subcommand)]
enum WorktreeCommand {
    /// Create a new git worktree on `<BRANCH>`
    Create {
        branch: String,
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        #[arg(long, value_name = "DIR")]
        path: Option<PathBuf>,
    },
    /// List git worktrees for a repository
    List {
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Remove a git worktree cleanly
    Remove {
        worktree_path: PathBuf,
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Prune stale git worktree metadata
    Prune {
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum PrCommand {
    /// Push a task's worktree branch and open a GitHub PR via `gh`
    Create {
        task_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        draft: bool,
    },
    /// Inspect CI checks for a task's pull request via `gh pr checks`
    Checks { task_id: String },
}

#[derive(Debug, Subcommand)]
enum ScheduleCommand {
    /// List all background schedules persisted in tylosd
    List,
    /// Create or update a recurring scheduled task
    Create {
        name: String,
        #[arg(long, short = 'p', value_name = "PATH")]
        project: Option<PathBuf>,
        #[arg(long, value_name = "PROMPT")]
        prompt: String,
        #[arg(long, value_name = "CRON")]
        cron: Option<String>,
        #[arg(long, value_name = "SECS")]
        interval: Option<u64>,
        #[arg(long, value_name = "ID")]
        profile: Option<String>,
        #[arg(long = "current-tree")]
        current_tree: bool,
    },
    /// Delete a schedule by ID
    Delete { schedule_id: String },
}

/// Entrypoint called by both `tylos-cli` and `Tylos.exe` (`tylos-app`).
pub fn run_cli(args: &[String]) -> Result<i32> {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    run_cli_with_io(args, None, true, &mut stdout, &mut stderr)
}

/// Test seam allowing an explicit IPC endpoint override and auto-start toggle.
pub fn run_cli_with_endpoint(
    args: &[String],
    endpoint: Option<IpcEndpoint>,
    auto_start: bool,
) -> Result<i32> {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    run_cli_with_io(args, endpoint, auto_start, &mut stdout, &mut stderr)
}

/// Full test seam capturing stdout and stderr streams directly.
pub fn run_cli_with_io(
    args: &[String],
    endpoint: Option<IpcEndpoint>,
    auto_start: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build tokio CLI runtime")?;
    rt.block_on(run_cli_async(args, endpoint, auto_start, out, err))
}

fn resolve_prompt_parts(parts: &[String]) -> Result<String> {
    if parts.len() == 1 && parts[0] == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read prompt from stdin")?;
        return Ok(buf.trim().to_string());
    }
    Ok(parts.join(" ").trim().to_string())
}

fn resolve_project_root(project: Option<PathBuf>) -> Result<PathBuf> {
    match project {
        Some(p) => Ok(p),
        None => std::env::current_dir().context("failed to determine current directory"),
    }
}

async fn ensure_connected(client: &IpcClient, auto_start: bool) -> Result<()> {
    if auto_start {
        client.ensure_daemon_running(None).await?;
    }
    Ok(())
}

async fn run_cli_async(
    args: &[String],
    endpoint_override: Option<IpcEndpoint>,
    auto_start: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let normalized_args: Vec<String> = if args.is_empty() {
        vec!["tylos".to_string()]
    } else {
        args.to_vec()
    };

    let cli = match Cli::try_parse_from(&normalized_args) {
        Ok(c) => c,
        Err(e) => match e.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                write!(out, "{e}")?;
                return Ok(0);
            }
            _ => {
                write!(err, "{e}")?;
                return Ok(2);
            }
        },
    };

    let endpoint = endpoint_override
        .or_else(|| cli.endpoint.as_deref().map(IpcEndpoint::from_override))
        .unwrap_or_else(IpcEndpoint::default_endpoint);
    let client = IpcClient::new(endpoint);
    let json_output = cli.json;
    let ndjson_output = cli.ndjson;

    let Some(cmd) = cli.command else {
        let mut app = <Cli as clap::CommandFactory>::command();
        let help = app.render_help().to_string();
        writeln!(out, "{help}")?;
        return Ok(0);
    };

    match cmd {
        TopCommand::Run {
            project,
            profile,
            model,
            base,
            current_tree,
            auto_approve,
            fail_on_permission,
            timeout,
            prompt,
        } => {
            let prompt_text = resolve_prompt_parts(&prompt)?;
            if prompt_text.is_empty() {
                writeln!(err, "Error: prompt is required (`tylos run \"...\"`).")?;
                return Ok(2);
            }
            let root = resolve_project_root(project)?;
            ensure_connected(&client, auto_start).await?;
            let resp = client
                .request(DaemonRequest::StartTask(StartTaskParams {
                    project_root: root,
                    prompt: prompt_text,
                    title: None,
                    agent_profile_id: profile,
                    model_id: model,
                    base_branch: base,
                    use_worktree: !current_tree,
                    ..Default::default()
                }))
                .await?;
            match resp {
                DaemonResponse::TaskStarted { task } => {
                    wait_for_task(
                        &client,
                        &task.id,
                        timeout,
                        auto_approve,
                        fail_on_permission,
                        json_output,
                        ndjson_output,
                        true,
                        out,
                        err,
                    )
                    .await
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TopCommand::McpServe { workspace } => {
            let root = resolve_project_root(workspace)?;
            mcp_serve::run_mcp_stdio_server(root).await?;
            Ok(0)
        }
        TopCommand::Skill => {
            writeln!(out, "{BUILTIN_SELF_DRIVING_SKILL}")?;
            Ok(0)
        }
        TopCommand::Projects => handle_projects(&client, auto_start, json_output, out, err).await,
        TopCommand::Profiles => handle_profiles(json_output, out),
        TopCommand::Daemon { sub } => match sub {
            Some(d) => handle_daemon_cmd(&client, d, json_output, out, err).await,
            None => {
                let mut app = <Cli as clap::CommandFactory>::command();
                if let Some(sub_cmd) = app.find_subcommand_mut("daemon") {
                    writeln!(out, "{}", sub_cmd.render_help())?;
                }
                Ok(0)
            }
        },
        TopCommand::Task { sub } => match sub {
            Some(t) => {
                handle_task_cmd(&client, auto_start, t, json_output, ndjson_output, out, err).await
            }
            None => {
                let mut app = <Cli as clap::CommandFactory>::command();
                if let Some(sub_cmd) = app.find_subcommand_mut("task") {
                    writeln!(out, "{}", sub_cmd.render_help())?;
                }
                Ok(0)
            }
        },
        TopCommand::Worktree { sub } => match sub {
            Some(w) => handle_worktree_cmd(w, json_output, out, err),
            None => {
                let mut app = <Cli as clap::CommandFactory>::command();
                if let Some(sub_cmd) = app.find_subcommand_mut("worktree") {
                    writeln!(out, "{}", sub_cmd.render_help())?;
                }
                Ok(0)
            }
        },
        TopCommand::Pr { sub } => match sub {
            Some(p) => handle_pr_cmd(&client, auto_start, p, json_output, out, err).await,
            None => {
                let mut app = <Cli as clap::CommandFactory>::command();
                if let Some(sub_cmd) = app.find_subcommand_mut("pr") {
                    writeln!(out, "{}", sub_cmd.render_help())?;
                }
                Ok(0)
            }
        },
        TopCommand::Schedule { sub } => match sub {
            Some(s) => handle_schedule_cmd(&client, auto_start, s, json_output, out, err).await,
            None => {
                let mut app = <Cli as clap::CommandFactory>::command();
                if let Some(sub_cmd) = app.find_subcommand_mut("schedule") {
                    writeln!(out, "{}", sub_cmd.render_help())?;
                }
                Ok(0)
            }
        },
        TopCommand::ShellIntegration { sub } => match sub {
            Some(cmd) => handle_shell_integration(cmd, json_output, out, err),
            None => {
                let mut app = <Cli as clap::CommandFactory>::command();
                if let Some(sub_cmd) = app.find_subcommand_mut("shell-integration") {
                    writeln!(out, "{}", sub_cmd.render_help())?;
                }
                Ok(0)
            }
        },
        TopCommand::Update { url } => handle_update_check(url, json_output, out, err).await,
    }
}

async fn handle_update_check(
    url_override: Option<String>,
    json_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let settings = load_settings();
    let manifest_url = url_override
        .filter(|s| !s.trim().is_empty())
        .or_else(|| resolve_update_manifest_url(&settings.update_manifest_url));
    let Some(target_url) = manifest_url else {
        writeln!(
            err,
            "No update URL configured. Pass --url <MANIFEST_URL> or set `update_manifest_url` in settings.toml."
        )?;
        return Ok(2);
    };
    let info = check_for_updates(env!("CARGO_PKG_VERSION"), &target_url).await?;
    if json_output {
        writeln!(out, "{}", serde_json::to_string_pretty(&info)?)?;
        return Ok(0);
    }
    if info.update_available {
        writeln!(
            out,
            "Update available: v{} -> v{}",
            info.current_version, info.latest_version
        )?;
        writeln!(out, "  Download : {}", info.download_url)?;
        if let Some(sha) = info.asset_sha256 {
            writeln!(out, "  SHA-256  : {sha}")?;
        }
        if !info.notes_url.is_empty() {
            writeln!(out, "  Notes    : {}", info.notes_url)?;
        }
    } else {
        writeln!(out, "Tylos v{} is up to date.", info.current_version)?;
    }
    Ok(0)
}

fn handle_shell_integration(
    cmd: ShellIntegrationCommand,
    json_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    match cmd {
        ShellIntegrationCommand::Status => {
            let st = windows_context_menu_status();
            let app_st = windows_desktop_app_status();
            if json_output {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "context_menu": st,
                        "desktop_app": app_st,
                    }))?
                )?;
            } else if !st.supported {
                writeln!(out, "Windows desktop & Explorer integration is only supported on Windows.")?;
            } else {
                writeln!(
                    out,
                    "Desktop App: {}",
                    if app_st.start_menu_shortcut && app_st.app_paths_registered {
                        "installed"
                    } else {
                        "not installed (run `tylos shell-integration install-app`)"
                    }
                )?;
                writeln!(
                    out,
                    "  Start Menu : {}",
                    if app_st.start_menu_shortcut { "yes" } else { "no" }
                )?;
                writeln!(
                    out,
                    "  Desktop    : {}",
                    if app_st.desktop_shortcut { "yes" } else { "no" }
                )?;
                writeln!(
                    out,
                    "  App Paths  : {}",
                    if app_st.app_paths_registered { "yes" } else { "no" }
                )?;
                if st.installed {
                    let exe = st
                        .registered_exe
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    writeln!(out, "Context Menu: installed (Open with Tylos)")?;
                    writeln!(out, "  Executable : {exe}")?;
                    writeln!(out, "  Folders    : {}", if st.directory_registered { "yes" } else { "no" })?;
                    writeln!(out, "  Background : {}", if st.background_registered { "yes" } else { "no" })?;
                    writeln!(out, "  Files      : {}", if st.file_registered { "yes" } else { "no" })?;
                    if !st.matches_current_exe {
                        writeln!(out, "  Note       : registered path differs from current tylos.exe (run `install-app` to update)")?;
                    }
                } else {
                    writeln!(out, "Context Menu: not installed (run `tylos shell-integration install`)")?;
                }
            }
            Ok(0)
        }
        ShellIntegrationCommand::Install { exe } => {
            let target_exe = match exe.or_else(resolve_tylos_gui_exe) {
                Some(p) => p,
                None => {
                    writeln!(err, "Error: could not resolve tylos.exe path; pass --exe <PATH>.")?;
                    return Ok(1);
                }
            };
            install_windows_context_menu(&target_exe)?;
            let st = windows_context_menu_status();
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
            } else {
                writeln!(
                    out,
                    "Registered 'Open with Tylos' in Windows Explorer (folders, backgrounds & files) -> {}",
                    target_exe.display()
                )?;
            }
            Ok(0)
        }
        ShellIntegrationCommand::Uninstall => {
            uninstall_windows_context_menu()?;
            let st = windows_context_menu_status();
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
            } else {
                writeln!(out, "Removed 'Open with Tylos' from Windows Explorer context menus.")?;
            }
            Ok(0)
        }
        ShellIntegrationCommand::InstallApp { exe, no_desktop } => {
            let target_exe = match exe.or_else(resolve_tylos_gui_exe) {
                Some(p) => p,
                None => {
                    writeln!(err, "Error: could not resolve tylos.exe path; pass --exe <PATH>.")?;
                    return Ok(1);
                }
            };
            let st = install_windows_desktop_app(&target_exe, !no_desktop)?;
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
            } else {
                writeln!(
                    out,
                    "Registered Tylos desktop app (Start Menu{}, Win+R, Open with, Explorer) -> {}",
                    if st.desktop_shortcut { ", Desktop" } else { "" },
                    target_exe.display()
                )?;
            }
            Ok(0)
        }
        ShellIntegrationCommand::UninstallApp => {
            uninstall_windows_desktop_app()?;
            let st = windows_desktop_app_status();
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
            } else {
                writeln!(out, "Removed Tylos Start Menu/Desktop shortcuts and Windows app registration.")?;
            }
            Ok(0)
        }
    }
}

async fn handle_projects(
    client: &IpcClient,
    auto_start: bool,
    json_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    if auto_start {
        let _ = client.ensure_daemon_running(None).await;
    }
    let projects = match client.request(DaemonRequest::ListProjects).await {
        Ok(DaemonResponse::ProjectList { projects }) => projects,
        Ok(DaemonResponse::Error { message }) => {
            writeln!(err, "Error: {message}")?;
            return Ok(1);
        }
        _ => ProjectRegistry::load().map(|r| r.projects).unwrap_or_default(),
    };
    if json_output {
        writeln!(out, "{}", serde_json::to_string_pretty(&projects)?)?;
        return Ok(0);
    }
    if projects.is_empty() {
        writeln!(out, "No registered projects.")?;
        return Ok(0);
    }
    writeln!(out, "{:<24} {:<20} {}", "PROJECT ID", "NAME", "ROOT PATH")?;
    for p in projects {
        writeln!(out, "{:<24} {:<20} {}", p.id, p.name, p.root_path.display())?;
    }
    Ok(0)
}

fn handle_profiles(json_output: bool, out: &mut dyn Write) -> Result<i32> {
    let settings = load_settings();
    let registry = AgentRegistry::from_settings(&settings);
    let detected = registry.detect_available();
    if json_output {
        let payload: Vec<serde_json::Value> = registry
            .profiles()
            .iter()
            .map(|p| {
                let av = detected.iter().find(|d| d.profile_id == p.id);
                serde_json::json!({
                    "id": p.id,
                    "name": p.name,
                    "tier": p.tier.label(),
                    "available": av.is_some_and(|d| d.available),
                    "reason": av.map(|d| d.reason.as_str()).unwrap_or(""),
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&payload)?)?;
        return Ok(0);
    }
    writeln!(
        out,
        "{:<22} {:<10} {:<10} {}",
        "PROFILE ID", "TIER", "STATUS", "DETAILS"
    )?;
    for p in registry.profiles() {
        let av = detected.iter().find(|d| d.profile_id == p.id);
        let status = if av.is_some_and(|d| d.available) {
            "ready"
        } else {
            "offline"
        };
        let reason = av.map(|d| d.reason.as_str()).unwrap_or("");
        writeln!(
            out,
            "{:<22} {:<10} {:<10} {}",
            p.id,
            p.tier.label(),
            status,
            reason
        )?;
    }
    Ok(0)
}

async fn handle_daemon_cmd(
    client: &IpcClient,
    cmd: DaemonCommand,
    json_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    match cmd {
        DaemonCommand::Status => match client.ping().await {
            Ok(DaemonResponse::Pong {
                version,
                protocol_version,
                pid,
                uptime_secs,
            }) => {
                if json_output {
                    writeln!(
                        out,
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "running": true,
                            "version": version,
                            "protocol_version": protocol_version,
                            "pid": pid,
                            "uptime_secs": uptime_secs,
                            "endpoint": client.endpoint().as_str(),
                        }))?
                    )?;
                } else {
                    writeln!(
                        out,
                        "tylosd is running (version={version}, proto=v{protocol_version}, pid={pid}, uptime={uptime_secs}s, endpoint={})",
                        client.endpoint().as_str()
                    )?;
                }
                Ok(0)
            }
            Ok(other) => {
                writeln!(err, "Unexpected daemon response: {other:?}")?;
                Ok(1)
            }
            Err(_) => {
                if json_output {
                    writeln!(
                        out,
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "running": false,
                            "endpoint": client.endpoint().as_str(),
                        }))?
                    )?;
                } else {
                    writeln!(
                        out,
                        "tylosd is stopped (endpoint={})",
                        client.endpoint().as_str()
                    )?;
                }
                Ok(1)
            }
        },
        DaemonCommand::Start => {
            client.ensure_daemon_running(None).await?;
            match client.ping().await? {
                DaemonResponse::Pong { pid, .. } => {
                    writeln!(
                        out,
                        "tylosd ready (pid={pid}, endpoint={})",
                        client.endpoint().as_str()
                    )?;
                    Ok(0)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        DaemonCommand::Stop => match client.request(DaemonRequest::Shutdown).await {
            Ok(DaemonResponse::Ok { message }) => {
                writeln!(
                    out,
                    "{}",
                    message.unwrap_or_else(|| "tylosd stopped".to_string())
                )?;
                Ok(0)
            }
            Ok(DaemonResponse::Error { message }) => {
                writeln!(err, "Error stopping tylosd: {message}")?;
                Ok(1)
            }
            Ok(other) => {
                writeln!(err, "Unexpected response: {other:?}")?;
                Ok(1)
            }
            Err(_) => {
                writeln!(out, "tylosd is not running")?;
                Ok(0)
            }
        },
    }
}

async fn handle_task_cmd(
    client: &IpcClient,
    auto_start: bool,
    cmd: TaskCommand,
    json_output: bool,
    ndjson_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    match cmd {
        TaskCommand::Start {
            project,
            profile,
            model,
            base,
            title,
            current_tree,
            attach,
            prompt,
        } => {
            let prompt_text = resolve_prompt_parts(&prompt)?;
            if prompt_text.is_empty() {
                writeln!(err, "Error: prompt is required (`tylos task start \"...\"`).")?;
                return Ok(2);
            }
            let root = resolve_project_root(project)?;
            ensure_connected(client, auto_start).await?;
            let resp = client
                .request(DaemonRequest::StartTask(StartTaskParams {
                    project_root: root,
                    prompt: prompt_text,
                    title,
                    agent_profile_id: profile,
                    model_id: model,
                    base_branch: base,
                    use_worktree: !current_tree,
                    ..Default::default()
                }))
                .await?;
            match resp {
                DaemonResponse::TaskStarted { task } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::to_string_pretty(&task)?)?;
                    } else if ndjson_output {
                        writeln!(out, "{}", serde_json::to_string(&task)?)?;
                    } else {
                        writeln!(
                            out,
                            "Started task {} ({}) [profile={}]",
                            task.id, task.title, task.agent_profile_id
                        )?;
                        if let Some(wt) = task.workspace_kind.worktree_path() {
                            writeln!(out, "  worktree: {}", wt.display())?;
                        }
                    }
                    if attach {
                        return attach_loop(client, &task.id, ndjson_output, out, err).await;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::List { project } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::ListTasks {
                    project_root: project,
                })
                .await?
            {
                DaemonResponse::TaskList { tasks } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::to_string_pretty(&tasks)?)?;
                        return Ok(0);
                    }
                    if tasks.is_empty() {
                        writeln!(out, "No tasks found.")?;
                        return Ok(0);
                    }
                    print_task_table(&tasks, out)?;
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Show { task_id } => {
            ensure_connected(client, auto_start).await?;
            match client.request(DaemonRequest::GetTask { task_id }).await? {
                DaemonResponse::TaskDetail {
                    task,
                    live_status,
                    pending_permissions,
                } => {
                    if json_output {
                        writeln!(
                            out,
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "task": task,
                                "live_status": live_status,
                                "pending_permissions": pending_permissions,
                            }))?
                        )?;
                        return Ok(0);
                    }
                    writeln!(out, "Task: {} ({})", task.id, task.title)?;
                    writeln!(
                        out,
                        "Status: {:?} (live={:?}) | Profile: {}",
                        task.status, live_status, task.agent_profile_id
                    )?;
                    writeln!(out, "Workspace: {}", task.working_dir().display())?;
                    writeln!(
                        out,
                        "Diff: +{} -{} | Tokens: {} in / {} out (${:.4})",
                        task.diff_additions,
                        task.diff_deletions,
                        task.token_usage.input_tokens,
                        task.token_usage.output_tokens,
                        task.token_usage.estimated_cost_usd()
                    )?;
                    if !task.checkpoints.is_empty() {
                        writeln!(out, "Checkpoints ({}):", task.checkpoints.len())?;
                        for cp in &task.checkpoints {
                            writeln!(out, "  - {} [turn {}] {}", cp.id, cp.turn_index, cp.label)?;
                        }
                    }
                    if !pending_permissions.is_empty() {
                        writeln!(out, "Pending Permissions ({}):", pending_permissions.len())?;
                        for p in &pending_permissions {
                            writeln!(out, "  - {} ({}): {}", p.request_id, p.tool_name, p.description)?;
                        }
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Send {
            task_id,
            attach,
            prompt,
        } => {
            let prompt_text = resolve_prompt_parts(&prompt)?;
            if prompt_text.is_empty() {
                writeln!(err, "Error: prompt is required (`tylos task send <ID> \"...\"`).")?;
                return Ok(2);
            }
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::SendPrompt {
                    task_id: task_id.clone(),
                    prompt: prompt_text,
                    attachments: Vec::new(),
                })
                .await?
            {
                DaemonResponse::Ok { message } => {
                    if !ndjson_output {
                        writeln!(
                            out,
                            "{}",
                            message.unwrap_or_else(|| format!("Prompt sent to {task_id}"))
                        )?;
                    }
                    if attach {
                        return attach_loop(client, &task_id, ndjson_output, out, err).await;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Attach { task_id } => {
            ensure_connected(client, auto_start).await?;
            attach_loop(client, &task_id, ndjson_output, out, err).await
        }
        TaskCommand::Wait {
            task_id,
            timeout,
            auto_approve,
            fail_on_permission,
        } => {
            ensure_connected(client, auto_start).await?;
            wait_for_task(
                client,
                &task_id,
                timeout,
                auto_approve,
                fail_on_permission,
                json_output,
                ndjson_output,
                false,
                out,
                err,
            )
            .await
        }
        TaskCommand::Logs { task_id, tail } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::GetTaskLogs {
                    task_id: task_id.clone(),
                    tail_lines: tail,
                })
                .await?
            {
                DaemonResponse::TaskLogs { content, .. } => {
                    if !content.is_empty() {
                        writeln!(out, "{content}")?;
                    } else {
                        writeln!(out, "(no logs available for {task_id})")?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Cancel { task_id } => {
            ensure_connected(client, auto_start).await?;
            match client.request(DaemonRequest::CancelTask { task_id: task_id.clone() }).await? {
                DaemonResponse::Ok { message } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::json!({ "ok": true, "task_id": task_id, "message": message }))?;
                    } else {
                        writeln!(out, "{}", message.unwrap_or_else(|| "cancelled".to_string()))?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Stop { task_id } => {
            ensure_connected(client, auto_start).await?;
            match client.request(DaemonRequest::StopTask { task_id: task_id.clone() }).await? {
                DaemonResponse::Ok { message } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::json!({ "ok": true, "task_id": task_id, "message": message }))?;
                    } else {
                        writeln!(out, "{}", message.unwrap_or_else(|| "stopped".to_string()))?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Delete { task_id } => {
            ensure_connected(client, auto_start).await?;
            match client.request(DaemonRequest::DeleteTask { task_id: task_id.clone() }).await? {
                DaemonResponse::Ok { message } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::json!({ "ok": true, "task_id": task_id, "message": message }))?;
                    } else {
                        writeln!(out, "{}", message.unwrap_or_else(|| "deleted".to_string()))?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Diff { task_id, patch } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::GetTaskDiff { task_id })
                .await?
            {
                DaemonResponse::TaskDiff { summary, .. } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)?;
                        return Ok(0);
                    }
                    writeln!(
                        out,
                        "Base: {} | Files: {} | +{} -{}",
                        summary.base_ref, summary.files_changed, summary.additions, summary.deletions
                    )?;
                    for f in &summary.changed_files {
                        writeln!(out, "  {} {}", f.status.badge(), f.path)?;
                    }
                    if patch && !summary.raw_patch.is_empty() {
                        writeln!(out, "\n{}", summary.raw_patch)?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Merge {
            task_id,
            target,
            strategy,
            message,
            keep_worktree,
        } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::MergeTask(MergeTaskParams {
                    task_id,
                    target_branch: target,
                    strategy: strategy.into(),
                    commit_message: message,
                    remove_worktree: !keep_worktree,
                }))
                .await?
            {
                DaemonResponse::TaskMerged {
                    task_id,
                    merged_sha,
                    target_branch,
                } => {
                    if json_output {
                        writeln!(
                            out,
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "task_id": task_id,
                                "target_branch": target_branch,
                                "merged_sha": merged_sha,
                            }))?
                        )?;
                    } else {
                        writeln!(
                            out,
                            "Merged task {task_id} into {target_branch} (HEAD={merged_sha})"
                        )?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Approve {
            task_id,
            request_id,
            always,
        } => {
            ensure_connected(client, auto_start).await?;
            let decision = if always {
                PermissionDecision::ApproveAlways
            } else {
                PermissionDecision::ApproveOnce
            };
            match client
                .request(DaemonRequest::RespondPermission {
                    task_id,
                    request_id,
                    decision,
                })
                .await?
            {
                DaemonResponse::Ok { message } => {
                    writeln!(out, "{}", message.unwrap_or_else(|| "approved".to_string()))?;
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Deny {
            task_id,
            request_id,
        } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::RespondPermission {
                    task_id,
                    request_id,
                    decision: PermissionDecision::Reject,
                })
                .await?
            {
                DaemonResponse::Ok { message } => {
                    writeln!(out, "{}", message.unwrap_or_else(|| "denied".to_string()))?;
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Archive { task_id } => {
            ensure_connected(client, auto_start).await?;
            match client.request(DaemonRequest::ArchiveTask { task_id }).await? {
                DaemonResponse::Ok { message } => {
                    writeln!(out, "{}", message.unwrap_or_else(|| "archived".to_string()))?;
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Verify { task_id } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::RunVerification { task_id })
                .await?
            {
                DaemonResponse::VerificationResult { task_id, summary } => {
                    if json_output {
                        writeln!(
                            out,
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "task_id": task_id,
                                "verification": summary,
                            }))?
                        )?;
                    } else {
                        writeln!(
                            out,
                            "[{}] {} => {}",
                            if summary.passed { "PASS" } else { "FAIL" },
                            summary.command,
                            summary.summary
                        )?;
                    }
                    Ok(if summary.passed { 0 } else { 1 })
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        TaskCommand::Rewind {
            task_id,
            checkpoint_id,
        } => {
            ensure_connected(client, auto_start).await?;
            match client
                .request(DaemonRequest::RewindCheckpoint {
                    task_id,
                    checkpoint_id,
                })
                .await?
            {
                DaemonResponse::Ok { message } => {
                    writeln!(out, "{}", message.unwrap_or_else(|| "rewound".to_string()))?;
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
    }
}

fn handle_worktree_cmd(
    cmd: WorktreeCommand,
    json_output: bool,
    out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<i32> {
    match cmd {
        WorktreeCommand::Create {
            branch,
            project,
            base,
            path,
        } => {
            let root = resolve_project_root(project)?;
            let proj_cfg = tylos_workspace::ProjectConfig::load_for_project(&root).unwrap_or_default();
            let setup = WorktreeSetupOptions {
                copy_env_files: proj_cfg.worktree_setup.copy_env_files,
                junction_heavy_dirs: proj_cfg.worktree_setup.junction_heavy_dirs,
                heavy_dir_names: proj_cfg.worktree_setup.heavy_dir_names,
                custom_hook_cmd: proj_cfg.worktree_setup.setup_command,
            };
            let info = create_worktree(
                &root,
                &branch,
                base.as_deref().or(proj_cfg.default_base_branch.as_deref()),
                path.as_deref(),
                &setup,
            )?;
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&info)?)?;
            } else {
                writeln!(
                    out,
                    "Created worktree {} (branch={})",
                    info.path.display(),
                    info.branch.as_deref().unwrap_or(&branch)
                )?;
            }
            Ok(0)
        }
        WorktreeCommand::List { project } => {
            let root = resolve_project_root(project)?;
            let list = list_worktrees(&root)?;
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&list)?)?;
                return Ok(0);
            }
            for wt in list {
                writeln!(
                    out,
                    "{:<24} {:<8} {}",
                    wt.branch.as_deref().unwrap_or("(detached)"),
                    if wt.is_main { "main" } else { "linked" },
                    wt.path.display()
                )?;
            }
            Ok(0)
        }
        WorktreeCommand::Remove {
            worktree_path,
            project,
            branch,
            force,
        } => {
            let root = resolve_project_root(project)?;
            remove_worktree(&root, &worktree_path, force, branch.as_deref())?;
            writeln!(out, "Removed worktree {}", worktree_path.display())?;
            Ok(0)
        }
        WorktreeCommand::Prune { project } => {
            let root = resolve_project_root(project)?;
            let output = prune_worktrees(&root)?;
            writeln!(
                out,
                "{}",
                if output.trim().is_empty() {
                    "Worktrees pruned."
                } else {
                    output.trim()
                }
            )?;
            Ok(0)
        }
    }
}

async fn handle_pr_cmd(
    client: &IpcClient,
    auto_start: bool,
    cmd: PrCommand,
    json_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    ensure_connected(client, auto_start).await?;
    match cmd {
        PrCommand::Create {
            task_id,
            title,
            body,
            base,
            draft,
        } => match client.request(DaemonRequest::GetTask { task_id }).await? {
            DaemonResponse::TaskDetail { task, .. } => {
                let (wt_path, branch, default_base) = match &task.workspace_kind {
                    TaskWorkspaceKind::Worktree {
                        worktree_path,
                        branch,
                        base_branch,
                    } => (worktree_path.clone(), branch.clone(), Some(base_branch.clone())),
                    TaskWorkspaceKind::CurrentTree => {
                        bail!("task {} is not running in a git worktree branch", task.id);
                    }
                };
                let opts = PrCreateOptions {
                    title: title.unwrap_or_else(|| task.title.clone()),
                    body: body.unwrap_or_else(|| {
                        format!(
                            "Automated Pull Request from Tylos task `{}`.\n\nPrompt:\n{}",
                            task.id, task.prompt
                        )
                    }),
                    base_branch: base.or(default_base),
                    draft,
                };
                let info = push_and_create_pr(&wt_path, &branch, &opts)?;
                let _ = client
                    .request(DaemonRequest::SetPrUrl {
                        task_id: task.id.clone(),
                        pr_url: info.url.clone(),
                    })
                    .await;
                if json_output {
                    writeln!(out, "{}", serde_json::to_string_pretty(&info)?)?;
                } else {
                    writeln!(out, "Created PR: {}", info.url)?;
                }
                Ok(0)
            }
            DaemonResponse::Error { message } => {
                writeln!(err, "Error: {message}")?;
                Ok(1)
            }
            other => {
                writeln!(err, "Unexpected daemon response: {other:?}")?;
                Ok(1)
            }
        },
        PrCommand::Checks { task_id } => {
            match client.request(DaemonRequest::GetTask { task_id }).await? {
                DaemonResponse::TaskDetail { task, .. } => {
                    let checks = inspect_pr_checks(task.working_dir())?;
                    if json_output {
                        writeln!(
                            out,
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "task_id": task.id,
                                "checks": checks,
                            }))?
                        )?;
                    } else {
                        writeln!(out, "{checks}")?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
    }
}

async fn handle_schedule_cmd(
    client: &IpcClient,
    auto_start: bool,
    cmd: ScheduleCommand,
    json_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    ensure_connected(client, auto_start).await?;
    match cmd {
        ScheduleCommand::List => match client.request(DaemonRequest::ListSchedules).await? {
            DaemonResponse::ScheduleList { schedules } => {
                if json_output {
                    writeln!(out, "{}", serde_json::to_string_pretty(&schedules)?)?;
                    return Ok(0);
                }
                if schedules.is_empty() {
                    writeln!(out, "No scheduled tasks configured.")?;
                    return Ok(0);
                }
                writeln!(
                    out,
                    "{:<20} {:<18} {:<12} {}",
                    "SCHEDULE ID", "NAME", "CADENCE", "PROJECT"
                )?;
                for s in schedules {
                    let cadence = s
                        .cron_expr
                        .clone()
                        .or_else(|| s.interval_secs.map(|v| format!("every {v}s")))
                        .unwrap_or_else(|| "manual".to_string());
                    writeln!(
                        out,
                        "{:<20} {:<18} {:<12} {}",
                        s.id,
                        s.name,
                        cadence,
                        s.project_root.display()
                    )?;
                }
                Ok(0)
            }
            DaemonResponse::Error { message } => {
                writeln!(err, "Error: {message}")?;
                Ok(1)
            }
            other => {
                writeln!(err, "Unexpected daemon response: {other:?}")?;
                Ok(1)
            }
        },
        ScheduleCommand::Create {
            name,
            project,
            prompt,
            cron,
            interval,
            profile,
            current_tree,
        } => {
            if cron.is_none() && interval.is_none() {
                writeln!(err, "Error: specify either --cron <EXPR> or --interval <SECS>")?;
                return Ok(2);
            }
            let root = resolve_project_root(project)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let id = format!("sched-{now}");
            let next_run_unix = now + interval.unwrap_or(60);
            let schedule = ScheduledTaskRecord {
                id: id.clone(),
                name,
                project_root: root,
                prompt,
                agent_profile_id: profile,
                cron_expr: cron,
                interval_secs: interval,
                use_worktree: !current_tree,
                enabled: true,
                last_run_unix: None,
                next_run_unix,
                last_task_id: None,
            };
            match client
                .request(DaemonRequest::UpsertSchedule {
                    schedule: schedule.clone(),
                })
                .await?
            {
                DaemonResponse::ScheduleList { .. } | DaemonResponse::Ok { .. } => {
                    if json_output {
                        writeln!(out, "{}", serde_json::to_string_pretty(&schedule)?)?;
                    } else {
                        writeln!(out, "Created schedule {} ({})", schedule.id, schedule.name)?;
                    }
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
        ScheduleCommand::Delete { schedule_id } => {
            match client
                .request(DaemonRequest::DeleteSchedule {
                    schedule_id: schedule_id.clone(),
                })
                .await?
            {
                DaemonResponse::ScheduleList { .. } => {
                    writeln!(out, "Deleted schedule {schedule_id}")?;
                    Ok(0)
                }
                DaemonResponse::Ok { message } => {
                    writeln!(
                        out,
                        "{}",
                        message.unwrap_or_else(|| format!("Deleted schedule {schedule_id}"))
                    )?;
                    Ok(0)
                }
                DaemonResponse::Error { message } => {
                    writeln!(err, "Error: {message}")?;
                    Ok(1)
                }
                other => {
                    writeln!(err, "Unexpected daemon response: {other:?}")?;
                    Ok(1)
                }
            }
        }
    }
}

fn print_task_table(tasks: &[TaskSummary], out: &mut dyn Write) -> Result<()> {
    writeln!(
        out,
        "{:<22} {:<16} {:<14} {:<10} {}",
        "TASK ID", "STATUS", "PROFILE", "DIFF", "TITLE"
    )?;
    for t in tasks {
        let status = format!("{:?}", t.status);
        let diff = format!("+{} -{}", t.diff_additions, t.diff_deletions);
        writeln!(
            out,
            "{:<22} {:<16} {:<14} {:<10} {}",
            t.id, status, t.agent_profile_id, diff, t.title
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_task(
    client: &IpcClient,
    task_id: &str,
    timeout_secs: u64,
    auto_approve: bool,
    fail_on_permission: bool,
    json_output: bool,
    ndjson_output: bool,
    stream_text: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    // Fast check: if already idle/exited/failed, return immediately.
    if let Ok(DaemonResponse::TaskDetail {
        task, live_status, ..
    }) = client
        .request(DaemonRequest::GetTask {
            task_id: task_id.to_string(),
        })
        .await
    {
        let done = live_status
            .map(|s| !matches!(s, tylos_agent::AgentStatus::Working))
            .unwrap_or_else(|| task.status != PersistedTaskStatus::Running);
        if done {
            if json_output {
                writeln!(out, "{}", serde_json::to_string_pretty(&task)?)?;
            } else {
                writeln!(out, "Task {} is {:?}.", task.id, task.status)?;
            }
            return Ok(if task.status == PersistedTaskStatus::Failed {
                1
            } else {
                0
            });
        }
    }

    let mut sub = client
        .subscribe_events_since(Some(task_id.to_string()), Some(0))
        .await?;
    let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs.max(1)));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                writeln!(err, "Timed out after {timeout_secs}s waiting for task {task_id}.")?;
                return Ok(124);
            }
            ev_res = sub.next_event() => {
                match ev_res? {
                    Some(ev) => {
                        if ndjson_output {
                            writeln!(out, "{}", serde_json::to_string(&ev)?)?;
                            out.flush()?;
                        }
                        match ev {
                            DaemonEvent::Agent { event, .. } => match event {
                                AgentEvent::MarkdownDelta { delta, .. } => {
                                    if stream_text && !json_output && !ndjson_output {
                                        write!(out, "{delta}")?;
                                        out.flush()?;
                                    }
                                }
                                AgentEvent::PermissionRequired {
                                    request_id,
                                    tool_name,
                                    description,
                                    ..
                                } => {
                                    if auto_approve {
                                        let _ = client
                                            .request(DaemonRequest::RespondPermission {
                                                task_id: task_id.to_string(),
                                                request_id,
                                                decision: PermissionDecision::ApproveOnce,
                                            })
                                            .await;
                                    } else if fail_on_permission {
                                        writeln!(
                                            err,
                                            "Task {task_id} requested permission ({tool_name}: {description}); failing due to --fail-on-permission."
                                        )?;
                                        return Ok(2);
                                    } else if !json_output && !ndjson_output {
                                        writeln!(
                                            err,
                                            "\n[permission required id={request_id}] {tool_name}: {description} (run `tylos task approve {task_id} {request_id}`)"
                                        )?;
                                    }
                                }
                                AgentEvent::TurnCompleted { .. } => {
                                    if json_output
                                        && let Ok(DaemonResponse::TaskDetail { task, .. }) = client
                                            .request(DaemonRequest::GetTask { task_id: task_id.to_string() })
                                            .await
                                    {
                                        writeln!(out, "{}", serde_json::to_string_pretty(&task)?)?;
                                    } else if !ndjson_output {
                                        if stream_text {
                                            writeln!(out)?;
                                        } else {
                                            writeln!(out, "Task {task_id} completed turn.")?;
                                        }
                                    }
                                    return Ok(0);
                                }
                                AgentEvent::StatusChanged { status, .. }
                                    if matches!(status, tylos_agent::AgentStatus::Failed | tylos_agent::AgentStatus::Exited) =>
                                {
                                    if !ndjson_output {
                                        writeln!(out, "Task {task_id} ended with status {status:?}.")?;
                                    }
                                    return Ok(if status == tylos_agent::AgentStatus::Failed { 1 } else { 0 });
                                }
                                AgentEvent::Error { message, .. } => {
                                    writeln!(err, "Task {task_id} failed: {message}")?;
                                    return Ok(1);
                                }
                                _ => {}
                            },
                            DaemonEvent::TaskUpdated { task, .. }
                                if matches!(task.status, PersistedTaskStatus::Failed | PersistedTaskStatus::Exited) =>
                            {
                                if json_output {
                                    writeln!(out, "{}", serde_json::to_string_pretty(&task)?)?;
                                } else if !ndjson_output {
                                    writeln!(out, "Task {} status: {:?}.", task.id, task.status)?;
                                }
                                return Ok(if task.status == PersistedTaskStatus::Failed { 1 } else { 0 });
                            }
                            DaemonEvent::Heartbeat { .. } => {}
                            DaemonEvent::DaemonStopping => {
                                writeln!(err, "Daemon disconnected while waiting for {task_id}.")?;
                                return Ok(1);
                            }
                            _ => {}
                        }
                    }
                    None => {
                        writeln!(err, "Daemon disconnected while waiting for {task_id}.")?;
                        return Ok(1);
                    }
                }
            }
        }
    }
}

async fn attach_loop(
    client: &IpcClient,
    task_id: &str,
    ndjson_output: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let mut sub = client
        .subscribe_events_since(Some(task_id.to_string()), Some(0))
        .await?;
    if !ndjson_output {
        writeln!(out, "Attached to task {task_id} (Ctrl+C to detach)...")?;
        out.flush()?;
    }

    let mut exit_code = 0;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if !ndjson_output {
                    writeln!(out, "\nDetached from task {task_id}.")?;
                }
                break;
            }
            ev_res = sub.next_event() => {
                match ev_res? {
                    Some(ev) => {
                        if ndjson_output {
                            writeln!(out, "{}", serde_json::to_string(&ev)?)?;
                            out.flush()?;
                        }
                        match ev {
                            DaemonEvent::Agent { event, .. } => match event {
                                AgentEvent::ThinkingDelta { delta, .. } => {
                                    if !ndjson_output {
                                        write!(err, "{delta}")?;
                                        err.flush()?;
                                    }
                                }
                                AgentEvent::MarkdownDelta { delta, .. } => {
                                    if !ndjson_output {
                                        write!(out, "{delta}")?;
                                        out.flush()?;
                                    }
                                }
                                AgentEvent::PtyOutputUpdated { text_delta, .. } => {
                                    if !ndjson_output {
                                        write!(out, "{text_delta}")?;
                                        out.flush()?;
                                    }
                                }
                                AgentEvent::ToolCallUpdate { name, status, output, .. } => {
                                    if !ndjson_output
                                        && matches!(status, ToolCallStatus::Running | ToolCallStatus::Completed | ToolCallStatus::Failed)
                                    {
                                        writeln!(out, "\n[tool:{name} {status:?}] {}", output.as_deref().unwrap_or(""))?;
                                        out.flush()?;
                                    }
                                }
                                AgentEvent::PermissionRequired { request_id, tool_name, description, .. } => {
                                    if !ndjson_output {
                                        writeln!(
                                            out,
                                            "\n[permission required id={request_id}] {tool_name}: {description}"
                                        )?;
                                        out.flush()?;
                                    }
                                }
                                AgentEvent::StatusChanged { status, reason, .. } => {
                                    if matches!(status, tylos_agent::AgentStatus::Exited | tylos_agent::AgentStatus::Failed) {
                                        if !ndjson_output {
                                            writeln!(
                                                out,
                                                "\n[status {status:?}] {}",
                                                reason.unwrap_or_default()
                                            )?;
                                        }
                                        if status == tylos_agent::AgentStatus::Failed {
                                            exit_code = 1;
                                        }
                                        break;
                                    }
                                }
                                AgentEvent::TurnCompleted { summary, .. } => {
                                    if !ndjson_output {
                                        if let Some(s) = summary && !s.trim().is_empty() {
                                            writeln!(out, "\n[turn completed] {s}")?;
                                        } else {
                                            writeln!(out)?;
                                        }
                                        out.flush()?;
                                    }
                                    break;
                                }
                                AgentEvent::UsageUpdated { .. }
                                | AgentEvent::PlanUpdated { .. }
                                | AgentEvent::ArtifactCreated { .. }
                                | AgentEvent::CheckpointCreated { .. } => {}
                                AgentEvent::Error { message, .. } => {
                                    if !ndjson_output {
                                        writeln!(err, "\n[agent error] {message}")?;
                                    }
                                    exit_code = 1;
                                    break;
                                }
                            },
                            DaemonEvent::TaskUpdated { task, .. } => {
                                if matches!(task.status, PersistedTaskStatus::Failed | PersistedTaskStatus::Exited) {
                                    break;
                                }
                            }
                            DaemonEvent::Heartbeat { .. } => {}
                            DaemonEvent::DaemonStopping => {
                                if !ndjson_output {
                                    writeln!(out, "\nDaemon disconnected.")?;
                                }
                                break;
                            }
                        }
                    }
                    None => {
                        if !ndjson_output {
                            writeln!(out, "\nDaemon disconnected.")?;
                        }
                        break;
                    }
                }
            }
        }
    }

    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tylos_agent::{AgentProfile, AgentTier};
    use tylos_ai::{LlmProviderConfig, LlmProviderKind};
    use tylos_daemon::{DaemonConfig, start_daemon_server};

    #[cfg(windows)]
    use std::os::windows::process::CommandExt;

    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn run_git(cwd: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(cwd).args(args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_temp_repo(label: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "tylos_cli_{label}_{}_{nanos}",
            std::process::id()
        ));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@tylos.dev"]);
        run_git(&repo, &["config", "user.name", "Tylos Test"]);
        fs::write(repo.join("app.txt"), "v1\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        (base, repo)
    }

    async fn spawn_mock_llm() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut hend = None;
                    let mut clen = 0usize;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if hend.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            hend = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    clen = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(h) = hend
                            && buf.len() >= h + clen
                        {
                            break;
                        }
                    }
                    let chunk =
                        "data: {\"choices\":[{\"delta\":{\"content\":\"CLI mock reply\"}}]}\n\n";
                    let done = "data: [DONE]\n\n";
                    let body = format!("{chunk}{done}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn cli_help_skill_profiles_and_unknown_subcommand() {
        let args = vec!["tylos".to_string(), "task".to_string(), "--help".to_string()];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_with_io(&args, None, false, &mut out, &mut err).unwrap();
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("SUBCOMMANDS:"));
        assert!(text.contains("merge"));
        assert!(text.contains("rewind"));
        assert!(text.contains("verify"));

        let mut d_out = Vec::new();
        let mut d_err = Vec::new();
        let d_code = run_cli_with_io(
            &["tylos".into(), "daemon".into(), "--help".into()],
            None,
            false,
            &mut d_out,
            &mut d_err,
        )
        .unwrap();
        assert_eq!(d_code, 0);
        assert!(String::from_utf8_lossy(&d_out).contains("tylosd"));

        let mut s_out = Vec::new();
        let mut s_err = Vec::new();
        let s_code = run_cli_with_io(
            &["tylos".into(), "skill".into()],
            None,
            false,
            &mut s_out,
            &mut s_err,
        )
        .unwrap();
        assert_eq!(s_code, 0);
        assert!(String::from_utf8_lossy(&s_out).contains("name: tylos-cli"));

        let mut p_out = Vec::new();
        let mut p_err = Vec::new();
        let p_code = run_cli_with_io(
            &["tylos".into(), "profiles".into(), "--json".into()],
            None,
            false,
            &mut p_out,
            &mut p_err,
        )
        .unwrap();
        assert_eq!(p_code, 0);
        let parsed_profiles: serde_json::Value = serde_json::from_slice(&p_out).unwrap();
        assert!(parsed_profiles.as_array().is_some_and(|a| !a.is_empty()));

        let mut bad_out = Vec::new();
        let mut bad_err = Vec::new();
        let bad_code = run_cli_with_io(
            &["tylos".into(), "unknown".into()],
            None,
            false,
            &mut bad_out,
            &mut bad_err,
        )
        .unwrap();
        assert_eq!(bad_code, 2);
    }

    #[test]
    fn cli_end_to_end_start_show_send_schedule_diff_merge_and_stop() {
        let (base, repo) = init_temp_repo("e2e");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let endpoint = IpcEndpoint::test_endpoint("cli_e2e");

        let (daemon, llm_url) = rt.block_on(async {
            let url = spawn_mock_llm().await;
            let mock_profile = AgentProfile {
                id: "cli-mock".to_string(),
                name: "CLI Mock".to_string(),
                tier: AgentTier::NativeAi,
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
                llm_config: Some(LlmProviderConfig {
                    kind: LlmProviderKind::OpenAiCompatible,
                    base_url: url.clone(),
                    api_key: None,
                    model: "mock".to_string(),
                    temperature: Some(0.0),
                    max_tokens: None,
                    keep_alive_secs: 30,
                }),
                is_builtin: false,
                available_hint: None,
            };
            let d = start_daemon_server(DaemonConfig {
                endpoint: endpoint.clone(),
                config_dir_override: Some(base.join("cfg")),
                log_dir_override: Some(base.join("logs")),
                extra_profiles: vec![mock_profile],
            })
            .await
            .unwrap();
            (d, url)
        });
        let _ = llm_url;

        // 1. daemon status
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_with_io(
            &["tylos".into(), "daemon".into(), "status".into()],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("tylosd is running"));

        // 2. task start --attach
        out.clear();
        let code = run_cli_with_io(
            &[
                "tylos".into(),
                "task".into(),
                "start".into(),
                "--project".into(),
                repo.to_string_lossy().into_owned(),
                "--profile".into(),
                "cli-mock".into(),
                "--base".into(),
                "main".into(),
                "--attach".into(),
                "Implement feature".into(),
            ],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        let start_out = String::from_utf8_lossy(&out).to_string();
        assert!(start_out.contains("Started task "));
        assert!(start_out.contains("CLI mock reply"));

        let task_id = start_out
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Started task ")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();

        // 3. task show --json
        out.clear();
        let code = run_cli_with_io(
            &[
                "tylos".into(),
                "task".into(),
                "show".into(),
                task_id.clone(),
                "--json".into(),
            ],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        let detail_json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(detail_json["task"]["id"], task_id);

        // 4. task list --json
        out.clear();
        let code = run_cli_with_io(
            &["tylos".into(), "task".into(), "list".into(), "--json".into()],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        let listed: Vec<TaskSummary> = serde_json::from_slice(&out).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, task_id);

        let wt_path = listed[0]
            .workspace_kind
            .worktree_path()
            .unwrap()
            .to_path_buf();
        fs::write(wt_path.join("cli_change.txt"), "added via cli\n").unwrap();
        run_git(&wt_path, &["add", "."]);
        run_git(&wt_path, &["commit", "-m", "cli commit"]);

        // 5. schedule create + list + delete
        out.clear();
        let code = run_cli_with_io(
            &[
                "tylos".into(),
                "schedule".into(),
                "create".into(),
                "nightly-check".into(),
                "--project".into(),
                repo.to_string_lossy().into_owned(),
                "--prompt".into(),
                "Run checks".into(),
                "--interval".into(),
                "3600".into(),
                "--json".into(),
            ],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        let sched: ScheduledTaskRecord = serde_json::from_slice(&out).unwrap();
        assert_eq!(sched.name, "nightly-check");

        out.clear();
        let code = run_cli_with_io(
            &[
                "tylos".into(),
                "schedule".into(),
                "delete".into(),
                sched.id.clone(),
            ],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);

        // 6. task logs
        out.clear();
        let code = run_cli_with_io(
            &["tylos".into(), "task".into(), "logs".into(), task_id.clone()],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("CLI mock reply"));

        // 7. task diff --patch
        out.clear();
        let code = run_cli_with_io(
            &[
                "tylos".into(),
                "task".into(),
                "diff".into(),
                task_id.clone(),
                "--patch".into(),
            ],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        let diff_out = String::from_utf8_lossy(&out);
        assert!(diff_out.contains("cli_change.txt"));
        assert!(diff_out.contains("added via cli"));

        // 8. task merge --strategy squash
        out.clear();
        let code = run_cli_with_io(
            &[
                "tylos".into(),
                "task".into(),
                "merge".into(),
                task_id.clone(),
                "--strategy".into(),
                "squash".into(),
                "--message".into(),
                "Squash CLI feature".into(),
            ],
            Some(endpoint.clone()),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("Merged task"));
        assert!(repo.join("cli_change.txt").is_file());

        // 9. daemon stop
        out.clear();
        let code = run_cli_with_io(
            &["tylos".into(), "daemon".into(), "stop".into()],
            Some(endpoint),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 0);

        rt.block_on(daemon.shutdown());
        let _ = fs::remove_dir_all(base);
    }
}
