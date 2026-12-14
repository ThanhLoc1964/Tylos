//! Dockable 4-tab bottom panel: Terminal, Problems (LSP diagnostics & references),
//! Output (Tasks & Tests runner), and Debug Console (DAP output & REPL).

use crate::state::{BottomTab, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
    rems,
};
use lsp_types::DiagnosticSeverity;

impl TylosAppView {
    pub fn total_diagnostic_counts(&self) -> (usize, usize) {
        let mut errors = 0usize;
        let mut warnings = 0usize;
        for list in self.diagnostics_by_file.values() {
            for d in list {
                match d.severity {
                    Some(DiagnosticSeverity::ERROR) => errors += 1,
                    Some(DiagnosticSeverity::WARNING) => warnings += 1,
                    _ => {}
                }
            }
        }
        (errors, warnings)
    }

    pub fn open_bottom_tab(&mut self, tab: BottomTab, window: &mut Window, cx: &mut Context<Self>) {
        self.bottom_tab = tab;
        self.terminal_visible = true;
        if tab == BottomTab::Terminal {
            if self.terminals.is_empty() {
                self.spawn_terminal_tab(None, window, cx);
                return;
            } else {
                self.terminal_focus.focus(window, cx);
            }
        } else if tab == BottomTab::Jobs {
            self.jobs_focus.focus(window, cx);
        }
        cx.notify();
    }

    pub fn render_bottom_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (errors, warnings) = self.total_diagnostic_counts();
        let total_problems = errors + warnings;
        let active_tab = self.bottom_tab;
        let running_jobs = tylos_terminal::AgentJobRegistry::global().running_count();
        let total_jobs = tylos_terminal::AgentJobRegistry::global().list_jobs().len();

