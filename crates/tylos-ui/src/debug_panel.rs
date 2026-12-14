//! Run & Debug sidebar panel: Workspace Tasks/Tests runner + DAP Debugger controls,
//! breakpoints, call stack, and variables inspector.

use crate::state::{BottomTab, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use std::path::PathBuf;
use tylos_debug::builtin_dap_adapters;

impl TylosAppView {
    pub fn render_debug_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let adapters = builtin_dap_adapters();
        let selected_idx = self
            .selected_dap_adapter
            .min(adapters.len().saturating_sub(1));
        let active_adapter = adapters.get(selected_idx).cloned();
        let dap_running = self.dap_running;
        let is_paused = self.dap_paused_thread.is_some();

        let mut total_bps = 0usize;
        let mut flat_bps: Vec<(PathBuf, u32)> = Vec::new();
        for (path, lines) in &self.breakpoints {
            for &l in lines {
                total_bps += 1;
                flat_bps.push((path.clone(), l));
            }
        }
        flat_bps.sort();

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("debug-panel-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_2p5()
                    .child(
                        v_flex()
                            .gap_3()
                            // Section 1: Debugger Launch & Controls
                            .child(
                                v_flex()
                                    .gap_2()
                                    .pb_2p5()
                                    .border_b_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_muted())
                                                    .child("DEBUGGER (DAP)"),
                                            )
                                            .child(
                                                Button::new("dbg-cycle-adapter")
                                                    .secondary()
                                                    .small()
                                                    .label(SharedString::from(
                                                        active_adapter
                                                            .as_ref()
                                                            .map(|a| a.id.clone())
                                                            .unwrap_or_else(|| "none".to_string()),
                                                    ))
                                                    .tooltip("Switch Debug Adapter")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let count = builtin_dap_adapters().len().max(1);
                                                        this.selected_dap_adapter =
                                                            (this.selected_dap_adapter + 1) % count;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .child(Input::new(&self.debug_program_input))
                                    .child(Input::new(&self.debug_args_input))
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .child(
                                                Button::new("dbg-start-cont")
                                                    .primary()
                                                    .small()
                                                    .icon(LucideIcon::Play)
                                                    .label(if !dap_running {
                                                        "Start (F5)"
                                                    } else if is_paused {
                                                        "Continue"
                                                    } else {
                                                        "Running"
                                                    })
                                                    .disabled(dap_running && !is_paused)
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.debug_start_or_continue(window, cx);
                                                    })),
                                            )
                                            .when(dap_running && !is_paused, |el| {
                                                el.child(
                                                    Button::new("dbg-pause")
                                                        .secondary()
                                                        .small()
                                                        .label("Pause")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.debug_pause(window, cx);
                                                        })),
                                                )
                                            })
                                            .when(dap_running && is_paused, |el| {
                                                el.child(
                                                    Button::new("dbg-step-over")
                                                        .secondary()
                                                        .small()
                                                        .label("Over (F10)")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.debug_step("next", window, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("dbg-step-in")
                                                        .secondary()
                                                        .small()
                                                        .label("In (F11)")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.debug_step("in", window, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("dbg-step-out")
                                                        .secondary()
                                                        .small()
                                                        .label("Out")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.debug_step("out", window, cx);
                                                        })),
                                                )
                                            })
                                            .when(dap_running, |el| {
                                                el.child(
                                                    Button::new("dbg-stop")
                                                        .danger()
                                                        .small()
                                                        .label("Stop")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.debug_stop(window, cx);
                                                        })),
                                                )
                                            }),
                                    ),
                            )
                            // Section 2: Call Stack (when paused)
                            .when(!self.dap_frames.is_empty(), |el| {
                                el.child(
                                    v_flex()
                                        .gap_1()
                                        .pb_2p5()
                                        .border_b_1()
                                        .border_color(border_subtle())
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child("CALL STACK"),
                                        )
                                        .children(self.dap_frames.iter().enumerate().map(
                                            |(ix, frame)| {
                                                let name = frame.name.clone();
                                                let line = frame.line as usize;
                                                let col = frame.column as usize;
                                                let path_opt = frame.source_path.clone();
                                                h_flex()
                                                    .id(("dbg-frame", ix))
                                                    .px_1p5()
                                                    .py_1()
                                                    .rounded(px(4.))
                                                    .justify_between()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            if let Some(p) = &path_opt {
                                                                this.open_file_in_tab_at(
                                                                    p.clone(),
                                                                    Some((line, col)),
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .text_color(text_primary())
                                                            .truncate()
                                                            .child(SharedString::from(name)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .text_color(text_muted())
                                                            .child(format!("L{line}")),
                                                    )
                                            },
                                        )),
                                )
                            })
                            // Section 3: Variables
                            .when(!self.dap_variables.is_empty(), |el| {
                                el.child(
                                    v_flex()
                                        .gap_1()
                                        .pb_2p5()
                                        .border_b_1()
                                        .border_color(border_subtle())
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child("VARIABLES"),
                                        )
                                        .children(self.dap_variables.iter().take(30).enumerate().map(
                                            |(ix, var)| {
                                                h_flex()
                                                    .id(("dbg-var", ix))
                                                    .gap_1p5()
                                                    .text_size(text_body())
                                                    .child(
                                                        div()
                                                            .text_color(accent())
                                                            .child(SharedString::from(
                                                                var.name.clone(),
                                                            )),
                                                    )
                                                    .child(div().text_color(text_muted()).child("="))
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_color(text_primary())
                                                            .truncate()
                                                            .child(SharedString::from(
                                                                var.value.clone(),
                                                            )),
                                                    )
                                            },
                                        )),
                                )
                            })
                            // Section 4: Breakpoints
                            .child(
                                v_flex()
                                    .gap_1()
                                    .pb_2p5()
                                    .border_b_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_muted())
                                                    .child(SharedString::from(format!(
                                                        "BREAKPOINTS ({total_bps})"
                                                    ))),
                                            )
                                            .child(
                                                Button::new("dbg-toggle-bp")
                                                    .ghost()
                                                    .small()
                                                    .label("Toggle F9")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.toggle_breakpoint_at_cursor(window, cx);
                                                    })),
                                            ),
                                    )
                                    .children(if flat_bps.is_empty() {
                                        vec![div()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .child("Press F9 in an editor to toggle a breakpoint.")
                                            .into_any_element()]
                                    } else {
                                        flat_bps
                                            .into_iter()
                                            .enumerate()
                                            .map(|(ix, (path, line))| {
                                                let rel = self.compute_relative_path(&path);
                                                let p_click = path.clone();
                                                let p_del = path;
                                                h_flex()
                                                    .id(("bp-row", ix))
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .justify_between()
                                                    .items_center()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_file_in_tab_at(
                                                                p_click.clone(),
                                                                Some((line as usize, 1)),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_size(text_body())
                                                            .text_color(text_primary())
                                                            .truncate()
                                                            .child(SharedString::from(format!(
                                                                "{rel}:{line}"
                                                            ))),
                                                    )
                                                    .child(
                                                        Button::new(("bp-rm", ix))
                                                            .ghost()
                                                            .small()
                                                            .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.remove_breakpoint(
                                                                        &p_del, line, cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .into_any_element()
                                            })
                                            .collect()
                                    }),
                            )
                            // Section 5: Tasks & Tests Runner
                            .child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_muted())
                                                    .child(SharedString::from(format!(
                                                        "TASKS & TESTS ({})",
                                                        self.discovered_tasks.len()
                                                    ))),
                                            )
                                            .child(
                                                Button::new("tasks-refresh")
                                                    .ghost()
                                                    .small()
                                                    .icon(LucideIcon::RefreshCw)
                                                    .tooltip("Rescan Workspace Tasks")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_tasks_and_extensions(cx);
                                                    })),
                                            ),
                                    )
                                    .children(if self.discovered_tasks.is_empty() {
                                        vec![div()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .child("No Cargo, npm, Go, .NET, Python, or .tylos/tasks.json tasks found.")
                                            .into_any_element()]
                                    } else {
                                        self.discovered_tasks
                                            .iter()
                                            .enumerate()
                                            .map(|(ix, task)| {
                                                let t_out = task.clone();
                                                let t_term = task.clone();
                                                h_flex()
                                                    .id(("task-row", ix))
                                                    .px_2()
                                                    .py_1p5()
                                                    .rounded(px(5.))
                                                    .bg(bg_surface())
                                                    .border_1()
                                                    .border_color(border_subtle())
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_1p5()
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(
                                                                div()
                                                                    .text_size(text_body())
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::MEDIUM,
                                                                    )
                                                                    .text_color(text_primary())
                                                                    .truncate()
                                                                    .child(SharedString::from(
                                                                        task.name.clone(),
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(text_meta())
                                                                    .text_color(text_muted())
                                                                    .truncate()
                                                                    .child(SharedString::from(
                                                                        task.display_command(),
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_1()
                                                            .flex_shrink_0()
                                                            .child(
                                                                Button::new(("task-run", ix))
                                                                    .primary()
                                                                    .small()
                                                                    .icon(LucideIcon::Play)
                                                                    .tooltip("Run in Output Panel")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.open_bottom_tab(
                                                                                BottomTab::Output,
                                                                                window,
                                                                                cx,
                                                                            );
                                                                            this.run_task_in_output(
                                                                                t_out.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                            .child(
                                                                Button::new(("task-term", ix))
                                                                    .secondary()
                                                                    .small()
                                                                    .icon(LucideIcon::Terminal)
                                                                    .tooltip("Run in Integrated Terminal")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.run_task_in_terminal(
                                                                                t_term.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            ),
                                                    )
                                                    .into_any_element()
                                            })
                                            .collect()
                                    }),
                            ),
                    ),
            )
    }
}
