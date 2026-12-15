//! Orca-style Agent Accounts & Live Token Quota Dashboard modal (`OverlayMode::AgentAccounts`)
//! with 1-click browser OAuth "Sign In & Add Account", live sign-in monitoring with auto-refresh,
//! multi-account switching, and optional DPAPI-encrypted API Key profiles.

use crate::state::{OverlayMode, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _, px, relative,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tylos_agent::{
    AccountQuotaSnapshot, AgentCliVersionInfo, QuotaBucketSnapshot, allocate_isolated_account_dir,
    check_all_agent_cli_versions, probe_all_account_quotas, probe_all_provider_models,
    remove_isolated_account_dir_if_managed, run_account_oauth_login_and_wait,
    run_agent_cli_update, suggest_account_label,
};
use tylos_workspace::{
    AgentAccountAuthKind, AgentAccountConfig, AgentAccountProvider, protect_secret_string,
    save_settings,
};

const OAUTH_SIGN_IN_TIMEOUT: Duration = Duration::from_secs(240);

fn format_compact_tokens_u64(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn sanitize_slug(raw: &str) -> String {
    let s: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "account".to_string()
    } else {
        trimmed.chars().take(28).collect()
    }
}

impl TylosAppView {
    pub fn open_agent_accounts_modal(
        &mut self,
        filter: Option<AgentAccountProvider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay = OverlayMode::AgentAccounts;
        self.account_modal_filter = filter;
        if let Some(prov) = filter {
            self.account_new_provider = prov;
        }
        let _ = window;
        self.refresh_agent_quotas_if_stale(Duration::from_secs(60), cx);
        if self.cli_versions.is_empty() && !self.cli_versions_loading {
            self.refresh_cli_versions(cx);
        }
        cx.notify();
    }

    /// Probes installed Agent CLI versions and latest npm registry versions in background.
    pub fn refresh_cli_versions(&mut self, cx: &mut Context<Self>) {
        if self.cli_versions_loading {
            return;
        }
        self.cli_versions_loading = true;
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let versions = rt
                .spawn_blocking(check_all_agent_cli_versions)
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                view.cli_versions = versions;
                view.cli_versions_loading = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Executes 1-click CLI update for a single Agent CLI in background.
    pub fn trigger_cli_update(&mut self, info: AgentCliVersionInfo, cx: &mut Context<Self>) {
        if self.cli_updating_id.is_some() {
            return;
        }
        let id = info.id.clone();
        let name = info.name.clone();
        self.cli_updating_id = Some(id);
        self.set_notice(format!("Updating {name} CLI..."), false, cx);
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || run_agent_cli_update(&info.update_command))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.cli_updating_id = None;
                match res {
                    Ok(Ok(_)) => {
                        view.set_notice(format!("Updated {name} CLI successfully"), false, cx);
                        view.refresh_cli_versions(cx);
                    }
                    Ok(Err(err)) => {
                        view.set_notice(format!("{name} update failed: {err}"), true, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("{name} update task failed: {err}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Updates all outdated Agent CLIs sequentially in background.
    pub fn trigger_cli_update_all(&mut self, cx: &mut Context<Self>) {
        if self.cli_updating_id.is_some() {
            return;
        }
        let outdated: Vec<AgentCliVersionInfo> = self
            .cli_versions
            .iter()
            .filter(|v| v.update_available)
            .cloned()
            .collect();
        if outdated.is_empty() {
            return;
        }
        let total = outdated.len();
        self.cli_updating_id = Some("all".to_string());
        self.set_notice(format!("Updating {total} outdated Agent CLI(s)..."), false, cx);
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let ok_count = rt
                .spawn_blocking(move || {
                    let mut ok = 0usize;
                    for cli in outdated {
                        if run_agent_cli_update(&cli.update_command).is_ok() {
                            ok += 1;
                        }
                    }
                    ok
                })
                .await
                .unwrap_or(0);
            let _ = this.update(cx, |view, cx| {
                view.cli_updating_id = None;
                view.set_notice(
                    format!("Updated {ok_count}/{total} Agent CLI(s)"),
                    ok_count == 0,
                    cx,
                );
                view.refresh_cli_versions(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Pauses or resumes an account for automatic rate-limit failover.
    pub fn toggle_account_pause(&mut self, account_id: String, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .settings
            .paused_account_ids
            .iter()
            .position(|id| id == &account_id)
        {
            self.settings.paused_account_ids.remove(pos);
            self.set_notice(format!("Resumed auto-switch for '{account_id}'"), false, cx);
        } else {
            self.settings.paused_account_ids.push(account_id.clone());
            self.set_notice(format!("Paused auto-switch for '{account_id}'"), false, cx);
        }
        self.persist_and_sync_account_settings(cx);
        cx.notify();
    }

    pub fn refresh_agent_quotas_if_stale(&mut self, max_age: Duration, cx: &mut Context<Self>) {
        if self.account_quotas_loading {
            return;
        }
        let stale = self
            .account_quotas_last_refresh
            .is_none_or(|t| t.elapsed() >= max_age);
        if stale || self.account_quotas.is_empty() {
            self.refresh_agent_quotas(cx);
        }
    }

    pub fn refresh_agent_quotas(&mut self, cx: &mut Context<Self>) {
        if self.account_quotas_loading {
            return;
        }
        self.account_quotas_loading = true;
        cx.notify();

        let settings = self.settings.clone();
        let tracked = self.agent_hub.read(cx).tracked_usage_by_provider();
        let rt = Arc::clone(&self.tokio_rt);

        cx.spawn(async move |this, cx| {
            let result = rt
                .spawn_blocking(move || {
                    let snaps = probe_all_account_quotas(&settings, &tracked);
                    let models = probe_all_provider_models(&settings);
                    (snaps, models)
                })
                .await;
            if let Ok((snaps, models)) = result {
                let _ = this.update(cx, |view, cx| {
                    view.account_quotas = snaps.clone();
                    view.account_quotas_loading = false;
                    view.account_quotas_last_refresh = Some(Instant::now());
                    view.agent_hub.update(cx, |hub, cx| {
                        hub.set_account_quotas(snaps, cx);
                        hub.set_provider_models(models, cx);
                    });
                    cx.notify();
                });
            } else {
                let _ = this.update(cx, |view, cx| {
                    view.account_quotas_loading = false;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn persist_and_sync_account_settings(&mut self, cx: &mut Context<Self>) {
        self.sync_shared_settings();
        let settings_clone = self.settings.clone();
        self.tokio_rt.spawn_blocking(move || {
            let _ = save_settings(&settings_clone);
        });
        let updated = self.settings.clone();
        self.agent_hub
            .update(cx, |hub, cx| hub.update_settings(updated, cx));
    }

    fn next_unique_account_id(&self, provider: AgentAccountProvider, hint: &str) -> String {
        let base_slug = format!("{}-{}", provider.key(), sanitize_slug(hint));
        let mut id = base_slug.clone();
        let mut suffix = 2usize;
        while self
            .settings
            .agent_accounts
            .iter()
            .any(|a| a.provider == provider && a.id == id)
        {
            id = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        id
    }

    pub fn switch_agent_account(
        &mut self,
        provider: AgentAccountProvider,
        account_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target_label = match account_id
            .as_deref()
            .filter(|id| !id.is_empty() && *id != "default")
        {
            Some(id) => self
                .settings
                .agent_accounts
                .iter()
                .find(|a| a.provider == provider && a.id == id)
                .map(|a| a.label.clone())
                .unwrap_or_else(|| id.to_string()),
            None => "Default Account".to_string(),
        };

        self.settings.set_active_account(provider, account_id.clone());
        self.persist_and_sync_account_settings(cx);

        // Optimistically update `is_active` flags right away before async re-probe completes.
        let active_key = account_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or("default");
        for snap in &mut self.account_quotas {
            if snap.provider == provider {
                snap.is_active = snap.account_id == active_key;
            }
        }
        let snaps = self.account_quotas.clone();
        self.agent_hub
            .update(cx, |hub, cx| hub.set_account_quotas(snaps, cx));

        self.set_notice(
            format!(
                "Switched {} to '{}' (applies to new agent sessions)",
                provider.display_name(),
                target_label
            ),
            false,
            cx,
        );
        self.refresh_agent_quotas(cx);
        cx.notify();
    }

    /// Cancels an in-flight OAuth sign-in flow and terminates its child process cleanly.
    pub fn cancel_agent_account_login(&mut self, cx: &mut Context<Self>) {
        if let Some((provider, _, cancel)) = self.account_login_active.as_ref() {
            cancel.store(true, Ordering::Relaxed);
            self.set_notice(
                format!("Cancelling {} sign-in...", provider.display_name()),
                false,
                cx,
            );
            cx.notify();
        }
    }

    /// Orca-style 1-click OAuth "Sign In & Add Account":
    /// - For Codex / Claude Code / Gemini CLI: allocates an isolated CLI home, launches official
    ///   browser OAuth sign-in, waits for completion, then automatically adds, activates, and
    ///   refreshes live quotas (cleaning up cleanly if cancelled or failed).
    /// - For Antigravity: launches official Google OAuth sign-in (`agy logout` + `agy login`),
    ///   waits for browser completion, activates Google OAuth, and refreshes email + live quotas.
    pub fn sign_in_and_add_agent_account(
        &mut self,
        provider: AgentAccountProvider,
        custom_label: String,
        cx: &mut Context<Self>,
    ) {
        if self.account_login_active.is_some() {
            self.set_notice(
                "A sign-in is already in progress. Finish it in your browser or click Cancel.",
                true,
                cx,
            );
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let rt = Arc::clone(&self.tokio_rt);

        if provider.supports_isolated_home() {
            let existing_count = self
                .settings
                .agent_accounts
                .iter()
                .filter(|a| a.provider == provider)
                .count();
            let slug_hint = if custom_label.trim().is_empty() {
                format!("acc-{}", existing_count + 2)
            } else {
                custom_label.trim().to_string()
            };
            let new_id = self.next_unique_account_id(provider, &slug_hint);
            let isolated_dir = allocate_isolated_account_dir(provider, &new_id);
            let _ = std::fs::create_dir_all(&isolated_dir);

            let staged = AgentAccountConfig {
                id: new_id.clone(),
                provider,
                label: custom_label.trim().to_string(),
                auth_kind: AgentAccountAuthKind::IsolatedCliHome,
                config_dir: Some(isolated_dir.clone()),
                api_key_secret: None,
                env_overrides: HashMap::new(),
            };

            let status_msg = if provider == AgentAccountProvider::Gemini {
                "Waiting for Gemini CLI sign-in — complete 'Login with Google' in the Gemini window then exit (/quit)."
                    .to_string()
            } else {
                format!(
                    "Waiting for {} browser sign-in — complete sign-in to add & activate automatically.",
                    provider.display_name()
                )
            };
            self.account_login_active = Some((provider, status_msg, Arc::clone(&cancel)));
            self.set_notice(
                format!("Opening {} sign-in...", provider.display_name()),
                false,
                cx,
            );
            cx.notify();

            let staged_for_thread = staged.clone();
            cx.spawn(async move |this, cx| {
                let outcome = rt
                    .spawn_blocking(move || {
                        run_account_oauth_login_and_wait(
                            provider,
                            Some(&staged_for_thread),
                            cancel,
                            OAUTH_SIGN_IN_TIMEOUT,
                        )
                    })
                    .await;

                let _ = this.update(cx, |view, cx| {
                    view.account_login_active = None;
                    match outcome {
                        Ok(Ok(res)) => {
                            let cur_count = view
                                .settings
                                .agent_accounts
                                .iter()
                                .filter(|a| a.provider == provider)
                                .count();
                            let final_label = suggest_account_label(
                                provider,
                                &custom_label,
                                res.identity.as_deref(),
                                cur_count,
                            );
                            let mut saved = staged;
                            saved.label = final_label.clone();
                            view.settings.agent_accounts.push(saved);
                            view.settings
                                .set_active_account(provider, Some(new_id.clone()));
                            view.persist_and_sync_account_settings(cx);
                            view.set_notice(
                                format!(
                                    "Signed in & added {} account '{}'",
                                    provider.display_name(),
                                    final_label
                                ),
                                false,
                                cx,
                            );
                            view.refresh_agent_quotas(cx);
                        }
                        Ok(Err(err)) => {
                            let dir_cleanup = isolated_dir.clone();
                            view.tokio_rt.spawn_blocking(move || {
                                remove_isolated_account_dir_if_managed(&dir_cleanup);
                            });
                            view.set_notice(format!("{err}"), true, cx);
                        }
                        Err(join_err) => {
                            let dir_cleanup = isolated_dir.clone();
                            view.tokio_rt.spawn_blocking(move || {
                                remove_isolated_account_dir_if_managed(&dir_cleanup);
                            });
                            view.set_notice(
                                format!("Sign-in task failed: {join_err}"),
                                true,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        } else {
            // Antigravity (`agy`): official single-system Google OAuth sign-in with auto-refresh.
            let status_msg =
                "Waiting for Google sign-in in your browser — Antigravity email & live quotas will refresh automatically."
                    .to_string();
            self.account_login_active = Some((provider, status_msg, Arc::clone(&cancel)));
            self.set_notice(
                "Opening Google OAuth sign-in for Antigravity...",
                false,
                cx,
            );
            cx.notify();

            cx.spawn(async move |this, cx| {
                let outcome = rt
                    .spawn_blocking(move || {
                        run_account_oauth_login_and_wait(
                            provider,
                            None,
                            cancel,
                            OAUTH_SIGN_IN_TIMEOUT,
                        )
                    })
                    .await;

                let _ = this.update(cx, |view, cx| {
                    view.account_login_active = None;
                    match outcome {
                        Ok(Ok(res)) => {
                            // Activate the newly signed-in Google OAuth default session.
                            view.settings.set_active_account(provider, None);
                            view.persist_and_sync_account_settings(cx);
                            view.set_notice(res.message, false, cx);
                            view.refresh_agent_quotas(cx);
                        }
                        Ok(Err(err)) => {
                            view.set_notice(format!("{err}"), true, cx);
                            view.refresh_agent_quotas(cx);
                        }
                        Err(join_err) => {
                            view.set_notice(format!("Sign-in task failed: {join_err}"), true, cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Re-authenticates an existing account (either the System Default account or an existing
    /// isolated CLI account) using the same monitored browser OAuth flow with auto-refresh.
    pub fn launch_agent_account_login(
        &mut self,
        provider: AgentAccountProvider,
        account_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.account_login_active.is_some() {
            self.set_notice(
                "A sign-in is already in progress. Finish it in your browser or click Cancel.",
                true,
                cx,
            );
            return;
        }

        let acc = account_id
            .as_deref()
            .filter(|id| !id.is_empty() && *id != "default")
            .and_then(|id| {
                self.settings
                    .agent_accounts
                    .iter()
                    .find(|a| a.provider == provider && a.id == id)
            })
            .cloned();

        let target_name = acc
            .as_ref()
            .map(|a| a.label.clone())
            .unwrap_or_else(|| format!("{} Default", provider.display_name()));

        let cancel = Arc::new(AtomicBool::new(false));
        let status_msg = format!(
            "Waiting for browser sign-in for '{target_name}' — quotas will refresh automatically."
        );
        self.account_login_active = Some((provider, status_msg, Arc::clone(&cancel)));
        self.set_notice(format!("Opening sign-in for '{target_name}'..."), false, cx);
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let outcome = rt
                .spawn_blocking(move || {
                    run_account_oauth_login_and_wait(
                        provider,
                        acc.as_ref(),
                        cancel,
                        OAUTH_SIGN_IN_TIMEOUT,
                    )
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.account_login_active = None;
                match outcome {
                    Ok(Ok(res)) => {
                        view.set_notice(res.message, false, cx);
                        view.refresh_agent_quotas(cx);
                    }
                    Ok(Err(err)) => {
                        view.set_notice(format!("{err}"), true, cx);
                        view.refresh_agent_quotas(cx);
                    }
                    Err(join_err) => {
                        view.set_notice(format!("Sign-in task failed: {join_err}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Saves an optional DPAPI-encrypted API Key account profile.
    pub fn add_api_key_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provider = self.account_new_provider;
        let label = self
            .account_new_label_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let raw_key = self
            .account_new_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();

        if raw_key.is_empty() {
            self.set_notice(
                format!(
                    "Please enter {} for API Key account.",
                    provider.api_key_env_var()
                ),
                true,
                cx,
            );
            return;
        }

        let existing_count = self
            .settings
            .agent_accounts
            .iter()
            .filter(|a| a.provider == provider)
            .count();
        let final_label = if label.is_empty() {
            format!("{} API Key #{}", provider.display_name(), existing_count + 1)
        } else {
            label
        };

        let id = self.next_unique_account_id(provider, &final_label);
        let api_key_secret = match protect_secret_string(&raw_key) {
            Ok(enc) => Some(enc),
            Err(err) => {
                self.set_notice(format!("Failed to encrypt API key: {err}"), true, cx);
                return;
            }
        };

        self.settings.agent_accounts.push(AgentAccountConfig {
            id: id.clone(),
            provider,
            label: final_label.clone(),
            auth_kind: AgentAccountAuthKind::ApiKey,
            config_dir: None,
            api_key_secret,
            env_overrides: HashMap::new(),
        });
        self.settings.set_active_account(provider, Some(id));

        self.account_new_label_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.account_new_key_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.account_show_api_key_form = false;

        self.persist_and_sync_account_settings(cx);
        self.set_notice(
            format!(
                "Saved & activated {} API Key account '{}'",
                provider.display_name(),
                final_label
            ),
            false,
            cx,
        );
        self.refresh_agent_quotas(cx);
        cx.notify();
    }

    pub fn delete_agent_account(
        &mut self,
        provider: AgentAccountProvider,
        account_id: String,
        cx: &mut Context<Self>,
    ) {
        let removed_dir = self
            .settings
            .agent_accounts
            .iter()
            .find(|a| a.provider == provider && a.id == account_id)
            .and_then(|a| a.config_dir.clone());

        self.settings
            .agent_accounts
            .retain(|a| !(a.provider == provider && a.id == account_id));
        if self
            .settings
            .active_agent_accounts
            .get(provider.key())
            .map(String::as_str)
            == Some(account_id.as_str())
        {
            self.settings.set_active_account(provider, None);
        }

        if let Some(dir) = removed_dir {
            self.tokio_rt.spawn_blocking(move || {
                remove_isolated_account_dir_if_managed(&dir);
            });
        }

        self.persist_and_sync_account_settings(cx);
        self.set_notice(
            format!("Removed {} account.", provider.display_name()),
            false,
            cx,
        );
        self.refresh_agent_quotas(cx);
        cx.notify();
    }

    /// Returns the active account quota snapshot for the currently selected chat agent
    /// (falling back to the first installed active agent with quota data) for the Status Bar pill.
    pub fn active_status_bar_quota(&self, cx: &Context<Self>) -> Option<AccountQuotaSnapshot> {
        let selected_profile_id = self
            .agent_hub
            .read(cx)
            .chat_view
            .read(cx)
            .selected_profile_id
            .clone();
        if let Some(prov) = AgentAccountProvider::from_profile_id(&selected_profile_id)
            && let Some(snap) = self
                .account_quotas
                .iter()
                .find(|s| s.provider == prov && s.is_active)
        {
            return Some(snap.clone());
        }
        self.account_quotas
            .iter()
            .find(|s| s.is_active && (!s.buckets.is_empty() || s.cli_installed))
            .cloned()
    }

    fn render_quota_bucket_row(&self, bucket: &QuotaBucketSnapshot) -> gpui_kit::AnyElement {
        let pct_rem = bucket.remaining_percent;
        let bar_color = if bucket.disabled {
            border_strong()
        } else if bucket.is_exhausted() {
            danger()
        } else if bucket.is_warning() {
            warning()
        } else {
            success()
        };
        let fill_fraction = if bucket.disabled {
            0.0
        } else {
            pct_rem.unwrap_or(0) as f32 / 100.0
        };
        let right_label = if bucket.disabled {
            "Disabled (weekly cap reached)".to_string()
        } else {
            let pct_str = pct_rem
                .map(|r| format!("{r}% left"))
                .unwrap_or_else(|| "—".to_string());
            match bucket.reset_label.as_deref() {
                Some(rst) => format!("{pct_str} · resets in {rst}"),
                None => pct_str,
            }
        };

        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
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
                                    .text_size(text_meta())
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(SharedString::from(bucket.group_name.clone())),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(bg_rail())
                                    .text_size(text_badge())
                                    .text_color(text_muted())
                                    .flex_shrink_0()
                                    .child(SharedString::from(bucket.window_label.clone())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(text_meta())
                            .font_family(mono_font_family())
                            .text_color(if bucket.disabled {
                                text_muted()
                            } else {
                                bar_color
                            })
                            .flex_shrink_0()
                            .child(SharedString::from(right_label)),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(4.))
                    .rounded(px(99.))
                    .bg(bg_canvas())
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(fill_fraction.clamp(0.0, 1.0)))
                            .rounded(px(99.))
                            .bg(bar_color),
                    ),
            )
            .into_any_element()
    }

    pub fn render_agent_accounts_modal(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let filter = self.account_modal_filter;
        let loading = self.account_quotas_loading;
        let new_provider = self.account_new_provider;
        let show_api_key = self.account_show_api_key_form;
        let login_busy = self.account_login_active.is_some();
        let login_banner = self
            .account_login_active
            .as_ref()
            .map(|(p, msg, _)| (*p, msg.clone()));

        let providers_to_show: Vec<AgentAccountProvider> = match filter {
            Some(p) => vec![p],
            None => AgentAccountProvider::all().to_vec(),
        };

        let mut provider_cards: Vec<gpui_kit::AnyElement> = Vec::new();
        for (p_ix, provider) in providers_to_show.into_iter().enumerate() {
            let snaps: Vec<AccountQuotaSnapshot> = self
                .account_quotas
                .iter()
                .filter(|s| s.provider == provider)
                .cloned()
                .collect();
            let active_snap = snaps.iter().find(|s| s.is_active).cloned();
            let cli_installed = snaps.iter().any(|s| s.cli_installed);
            let is_logging_this = login_banner.as_ref().is_some_and(|(p, _)| *p == provider);

            let primary_oauth_label = if provider.supports_isolated_home() {
                "Sign In & Add Account"
            } else {
                "Sign In with Another Google Account"
            };

            let card = v_flex()
                .id(("acc-prov-card", p_ix))
                .w_full()
                .p_3()
                .gap_2p5()
                .rounded(px(8.))
                .bg(bg_surface())
                .border_1()
                .border_color(if is_logging_this {
                    accent()
                } else if active_snap.as_ref().is_some_and(|s| s.all_models_exhausted()) {
                    danger()
                } else {
                    border_subtle()
                })
                // Provider header + 1-click OAuth Sign-In action
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .min_w_0()
                                .child(
                                    div()
                                        .w(px(8.))
                                        .h(px(8.))
                                        .rounded(px(99.))
                                        .bg(if cli_installed { success() } else { border_strong() })
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(text_primary())
                                        .child(provider.display_name()),
                                )
                                .when_some(
                                    active_snap.as_ref().and_then(|s| s.identity.clone()),
                                    |el, ident| {
                                        el.child(
                                            div()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(99.))
                                                .bg(bg_elevated())
                                                .border_1()
                                                .border_color(border_subtle())
                                                .text_size(text_meta())
                                                .text_color(text_secondary())
                                                .truncate()
                                                .child(SharedString::from(ident)),
                                        )
                                    },
                                )
                                .when(!cli_installed, |el| {
                                    el.child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child("CLI not installed"),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .flex_shrink_0()
                                .when(cli_installed, |el| {
                                    el.child(
                                        Button::new(("prov-oauth-add", p_ix))
                                            .primary()
                                            .small()
                                            .disabled(login_busy)
                                            .icon(if provider.supports_isolated_home() {
                                                LucideIcon::UserPlus
                                            } else {
                                                LucideIcon::LogIn
                                            })
                                            .label(primary_oauth_label)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.sign_in_and_add_agent_account(
                                                    provider,
                                                    String::new(),
                                                    cx,
                                                );
                                            })),
                                    )
                                }),
                        ),
                )
                // Active Account Live Quota Bars
                .when_some(active_snap.as_ref(), |el, snap| {
                    let has_buckets = !snap.buckets.is_empty();
                    let tok = &snap.token_metrics;
                    let cost_usd = tok.estimated_cost_micros_usd as f64 / 1_000_000.0;
                    let tok_line = if tok.total_tokens > 0 {
                        let cost_part = if cost_usd >= 0.0005 {
                            format!(" · ${cost_usd:.3}")
                        } else {
                            String::new()
                        };
                        format!(
                            "Tokens ({}): {} total ({} in / {} out / {} cached){}",
                            tok.source_label,
                            format_compact_tokens_u64(tok.total_tokens),
                            format_compact_tokens_u64(tok.input_tokens),
                            format_compact_tokens_u64(tok.output_tokens),
                            format_compact_tokens_u64(tok.cached_tokens),
                            cost_part
                        )
                    } else {
                        "No token telemetry recorded yet for this account.".to_string()
                    };
                    let diag = snap.diagnostic.clone();

                    el.when(has_buckets, |el2| {
                        el2.child(
                            v_flex()
                                .w_full()
                                .py_2()
                                .gap_2()
                                .border_t_1()
                                .border_b_1()
                                .border_color(border_subtle())
                                .children(
                                    snap.buckets
                                        .iter()
                                        .map(|b| self.render_quota_bucket_row(b)),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .font_family(mono_font_family())
                                    .text_color(text_muted())
                                    .truncate()
                                    .child(SharedString::from(tok_line)),
                            ),
                    )
                    .when_some(diag, |el2, d| {
                        el2.child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(5.))
                                .bg(bg_canvas())
                                .border_1()
                                .border_color(border_subtle())
                                .text_size(text_meta())
                                .text_color(warning())
                                .child(SharedString::from(d)),
                        )
                    })
                })
                // Clear note for Antigravity single-system OAuth behavior
                .when(provider == AgentAccountProvider::Antigravity, |el| {
                    el.child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child(
                                "Antigravity CLI (agy) stores 1 active Google OAuth login system-wide. Click 'Sign In with Another Google Account' to switch in browser (quotas refresh automatically), or add a GEMINI_API_KEY profile below.",
                            ),
                    )
                })
                // Account List (1-click switcher)
                .child(
                    v_flex()
                        .w_full()
                        .gap_1()
                        .child(
                            div()
                                .text_size(text_meta())
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(text_muted())
                                .child("Accounts"),
                        )
                        .children(snaps.into_iter().enumerate().map(|(a_ix, snap)| {
                            let acc_id = snap.account_id.clone();
                            let acc_id_login = snap.account_id.clone();
                            let acc_id_del = snap.account_id.clone();
                            let acc_id_pause = snap.account_id.clone();
                            let is_default = snap.account_id == "default";
                            let is_active = snap.is_active;
                            let is_paused = self
                                .settings
                                .paused_account_ids
                                .iter()
                                .any(|id| id == &snap.account_id);
                            let auth_badge = match snap.auth_kind {
                                AgentAccountAuthKind::SystemDefault => "System",
                                AgentAccountAuthKind::IsolatedCliHome => "OAuth",
                                AgentAccountAuthKind::ApiKey => "API Key",
                            };
                            let min_rem = snap.best_available_remaining_percent();
                            let detail_sub = snap
                                .identity
                                .clone()
                                .or_else(|| snap.plan_label.clone())
                                .unwrap_or_else(|| {
                                    if snap.signed_in {
                                        "Signed in".to_string()
                                    } else {
                                        "Not signed in".to_string()
                                    }
                                });
                            let can_row_signin = cli_installed
                                && snap.auth_kind != AgentAccountAuthKind::ApiKey
                                && (!is_default || !snap.signed_in);

                            h_flex()
                                .id(("acc-row", p_ix * 100 + a_ix))
                                .w_full()
                                .px_2p5()
                                .py_1p5()
                                .rounded(px(6.))
                                .bg(if is_active { bg_elevated() } else { bg_canvas() })
                                .border_1()
                                .border_color(if is_active {
                                    border_strong()
                                } else {
                                    border_subtle()
                                })
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            Icon::new(if is_active {
                                                LucideIcon::UserCheck
                                            } else if snap.auth_kind == AgentAccountAuthKind::ApiKey
                                            {
                                                LucideIcon::KeyRound
                                            } else {
                                                LucideIcon::User
                                            })
                                            .size(px(13.))
                                            .text_color(if is_active {
                                                accent()
                                            } else {
                                                text_muted()
                                            }),
                                        )
                                        .child(
                                            v_flex()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .font_weight(if is_active {
                                                                    gpui_kit::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui_kit::FontWeight::MEDIUM
                                                                })
                                                                .text_color(text_primary())
                                                                .truncate()
                                                                .child(SharedString::from(
                                                                    snap.account_label.clone(),
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded(px(4.))
                                                                .bg(bg_rail())
                                                                .text_size(text_badge())
                                                                .text_color(text_muted())
                                                                .flex_shrink_0()
                                                                .child(auth_badge),
                                                        )
                                                        .when(is_paused, |row| {
                                                            row.child(
                                                                div()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded(px(4.))
                                                                    .bg(bg_rail())
                                                                    .text_size(text_badge())
                                                                    .text_color(warning())
                                                                    .flex_shrink_0()
                                                                    .child("Paused"),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .truncate()
                                                        .child(SharedString::from(detail_sub)),
                                                ),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .flex_shrink_0()
                                        .when_some(min_rem, |el, r| {
                                            let c = if r == 0 {
                                                danger()
                                            } else if r <= 20 {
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
                                                    .text_color(c)
                                                    .child(format!("{r}%")),
                                            )
                                        })
                                        .when(can_row_signin, |el| {
                                            let target_login = if is_default {
                                                None
                                            } else {
                                                Some(acc_id_login.clone())
                                            };
                                            if !snap.signed_in {
                                                el.child(
                                                    Button::new(("acc-login", p_ix * 100 + a_ix))
                                                        .secondary()
                                                        .small()
                                                        .disabled(login_busy)
                                                        .icon(LucideIcon::LogIn)
                                                        .label("Sign In")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.launch_agent_account_login(
                                                                    provider,
                                                                    target_login.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            } else {
                                                el.child(
                                                    Button::new(("acc-login", p_ix * 100 + a_ix))
                                                        .ghost()
                                                        .small()
                                                        .disabled(login_busy)
                                                        .icon(LucideIcon::LogIn)
                                                        .tooltip("Re-sign in to this account")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.launch_agent_account_login(
                                                                    provider,
                                                                    target_login.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            }
                                        })
                                        .child(
                                            Button::new(("acc-pause", p_ix * 100 + a_ix))
                                                .ghost()
                                                .small()
                                                .label(if is_paused { "Resume" } else { "Pause" })
                                                .tooltip(if is_paused {
                                                    "Include this account in automatic rate-limit failover"
                                                } else {
                                                    "Pause this account from automatic rate-limit failover"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_account_pause(
                                                        acc_id_pause.clone(),
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(if is_active {
                                            div()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(5.))
                                                .bg(accent_bg())
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(accent())
                                                .child("Active")
                                                .into_any_element()
                                        } else {
                                            Button::new(("acc-use", p_ix * 100 + a_ix))
                                                .secondary()
                                                .small()
                                                .label("Use")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let target = if is_default {
                                                        None
                                                    } else {
                                                        Some(acc_id.clone())
                                                    };
                                                    this.switch_agent_account(provider, target, cx);
                                                }))
                                                .into_any_element()
                                        })
                                        .when(!is_default, |el| {
                                            el.child(
                                                Button::new(("acc-del", p_ix * 100 + a_ix))
                                                    .ghost()
                                                    .small()
                                                    .icon(Icon::new(LucideIcon::Trash).size(px(11.)))
                                                    .tooltip("Remove account")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.delete_agent_account(
                                                            provider,
                                                            acc_id_del.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        }),
                                )
                        })),
                )
                .into_any_element();
            provider_cards.push(card);
        }

        let selected_provider_installed = self
            .account_quotas
            .iter()
            .any(|s| s.provider == new_provider && s.cli_installed);

        let (modal_w, modal_h) = crate::primitives::modal_viewport_size(window, 52.0, 46.0);
        v_flex()
            .id("agent-accounts-modal")
            .w(modal_w)
            .max_h(modal_h)
            .rounded(px(10.))
            .bg(bg_elevated())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .overflow_hidden()
            // Header
            .child(
                h_flex()
                    .h(px(46.))
                    .px_4()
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
                                Icon::new(LucideIcon::Gauge)
                                    .size(px(15.))
                                    .text_color(accent()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("Agent Accounts & Token Quota"),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("acc-autoswitch-toggle")
                                    .small()
                                    .with_variant(if self.settings.auto_switch_accounts {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(if self.settings.auto_switch_accounts {
                                        "Auto-Switch: ON"
                                    } else {
                                        "Auto-Switch: OFF"
                                    })
                                    .tooltip("Automatically fail over to the next healthy account on rate limit")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings.auto_switch_accounts =
                                            !this.settings.auto_switch_accounts;
                                        this.persist_and_sync_account_settings(cx);
                                        this.set_notice(
                                            if this.settings.auto_switch_accounts {
                                                "Automatic account failover enabled"
                                            } else {
                                                "Automatic account failover disabled"
                                            },
                                            false,
                                            cx,
                                        );
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("acc-refresh-btn")
                                    .secondary()
                                    .small()
                                    .when(loading, |b| b.label("Refreshing..."))
                                    .when(!loading, |b| {
                                        b.icon(LucideIcon::RefreshCw).label("Refresh Quota")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_agent_quotas(cx);
                                    })),
                            )
                            .child(
                                Button::new("acc-close-btn")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay = OverlayMode::None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Provider Filter Tabs
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_1p5()
                    .bg(bg_sidebar())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("acc-filter-all")
                                    .small()
                                    .with_variant(if filter.is_none() {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Ghost
                                    })
                                    .label("All Agents")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.account_modal_filter = None;
                                        cx.notify();
                                    })),
                            )
                            .children(AgentAccountProvider::all().iter().enumerate().map(
                                |(ix, &prov)| {
                                    let is_sel = filter == Some(prov);
                                    Button::new(("acc-filter-prov", ix))
                                        .small()
                                        .with_variant(if is_sel {
                                            gpui_kit::component::button::ButtonVariant::Primary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Ghost
                                        })
                                        .label(prov.display_name())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.account_modal_filter = Some(prov);
                                            this.account_new_provider = prov;
                                            cx.notify();
                                        }))
                                },
                            )),
                    )
                    .when(loading, |el| {
                        el.child(
                            h_flex()
                                .id("acc-modal-loading")
                                .gap_1p5()
                                .items_center()
                                .child(Spinner::new().small().color(accent()))
                                .child(
                                    div()
                                        .text_size(text_meta())
                                        .text_color(text_muted())
                                        .child("Probing live quotas..."),
                                ),
                        )
                    }),
            )
            // Scrollable Body: Live OAuth Banner + Provider Quota Cards + Sign-In Add Account Panel
            .child(
                div()
                    .id("acc-modal-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_4()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_3()
                            // Active OAuth Sign-In Banner
                            .when_some(login_banner, |el, (prov, msg)| {
                                el.child(
                                    h_flex()
                                        .w_full()
                                        .px_3()
                                        .py_2p5()
                                        .gap_2p5()
                                        .rounded(px(8.))
                                        .bg(accent_bg())
                                        .border_1()
                                        .border_color(accent())
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .min_w_0()
                                                .flex_1()
                                                .child(Spinner::new().small().color(accent()))
                                                .child(
                                                    v_flex()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(text_primary())
                                                                .child(format!(
                                                                    "{} Sign-In in Progress",
                                                                    prov.display_name()
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_secondary())
                                                                .child(SharedString::from(msg)),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            Button::new("acc-login-cancel-btn")
                                                .secondary()
                                                .small()
                                                .icon(LucideIcon::X)
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cancel_agent_account_login(cx);
                                                })),
                                        ),
                                )
                            })
                            .children(provider_cards)
                            // Agent CLI Version Checker & 1-Click Auto-Updater Card
                            .child({
                                let outdated_count = self
                                    .cli_versions
                                    .iter()
                                    .filter(|v| v.update_available)
                                    .count();
                                let updating_any = self.cli_updating_id.is_some();
                                v_flex()
                                    .w_full()
                                    .p_3()
                                    .gap_2()
                                    .rounded(px(8.))
                                    .bg(bg_surface())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(LucideIcon::Terminal)
                                                            .size(px(13.))
                                                            .text_color(accent()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(text_primary())
                                                            .child("Agent CLI Updates"),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .when(outdated_count > 0, |r| {
                                                        r.child(
                                                            Button::new("cli-update-all-btn")
                                                                .primary()
                                                                .small()
                                                                .disabled(updating_any)
                                                                .label(SharedString::from(format!(
                                                                    "Update All ({outdated_count})"
                                                                )))
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.trigger_cli_update_all(
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new("cli-check-versions-btn")
                                                            .secondary()
                                                            .small()
                                                            .loading(self.cli_versions_loading)
                                                            .icon(LucideIcon::RefreshCw)
                                                            .label("Check Versions")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.refresh_cli_versions(cx);
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .when(self.cli_versions.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .child(if self.cli_versions_loading {
                                                    "Checking installed Agent CLI versions against npm registry..."
                                                } else {
                                                    "Click 'Check Versions' to inspect Claude, Codex, OpenCode, Gemini, Antigravity & Copilot CLIs."
                                                }),
                                        )
                                    })
                                    .children(self.cli_versions.iter().enumerate().map(
                                        |(cix, cli)| {
                                            let cli_clone = cli.clone();
                                            let is_updating = self.cli_updating_id.as_deref()
                                                == Some(cli.id.as_str())
                                                || self.cli_updating_id.as_deref() == Some("all");
                                            let ver_label = match (
                                                cli.installed_version.as_deref(),
                                                cli.latest_version.as_deref(),
                                            ) {
                                                (Some(ins), Some(lat)) if cli.update_available => {
                                                    format!("v{ins} → v{lat}")
                                                }
                                                (Some(ins), _) => format!("v{ins} (up to date)"),
                                                (None, Some(lat)) => {
                                                    format!("not installed (latest v{lat})")
                                                }
                                                (None, None) => "not installed".to_string(),
                                            };
                                            h_flex()
                                                .px_2p5()
                                                .py_1p5()
                                                .rounded(px(6.))
                                                .bg(bg_canvas())
                                                .border_1()
                                                .border_color(border_subtle())
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(text_primary())
                                                                .child(SharedString::from(
                                                                    cli.name.clone(),
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .font_family(mono_font_family())
                                                                .text_size(text_meta())
                                                                .text_color(if cli.update_available {
                                                                    warning()
                                                                } else if cli
                                                                    .installed_version
                                                                    .is_some()
                                                                {
                                                                    success()
                                                                } else {
                                                                    text_muted()
                                                                })
                                                                .child(SharedString::from(
                                                                    ver_label,
                                                                )),
                                                        ),
                                                )
                                                .when(
                                                    cli.update_available
                                                        || cli.installed_version.is_none(),
                                                    |r| {
                                                        r.child(
                                                            Button::new(("cli-upd", cix))
                                                                .small()
                                                                .with_variant(if cli.update_available {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                })
                                                                .loading(is_updating)
                                                                .disabled(updating_any)
                                                                .label(if cli.update_available {
                                                                    "Update"
                                                                } else {
                                                                    "Install"
                                                                })
                                                                .tooltip(SharedString::from(
                                                                    cli.update_command.clone(),
                                                                ))
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.trigger_cli_update(
                                                                            cli_clone.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                    },
                                                )
                                        },
                                    ))
                            })
                            // Orca-style OAuth-First "Sign In to Add Account" Footer
                            .child(
                                v_flex()
                                    .w_full()
                                    .p_3()
                                    .gap_2()
                                    .rounded(px(8.))
                                    .bg(bg_rail())
                                    .border_1()
                                    .border_color(border_strong())
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if show_api_key {
                                                            LucideIcon::KeyRound
                                                        } else {
                                                            LucideIcon::LogIn
                                                        })
                                                        .size(px(13.))
                                                        .text_color(accent()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(text_primary())
                                                            .child(if show_api_key {
                                                                "Add Account via API Key"
                                                            } else {
                                                                "Sign In to Add Account"
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                Button::new("acc-toggle-apikey-btn")
                                                    .ghost()
                                                    .small()
                                                    .icon(if show_api_key {
                                                        LucideIcon::LogIn
                                                    } else {
                                                        LucideIcon::KeyRound
                                                    })
                                                    .label(if show_api_key {
                                                        "Use Browser Sign-In"
                                                    } else {
                                                        "Or add via API Key"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.account_show_api_key_form =
                                                            !this.account_show_api_key_form;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .items_center()
                                            .children(AgentAccountProvider::all().iter().enumerate().map(
                                                |(ix, &prov)| {
                                                    let active = new_provider == prov;
                                                    Button::new(("new-acc-prov", ix))
                                                        .small()
                                                        .with_variant(if active {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Ghost
                                                        })
                                                        .label(prov.display_name())
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.account_new_provider = prov;
                                                            cx.notify();
                                                        }))
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child(if show_api_key {
                                                format!(
                                                    "Encrypts {} via Windows DPAPI and injects it when this {} account is active.",
                                                    new_provider.api_key_env_var(),
                                                    new_provider.display_name()
                                                )
                                            } else if new_provider.supports_isolated_home() {
                                                format!(
                                                    "Opens {} sign-in inside an isolated {} folder. Your account is saved automatically for 1-click switching.",
                                                    new_provider.display_name(),
                                                    new_provider
                                                        .config_dir_env_var()
                                                        .unwrap_or("config")
                                                )
                                            } else {
                                                "Opens Google OAuth in your browser to sign into another Antigravity account and automatically refreshes live quotas."
                                                    .to_string()
                                            }),
                                    )
                                    .child(if show_api_key {
                                        h_flex()
                                            .w_full()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .child(Input::new(&self.account_new_label_input)),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .child(Input::new(&self.account_new_key_input)),
                                            )
                                            .child(
                                                Button::new("new-acc-save-key-btn")
                                                    .primary()
                                                    .small()
                                                    .icon(LucideIcon::Plus)
                                                    .label("Save API Key")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.add_api_key_account(window, cx);
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        let oauth_btn_label = if new_provider.supports_isolated_home() {
                                            format!("Sign In & Add {}", new_provider.display_name())
                                        } else {
                                            "Sign In with Google".to_string()
                                        };
                                        h_flex()
                                            .w_full()
                                            .gap_2()
                                            .items_center()
                                            .when(new_provider.supports_isolated_home(), |el| {
                                                el.child(
                                                    div().flex_1().child(Input::new(
                                                        &self.account_new_label_input,
                                                    )),
                                                )
                                            })
                                            .child(
                                                Button::new("new-acc-oauth-btn")
                                                    .primary()
                                                    .small()
                                                    .disabled(
                                                        login_busy || !selected_provider_installed,
                                                    )
                                                    .icon(LucideIcon::LogIn)
                                                    .label(if selected_provider_installed {
                                                        oauth_btn_label
                                                    } else {
                                                        format!(
                                                            "{} CLI not installed",
                                                            new_provider.display_name()
                                                        )
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            let nick = this
                                                                .account_new_label_input
                                                                .read(cx)
                                                                .value()
                                                                .trim()
                                                                .to_string();
                                                            this.account_new_label_input.update(
                                                                cx,
                                                                |inp, cx| {
                                                                    inp.set_value("", window, cx)
                                                                },
                                                            );
                                                            this.sign_in_and_add_agent_account(
                                                                new_provider,
                                                                nick,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .into_any_element()
                                    }),
                            ),
                    ),
            )
    }
}
