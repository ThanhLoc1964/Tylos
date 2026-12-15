//! Project-wide regex/whole-word Search & Replace sidebar panel (`Ctrl+Shift+F`).

use crate::state::{PendingConfirm, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
    rems,
};

impl TylosAppView {
    pub fn render_search_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.search_results.len();
        let running = self.search_running;
        let case_sensitive = self.search_case_sensitive;
        let use_regex = self.search_use_regex;
        let whole_word = self.search_whole_word;
        let show_filters = self.search_show_filters;

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(Input::new(&self.search_input).cleanable(true))
                    .child(Input::new(&self.replace_input).cleanable(true))
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        div()
                                            .id("search-case")
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .bg(if case_sensitive {
                                                bg_elevated()
                                            } else {
                                                bg_surface()
                                            })
                                            .border_1()
                                            .border_color(if case_sensitive {
                                                border_strong()
                                            } else {
                                                border_subtle()
                                            })
                                            .text_color(if case_sensitive {
                                                accent()
                                            } else {
                                                text_muted()
                                            })
                                            .hover(|s| s.border_color(border_strong()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.search_case_sensitive =
                                                    !this.search_case_sensitive;
                                                this.run_project_search(window, cx);
                                            }))
                                            .child("Aa"),
                                    )
                                    .child(
                                        div()
                                            .id("search-word")
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .bg(if whole_word {
                                                bg_elevated()
                                            } else {
                                                bg_surface()
                                            })
                                            .border_1()
                                            .border_color(if whole_word {
                                                border_strong()
                                            } else {
                                                border_subtle()
                                            })
                                            .text_color(if whole_word {
                                                accent()
                                            } else {
                                                text_muted()
                                            })
                                            .hover(|s| s.border_color(border_strong()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.search_whole_word = !this.search_whole_word;
                                                this.run_project_search(window, cx);
                                            }))
                                            .child("Ab"),
                                    )
                                    .child(
                                        div()
                                            .id("search-regex")
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .bg(if use_regex {
                                                bg_elevated()
                                            } else {
                                                bg_surface()
                                            })
                                            .border_1()
                                            .border_color(if use_regex {
                                                border_strong()
                                            } else {
                                                border_subtle()
                                            })
                                            .text_color(if use_regex {
                                                accent()
                                            } else {
                                                text_muted()
                                            })
                                            .hover(|s| s.border_color(border_strong()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.search_use_regex = !this.search_use_regex;
                                                this.run_project_search(window, cx);
                                            }))
                                            .child(".*"),
                                    )
                                    .child(
                                        div()
                                            .id("search-filters-toggle")
                                            .w(rems(1.75))
                                            .h(rems(1.625))
                                            .rounded(px(5.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .bg(if show_filters {
                                                bg_elevated()
                                            } else {
                                                bg_surface()
                                            })
                                            .border_1()
                                            .border_color(if show_filters {
                                                border_strong()
                                            } else {
                                                border_subtle()
                                            })
                                            .hover(|s| s.border_color(border_strong()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.search_show_filters = !this.search_show_filters;
                                                cx.notify();
                                            }))
                                            .child(
                                                Icon::new(LucideIcon::Settings)
                                                    .size(icon_sm())
                                                    .text_color(if show_filters {
                                                        accent()
                                                    } else {
                                                        text_muted()
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("search-go")
                                            .primary()
                                            .small()
                                            .loading(running)
                                            .icon(LucideIcon::Search)
                                            .label("Find")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.run_project_search(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("search-replace-all")
                                            .secondary()
                                            .small()
                                            .disabled(running || self.workspace.is_none())
                                            .label("Replace")
                                            .tooltip("Replace All in Workspace")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let q = this.search_input.read(cx).value().to_string();
                                                if q.trim().is_empty() {
                                                    this.set_notice(
                                                        "Enter a search pattern first.",
                                                        true,
                                                        cx,
                                                    );
                                                    return;
                                                }
                                                this.pending_confirm =
                                                    Some(PendingConfirm::ReplaceAllInWorkspace);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .when(show_filters, |el| {
                        el.child(
                            v_flex()
                                .gap_1p5()
                                .child(Input::new(&self.search_include_input).small().cleanable(true))
                                .child(Input::new(&self.search_exclude_input).small().cleanable(true)),
                        )
                    })
                    .child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child(if running {
                                "Searching workspace in parallel...".to_string()
                            } else {
                                let file_count = self
                                    .search_results
                                    .iter()
                                    .map(|h| &h.full_path)
                                    .collect::<std::collections::HashSet<_>>()
                                    .len();
                                format!("{count} result(s) in {file_count} file(s)")
                            }),
                    ),
            )
            .child({
                // Group matches deterministically by file path preserving discovery order.
                let mut groups: Vec<(std::path::PathBuf, String, Vec<(usize, usize, usize, String)>)> =
                    Vec::new();
                let mut group_idx: std::collections::HashMap<std::path::PathBuf, usize> =
                    std::collections::HashMap::new();
                for hit in &self.search_results {
                    let entry_ix = if let Some(&ix) = group_idx.get(&hit.full_path) {
                        ix
                    } else {
                        let rel = hit.relative_path.to_string_lossy().replace('\\', "/");
                        let label = format!("{}/{}", hit.root_name, rel);
                        let ix = groups.len();
                        group_idx.insert(hit.full_path.clone(), ix);
                        groups.push((hit.full_path.clone(), label, Vec::new()));
                        ix
                    };
                    groups[entry_ix].2.push((
                        hit.line_number,
                        hit.column.max(1),
                        hit.match_len,
                        hit.line_text.clone(),
                    ));
                }

                div()
                    .id("search-results-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .pl_1p5()
                    .pr_3p5()
                    .py_1p5()
                    .children(groups.into_iter().enumerate().map(|(g_ix, (file_path, file_label, matches))| {
                        let collapsed = self.search_collapsed_files.contains(&file_path);
                        let match_cnt = matches.len();
                        let fname = file_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        let (f_icon, f_color) = file_icon_and_color(fname);
                        let path_toggle = file_path.clone();
                        let path_replace_file = file_path.clone();

                        v_flex()
                            .id(("search-file-group", g_ix))
                            .mb_1p5()
                            .child(
                                h_flex()
                                    .id(("search-file-hdr", g_ix))
                                    .px_1p5()
                                    .py_1()
                                    .gap_1p5()
                                    .rounded(px(5.))
                                    .items_center()
                                    .cursor_pointer()
                                    .bg(bg_surface())
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.search_collapsed_files.contains(&path_toggle) {
                                            this.search_collapsed_files.remove(&path_toggle);
                                        } else {
                                            this.search_collapsed_files.insert(path_toggle.clone());
                                        }
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(if collapsed {
                                            LucideIcon::ChevronRight
                                        } else {
                                            LucideIcon::ChevronDown
                                        })
                                        .size(icon_xs())
                                        .text_color(text_muted()),
                                    )
                                    .child(Icon::new(f_icon).size(icon_sm()).text_color(f_color))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(file_label)),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(99.))
                                            .bg(bg_elevated())
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .child(SharedString::from(match_cnt.to_string())),
                                    )
                                    .child(
                                        Button::new(("search-replace-file", g_ix))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Replace).size(icon_xs()))
                                            .tooltip("Replace all matches in this file")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.replace_in_search_file(
                                                    path_replace_file.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                            .when(!collapsed, |el| {
                                el.children(matches.into_iter().enumerate().map(
                                    |(m_ix, (line, col, match_len, preview))| {
                                        let p_open = file_path.clone();
                                        let p_rep = file_path.clone();
                                        let row_id = g_ix * 10_000 + m_ix;
                                        h_flex()
                                            .id(("search-hit", row_id))
                                            .pl_5()
                                            .pr_1p5()
                                            .py_1()
                                            .gap_1p5()
                                            .rounded(px(4.))
                                            .items_center()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(bg_elevated()))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_file_in_tab_at(
                                                    p_open.clone(),
                                                    Some((line, col)),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                div()
                                                    .w(px(44.))
                                                    .flex_shrink_0()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_meta())
                                                    .text_color(accent())
                                                    .child(SharedString::from(format!(
                                                        "{line}:{col}"
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_meta())
                                                    .text_color(text_secondary())
                                                    .truncate()
                                                    .child(SharedString::from(preview)),
                                            )
                                            .child(
                                                Button::new(("search-replace-one", row_id))
                                                    .ghost()
                                                    .small()
                                                    .icon(
                                                        Icon::new(LucideIcon::Check).size(icon_xs()),
                                                    )
                                                    .tooltip("Replace this match")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.replace_single_search_match(
                                                                p_rep.clone(),
                                                                line,
                                                                col,
                                                                match_len,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                    },
                                ))
                            })
                    }))
            })
    }
}
