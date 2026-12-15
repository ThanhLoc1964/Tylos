//! Multi-tier AI agent orchestration engine for Tylos:
//! - Tier 1: ACP (JSON-RPC 2.0 over stdio)
//! - Tier 2: Managed Agent PTY (`tylos-terminal` ConPTY/PTY + `vt100`)
//! - Tier 3: Native Built-in AI (`tylos-ai` streaming loop + workspace tools + MCP)
//! - Fan-out orchestration & inline diff review prompt builder.

pub mod accounts;
pub mod acp;
pub mod driver;
pub mod history;
pub mod mcp;
pub mod native_driver;
pub mod orchestrator;
pub mod pty_driver;
pub mod runtime_ops;
pub mod session_search;

pub use accounts::{
    AccountLoginOutcome, AccountQuotaSnapshot, AgentModelOption, QuotaBucketSnapshot,
    TokenMetricsSnapshot, allocate_isolated_account_dir, apply_account_config_to_env,
    builtin_models_for_provider, launch_interactive_account_login, parse_agy_login_status,
    parse_agy_models_output, parse_agy_usage_json, pick_next_failover_account,
    probe_all_account_quotas, probe_all_provider_models, read_gemini_active_account_email,
    remove_isolated_account_dir_if_managed, resolve_account_env_for_provider,
    run_account_oauth_login_and_wait, scan_claude_sessions_dir, scan_codex_sessions_dir,
    suggest_account_label,
};
pub use acp::{AcpAgentDriver, AcpSessionHandle};
pub use driver::{
    AgentDriver, AgentEvent, AgentEventBus, AgentProfile, AgentSessionContext,
    AgentSessionHandle, AgentStatus, AgentTier, BoxFuture, HandoffContextMode,
    HiddenCharSanitizeResult, InlineVisualDirective, PermissionDecision, RateLimitDetection,
    StructuredQuestionItem, ToolCallStatus, build_artifacts_and_plan_handoff_message,
    build_cross_agent_handoff_messages, capture_pre_turn_checkpoint, detect_rate_limit_error,
    format_conversation_history_recap, format_multi_root_workspace_preamble,
    parse_inline_visual_directives, parse_structured_questions, sanitize_hidden_unicode,
};
pub use history::{
    AttachedConversationContext, ExternalChatArtifact, ExternalChatSessionSummary,
    ExternalChatTranscript, ExternalHistorySource, ExternalProjectGroup, ExternalSessionLocator,
    build_attached_context, build_project_context_entry, discover_all_external_sessions,
    discover_all_external_sessions_with_options, format_referenced_conversations_prefix,
    group_sessions_by_project, load_external_transcript, parse_antigravity_transcript_with_plan,
    parse_export_file_summaries, parse_export_file_transcripts,
    reload_external_transcript_by_import_id, scan_wsl_external_sessions,
    split_referenced_conversations_prefix,
};
pub use runtime_ops::{
    AgentCliVersionInfo, ListeningPortInfo, ManagedProcessInfo, ResourceSnapshot,
    check_all_agent_cli_versions, collect_resource_snapshot, discover_wsl_distros,
    extract_semver_token, group_ports_by_workspace, match_ports_for_workspace,
    parse_listening_tcp_ports_output, record_voice_dictation_once, run_agent_cli_update,
    scan_listening_dev_ports, terminate_process_pid,
};
pub use session_search::{
    SessionSearchHit, SessionSearchIndex, SessionSearchStats, build_safe_fts5_query,
    search_past_sessions_for_agent,
};
pub use mcp::{
    McpClient, McpPromptInfo, McpResourceInfo, McpToolExecutor, McpToolInfo, McpTransport,
    interpolate_env_vars,
};
pub use native_driver::{NativeAgentDriver, NativeSessionHandle};
pub use orchestrator::{
    FanOutBranch, FanOutBranchInfo, FanOutDiffEntry, FanOutLaunchOptions, FanOutRun,
    FanOutWinnerOutcome, compare_fan_out_diffs, format_review_comments_prompt, launch_fan_out,
    pick_fan_out_winner,
};
pub use pty_driver::{PtyAgentDriver, PtySessionHandle};

use anyhow::{Result, bail};
use std::collections::HashMap;
use std::sync::Arc;
use tylos_ai::LlmProviderConfig;
use tylos_terminal::resolve_command_for_spawn;
use tylos_workspace::{AgentAccountProvider, CustomAgentTier, TylosSettings};