        let tab_btn = |id: &'static str,
                       label: String,
                       tab: BottomTab,
                       badge: Option<String>,
                       cx: &mut Context<Self>| {
            let is_active = active_tab == tab;
            h_flex()
                .id(id)
                .relative()
                .h_full()
                .px_2p5()
                .gap_1p5()
                .items_center()
                .cursor_pointer()
                .rounded(px(4.))
                .bg(if is_active { bg_elevated() } else { bg_rail() })
                .hover(|s| s.bg(bg_surface()))
                .when(is_active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left(px(4.))
                            .right(px(4.))
                            .h(px(2.))
                            .rounded_t(px(2.))
                            .bg(accent()),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_bottom_tab(tab, window, cx);
                }))
                .child(
                    div()
                        .text_size(text_body())
                        .font_weight(if is_active {
                            gpui_kit::FontWeight::MEDIUM
                        } else {
                            gpui_kit::FontWeight::NORMAL
                        })
                        .text_color(if is_active {
                            text_primary()
                        } else {
                            text_muted()
                        })
                        .child(SharedString::from(label)),
                )
                .when_some(badge, |el, b| {
                    el.child(
                        div()
                            .px_1p5()
                            .rounded(px(99.))
                            .bg(bg_surface())
                            .text_size(text_badge())
                            .text_color(if tab == BottomTab::Problems && errors > 0 {
                                danger()
                            } else if tab == BottomTab::Jobs && running_jobs > 0 {
                                success()
                            } else {
                                text_secondary()
                            })
                            .child(SharedString::from(b)),
                    )
                })
        };

        let switcher = h_flex()
            .h(rems(2.375))
            .w_full()
            .px_2p5()
            .bg(bg_rail())
            .border_b_1()
            .border_color(border_subtle())
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .h_full()
                    .py_0p5()
                    .gap_1()
                    .items_center()
                    .child(tab_btn(
                        "bot-tab-term",
                        "Terminal".to_string(),
                        BottomTab::Terminal,
                        (!self.terminals.is_empty()).then(|| self.terminals.len().to_string()),
                        cx,
                    ))
                    .child(tab_btn(
                        "bot-tab-jobs",
                        "Jobs".to_string(),
                        BottomTab::Jobs,
                        if running_jobs > 0 {
                            Some(format!("{running_jobs} live"))
                        } else if total_jobs > 0 {
                            Some(total_jobs.to_string())
                        } else {
                            None
                        },
                        cx,
                    ))
                    .child(tab_btn(
                        "bot-tab-problems",
                        "Problems".to_string(),
                        BottomTab::Problems,
                        (total_problems > 0 || !self.references_results.is_empty())
                            .then(|| (total_problems + self.references_results.len()).to_string()),
                        cx,
                    ))
                    .child(tab_btn(
                        "bot-tab-output",
                        if self.task_running {
                            "Output (Running)".to_string()
                        } else {
                            "Output".to_string()
                        },
                        BottomTab::Output,
                        None,
                        cx,
                    ))
                    .child(tab_btn(
                        "bot-tab-dbg",
                        "Debug Console".to_string(),
                        BottomTab::DebugConsole,
                        self.dap_running.then(|| "LIVE".to_string()),
                        cx,
                    )),
            )
            .child(
                Button::new("bottom-panel-hide")
                    .ghost()
                    .small()
                    .icon(Icon::new(LucideIcon::X).size(icon_sm()))
                    .tooltip("Hide Bottom Panel (Ctrl+`)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.terminal_visible = false;
                        this.root_focus.focus(window, cx);
                        cx.notify();
                    })),
            );

        let content = match active_tab {
            BottomTab::Terminal => self.render_terminal_panel(window, cx).into_any_element(),
            BottomTab::Jobs => self.render_jobs_panel(window, cx).into_any_element(),
            BottomTab::Problems => self.render_problems_panel(cx).into_any_element(),
            BottomTab::Output => self.render_output_panel(cx).into_any_element(),
            BottomTab::DebugConsole => self.render_debug_console_panel(cx).into_any_element(),
        };

        v_flex()
            .size_full()
            .bg(bg_canvas())
            .border_t_1()
            .border_color(border_subtle())
            .child(switcher)
            .child(div().flex_1().min_h_0().w_full().child(content))
    }

    fn render_problems_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let errors_only = self.problems_errors_only;
        let mut items: Vec<(std::path::PathBuf, lsp_types::Diagnostic)> = Vec::new();
        for (path, diags) in &self.diagnostics_by_file {
            for d in diags {
                if errors_only && d.severity != Some(DiagnosticSeverity::ERROR) {
                    continue;
                }
                items.push((path.clone(), d.clone()));
            }
        }
        items.sort_by(|a, b| {
            let sa = match a.1.severity {
                Some(DiagnosticSeverity::ERROR) => 0,
                Some(DiagnosticSeverity::WARNING) => 1,
                _ => 2,
            };
            let sb = match b.1.severity {
                Some(DiagnosticSeverity::ERROR) => 0,
                Some(DiagnosticSeverity::WARNING) => 1,
                _ => 2,
            };
            sa.cmp(&sb)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.range.start.line.cmp(&b.1.range.start.line))
        });

        v_flex()
            .size_full()
            .bg(bg_canvas())
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .id("prob-filter-err")
                                    .px_2p5()
                                    .py_1()
                                    .rounded(px(5.))
                                    .cursor_pointer()
                                    .text_size(text_meta())
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .bg(if errors_only {
                                        bg_elevated()
                                    } else {
                                        bg_surface()
                                    })
                                    .border_1()
                                    .border_color(if errors_only {
                                        border_strong()
                                    } else {
                                        border_subtle()
                                    })
                                    .text_color(if errors_only {
                                        accent()
                                    } else {
                                        text_secondary()
                                    })
                                    .hover(|s| s.border_color(border_strong()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.problems_errors_only = !this.problems_errors_only;
                                        cx.notify();
                                    }))
                                    .child("Errors Only"),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child(SharedString::from(format!(
                                        "{} diagnostic(s), {} reference(s)",
                                        items.len(),
                                        self.references_results.len()
                                    ))),
                            ),
                    )
                    .when(!self.references_results.is_empty(), |el| {
                        el.child(
                            Button::new("prob-clear-refs")
                                .ghost()
                                .small()
                                .label("Clear References")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.references_results.clear();
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("problems-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_2()
                    .children(if items.is_empty() && self.references_results.is_empty() {
                        vec![div()
                            .p_2()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("No workspace problems reported by active language servers.")
                            .into_any_element()]
                    } else {
                        let mut rows: Vec<_> = items
                            .into_iter()
                            .enumerate()
                            .map(|(ix, (path, d))| {
                                let line = d.range.start.line as usize + 1;
                                let col = d.range.start.character as usize + 1;
                                let rel = self.compute_relative_path(&path);
                                let sev_color = match d.severity {
                                    Some(DiagnosticSeverity::ERROR) => danger(),
                                    Some(DiagnosticSeverity::WARNING) => warning(),
                                    _ => info(),
                                };
                                let source = d.source.clone().unwrap_or_else(|| "lsp".to_string());
                                let msg = d.message.clone();
                                let fix_path = path.clone();
                                let fix_msg = msg.clone();

                                h_flex()
                                    .id(("prob-item", ix))
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .rounded(px(4.))
                                    .items_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_file_in_tab_at(
                                            path.clone(),
                                            Some((line, col)),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        Icon::new(LucideIcon::CircleAlert)
                                            .size(icon_sm())
                                            .text_color(sev_color),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(text_body())
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(msg)),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .flex_shrink_0()
                                            .child(SharedString::from(format!(
                                                "[{source}] {rel}:{line}:{col}"
                                            ))),
                                    )
                                    .child(
                                        Button::new(("prob-fix-ai", ix))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Sparkles).size(icon_xs()))
                                            .label("Fix with AI")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.fix_diagnostic_with_ai(
                                                    fix_path.clone(),
                                                    line,
                                                    fix_msg.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .into_any_element()
                            })
                            .collect();

                        for (rix, hit) in self.references_results.iter().enumerate() {
                            let path = hit.path.clone();
                            let line = hit.line as usize;
                            let col = hit.col as usize;
                            let rel = self.compute_relative_path(&path);
                            let preview = hit.preview.clone();
                            rows.push(
                                h_flex()
                                    .id(("ref-item", rix))
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .rounded(px(4.))
                                    .items_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_file_in_tab_at(
                                            path.clone(),
                                            Some((line, col)),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        Icon::new(LucideIcon::Search)
                                            .size(icon_sm())
                                            .text_color(accent()),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(accent())
                                            .flex_shrink_0()
                                            .child(SharedString::from(format!(
                                                "REF {rel}:{line}:{col}"
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .truncate()
                                            .child(SharedString::from(preview)),
                                    )
                                    .into_any_element(),
                            );
                        }
                        rows
                    }),
            )
    }

    fn render_output_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.task_running;
        let label = self
            .active_task_name
            .clone()
            .unwrap_or_else(|| "Task Output".to_string());

        v_flex()
            .size_full()
            .bg(bg_canvas())
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(text_secondary())
                            .child(SharedString::from(label)),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when(running, |el| {
                                el.child(
                                    Button::new("task-stop-btn")
                                        .danger()
                                        .small()
                                        .label("Stop")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_active_task(cx);
                                        })),
                                )
                            })
                            .when(!self.task_output_lines.is_empty(), |el| {
                                el.child(
                                    Button::new("task-fix-ai-btn")
                                        .secondary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::Sparkles).size(icon_xs()))
                                        .label("Fix with Agent")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.fix_output_with_ai(window, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("task-clear-btn")
                                    .ghost()
                                    .small()
                                    .label("Clear")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.task_output_lines.clear();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("task-output-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_3()
                    .font_family(mono_font_family())
                    .text_size(text_body())
                    .children(if self.task_output_lines.is_empty() {
                        vec![div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("Run a build or test task from the Run & Debug sidebar.")
                            .into_any_element()]
                    } else {
                        self.task_output_lines
                            .iter()
                            .enumerate()
                            .map(|(ix, line)| {
                                div()
                                    .id(("out-line", ix))
                                    .text_color(text_primary())
                                    .child(SharedString::from(line.clone()))
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
    }

    fn render_debug_console_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .bg(bg_canvas())
            .child(
                div()
                    .id("debug-console-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_3()
                    .font_family(mono_font_family())
                    .text_size(text_body())
                    .children(if self.debug_console_lines.is_empty() {
                        vec![div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("Start a debug session (F5) to view output and evaluate expressions.")
                            .into_any_element()]
                    } else {
                        self.debug_console_lines
                            .iter()
                            .enumerate()
                            .map(|(ix, line)| {
                                div()
                                    .id(("dbg-line", ix))
                                    .text_color(text_primary())
                                    .child(SharedString::from(line.clone()))
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
            .child(
                h_flex()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .border_t_1()
                    .border_color(border_subtle())
                    .items_center()
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(accent())
                            .child(">"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.debug_console_input).small()),
                    )
                    .child(
                        Button::new("dbg-eval-btn")
                            .secondary()
                            .small()
                            .label("Eval")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.evaluate_debug_console_expr(window, cx);
                            })),
                    )
                    .when(!self.debug_console_lines.is_empty(), |el| {
                        el.child(
                            Button::new("dbg-fix-ai-btn")
                                .secondary()
                                .small()
                                .icon(Icon::new(LucideIcon::Wrench).size(icon_xs()))
                                .label("Fix with AI")
                                .tooltip("Send recent Debug Console output to Agent Chat")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.fix_debug_console_with_ai(window, cx);
                                })),
                        )
                    }),
            )
    }
}
