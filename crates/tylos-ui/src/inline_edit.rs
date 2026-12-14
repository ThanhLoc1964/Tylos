//! AI-Native Editor controllers: `Ctrl+I` Inline Edit bar, `Ctrl+Shift+O` / `Ctrl+T`
//! Document & Workspace Symbols, Editor/Problems/Output/Terminal -> AI Drawer bridges,
//! and Git Conflict Resolution helpers.

use crate::lsp_bridge::resolve_inline_ai_provider;
use crate::state::{OpenTab, OverlayMode, TylosAppView};
use crate::theme::*;
use futures_channel::mpsc;
use futures_util::StreamExt as _;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, RopeExt as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    SharedString, Styled as _, Window, div, hsla, prelude::FluentBuilder as _, px,
};
use std::path::{Path, PathBuf};
use tylos_ai::{extract_fim_window, stream_inline_edit};
use tylos_search::{extract_document_symbols, index_workspace_symbols};

/// Active `Ctrl+I` inline edit session anchored to an open editor tab.
#[derive(Debug, Clone)]
pub struct InlineEditSession {
    pub tab_id: u64,
    pub file_path: Option<PathBuf>,
    pub display_path: String,
    pub language: &'static str,
    pub start_offset: usize,
    pub end_offset: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub original_text: String,
    pub prefix: String,
    pub suffix: String,
    pub instruction: String,
    pub preview_text: String,
    pub streaming: bool,
    pub error: Option<String>,
    pub seq: u64,
}

impl TylosAppView {
    /// Opens the `Ctrl+I` Inline AI Edit bar for the currently focused editor tab.
    pub fn open_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dual_mode.agent_hub_active {
            self.set_notice("Switch to IDE Editor to use Inline Edit (Ctrl+I)", false, cx);
            return;
        }
        let Some(tab_ix) = self.focused_tab_index() else {
            self.set_notice("Open a file before using Inline Edit (Ctrl+I)", false, cx);
            return;
        };
        let Some(OpenTab::Editor {
            id,
            path,
            title,
            language,
            state,
            ..
        }) = self.tabs.get(tab_ix)
        else {
            self.set_notice("Inline Edit is only available in code editor tabs", false, cx);
            return;
        };

        let tab_id = *id;
        let file_path = path.clone();
        let display_path = path
            .as_ref()
            .map(|p| self.compute_relative_path(p))
            .unwrap_or_else(|| title.clone());
        let language = *language;

        let (start_offset, end_offset, start_line, end_line, original_text, prefix, suffix) = {
            let ed = state.read(cx);
            let rope = ed.text();
            let doc = rope.to_string();
            let sels = ed.selections();
            let sel = sels
                .into_iter()
                .map(|(r, _)| r)
                .find(|r| !r.is_empty())
                .unwrap_or_else(|| {
                    let row = ed.cursor_position().line as usize;
                    let s = rope.line_start_offset(row);
                    let e = rope.line_end_offset(row);
                    s..e
                });
            let s_pos = rope.offset_to_position(sel.start);
            let e_pos = rope.offset_to_position(sel.end);
            let original = rope.slice(sel.clone()).to_string();
            let (pre, _) = extract_fim_window(&doc, sel.start);
            let (_, suf) = extract_fim_window(&doc, sel.end);
            (
                sel.start,
                sel.end,
                s_pos.line as usize + 1,
                e_pos.line as usize + 1,
                original,
                pre,
                suf,
            )
        };

        self.inline_edit_seq = self.inline_edit_seq.wrapping_add(1);
        let seq = self.inline_edit_seq;
        self.inline_edit = Some(InlineEditSession {
            tab_id,
            file_path,
            display_path,
            language,
            start_offset,
            end_offset,
            start_line,
            end_line,
            original_text,
            prefix,
            suffix,
            instruction: String::new(),
            preview_text: String::new(),
            streaming: false,
            error: None,
            seq,
        });
        self.inline_edit_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    /// Streams the replacement code for the active `Ctrl+I` inline edit session.
    pub fn run_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let instruction = self.inline_edit_input.read(cx).value().trim().to_string();
        if instruction.is_empty() {
            return;
        }
        let Some(provider) = resolve_inline_ai_provider(&self.settings) else {
            if let Some(sess) = &mut self.inline_edit {
                sess.error = Some(
                    "No coding AI provider configured yet. Add an OpenAI, Anthropic, Gemini, or compatible provider in Settings → Providers."
                        .to_string(),
                );
            }
            cx.notify();
            return;
        };