/// Resolves an ACP adapter command on `PATH`, transparently falling back between the current
/// official `@agentclientprotocol/claude-agent-acp` binary and the legacy `claude-code-acp` name.
pub fn resolve_acp_command_with_fallback(
    cmd: &str,
    args: &[String],
) -> Option<tylos_terminal::ResolvedCommand> {
    if let Some(resolved) = resolve_command_for_spawn(cmd, args) {
        return Some(resolved);
    }
    let fallback = match cmd.trim() {
        "claude-agent-acp" => Some("claude-code-acp"),
        "claude-code-acp" => Some("claude-agent-acp"),
        _ => None,
    }?;
    resolve_command_for_spawn(fallback, args)
}

/// Availability status probed for an [`AgentProfile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedAgentProfile {
    pub profile_id: String,
    pub available: bool,
    pub resolved_program: Option<String>,
    pub reason: String,
}

/// Registry of built-in Tier 1/2/3 agent profiles, custom BYOS entries, and
/// `settings.agent_providers` profiles.
#[derive(Debug, Clone)]
pub struct AgentRegistry {
    profiles: Vec<AgentProfile>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::from_settings(&TylosSettings::default())
    }
}

impl AgentRegistry {
    /// Builds the complete registry from built-in defaults plus user `TylosSettings`.
    pub fn from_settings(settings: &TylosSettings) -> Self {
        let mut profiles = builtin_profiles(settings);

        for prov in &settings.agent_providers {
            let id = prov.id.trim();
            if id.is_empty() {
                continue;
            }
            let llm_cfg = LlmProviderConfig::from_profile(prov);
            let entry = AgentProfile {
                id: id.to_string(),
                name: if prov.name.trim().is_empty() {
                    id.to_string()
                } else {
                    prov.name.clone()
                },
                tier: AgentTier::NativeAi,
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
                llm_config: Some(llm_cfg),
                is_builtin: id == "tylos-native",
                available_hint: Some(format!("{} ({})", prov.model, prov.base_url)),
            };
            if let Some(existing) = profiles.iter_mut().find(|p| p.id == id) {
                *existing = entry;
            } else {
                profiles.push(entry);
            }
        }

        for custom in &settings.custom_agent_profiles {
            if !custom.enabled {
                continue;
            }
            let id = custom.id.trim();
            let cmd = custom.command.trim();
            if id.is_empty() || cmd.is_empty() {
                continue;
            }
            let tier = match custom.tier {
                CustomAgentTier::Acp => AgentTier::Acp,
                CustomAgentTier::ManagedPty => AgentTier::ManagedPty,
            };
            let entry = AgentProfile {
                id: id.to_string(),
                name: if custom.name.trim().is_empty() {
                    id.to_string()
                } else {
                    custom.name.clone()
                },
                tier,
                command: Some(cmd.to_string()),
                args: custom.args.clone(),
                env: custom.env.clone(),
                llm_config: None,
                is_builtin: false,
                available_hint: Some(format!("Custom {} ({cmd})", tier.label())),
            };
            if let Some(existing) = profiles.iter_mut().find(|p| p.id == id) {
                *existing = entry;
            } else {
                profiles.push(entry);
            }
        }

        // Apply active multi-account isolation (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`,
        // `GEMINI_CLI_HOME`, encrypted API keys) to every matching agent profile.
        for prof in &mut profiles {
            if let Some(provider) = AgentAccountProvider::from_profile_id(&prof.id) {
                let acc_env = resolve_account_env_for_provider(settings, provider);
                for (k, v) in acc_env {
                    prof.env.insert(k, v);
                }
            }
        }

        Self { profiles }
    }

    pub fn profiles(&self) -> &[AgentProfile] {
        &self.profiles
    }

