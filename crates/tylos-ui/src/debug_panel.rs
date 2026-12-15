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
                                    .when(!self.launch_configs.is_empty(), |el| {
                                        el.child(
                                            h_flex()
                                                .gap_1()
                                                .flex_wrap()
                                                .children(self.launch_configs.iter().enumerate().map(|(lix, cfg)| {
                                                    let is_sel = self.selected_launch_config == Some(lix);
                                                    let lbl = format!(
                                                        "{} ({})",
                                                        cfg.name,
                                                        if cfg.request == "attach" { "attach" } else { &cfg.adapter }
                                                    );
                                                    Button::new(("dbg-launch-cfg", lix))
                                                        .small()
                                                        .with_variant(if is_sel {
                                                            gpui_kit::component::button::ButtonVariant::Primary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        })
                                                        .label(SharedString::from(lbl))
                                                        .on_click(cx.listener(move |this, _, window, cx| {
                                                            let next = if this.selected_launch_config == Some(lix) {
                                                                None
                                                            } else {
                                                                Some(lix)
                                                            };
                                                            this.apply_launch_config_preset(next, window, cx);
                                                        }))
                                                })),
                                        )
                                    })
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
                                                let frame_id = frame.id;
                                                let is_selected = self.dap_selected_frame_id == Some(frame_id);
                                                let name = frame.name.clone();
                                                let line = frame.line as usize;
                                                let col = frame.column as usize;
                                                let path_opt = frame.source_path.clone();
                                                h_flex()
                                                    .id(("dbg-frame", ix))
                                                    .px_1p5()
                                                    .py_1()
                                                    .rounded(px(4.))
                                                    .bg(if is_selected { accent_bg() } else { bg_surface() })
                                                    .justify_between()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.debug_select_frame(frame_id, window, cx);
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
                                                            .text_color(if is_selected { accent() } else { text_primary() })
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
                            // Section 3: Expandable Variables Tree
                            .when(!self.dap_variables.is_empty(), |el| {
                                let mut flat_vars: Vec<(usize, tylos_debug::DapVariable)> = Vec::new();
                                fn flatten_vars(
                                    vars: &[tylos_debug::DapVariable],
                                    depth: usize,
                                    expanded: &std::collections::HashMap<i64, Vec<tylos_debug::DapVariable>>,
                                    out: &mut Vec<(usize, tylos_debug::DapVariable)>,
                                ) {
                                    for v in vars.iter().take(40) {
                                        out.push((depth, v.clone()));
                                        if depth < 3
                                            && v.variables_reference > 0
                                            && let Some(children) = expanded.get(&v.variables_reference)
                                        {
                                            flatten_vars(children, depth + 1, expanded, out);
                                        }
                                    }
                                }
                                flatten_vars(&self.dap_variables, 0, &self.dap_expanded_vars, &mut flat_vars);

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
                                        .children(flat_vars.into_iter().enumerate().map(
                                            |(ix, (depth, var))| {
                                                let vref = var.variables_reference;
                                                let expandable = vref > 0;
                                                let is_expanded = expandable
                                                    && self.dap_expanded_vars.contains_key(&vref);
                                                let is_loading = expandable
                                                    && self.dap_loading_vrefs.contains(&vref);
                                                let indent_px = (depth as f32) * 14.0;
                                                h_flex()
                                                    .id(("dbg-var", ix))
                                                    .pl(px(indent_px))
                                                    .py_0p5()
                                                    .gap_1()
                                                    .items_center()
                                                    .rounded(px(4.))
                                                    .text_size(text_body())
                                                    .when(expandable, |row| {
                                                        row.cursor_pointer()
                                                            .hover(|s| s.bg(bg_elevated()))
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.debug_toggle_variable_expand(
                                                                        vref, window, cx,
                                                                    );
                                                                },
                                                            ))
                                                    })
                                                    .child(if expandable {
                                                        Icon::new(if is_expanded {
                                                            LucideIcon::ChevronDown
                                                        } else {
                                                            LucideIcon::ChevronRight
                                                        })
                                                        .size(icon_xs())
                                                        .text_color(text_muted())
                                                        .into_any_element()
                                                    } else {
                                                        div().w(px(12.)).into_any_element()
                                                    })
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
                                                            .child(SharedString::from(if is_loading {
                                                                "loading...".to_string()
                                                            } else {
                                                                var.value.clone()
                                                            })),
                                                    )
                                            },
                                        )),
                                )
                            })
                            // Section 3.5: Watch Expressions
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
                                                        "WATCH ({})",
                                                        self.debug_watches.len()
                                                    ))),
                                            )
                                            .when(!self.debug_watches.is_empty() && dap_running, |row| {
                                                row.child(
                                                    Button::new("dbg-watch-refresh")
                                                        .ghost()
                                                        .small()
                                                        .icon(LucideIcon::RefreshCw)
                                                        .tooltip("Re-evaluate Watches")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.debug_refresh_watches(window, cx);
                                                        })),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(Input::new(&self.debug_watch_input).small()),
                                            )
                                            .child(
                                                Button::new("dbg-watch-add")
                                                    .secondary()
                                                    .small()
                                                    .icon(LucideIcon::Plus)
                                                    .tooltip("Add Watch Expression")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.debug_add_watch(window, cx);
                                                    })),
                                            ),
                                    )
                                    .children(self.debug_watches.iter().enumerate().map(
                                        |(wix, (expr, val))| {
                                            h_flex()
                                                .id(("dbg-watch-row", wix))
                                                .px_1p5()
                                                .py_0p5()
                                                .gap_1()
                                                .items_center()
                                                .text_size(text_body())
                                                .child(
                                                    div()
                                                        .text_color(accent())
                                                        .child(SharedString::from(expr.clone())),
                                                )
                                                .child(div().text_color(text_muted()).child("="))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_color(text_primary())
                                                        .truncate()
                                                        .child(SharedString::from(val.clone())),
                                                )
                                                .child(
                                                    Button::new(("dbg-watch-rm", wix))
                                                        .ghost()
                                                        .small()
                                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.debug_remove_watch(wix, cx);
                                                        })),
                                                )
                                        },
                                    )),
                            )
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