        self.inline_edit_seq = self.inline_edit_seq.wrapping_add(1);
        let seq = self.inline_edit_seq;
        let Some(sess) = &mut self.inline_edit else {
            return;
        };
        sess.instruction = instruction.clone();
        sess.preview_text.clear();
        sess.streaming = true;
        sess.error = None;
        sess.seq = seq;

        let file_path = sess.display_path.clone();
        let lang = sess.language.to_string();
        let prefix = sess.prefix.clone();
        let selected = sess.original_text.clone();
        let suffix = sess.suffix.clone();

        let (tx, mut rx) = mpsc::unbounded::<Result<Option<String>, String>>();
        let rt = std::sync::Arc::clone(&self.tokio_rt);
        rt.spawn(async move {
            let tx_chunk = tx.clone();
            let res = stream_inline_edit(
                &provider,
                &file_path,
                &lang,
                &instruction,
                &prefix,
                &selected,
                &suffix,
                move |delta| {
                    let _ = tx_chunk.unbounded_send(Ok(Some(delta.to_string())));
                },
            )
            .await;
            match res {
                Ok(final_clean) => {
                    let _ = tx.unbounded_send(Ok(Some(format!("\u{0000}FINAL{final_clean}"))));
                    let _ = tx.unbounded_send(Ok(None));
                }
                Err(err) => {
                    let _ = tx.unbounded_send(Err(format!("{err:#}")));
                }
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            while let Some(msg) = rx.next().await {
                let keep = this
                    .update(cx, |view, cx| {
                        let Some(sess) = &mut view.inline_edit else {
                            return false;
                        };
                        if sess.seq != seq {
                            return false;
                        }
                        match msg {
                            Ok(Some(chunk)) => {
                                if let Some(clean) = chunk.strip_prefix("\u{0000}FINAL") {
                                    sess.preview_text = clean.to_string();
                                } else {
                                    sess.preview_text.push_str(&chunk);
                                }
                                cx.notify();
                                true
                            }
                            Ok(None) => {
                                sess.streaming = false;
                                cx.notify();
                                false
                            }
                            Err(err) => {
                                sess.streaming = false;
                                sess.error = Some(err);
                                cx.notify();
                                false
                            }
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Applies the previewed `Ctrl+I` inline edit directly into the target editor's undo history.
    pub fn accept_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.inline_edit.take() else {
            return;
        };
        if sess.preview_text.is_empty() {
            cx.notify();
            return;
        }
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id() == sess.tab_id) else {
            cx.notify();
            return;
        };
        if let OpenTab::Editor {
            state, is_dirty, ..
        } = tab
        {
            state.update(cx, |ed, cx| {
                let max_len = ed.text().len();
                let start = sess.start_offset.min(max_len);
                let end = sess.end_offset.min(max_len).max(start);
                ed.set_selected_range(start..end, cx);
                ed.replace(&sess.preview_text, window, cx);
                ed.focus(window, cx);
            });
            *is_dirty = true;
            self.schedule_lsp_did_change(sess.tab_id, window, cx);
            self.set_notice("Applied Inline AI Edit (Ctrl+Z to undo)", false, cx);
        }
        cx.notify();
    }

    /// Cancels and closes the `Ctrl+I` inline edit bar.
    pub fn reject_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(sess) = self.inline_edit.take()
            && let Some(OpenTab::Editor { state, .. }) =
                self.tabs.iter().find(|t| t.id() == sess.tab_id)
        {
            state.update(cx, |ed, cx| ed.focus(window, cx));
        }
        cx.notify();
    }

    /// Renders the floating `Ctrl+I` Inline AI Edit popover bar.
    pub fn render_inline_edit_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sess = self.inline_edit.clone()?;
        let has_preview = !sess.preview_text.is_empty();
        let streaming = sess.streaming;
        let orig_lines = sess.original_text.lines().count().max(1);
        let new_lines = sess.preview_text.lines().count();

        Some(
            div()
                .id("inline-edit-popover")
                .absolute()
                .top(px(44.))
                .left(px(48.))
                .right(px(48.))
                .max_w(px(720.))
                .mx_auto()
                .rounded(px(8.))
                .bg(bg_surface())
                .border_1()
                .border_color(accent())
                .shadow_lg()
                .overflow_hidden()
                .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                    let key = ev.keystroke.key.as_str();
                    if key == "escape" {
                        this.reject_inline_edit(window, cx);
                        cx.stop_propagation();
                    } else if key == "tab" && has_preview && !streaming {
                        this.accept_inline_edit(window, cx);
                        cx.stop_propagation();
                    } else if ev.keystroke.modifiers.control && key.eq_ignore_ascii_case("r") {
                        this.run_inline_edit(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    v_flex()
                        .p_2p5()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(LucideIcon::Sparkles)
                                                .size(icon_sm())
                                                .text_color(accent()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(accent())
                                                .child("INLINE AI EDIT (Ctrl+I)"),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .text_color(text_muted())
                                                .child(SharedString::from(format!(
                                                    "{}:L{}-L{}",
                                                    sess.display_path,
                                                    sess.start_line,
                                                    sess.end_line
                                                ))),
                                        ),
                                )
                                .child(
                                    Button::new("inline-edit-close")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::X).size(icon_sm()))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reject_inline_edit(window, cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&self.inline_edit_input).cleanable(true)),
                                )
                                .child(
                                    Button::new("inline-edit-run")
                                        .primary()
                                        .small()
                                        .loading(streaming)
                                        .label(if streaming { "Editing..." } else { "Generate" })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.run_inline_edit(window, cx);
                                        })),
                                ),
                        )
                        .when_some(sess.error, |el, err| {
                            let is_missing_provider = err.contains("No coding AI provider");
                            el.child(
                                h_flex()
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(px(4.))
                                    .bg(hsla(0.0, 0.7, 0.4, 0.16))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(text_body())
                                            .text_color(danger())
                                            .child(SharedString::from(err)),
                                    )
                                    .when(is_missing_provider, |r| {
                                        r.child(
                                            Button::new("inline-edit-cfg-prov")
                                                .primary()
                                                .small()
                                                .label("Configure Provider")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.inline_edit = None;
                                                    this.settings_tab =
                                                        crate::state::SettingsTab::Providers;
                                                    this.overlay = crate::state::OverlayMode::Settings;
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            )
                        })
                        .when(has_preview, |el| {
                            let diff_rows = build_inline_diff_preview(
                                &sess.original_text,
                                &sess.preview_text,
                            );
                            let ff = mono_font_family();
                            el.child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .id("inline-edit-preview")
                                            .max_h(px(220.))
                                            .overflow_y_scrollbar()
                                            .p_1p5()
                                            .rounded(px(5.))
                                            .bg(bg_canvas())
                                            .border_1()
                                            .border_color(border_subtle())
                                            .font_family(ff)
                                            .text_size(text_body())
                                            .child(v_flex().w_full().children(
                                                diff_rows.into_iter().enumerate().map(|(ix, (kind, line))| {
                                                    let (prefix, fg, row_bg) = match kind {
                                                        '-' => (
                                                            "- ",
                                                            danger(),
                                                            Some(hsla(0.0, 0.65, 0.42, 0.14)),
                                                        ),
                                                        '+' => (
                                                            "+ ",
                                                            success(),
                                                            Some(hsla(0.38, 0.65, 0.38, 0.14)),
                                                        ),
                                                        _ => ("  ", text_secondary(), None),
                                                    };
                                                    let mut r = div()
                                                        .id(("inline-diff-row", ix))
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .text_color(fg)
                                                        .whitespace_nowrap();
                                                    if let Some(bg) = row_bg {
                                                        r = r.bg(bg);
                                                    }
                                                    r.child(SharedString::from(format!("{prefix}{line}")))
                                                }),
                                            )),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_muted())
                                                    .child(SharedString::from(format!(
                                                        "-{orig_lines} / +{new_lines} lines · Tab Accept · Ctrl+R Retry · Esc Reject"
                                                    ))),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .child(
                                                        Button::new("inline-edit-retry")
                                                            .ghost()
                                                            .small()
                                                            .label("Retry")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.run_inline_edit(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("inline-edit-reject")
                                                            .secondary()
                                                            .small()
                                                            .label("Reject")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.reject_inline_edit(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("inline-edit-accept")
                                                            .primary()
                                                            .small()
                                                            .label("Accept (Tab)")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.accept_inline_edit(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    ),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    /// Opens the Right AI Drawer and prefills (or sends) a structured prompt to the active agent.
    pub fn send_prompt_to_ai_drawer(
        &mut self,
        prompt: String,
        auto_send: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dual_mode.agent_hub_active = false;
        self.dual_mode.ai_drawer_visible = true;
        self.agent_hub.update(cx, |hub, cx| {
            hub.prefill_or_send_prompt(prompt, auto_send, window, cx);
        });
        cx.notify();
    }

    /// Sends the current editor selection (or current line) to the Right AI Drawer.
    pub fn send_selection_to_ai(
        &mut self,
        instruction: Option<&str>,
        auto_send: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_ix) = self.focused_tab_index() else {
            self.set_notice("No active editor tab", false, cx);
            return;
        };
        let Some(OpenTab::Editor {
            path,
            title,
            language,
            state,
            ..
        }) = self.tabs.get(tab_ix)
        else {
            return;
        };
        let display_path = path
            .as_ref()
            .map(|p| self.compute_relative_path(p))
            .unwrap_or_else(|| title.clone());
        let lang = *language;

        let (start_line, end_line, snippet) = {
            let ed = state.read(cx);
            let rope = ed.text();
            let sel = ed
                .selections()
                .into_iter()
                .map(|(r, _)| r)
                .find(|r| !r.is_empty())
                .unwrap_or_else(|| {
                    let row = ed.cursor_position().line as usize;
                    rope.line_start_offset(row)..rope.line_end_offset(row)
                });
            let s_line = rope.offset_to_position(sel.start).line as usize + 1;
            let e_line = rope.offset_to_position(sel.end).line as usize + 1;
            (s_line, e_line, rope.slice(sel).to_string())
        };

        let header = match instruction {
            Some(inst) => format!("{inst}\n\nFile: `{display_path}:{start_line}-{end_line}`"),
            None => format!("Context from `{display_path}:{start_line}-{end_line}`:"),
        };
        let prompt = format!("{header}\n```{lang}\n{snippet}\n```\n");
        self.send_prompt_to_ai_drawer(prompt, auto_send, window, cx);
    }

    /// Hands a single LSP diagnostic error directly to the AI Drawer with file:line & surrounding code.
    pub fn fix_diagnostic_with_ai(
        &mut self,
        path: PathBuf,
        line_1: usize,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rel = self.compute_relative_path(&path);
        let snippet = std::fs::read_to_string(&path)
            .ok()
            .map(|text| {
                let lines: Vec<&str> = text.lines().collect();
                let start = line_1.saturating_sub(6);
                let end = (line_1 + 6).min(lines.len());
                lines[start..end]
                    .iter()
                    .enumerate()
                    .map(|(i, l)| format!("{:>4} | {l}", start + i + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        let prompt = format!(
            "Please fix this diagnostic error in `{rel}` around line {line_1}:\n\nError:\n> {message}\n\nCode context:\n```\n{snippet}\n```"
        );
        self.send_prompt_to_ai_drawer(prompt, true, window, cx);
    }

    /// Sends the tail of Task Output to the AI Drawer for automatic diagnosis & fix.
    pub fn fix_output_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_output_lines.is_empty() {
            self.set_notice("No task output available to send to Agent", false, cx);
            return;
        }
        let start = self.task_output_lines.len().saturating_sub(45);
        let tail = self.task_output_lines[start..].join("\n");
        let task_name = self
            .active_task_name
            .clone()
            .unwrap_or_else(|| "Task".to_string());
        let prompt = format!(
            "The build/test task `{task_name}` produced the following output. Please diagnose any failures and fix them:\n```\n{tail}\n```"
        );
        self.send_prompt_to_ai_drawer(prompt, true, window, cx);
    }

    /// Sends the selected terminal text (or recent visible output) to the AI Drawer to fix failed commands.
    pub fn fix_terminal_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, tab)) = self.active_terminal_session() else {
            self.set_notice("No active terminal session", false, cx);
            return;
        };
        let snap = tab.session.snapshot();
        let selected = self
            .term_selection
            .map(|sel| crate::terminal_panel::extract_selected_text(&snap, sel))
            .unwrap_or_default();
        let tail = if !selected.trim().is_empty() {
            selected.trim().to_string()
        } else {
            let text = tab.session.visible_plain_text();
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(45);
            lines[start..].join("\n").trim().to_string()
        };
        if tail.is_empty() {
            self.set_notice("Terminal output is empty", false, cx);
            return;
        }
        let prompt = format!(
            "Please analyze and fix the error shown in my terminal (`{}`):\n```\n{tail}\n```",
            tab.cwd.display()
        );
        self.send_prompt_to_ai_drawer(prompt, true, window, cx);
    }

    /// Sends recent Agent Job terminal output to the AI Drawer for diagnosis & fix.
    pub fn fix_job_with_ai(&mut self, job_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let reg = tylos_terminal::AgentJobRegistry::global();
        let Some((info, _)) = reg.get_job(job_id) else {
            self.set_notice(format!("Job '{job_id}' is no longer available"), true, cx);
            return;
        };
        let output = reg.read_output(job_id, 60).unwrap_or_default();
        let trimmed = output.trim();
        if trimmed.is_empty() {
            self.set_notice("Job output is empty", false, cx);
            return;
        }
        let prompt = format!(
            "The background/agent command `{}` (cwd: `{}`, status: {}) produced the following output. Please diagnose any issues and fix them:\n```\n{trimmed}\n```",
            info.command,
            info.cwd.display(),
            info.status.label()
        );
        self.send_prompt_to_ai_drawer(prompt, true, window, cx);
    }

    /// Sends recent Debug Console output to the AI Drawer for automatic diagnosis.
    pub fn fix_debug_console_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.debug_console_lines.is_empty() {
            self.set_notice("Debug Console output is empty", false, cx);
            return;
        }
        let start = self.debug_console_lines.len().saturating_sub(50);
        let tail = self.debug_console_lines[start..].join("\n");
        let prompt = format!(
            "The debugger console produced the following output. Please analyze the error or stack trace and suggest or apply a fix:\n```\n{tail}\n```"
        );
        self.send_prompt_to_ai_drawer(prompt, true, window, cx);
    }

    /// Sends a conflicted file to the AI Drawer to resolve Git merge conflicts intelligently.
    pub fn resolve_conflict_with_ai(
        &mut self,
        repo_root: PathBuf,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let full = repo_root.join(&rel_path);
        let content = std::fs::read_to_string(&full).unwrap_or_default();
        let truncated: String = content.chars().take(12_000).collect();
        let prompt = format!(
            "Please resolve all Git merge conflict markers (`<<<<<<<`, `=======`, `>>>>>>>`) in `{rel_path}` cleanly, preserving both intended changes where appropriate, and write the resolved file:\n```\n{truncated}\n```"
        );
        self.send_prompt_to_ai_drawer(prompt, true, window, cx);
    }

    /// Writes a fully resolved `DiffState` conflict file back to disk and stages it in Git.
    pub fn save_resolved_conflict_tab(
        &mut self,
        tab_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Diff {
            repo_root,
            rel_path,
            diff_state,
            ..
        }) = self.tabs.get(tab_index)
        else {
            return;
        };
        let resolved = diff_state.read(cx).resolved_text(rel_path);
        let Some(resolved_content) = resolved else {
            self.set_notice(
                "Resolve all conflict blocks (Current / Incoming / Both) before saving",
                true,
                cx,
            );
            return;
        };
        let full_path = repo_root.join(rel_path);
        if let Err(err) = std::fs::write(&full_path, resolved_content) {
            self.set_notice(format!("Failed to write resolved file: {err}"), true, cx);
            return;
        }
        let rr = repo_root.clone();
        let rp = rel_path.clone();
        let _ = tylos_git::stage_file(&rr, &rp);
        self.set_notice(format!("Saved & staged resolved conflict: {rp}"), false, cx);
        self.refresh_all_repos(window, cx);
    }

    /// Opens the Document Symbols (`Ctrl+Shift+O`) or Workspace Symbols (`Ctrl+T`) overlay.
    pub fn open_symbol_overlay(
        &mut self,
        workspace_wide: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay_selected_index = 0;
        self.symbol_query.clear();
        self.symbol_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });

        if !workspace_wide {
            self.overlay = OverlayMode::GoToSymbol;
            if let Some(tab_ix) = self.focused_tab_index()
                && let Some(OpenTab::Editor {
                    path, title, state, ..
                }) = self.tabs.get(tab_ix)
            {
                let content = state.read(cx).text().to_string();
                let file_path = path
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(title.as_str()));
                let display = path
                    .as_ref()
                    .map(|p| self.compute_relative_path(p))
                    .unwrap_or_else(|| title.clone());
                self.symbol_entries = extract_document_symbols(&file_path, &display, &content);
            } else {
                self.symbol_entries.clear();
            }
            cx.notify();
            return;
        }

        self.overlay = OverlayMode::WorkspaceSymbols;
        self.symbol_entries.clear();
        let files = self.indexed_files.clone();
        cx.spawn_in(window, async move |this, cx| {
            let syms = cx
                .background_executor()
                .spawn(async move { index_workspace_symbols(&files, 4000) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.overlay == OverlayMode::WorkspaceSymbols {
                    view.symbol_entries = syms;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Detects whether a working file contains unresolved Git merge conflict markers.
    pub fn file_has_conflict_markers(repo_root: &Path, rel_path: &str) -> Option<String> {
        let full = repo_root.join(rel_path);
        let text = std::fs::read_to_string(full).ok()?;
        if text.contains("<<<<<<<") && text.contains("=======") && text.contains(">>>>>>>") {
            Some(text)
        } else {
            None
        }
    }
}

/// Produces a crisp line-by-line diff list (`' '`, `'-'`, `'+'`) between `original` and `replacement`
/// using an LCS table for small inline edit blocks (falling back to removed-then-added for huge blocks).
fn build_inline_diff_preview(original: &str, replacement: &str) -> Vec<(char, String)> {
    let old_lines: Vec<&str> = original.lines().collect();
    let new_lines: Vec<&str> = replacement.lines().collect();
    if old_lines.is_empty() {
        return new_lines
            .into_iter()
            .map(|l| ('+', l.to_string()))
            .collect();
    }
    let m = old_lines.len();
    let n = new_lines.len();
    if m.saturating_mul(n) > 40_000 {
        let mut out = Vec::with_capacity(m + n);
        for l in old_lines {
            out.push(('-', l.to_string()));
        }
        for l in new_lines {
            out.push(('+', l.to_string()));
        }
        return out;
    }

    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            out.push((' ', old_lines[i].to_string()));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(('-', old_lines[i].to_string()));
            i += 1;
        } else {
            out.push(('+', new_lines[j].to_string()));
            j += 1;
        }
    }
    while i < m {
        out.push(('-', old_lines[i].to_string()));
        i += 1;
    }
    while j < n {
        out.push(('+', new_lines[j].to_string()));
        j += 1;
    }
    out
}