    pub fn get(&self, id: &str) -> Option<&AgentProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn register_profile(&mut self, profile: AgentProfile) {
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.id == profile.id) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
    }

    /// Checks whether a profile's CLI command is installed on `PATH` (including
    /// Windows `.exe`/`.cmd`/`.bat`/`.ps1` shims via `resolve_command_for_spawn`),
    /// or whether a Tier 3 Native AI profile has an LLM configuration.
    pub fn is_profile_available(&self, profile: &AgentProfile) -> DetectedAgentProfile {
        match profile.tier {
            AgentTier::NativeAi => DetectedAgentProfile {
                profile_id: profile.id.clone(),
                available: profile.llm_config.is_some(),
                resolved_program: None,
                reason: if let Some(cfg) = &profile.llm_config {
                    format!("{} ({})", cfg.kind.label(), cfg.model)
                } else {
                    "Configure API provider in Settings".to_string()
                },
            },
            AgentTier::Acp | AgentTier::ManagedPty => {
                let Some(cmd) = profile.command.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    return DetectedAgentProfile {
                        profile_id: profile.id.clone(),
                        available: false,
                        resolved_program: None,
                        reason: "No command configured".to_string(),
                    };
                };
                let resolved_opt = if profile.tier == AgentTier::Acp {
                    resolve_acp_command_with_fallback(cmd, &[])
                } else {
                    resolve_command_for_spawn(cmd, &[])
                };
                match resolved_opt {
                    Some(resolved) => DetectedAgentProfile {
                        profile_id: profile.id.clone(),
                        available: true,
                        resolved_program: Some(resolved.resolved_path.to_string_lossy().into_owned()),
                        reason: format!("Found {}", resolved.resolved_path.display()),
                    },
                    None => DetectedAgentProfile {
                        profile_id: profile.id.clone(),
                        available: false,
                        resolved_program: None,
                        reason: format!("Command '{cmd}' not found in PATH"),
                    },
                }
            }
        }
    }

    /// Probes availability of all registered profiles.
    pub fn detect_available(&self) -> Vec<DetectedAgentProfile> {
        self.profiles
            .iter()
            .map(|p| self.is_profile_available(p))
            .collect()
    }
}

/// Resolves the default coding LLM config for the built-in `tylos-native` agent.
///
/// Local commit-generation models (`settings.ai_model` / `settings.ollama_url` / sidecar)
/// are intentionally reserved exclusively for Git commit messages and are NEVER wired into
/// the coding agent automatically. Users must configure a coding API provider in
/// `settings.agent_providers` (or use an external coding CLI agent such as Claude Code / Codex / Antigravity).
fn default_native_llm_config(settings: &TylosSettings) -> Option<LlmProviderConfig> {
    settings
        .agent_providers
        .iter()
        .find(|p| !p.model.trim().is_empty())
        .map(LlmProviderConfig::from_profile)
}

fn builtin_profiles(settings: &TylosSettings) -> Vec<AgentProfile> {
    let cli = |id: &str, name: &str, tier: AgentTier, cmd: &str, args: &[&str], hint: &str| {
        AgentProfile {
            id: id.to_string(),
            name: name.to_string(),
            tier,
            command: Some(cmd.to_string()),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            env: HashMap::new(),
            llm_config: None,
            is_builtin: true,
            available_hint: Some(hint.to_string()),
        }
    };

    vec![
        // Tier 3 Native Built-in AI (uses configured Coding API provider only, never Local Commit AI)
        AgentProfile {
            id: "tylos-native".to_string(),
            name: "Tylos Native AI".to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            llm_config: default_native_llm_config(settings),
            is_builtin: true,
            available_hint: Some("Requires Coding API provider in Settings".to_string()),
        },
        // Tier 1 ACP Adapters
        cli("agy-acp", "Antigravity (ACP)", AgentTier::Acp, "agy", &["acp"], "Requires `agy` CLI"),
        cli("gemini-acp", "Gemini CLI (ACP)", AgentTier::Acp, "gemini", &["--acp"], "Requires `gemini` CLI"),
        cli("claude-acp", "Claude Code (ACP)", AgentTier::Acp, "claude-agent-acp", &[], "Requires `@agentclientprotocol/claude-agent-acp`"),
        cli("codex-acp", "Codex (ACP)", AgentTier::Acp, "codex-acp", &[], "Requires `@agentclientprotocol/codex-acp`"),
        cli("opencode-acp", "OpenCode (ACP)", AgentTier::Acp, "opencode", &["acp"], "Requires `opencode` CLI"),
        // Tier 2 Managed PTY CLIs
        cli("claude-pty", "Claude Code (PTY)", AgentTier::ManagedPty, "claude", &[], "Requires `claude` CLI"),
        cli("codex-pty", "Codex CLI (PTY)", AgentTier::ManagedPty, "codex", &[], "Requires `codex` CLI"),
        cli("agy-pty", "Antigravity (PTY)", AgentTier::ManagedPty, "agy", &[], "Requires `agy` CLI"),
        cli("opencode-pty", "OpenCode (PTY)", AgentTier::ManagedPty, "opencode", &[], "Requires `opencode` CLI"),
        cli("aider-pty", "Aider (PTY)", AgentTier::ManagedPty, "aider", &[], "Requires `aider` CLI"),
    ]
}

