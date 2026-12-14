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
                                format!("{count} result(s) (capped at 500)")
                            }),
                    ),
            )
            .child(
                div()
                    .id("search-results-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_1p5()
                    .children(self.search_results.iter().enumerate().map(|(ix, hit)| {
                        let path = hit.full_path.clone();
                        let line = hit.line_number;
                        let col = hit.column.max(1);
                        let rel = hit.relative_path.to_string_lossy().replace('\\', "/");
                        let header = format!("{}/{} :{}:{}", hit.root_name, rel, line, col);
                        let preview = hit.line_text.clone();

                        v_flex()
                            .id(("search-hit", ix))
                            .p_2()
                            .mb_1()
                            .rounded(px(5.))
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
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(accent())
                                    .truncate()
                                    .child(SharedString::from(header)),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(text_meta())
                                    .text_color(text_secondary())
                                    .truncate()
                                    .child(SharedString::from(preview)),
                            )
                    })),
            )
    }
}