/// Dispatches `ctx.profile.tier` to the appropriate Tier 1 / Tier 2 / Tier 3 driver
/// and returns a unified [`AgentSessionHandle`].
pub async fn start_agent_session(ctx: AgentSessionContext) -> Result<Arc<dyn AgentSessionHandle>> {
    match ctx.profile.tier {
        AgentTier::Acp => AcpAgentDriver::new().start_session(ctx).await,
        AgentTier::ManagedPty => PtyAgentDriver::new().start_session(ctx).await,
        AgentTier::NativeAi => NativeAgentDriver::new().start_session(ctx).await,
    }
}

/// Helper to start an agent session by `profile_id` from an [`AgentRegistry`].
pub async fn start_profile_session(
    registry: &AgentRegistry,
    profile_id: &str,
    mut ctx: AgentSessionContext,
) -> Result<Arc<dyn AgentSessionHandle>> {
    let profile = registry
        .get(profile_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("unknown agent profile '{profile_id}'"))?;
    ctx.profile = profile;
    if ctx.profile.tier == AgentTier::NativeAi && ctx.profile.llm_config.is_none() {
        bail!("Native AI profile '{profile_id}' is missing llm_config");
    }
    start_agent_session(ctx).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tylos_workspace::{AiProviderKindSetting, AiProviderProfileConfig, CustomAgentProfileConfig};

    #[test]
    fn registry_includes_all_builtin_tiers_and_custom_profiles() {
        let mut settings = TylosSettings::default();
        settings.agent_providers.push(AiProviderProfileConfig {
            id: "openai-gpt4o".to_string(),
            name: "GPT-4o".to_string(),
            kind: AiProviderKindSetting::OpenAi,
            base_url: "https://api.openai.com".to_string(),
            api_key_env: None,
            api_key: Some("sk-test".to_string()),
            model: "gpt-4o".to_string(),
            temperature: Some(0.1),
            max_tokens: None,
            keep_alive_secs: 30,
        });
        settings.custom_agent_profiles.push(CustomAgentProfileConfig {
            id: "my-byos-acp".to_string(),
            name: "My BYOS ACP".to_string(),
            tier: CustomAgentTier::Acp,
            command: "my-custom-acp".to_string(),
            args: vec!["--stdio".to_string()],
            env: HashMap::new(),
            enabled: true,
        });

        let registry = AgentRegistry::from_settings(&settings);
        for expected in [
            "tylos-native",
            "agy-acp",
            "gemini-acp",
            "claude-acp",
            "codex-acp",
            "opencode-acp",
            "claude-pty",
            "codex-pty",
            "agy-pty",
            "opencode-pty",
            "aider-pty",
            "openai-gpt4o",
            "my-byos-acp",
        ] {
            assert!(
                registry.get(expected).is_some(),
                "expected profile '{expected}' in AgentRegistry"
            );
        }

        let detected = registry.detect_available();
        let native = detected.iter().find(|d| d.profile_id == "tylos-native").unwrap();
        assert!(native.available);
        let missing = detected.iter().find(|d| d.profile_id == "my-byos-acp").unwrap();
        assert!(!missing.available);
    }

    #[test]
    fn native_agent_does_not_use_local_commit_ai_without_coding_provider() {
        let defaults = TylosSettings::default();
        let registry = AgentRegistry::from_settings(&defaults);
        let native_profile = registry.get("tylos-native").unwrap();
        assert!(native_profile.llm_config.is_none());
        let avail = registry.is_profile_available(native_profile);
        assert!(!avail.available);
        assert!(avail.reason.contains("Settings"));
    }

    #[test]
    fn detect_available_resolves_windows_shims_via_spawn_resolver() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_reg_shim_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        #[cfg(windows)]
        let shim_path = dir.join("fake-agent.cmd");
        #[cfg(not(windows))]
        let shim_path = dir.join("fake-agent");
        std::fs::write(&shim_path, "@echo off\r\n").unwrap();

        let mut settings = TylosSettings::default();
        settings.custom_agent_profiles.push(CustomAgentProfileConfig {
            id: "fake-pty".to_string(),
            name: "Fake PTY".to_string(),
            tier: CustomAgentTier::ManagedPty,
            command: shim_path.to_string_lossy().into_owned(),
            args: vec![],
            env: HashMap::new(),
            enabled: true,
        });

        let registry = AgentRegistry::from_settings(&settings);
        let profile = registry.get("fake-pty").unwrap();
        let probed = registry.is_profile_available(profile);
        assert!(probed.available, "expected shim at {} to be detected", shim_path.display());

        let _ = std::fs::remove_dir_all(dir);
    }
}
