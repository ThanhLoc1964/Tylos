//! Floating Quick Open (`Ctrl+P`), Command Palette (`Ctrl+Shift+P`), Go to Line (`Ctrl+G`),
//! Rename Symbol (`F2`), Confirmation dialogs, and full Settings modal.

use crate::primitives::{fuzzy_score_command, modal_viewport_size};
use crate::state::{OverlayMode, PALETTE_COMMANDS, PendingConfirm, SettingsTab, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, hsla,
    prelude::FluentBuilder as _, px, rems,
};
use tylos_ai::{CURATED_MODELS, CommitLanguage, CommitStyle};
use tylos_search::{fuzzy_filter_files, fuzzy_filter_symbols};
use tylos_workspace::{AiBackendSetting, ThemePreset, WorktreeRootMode, save_settings, tylos_config_dir};

impl TylosAppView {
    fn handle_list_overlay_keydown(
        &mut self,
        event: &KeyDownEvent,
        list_len: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        match key {
            "down" => {
                if list_len > 0 {
                    self.overlay_selected_index = (self.overlay_selected_index + 1) % list_len;
                    self.overlay_scroll.scroll_to_item(self.overlay_selected_index);
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "up" => {
                if list_len > 0 {
                    self.overlay_selected_index = if self.overlay_selected_index == 0 {
                        list_len - 1
                    } else {
                        self.overlay_selected_index - 1
                    };
                    self.overlay_scroll.scroll_to_item(self.overlay_selected_index);
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "enter" => {
                self.activate_selected_overlay_item(window, cx);
                cx.stop_propagation();
            }
            "escape" => {
                self.overlay = OverlayMode::None;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    pub fn activate_selected_overlay_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.overlay {
            OverlayMode::QuickOpen => {
                let ranked = fuzzy_filter_files(&self.indexed_files, &self.quick_open_query, 30);
                if let Some(item) = ranked
                    .get(self.overlay_selected_index.min(ranked.len().saturating_sub(1)))
                {
                    let path = item.entry.full_path.clone();
                    self.overlay = OverlayMode::None;
                    self.open_file_in_tab(path, None, window, cx);
                }
            }
            OverlayMode::CommandPalette => {
                let mut scored: Vec<(i32, &crate::state::PaletteCommand)> = PALETTE_COMMANDS
                    .iter()
                    .filter_map(|cmd| {
                        fuzzy_score_command(&self.palette_query, cmd.title, cmd.category)
                            .map(|score| (score, cmd))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0));
                if let Some((_, cmd)) = scored
                    .get(self.overlay_selected_index.min(scored.len().saturating_sub(1)))
                {
                    let cmd_id = cmd.id;
                    self.overlay = OverlayMode::None;
                    self.execute_palette_command(cmd_id, window, cx);
                }
            }
            OverlayMode::GoToSymbol | OverlayMode::WorkspaceSymbols => {
                let ranked = fuzzy_filter_symbols(&self.symbol_entries, &self.symbol_query, 40);
                if let Some(item) = ranked
                    .get(self.overlay_selected_index.min(ranked.len().saturating_sub(1)))
                {
                    let path = item.entry.file_path.clone();
                    let line = item.entry.line;
                    let col = item.entry.column;
                    self.overlay = OverlayMode::None;
                    if path.is_file() {
                        self.open_file_in_tab_at(path, Some((line, col)), window, cx);
                    } else if let Some(tab_ix) = self.focused_tab_index()
                        && let Some(crate::state::OpenTab::Editor { state, .. }) =
                            self.tabs.get(tab_ix)
                    {
                        state.update(cx, |ed, cx| {
                            ed.set_cursor_position(
                                gpui_kit::component::input::Position::new(
                                    line.saturating_sub(1) as u32,
                                    col.saturating_sub(1) as u32,
                                ),
                                window,
                                cx,
                            );
                            ed.focus(window, cx);
                        });
                    }
                }
            }
            OverlayMode::TerminalFolderPicker => {
                let roots = self
                    .workspace
                    .as_ref()
                    .map(|w| w.roots.clone())
                    .unwrap_or_default();
                if let Some(root) = roots
                    .get(self.overlay_selected_index.min(roots.len().saturating_sub(1)))
                {
                    let path = root.path.clone();
                    self.overlay = OverlayMode::None;
                    self.spawn_terminal_tab(Some(path), window, cx);
                }
            }
            _ => {}
        }
    }

    pub fn render_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.overlay == OverlayMode::None {
            return None;
        }

        let modal = match self.overlay {
            OverlayMode::QuickOpen => self.render_quick_open_modal(window, cx).into_any_element(),
            OverlayMode::CommandPalette => self.render_palette_modal(window, cx).into_any_element(),
            OverlayMode::GoToLine => self.render_goto_line_modal(cx).into_any_element(),
            OverlayMode::GoToSymbol => self.render_symbol_modal(false, window, cx).into_any_element(),
            OverlayMode::WorkspaceSymbols => self.render_symbol_modal(true, window, cx).into_any_element(),
            OverlayMode::RenameSymbol => self.render_rename_symbol_modal(cx).into_any_element(),
            OverlayMode::TerminalFolderPicker => {
                self.render_terminal_folder_picker_modal(cx).into_any_element()
            }
            OverlayMode::Settings => self.render_settings_modal(window, cx).into_any_element(),
            OverlayMode::AgentAccounts => {
                self.render_agent_accounts_modal(window, cx).into_any_element()
            }
            OverlayMode::ExternalHistory => {
                self.render_external_history_modal(window, cx).into_any_element()
            }
            OverlayMode::JumpPalette => {
                self.render_jump_palette_modal(window, cx).into_any_element()
            }
            OverlayMode::ResourceManager => {
                self.render_resource_manager_modal(window, cx).into_any_element()
            }
            OverlayMode::FloatingDashboard => {
                self.render_floating_dashboard_modal(window, cx).into_any_element()
            }
            OverlayMode::GitPipelines => {
                self.render_git_pipelines_modal(window, cx).into_any_element()
            }
            OverlayMode::None => unreachable!(),
        };

        Some(
            div()
                .id("tylos-overlay-backdrop")
                .absolute()
                .inset_0()
                .bg(hsla(0., 0., 0., 0.55))
                .flex()
                .justify_center()
                .pt(px(40.))
                .pb(px(24.))
                .px(px(20.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.overlay = OverlayMode::None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("tylos-overlay-card")
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(modal),
                )
                .into_any_element(),
        )
    }

    fn render_symbol_modal(
        &self,
        workspace_wide: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ranked = fuzzy_filter_symbols(&self.symbol_entries, &self.symbol_query, 40);
        let list_len = ranked.len();
        let selected_ix = self.overlay_selected_index.min(list_len.saturating_sub(1));
        let heading = if workspace_wide {
            "WORKSPACE SYMBOLS (Ctrl+T)"
        } else {
            "GO TO SYMBOL IN EDITOR (Ctrl+Shift+O)"
        };
        let (mw, mh) = modal_viewport_size(window, 44.0, 35.0);

        v_flex()
            .w(mw)
            .max_h(mh)
            .rounded(px(9.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                this.handle_list_overlay_keydown(ev, list_len, window, cx);
            }))
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(accent())
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_muted())
                                    .child(format!("{} symbol(s) · ↑↓ Enter", self.symbol_entries.len())),
                            ),
                    )
                    .child(Input::new(&self.symbol_input).cleanable(true)),
            )
            .child(
                div()
                    .id("symbol-picker-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.overlay_scroll)
                    .vertical_scrollbar(&self.overlay_scroll)
                    .p_1p5()
                    .children(if ranked.is_empty() {
                        vec![div()
                            .p_3()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("No matching symbols found.")
                            .into_any_element()]
                    } else {
                        ranked
                            .into_iter()
                            .enumerate()
                            .map(|(ix, item)| {
                                let is_sel = ix == selected_ix;
                                let path = item.entry.file_path.clone();
                                let line = item.entry.line;
                                let col = item.entry.column;
                                let badge = item.entry.kind.badge();
                                let name = item.entry.name.clone();
                                let loc = format!("{}:{}", item.entry.display_path, line);
                                h_flex()
                                    .id(("sym-item", ix))
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(5.))
                                    .gap_2()
                                    .items_center()
                                    .cursor_pointer()
                                    .bg(if is_sel { accent_bg() } else { bg_surface() })
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.overlay = OverlayMode::None;
                                        if path.is_file() {
                                            this.open_file_in_tab_at(
                                                path.clone(),
                                                Some((line, col)),
                                                window,
                                                cx,
                                            );
                                        }
                                    }))
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(bg_elevated())
                                            .text_size(text_badge())
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .text_color(accent())
                                            .child(badge),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_primary())
                                            .child(SharedString::from(name)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_right()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(loc)),
                                    )
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
    }

    fn render_quick_open_modal(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ranked = fuzzy_filter_files(&self.indexed_files, &self.quick_open_query, 30);
        let list_len = ranked.len();
        let selected_ix = self
            .overlay_selected_index
            .min(list_len.saturating_sub(1));
        let (mw, mh) = modal_viewport_size(window, 42.5, 34.0);

        v_flex()
            .w(mw)
            .max_h(mh)
            .rounded(px(9.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                this.handle_list_overlay_keydown(ev, list_len, window, cx);
            }))
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(accent())
                                    .child("QUICK OPEN (Ctrl+P)"),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_muted())
                                    .child(format!("{} indexed files · ↑↓ Enter", self.indexed_files.len())),
                            ),
                    )
                    .child(Input::new(&self.quick_open_input).cleanable(true)),
            )
            .child(
                div()
                    .id("quick-open-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.overlay_scroll)
                    .vertical_scrollbar(&self.overlay_scroll)
                    .p_1p5()
                    .children(if ranked.is_empty() {
                        vec![div()
                            .p_3()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("No matching files found in workspace.")
                            .into_any_element()]
                    } else {
                        ranked
                            .into_iter()
                            .enumerate()
                            .map(|(ix, item)| {
                                let is_sel = ix == selected_ix;
                                let path = item.entry.full_path.clone();
                                let display = item.entry.display_path.clone();
                                let fname = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or(&display);
                                let (ficon, fcolor) = file_icon_and_color(fname);
                                h_flex()
                                    .id(("qo-item", ix))
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(5.))
                                    .gap_2()
                                    .items_center()
                                    .cursor_pointer()
                                    .bg(if is_sel { accent_bg() } else { bg_surface() })
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.overlay = OverlayMode::None;
                                        this.open_file_in_tab(path.clone(), None, window, cx);
                                    }))
                                    .child(
                                        Icon::new(ficon)
                                            .size(icon_sm())
                                            .text_color(fcolor),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(text_body())
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(display)),
                                    )
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
    }

    fn render_palette_modal(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut scored: Vec<(i32, &crate::state::PaletteCommand)> = PALETTE_COMMANDS
            .iter()
            .filter_map(|cmd| {
                fuzzy_score_command(&self.palette_query, cmd.title, cmd.category)
                    .map(|score| (score, cmd))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        let filtered: Vec<_> = scored.into_iter().map(|(_, c)| c).collect();
        let list_len = filtered.len();
        let selected_ix = self
            .overlay_selected_index
            .min(list_len.saturating_sub(1));
        let (mw, mh) = modal_viewport_size(window, 42.5, 34.0);

        v_flex()
            .w(mw)
            .max_h(mh)
            .rounded(px(9.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                this.handle_list_overlay_keydown(ev, list_len, window, cx);
            }))
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(accent())
                                    .child("COMMAND PALETTE (Ctrl+Shift+P)"),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_muted())
                                    .child("↑↓ Enter · Fuzzy Search"),
                            ),
                    )
                    .child(Input::new(&self.palette_input).cleanable(true)),
            )
            .child(
                div()
                    .id("palette-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.overlay_scroll)
                    .vertical_scrollbar(&self.overlay_scroll)
                    .p_1p5()
                    .children(filtered.into_iter().enumerate().map(|(ix, cmd)| {
                        let is_sel = ix == selected_ix;
                        let cmd_id = cmd.id;
                        h_flex()
                            .id(("pal-cmd", ix))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(5.))
                            .items_center()
                            .justify_between()
                            .cursor_pointer()
                            .bg(if is_sel { accent_bg() } else { bg_surface() })
                            .hover(|s| s.bg(bg_elevated()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.overlay = OverlayMode::None;
                                this.execute_palette_command(cmd_id, window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_primary())
                                    .child(cmd.title),
                            )
                            .when(!cmd.shortcut.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_elevated())
                                        .border_1()
                                        .border_color(border_strong())
                                        .text_size(text_body())
                                        .text_color(text_secondary())
                                        .child(cmd.shortcut),
                                )
                            })
                    })),
            )
    }

    fn render_goto_line_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(420.))
            .p_4()
            .gap_3()
            .rounded(px(8.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .child(
                div()
                    .text_size(text_body())
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(accent())
                    .child("GO TO LINE (Ctrl+G)"),
            )
            .child(
                div()
                    .text_size(text_body())
                    .text_color(text_muted())
                    .child("Type a line number (e.g. 42 or 42:10) and press Enter."),
            )
            .child(Input::new(&self.goto_line_input).cleanable(true))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("goto-cancel")
                            .secondary()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay = OverlayMode::None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("goto-go")
                            .primary()
                            .small()
                            .label("Jump")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_goto_line(window, cx);
                            })),
                    ),
            )
    }

    fn render_rename_symbol_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(440.))
            .p_4()
            .gap_3()
            .rounded(px(8.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .child(
                div()
                    .text_size(text_body())
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(accent())
                    .child("RENAME SYMBOL (LSP · F2)"),
            )
            .child(Input::new(&self.rename_input).cleanable(true))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("rename-cancel")
                            .secondary()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay = OverlayMode::None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rename-apply")
                            .primary()
                            .small()
                            .label("Rename Across Workspace")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_rename_symbol(window, cx);
                            })),
                    ),
            )
    }

    fn render_terminal_folder_picker_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let list_len = roots.len();
        let selected_ix = self
            .overlay_selected_index
            .min(list_len.saturating_sub(1));

        v_flex()
            .w(px(520.))
            .max_h(px(460.))
            .rounded(px(8.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                this.handle_list_overlay_keydown(ev, list_len, window, cx);
            }))
            .child(
                h_flex()
                    .p_3()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(accent())
                            .child("OPEN TERMINAL IN FOLDER / REPO"),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child(format!("{} root(s)", roots.len())),
                    ),
            )
            .child(
                div()
                    .id("term-folder-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_1p5()
                    .children(if roots.is_empty() {
                        vec![div()
                            .p_3()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("No workspace folders open yet. Browse any folder below.")
                            .into_any_element()]
                    } else {
                        roots
                            .into_iter()
                            .enumerate()
                            .map(|(ix, root)| {
                                let is_sel = ix == selected_ix;
                                let p = root.path.clone();
                                let full_text = root.path.to_string_lossy().to_string();
                                h_flex()
                                    .id(("term-pick-root", ix))
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(5.))
                                    .gap_2()
                                    .items_center()
                                    .cursor_pointer()
                                    .bg(if is_sel { accent_bg() } else { bg_surface() })
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.overlay = OverlayMode::None;
                                        this.spawn_terminal_tab(Some(p.clone()), window, cx);
                                    }))
                                    .child(
                                        Icon::new(if root.is_git_repo {
                                            LucideIcon::FolderGit2
                                        } else {
                                            LucideIcon::Folder
                                        })
                                        .size(px(14.))
                                        .text_color(accent()),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(text_primary())
                                                    .truncate()
                                                    .child(SharedString::from(root.name)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child(SharedString::from(full_text)),
                                            ),
                                    )
                                    .into_any_element()
                            })
                            .collect()
                    }),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(border_subtle())
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("term-browse-any-folder")
                            .primary()
                            .small()
                            .icon(LucideIcon::FolderOpen)
                            .label("Browse Any Folder...")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.overlay = OverlayMode::None;
                                let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                                    files: false,
                                    directories: true,
                                    multiple: false,
                                    prompt: Some("Open Terminal Here".into()),
                                });
                                cx.spawn_in(window, async move |this, cx| {
                                    if let Ok(Ok(Some(paths))) = rx.await
                                        && let Some(folder) = paths.into_iter().next()
                                    {
                                        let _ = this.update_in(cx, |view, window, cx| {
                                            view.spawn_terminal_tab(Some(folder), window, cx);
                                        });
                                    }
                                })
                                .detach();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("term-picker-close")
                            .secondary()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay = OverlayMode::None;
                                cx.notify();
                            })),
                    ),
            )
    }

    pub fn render_pending_confirm(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let confirm = self.pending_confirm.as_ref()?.clone();

        let body = match confirm {
            PendingConfirm::CloseDirtyTab { tab_index, .. } => {
                let name = self
                    .tabs
                    .get(tab_index)
                    .map(|t| t.title().to_string())
                    .unwrap_or_else(|| "file".to_string());
                v_flex()
                    .w(px(430.))
                    .p_4()
                    .gap_3()
                    .rounded(px(8.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(warning())
                            .child("UNSAVED CHANGES"),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_primary())
                            .child(SharedString::from(format!(
                                "Save changes to '{name}' before closing?"
                            ))),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("conf-tab-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pending_confirm = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("conf-tab-discard")
                                    .danger()
                                    .small()
                                    .label("Don't Save")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.pending_confirm = None;
                                        this.force_close_tab(tab_index, cx);
                                    })),
                            )
                            .child(
                                Button::new("conf-tab-save")
                                    .primary()
                                    .small()
                                    .label("Save & Close")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pending_confirm = None;
                                        let untitled_id = this.tabs.get(tab_index).and_then(|t| {
                                            if t.path().is_none() {
                                                Some(t.id())
                                            } else {
                                                None
                                            }
                                        });
                                        if let Some(tab_id) = untitled_id {
                                            this.save_tab_as_by_id(tab_id, true, window, cx);
                                        } else if this.save_tab_at(tab_index, window, cx) {
                                            this.force_close_tab(tab_index, cx);
                                        }
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            PendingConfirm::CloseAppWithDirtyTabs => {
                let dirty_count = self.tabs.iter().filter(|t| t.is_dirty()).count();
                v_flex()
                    .w(px(440.))
                    .p_4()
                    .gap_3()
                    .rounded(px(8.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(warning())
                            .child("UNSAVED FILES BEFORE EXIT"),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_primary())
                            .child(SharedString::from(format!(
                                "You have {dirty_count} unsaved file(s). Save all before closing Tylos?"
                            ))),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("conf-exit-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pending_confirm = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("conf-exit-discard")
                                    .danger()
                                    .small()
                                    .label("Discard & Quit")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pending_confirm = None;
                                        this.cleanup_on_exit(cx);
                                        this.allow_window_close = true;
                                        window.remove_window();
                                    })),
                            )
                            .child(
                                Button::new("conf-exit-save")
                                    .primary()
                                    .small()
                                    .label("Save All & Quit")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pending_confirm = None;
                                        this.save_all_tabs(window, cx);
                                        if !this.tabs.iter().any(|t| t.is_dirty()) {
                                            this.cleanup_on_exit(cx);
                                            this.allow_window_close = true;
                                            window.remove_window();
                                        }
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            PendingConfirm::DiscardGitFile {
                repo_root,
                rel_path,
                is_untracked,
            } => v_flex()
                .w(px(440.))
                .p_4()
                .gap_3()
                .rounded(px(8.))
                .bg(bg_surface())
                .border_1()
                .border_color(border_strong())
                .shadow_lg()
                .child(
                    div()
                        .text_size(text_body())
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(danger())
                        .child("DISCARD GIT CHANGES"),
                )
                .child(
                    div()
                        .text_size(text_body())
                        .text_color(text_primary())
                        .child(SharedString::from(if is_untracked {
                            format!("Move untracked file '{rel_path}' to Recycle Bin / delete?")
                        } else {
                            format!("Revert all local changes in '{rel_path}'?")
                        })),
                )
                .child(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("conf-git-cancel")
                                .secondary()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_confirm = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("conf-git-ok")
                                .danger()
                                .small()
                                .label("Discard")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pending_confirm = None;
                                    this.discard_repo_file(
                                        repo_root.clone(),
                                        rel_path.clone(),
                                        is_untracked,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
                .into_any_element(),
            PendingConfirm::ReplaceAllInWorkspace => {
                let query = self.search_input.read(cx).value().to_string();
                let repl = self.replace_input.read(cx).value().to_string();
                v_flex()
                    .w(px(440.))
                    .p_4()
                    .gap_3()
                    .rounded(px(8.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(warning())
                            .child("REPLACE ALL IN WORKSPACE"),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_primary())
                            .child(SharedString::from(format!(
                                "Replace all occurrences of '{query}' with '{repl}' across matching files?"
                            ))),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("conf-rep-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pending_confirm = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("conf-rep-ok")
                                    .primary()
                                    .small()
                                    .label("Replace All")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pending_confirm = None;
                                        this.run_project_replace(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            PendingConfirm::OpenWorktreeInEditor { worktree_path } => {
                let dirty_count = self.tabs.iter().filter(|t| t.is_dirty()).count();
                let wt_discard = worktree_path.clone();
                let wt_save = worktree_path.clone();
                v_flex()
                    .w(px(460.))
                    .p_4()
                    .gap_3()
                    .rounded(px(8.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(warning())
                            .child("UNSAVED FILES BEFORE SWITCHING WORKTREE"),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_primary())
                            .child(SharedString::from(format!(
                                "You have {dirty_count} unsaved file(s). Save or discard before opening worktree '{}' in the Editor?",
                                worktree_path.display()
                            ))),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("conf-wt-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pending_confirm = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("conf-wt-discard")
                                    .danger()
                                    .small()
                                    .label("Discard & Switch")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pending_confirm = None;
                                        this.force_open_worktree_in_editor(
                                            wt_discard.clone(),
                                            true,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("conf-wt-save")
                                    .primary()
                                    .small()
                                    .label("Save All & Switch")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pending_confirm = None;
                                        this.save_all_tabs(window, cx);
                                        if !this.tabs.iter().any(|t| t.is_dirty()) {
                                            this.force_open_worktree_in_editor(
                                                wt_save.clone(),
                                                false,
                                                window,
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    )
                    .into_any_element()
            }
        };

        Some(
            div()
                .id("tylos-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(hsla(0., 0., 0., 0.55))
                .flex()
                .items_start()
                .justify_center()
                .pt(px(110.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pending_confirm = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("tylos-confirm-card")
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(body),
                )
                .into_any_element(),
        )
    }

    fn render_settings_modal(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let soft_wrap = self.settings.soft_wrap;
        let show_ignored = self.settings.show_ignored_files;
        let auto_save = self.settings.auto_save;
        let format_on_save = self.settings.format_on_save;
        let lsp_enabled = self.settings.lsp_enabled;
        let hard_tabs = self.settings.hard_tabs;
        let tab_size = self.settings.tab_size;
        let keep_alive = self.settings.keep_alive_secs;
        let font_size = self.settings.font_size;
        let font_family = self.settings.font_family.clone();
        let ui_scale_val = self.settings.clamped_ui_scale();
        let ui_scale_pct = (ui_scale_val * 100.0).round();
        let installed_mono_fonts = self.cached_mono_fonts.clone();
        let (modal_w, modal_h) = modal_viewport_size(window, 52.0, 46.0);

        let mut theme_choices: Vec<ThemePreset> = vec![
            ThemePreset::Obsidian,
            ThemePreset::Midnight,
            ThemePreset::Nord,
            ThemePreset::Light,
        ];
        for ext in &self.loaded_extensions {
            for t in &ext.manifest.themes {
                theme_choices.push(ThemePreset::Custom(t.name.clone()));
            }
        }

        let lsp_summary = if self.installed_lsp_servers.is_empty() {
            "No LSP binaries found on PATH".to_string()
        } else {
            self.installed_lsp_servers
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };

        let commit_hw_summary = format!(
            "{} · {}",
            self.hardware.compact_badge(),
            if self.ollama_online {
                format!("Ollama online ({} models)", self.ollama_models.len())
            } else {
                "Standalone sidecar ready".to_string()
            }
        );
        let active_commit_model = self.settings.ai_model.clone();
        let mut commit_model_choices: Vec<(String, String)> = CURATED_MODELS
            .iter()
            .map(|m| (m.id.to_string(), m.id.to_string()))
            .collect();
        for m in &self.ollama_models {
            if !commit_model_choices.iter().any(|(id, _)| id == m) {
                commit_model_choices.push((m.clone(), m.clone()));
            }
        }
        commit_model_choices.truncate(6);

        let section_header = |title: &'static str| {
            div()
                .pt_2()
                .pb_1()
                .text_size(text_meta())
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(text_muted())
                .child(title)
        };

        let active_settings_tab = self.settings_tab;
        let current_studio_root = self.studio_workspace_root();
        if self.studio_cached_root.as_ref() != Some(&current_studio_root) {
            self.refresh_studio_project_cache();
        }
        let studio_tabs: &[(SettingsTab, &'static str)] = &[
            (SettingsTab::General, "General"),
            (SettingsTab::Providers, "Providers"),
            (SettingsTab::Mcp, "MCP"),
            (SettingsTab::RulesMemory, "Rules & Memory"),
            (SettingsTab::Permissions, "Permissions & Hooks"),
            (SettingsTab::Automations, "Automations"),
        ];

        v_flex()
            .w(modal_w)
            .max_h(modal_h)
            .rounded(px(10.))
            .bg(bg_surface())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .p_5()
            .gap_3p5()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .pb_2p5()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2p5()
                            .child(gpui_kit::img(tylos_logo_image()).w(rems(1.5)).h(rems(1.5)))
                            .child(
                                div()
                                    .text_size(text_heading())
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(text_primary())
                                    .child("Settings & Agent Studio"),
                            ),
                    )
                    .child(
                        Button::new("settings-close")
                            .ghost()
                            .small()
                            .icon(LucideIcon::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay = OverlayMode::None;
                                cx.notify();
                            })),
                    ),
            )
            // Studio Tab Bar
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .pb_1()
                    .border_b_1()
                    .border_color(border_subtle())
                    .children(studio_tabs.iter().enumerate().map(|(tix, (tab, label))| {
                        let is_sel = active_settings_tab == *tab;
                        let target_tab = *tab;
                        Button::new(("settings-tab-btn", tix))
                            .small()
                            .with_variant(if is_sel {
                                gpui_kit::component::button::ButtonVariant::Primary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .label(*label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings_tab = target_tab;
                                match target_tab {
                                    SettingsTab::Automations => {
                                        this.refresh_studio_schedules(cx);
                                    }
                                    SettingsTab::Mcp
                                    | SettingsTab::RulesMemory
                                    | SettingsTab::Permissions => {
                                        this.refresh_studio_project_cache();
                                    }
                                    _ => {}
                                }
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .id("settings-body-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(match active_settings_tab {
                        SettingsTab::Providers => self.render_studio_providers_tab(cx).into_any_element(),
                        SettingsTab::Mcp => self.render_studio_mcp_tab(cx).into_any_element(),
                        SettingsTab::RulesMemory => self.render_studio_rules_memory_tab(cx).into_any_element(),
                        SettingsTab::Permissions => self.render_studio_permissions_tab(cx).into_any_element(),
                        SettingsTab::Automations => self.render_studio_automations_tab(cx).into_any_element(),
                        SettingsTab::General => v_flex()
                            .gap_2p5()
                            .child(section_header("EDITOR & WORKSPACE"))
                            // Appearance / Theme
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Theme"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .children(theme_choices.into_iter().enumerate().map(
                                                |(ix, preset)| {
                                                    let active = self.settings.theme == preset;
                                                    let label = preset.label().to_string();
                                                    Button::new(("set-theme", ix))
                                                        .small()
                                                        .with_variant(if active {
                                                            gpui_kit::component::button::ButtonVariant::Primary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        })
                                                        .label(SharedString::from(label))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.settings.theme =
                                                                    preset.clone();
                                                                let _ =
                                                                    save_settings(&this.settings);
                                                                this.apply_active_theme_and_notify(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                },
                                            )),
                                    ),
                            )
                            // Interface Scale (Global UI Zoom)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_primary())
                                                    .child(format!(
                                                        "Interface Scale (UI Zoom): {ui_scale_pct:.0}%"
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_badge())
                                                    .text_color(text_muted())
                                                    .child("Scales all menus, panels, chat, editor & terminal (Ctrl+= / - / 0)"),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .items_center()
                                            .child(
                                                Button::new("ui-scale-dec")
                                                    .secondary()
                                                    .small()
                                                    .label("-")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.adjust_ui_scale(Some(-0.05), cx);
                                                    })),
                                            )
                                            .children(
                                                [0.90_f32, 1.00, 1.10, 1.20, 1.35]
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(ix, preset)| {
                                                        let active = (ui_scale_val - preset).abs() < 0.025;
                                                        Button::new(("ui-scale-preset", ix))
                                                            .small()
                                                            .with_variant(if active {
                                                                gpui_kit::component::button::ButtonVariant::Primary
                                                            } else {
                                                                gpui_kit::component::button::ButtonVariant::Secondary
                                                            })
                                                            .label(SharedString::from(format!(
                                                                "{:.0}%",
                                                                preset * 100.0
                                                            )))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.set_ui_scale(preset, cx);
                                                                },
                                                            ))
                                                    }),
                                            )
                                            .child(
                                                Button::new("ui-scale-inc")
                                                    .secondary()
                                                    .small()
                                                    .label("+")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.adjust_ui_scale(Some(0.05), cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Font Family (installed coding fonts only)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child(format!("Code & Terminal Font: {font_family}")),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .children(installed_mono_fonts.into_iter().enumerate().map(
                                                |(ix, fam)| {
                                                    let active = font_family.eq_ignore_ascii_case(fam);
                                                    Button::new(("set-font-fam", ix))
                                                        .small()
                                                        .with_variant(if active {
                                                            gpui_kit::component::button::ButtonVariant::Primary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        })
                                                        .label(fam)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.settings.font_family =
                                                                    fam.to_string();
                                                                let _ = save_settings(&this.settings);
                                                                this.sync_shared_settings();
                                                                apply_typography(&this.settings, cx);
                                                                cx.notify();
                                                            },
                                                        ))
                                                },
                                            )),
                                    ),
                            )
                            // Font Size
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child(format!("Editor & Terminal Font Size: {font_size:.0} px")),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Button::new("font-dec")
                                                    .secondary()
                                                    .small()
                                                    .label("-")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.adjust_editor_zoom(Some(-1.0), cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("font-reset")
                                                    .secondary()
                                                    .small()
                                                    .label("15 px")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.adjust_editor_zoom(None, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("font-inc")
                                                    .secondary()
                                                    .small()
                                                    .label("+")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.adjust_editor_zoom(Some(1.0), cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Tab Size & Spaces/Tabs
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Indentation"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .children([2usize, 4, 8].into_iter().map(|sz| {
                                                Button::new(("tab-sz", sz))
                                                    .small()
                                                    .with_variant(if tab_size == sz {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    })
                                                    .label(SharedString::from(format!("{sz}")))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.settings.tab_size = sz;
                                                        let _ = save_settings(&this.settings);
                                                        this.apply_editor_settings_to_open_tabs(cx);
                                                    }))
                                            }))
                                            .child(
                                                Button::new("set-hard-tabs")
                                                    .small()
                                                    .secondary()
                                                    .label(if hard_tabs { "Tabs" } else { "Spaces" })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings.hard_tabs =
                                                            !this.settings.hard_tabs;
                                                        let _ = save_settings(&this.settings);
                                                        this.apply_editor_settings_to_open_tabs(cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Soft Wrap
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Editor Soft Wrap"),
                                    )
                                    .child(
                                        Button::new("set-wrap")
                                            .small()
                                            .with_variant(if soft_wrap {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if soft_wrap { "Enabled" } else { "Disabled" })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_soft_wrap(window, cx);
                                            })),
                                    ),
                            )
                            // Auto Save & Format on Save
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Save Automation"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Button::new("set-autosave")
                                                    .small()
                                                    .with_variant(if auto_save {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    })
                                                    .label(if auto_save {
                                                        "Auto Save: On"
                                                    } else {
                                                        "Auto Save: Off"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings.auto_save =
                                                            !this.settings.auto_save;
                                                        let _ = save_settings(&this.settings);
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("set-fmt-save")
                                                    .small()
                                                    .with_variant(if format_on_save {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    })
                                                    .label(if format_on_save {
                                                        "Format on Save: On"
                                                    } else {
                                                        "Format on Save: Off"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings.format_on_save =
                                                            !this.settings.format_on_save;
                                                        let _ = save_settings(&this.settings);
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            // Reasoning Effort (OpenAI o1/o3/o4/gpt-5 & Anthropic extended thinking)
                            .child({
                                let cur_effort = self.settings.reasoning_effort.to_ascii_lowercase();
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("AI Reasoning Effort (Native Agents)"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .children(
                                                [("low", "Low"), ("medium", "Medium"), ("high", "High")]
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(eix, (val, lbl))| {
                                                        let is_sel = cur_effort == val
                                                            || (cur_effort.is_empty() && val == "medium");
                                                        Button::new(("set-reasoning-effort", eix))
                                                            .small()
                                                            .with_variant(if is_sel {
                                                                gpui_kit::component::button::ButtonVariant::Primary
                                                            } else {
                                                                gpui_kit::component::button::ButtonVariant::Secondary
                                                            })
                                                            .label(lbl)
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                this.settings.reasoning_effort = val.to_string();
                                                                tylos_ai::set_default_reasoning_effort(val);
                                                                this.persist_settings_and_sync(cx);
                                                            }))
                                                    }),
                                            ),
                                    )
                            })
                            // Show Ignored
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Show Ignored Directories (node_modules / target)"),
                                    )
                                    .child(
                                        Button::new("set-ignored")
                                            .small()
                                            .with_variant(if show_ignored {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if show_ignored { "Shown" } else { "Hidden" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_show_ignored(cx);
                                            })),
                                    ),
                            )
                            // LSP
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child("LSP Code Intelligence"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child(SharedString::from(lsp_summary)),
                                            ),
                                    )
                                    .child(
                                        Button::new("set-lsp")
                                            .small()
                                            .with_variant(if lsp_enabled {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if lsp_enabled { "Enabled" } else { "Disabled" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.settings.lsp_enabled =
                                                    !this.settings.lsp_enabled;
                                                let _ = save_settings(&this.settings);
                                                this.sync_shared_settings();
                                                cx.notify();
                                            })),
                                    ),
                            )
                            // Windows Desktop App registration (Start Menu Search, Desktop Shortcut, Taskbar AppID, Win+R)
                            .when(self.desktop_app_status.supported, |col| {
                                let dst = &self.desktop_app_status;
                                let fully_registered = dst.start_menu_shortcut
                                    && dst.app_paths_registered
                                    && dst.installed_app_registered;
                                let subtitle = if fully_registered && dst.matches_current_exe {
                                    if dst.desktop_shortcut {
                                        "Start Menu, Desktop shortcut, Win+R & Installed Apps active".to_string()
                                    } else {
                                        "Start Menu, Win+R & Installed Apps active".to_string()
                                    }
                                } else if fully_registered {
                                    let reg = dst
                                        .registered_exe
                                        .as_ref()
                                        .map(|p| p.display().to_string())
                                        .unwrap_or_default();
                                    format!("Shortcuts point to different path ({reg})")
                                } else {
                                    "Create Start Menu & Desktop shortcuts with Tylos icon so Windows Search finds Tylos".to_string()
                                };
                                let needs_setup = !fully_registered
                                    || !dst.desktop_shortcut
                                    || !dst.matches_current_exe;
                                let has_any = dst.start_menu_shortcut
                                    || dst.desktop_shortcut
                                    || dst.app_paths_registered
                                    || dst.installed_app_registered;
                                col.child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            v_flex()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .text_color(text_secondary())
                                                        .child("Desktop App & Start Menu Shortcuts"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(if fully_registered && dst.matches_current_exe {
                                                            success()
                                                        } else {
                                                            text_muted()
                                                        })
                                                        .truncate()
                                                        .child(SharedString::from(subtitle)),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .when(needs_setup, |row| {
                                                    let lbl = if has_any {
                                                        "Update Shortcuts"
                                                    } else {
                                                        "Install App Shortcuts"
                                                    };
                                                    row.child(
                                                        Button::new("set-desktop-app-install")
                                                            .small()
                                                            .primary()
                                                            .label(lbl)
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    if let Some(exe) = tylos_workspace::resolve_tylos_gui_exe() {
                                                                        match tylos_workspace::install_windows_desktop_app(&exe, true) {
                                                                            Ok(next_st) => {
                                                                                this.desktop_app_status = next_st;
                                                                                this.shell_integration_status =
                                                                                    tylos_workspace::windows_context_menu_status();
                                                                                this.set_notice(
                                                                                    "Registered Tylos in Start Menu, Desktop, Win+R & Explorer.",
                                                                                    false,
                                                                                    cx,
                                                                                );
                                                                            }
                                                                            Err(err) => {
                                                                                this.set_notice(
                                                                                    format!("Failed to create app shortcuts: {err}"),
                                                                                    true,
                                                                                    cx,
                                                                                );
                                                                            }
                                                                        }
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when(has_any, |row| {
                                                    row.child(
                                                        Button::new("set-desktop-app-remove")
                                                            .small()
                                                            .secondary()
                                                            .label("Remove")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    match tylos_workspace::uninstall_windows_desktop_app() {
                                                                        Ok(()) => {
                                                                            this.desktop_app_status =
                                                                                tylos_workspace::windows_desktop_app_status();
                                                                            this.shell_integration_status =
                                                                                tylos_workspace::windows_context_menu_status();
                                                                            this.set_notice(
                                                                                "Removed Tylos shortcuts and Windows app registration.",
                                                                                false,
                                                                                cx,
                                                                            );
                                                                        }
                                                                        Err(err) => {
                                                                            this.set_notice(
                                                                                format!("Failed to remove shortcuts: {err}"),
                                                                                true,
                                                                                cx,
                                                                            );
                                                                        }
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                            })
                            // Windows Explorer right-click context menu ("Open with Tylos")
                            .when(self.shell_integration_status.supported, |col| {
                                let st = &self.shell_integration_status;
                                let subtitle = if st.installed && st.matches_current_exe {
                                    "Registered for folders, folder backgrounds & files".to_string()
                                } else if st.installed {
                                    let reg = st
                                        .registered_exe
                                        .as_ref()
                                        .map(|p| p.display().to_string())
                                        .unwrap_or_default();
                                    format!("Registered to different path ({reg})")
                                } else {
                                    "Add 'Open with Tylos' to right-click menu (no admin required)"
                                        .to_string()
                                };
                                let needs_install_or_update =
                                    !st.installed || !st.matches_current_exe;
                                let is_installed = st.installed;
                                col.child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            v_flex()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .text_color(text_secondary())
                                                        .child("Windows Explorer ('Open with Tylos')"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(if is_installed && !needs_install_or_update {
                                                            success()
                                                        } else {
                                                            text_muted()
                                                        })
                                                        .truncate()
                                                        .child(SharedString::from(subtitle)),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .when(needs_install_or_update, |row| {
                                                    let lbl = if is_installed {
                                                        "Update Path"
                                                    } else {
                                                        "Enable"
                                                    };
                                                    row.child(
                                                        Button::new("set-shell-install")
                                                            .small()
                                                            .primary()
                                                            .label(lbl)
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    if let Some(exe) = tylos_workspace::resolve_tylos_gui_exe() {
                                                                        match tylos_workspace::install_windows_context_menu(&exe) {
                                                                            Ok(()) => {
                                                                                this.shell_integration_status =
                                                                                    tylos_workspace::windows_context_menu_status();
                                                                                this.set_notice(
                                                                                    "Added 'Open with Tylos' to Windows Explorer right-click menu.",
                                                                                    false,
                                                                                    cx,
                                                                                );
                                                                            }
                                                                            Err(err) => {
                                                                                this.set_notice(
                                                                                    format!("Failed to register context menu: {err}"),
                                                                                    true,
                                                                                    cx,
                                                                                );
                                                                            }
                                                                        }
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when(is_installed, |row| {
                                                    row.child(
                                                        Button::new("set-shell-remove")
                                                            .small()
                                                            .secondary()
                                                            .label("Remove")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    match tylos_workspace::uninstall_windows_context_menu() {
                                                                        Ok(()) => {
                                                                            this.shell_integration_status =
                                                                                tylos_workspace::windows_context_menu_status();
                                                                            this.set_notice(
                                                                                "Removed 'Open with Tylos' from Windows Explorer.",
                                                                                false,
                                                                                cx,
                                                                            );
                                                                        }
                                                                        Err(err) => {
                                                                            this.set_notice(
                                                                                format!("Failed to remove context menu: {err}"),
                                                                                true,
                                                                                cx,
                                                                            );
                                                                        }
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                            })
                            // App Version & In-App Update Checker
                            .child({
                                let current_ver = env!("CARGO_PKG_VERSION");
                                let checking = self.update_checking;
                                let (sub_text, sub_color, dl_url_opt, dl_btn_label) = if checking {
                                    (
                                        "Checking release manifest...".to_string(),
                                        text_muted(),
                                        None,
                                        String::new(),
                                    )
                                } else {
                                    match &self.update_check_state {
                                        Some(Ok(info)) if info.update_available => (
                                            format!(
                                                "Update v{} available (installed v{})",
                                                info.latest_version, info.current_version
                                            ),
                                            success(),
                                            Some(info.download_url.clone()),
                                            format!("Download v{}", info.latest_version),
                                        ),
                                        Some(Ok(info)) => (
                                            format!("Up to date (v{})", info.current_version),
                                            success(),
                                            None,
                                            String::new(),
                                        ),
                                        Some(Err(msg)) => (msg.clone(), warning(), None, String::new()),
                                        None => (
                                            format!(
                                                "Installed v{current_ver} · checks GitHub Releases / latest.json"
                                            ),
                                            text_muted(),
                                            None,
                                            String::new(),
                                        ),
                                    }
                                };
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child(SharedString::from(format!(
                                                        "Tylos Updates (v{current_ver})"
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(sub_color)
                                                    .truncate()
                                                    .child(SharedString::from(sub_text)),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .when_some(dl_url_opt, |row, dl_url| {
                                                row.child(
                                                    Button::new("set-update-download")
                                                        .small()
                                                        .primary()
                                                        .label(SharedString::from(dl_btn_label))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let Err(err) = crate::terminal_panel::open_url_in_default_browser(&dl_url) {
                                                                    this.set_notice(
                                                                        format!("Open download URL failed: {err}"),
                                                                        true,
                                                                        cx,
                                                                    );
                                                                }
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                Button::new("set-update-check")
                                                    .small()
                                                    .secondary()
                                                    .label(if checking {
                                                        "Checking..."
                                                    } else {
                                                        "Check for Updates"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if this.update_checking {
                                                            return;
                                                        }
                                                        let Some(url) = tylos_workspace::resolve_update_manifest_url(
                                                            &this.settings.update_manifest_url,
                                                        ) else {
                                                            this.update_check_state = Some(Err(
                                                                "Set `update_manifest_url` in settings.toml or build via CI release.".to_string(),
                                                            ));
                                                            cx.notify();
                                                            return;
                                                        };
                                                        this.update_checking = true;
                                                        this.update_check_state = None;
                                                        cx.notify();
                                                        let rt = std::sync::Arc::clone(&this.tokio_rt);
                                                        let (tx, rx) = futures_channel::oneshot::channel();
                                                        rt.spawn(async move {
                                                            let res = tylos_workspace::check_for_updates(
                                                                env!("CARGO_PKG_VERSION"),
                                                                &url,
                                                            )
                                                            .await
                                                            .map_err(|e| format!("{e}"));
                                                            let _ = tx.send(res);
                                                        });
                                                        cx.spawn(async move |this, cx| {
                                                            if let Ok(result) = rx.await {
                                                                let _ = this.update(cx, |view, cx| {
                                                                    view.update_checking = false;
                                                                    view.update_check_state = Some(result);
                                                                    cx.notify();
                                                                });
                                                            }
                                                        })
                                                        .detach();
                                                    })),
                                            ),
                                    )
                            })
                            .child(div().h(px(1.)).bg(border_subtle()).my_1())
                            .child(section_header("CODING AGENTS & WORKTREES"))
                            // Agent Daemon Auto-Start
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Agent Daemon Auto-Start (tylosd)"),
                                    )
                                    .child(
                                        Button::new("set-daemon-auto")
                                            .small()
                                            .with_variant(if self.settings.daemon_auto_start {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if self.settings.daemon_auto_start {
                                                "Auto-Start: On"
                                            } else {
                                                "Auto-Start: Off"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.settings.daemon_auto_start =
                                                    !this.settings.daemon_auto_start;
                                                let _ = save_settings(&this.settings);
                                                let cloned = this.settings.clone();
                                                this.agent_hub.update(cx, |hub, cx| {
                                                    hub.update_settings(cloned, cx);
                                                });
                                                cx.notify();
                                            })),
                                    ),
                            )
                            // Agent Worktree Root Location
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Agent Worktree Root Location"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Button::new("wt-root-appdata")
                                                    .small()
                                                    .with_variant(
                                                        if self.settings.worktree_root_mode
                                                            == WorktreeRootMode::AppDataShort
                                                        {
                                                            gpui_kit::component::button::ButtonVariant::Primary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        },
                                                    )
                                                    .label("AppData Short")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings.worktree_root_mode =
                                                            WorktreeRootMode::AppDataShort;
                                                        let _ = save_settings(&this.settings);
                                                        let cloned = this.settings.clone();
                                                        this.agent_hub.update(cx, |hub, cx| {
                                                            hub.update_settings(cloned, cx);
                                                        });
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("wt-root-local")
                                                    .small()
                                                    .with_variant(
                                                        if self.settings.worktree_root_mode
                                                            == WorktreeRootMode::RepoLocalDotTylos
                                                        {
                                                            gpui_kit::component::button::ButtonVariant::Primary
                                                        } else {
                                                            gpui_kit::component::button::ButtonVariant::Secondary
                                                        },
                                                    )
                                                    .label(".tylos-worktrees")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings.worktree_root_mode =
                                                            WorktreeRootMode::RepoLocalDotTylos;
                                                        let _ = save_settings(&this.settings);
                                                        let cloned = this.settings.clone();
                                                        this.agent_hub.update(cx, |hub, cx| {
                                                            hub.update_settings(cloned, cx);
                                                        });
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            // Inline Code Completions (Tab) — Coding API provider only
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child("Inline Code Completions (Tab)"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .child("Uses the Coding API provider configured in Settings → Providers (separate from Local Commit AI)"),
                                            ),
                                    )
                                    .child({
                                        let fim_enabled = self.settings.inline_completion_enabled;
                                        Button::new("set-inline-fim")
                                            .small()
                                            .with_variant(if fim_enabled {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if fim_enabled { "Enabled" } else { "Disabled" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.settings.inline_completion_enabled =
                                                    !this.settings.inline_completion_enabled;
                                                let _ = save_settings(&this.settings);
                                                this.sync_shared_settings();
                                                cx.notify();
                                            }))
                                    }),
                            )
                            .child(div().h(px(1.)).bg(border_subtle()).my_1())
                            .child(section_header("COMMIT MESSAGE GENERATOR (LOCAL AI)"))
                            // Dedicated Commit-Only Local AI Card inside Settings
                            .child(
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .rounded(px(6.))
                                    .bg(bg_rail())
                                    .border_1()
                                    .border_color(border_subtle())
                                    // Status & Hardware Row
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .text_color(text_primary())
                                                            .child("Dedicated local model for Git commit messages only"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .text_color(text_muted())
                                                            .truncate()
                                                            .child(SharedString::from(commit_hw_summary)),
                                                    ),
                                            )
                                            .child(
                                                Button::new("commit-ai-refresh")
                                                    .ghost()
                                                    .small()
                                                    .icon(LucideIcon::RefreshCw)
                                                    .tooltip("Refresh local runtime status")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.refresh_ai_status(window, cx);
                                                    })),
                                            ),
                                    )
                                    // Commit Style & Language
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child("Commit Style & Language"),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .children(
                                                        [
                                                            CommitStyle::Conventional,
                                                            CommitStyle::ConciseOneLine,
                                                            CommitStyle::DetailedBullets,
                                                        ]
                                                        .into_iter()
                                                        .enumerate()
                                                        .map(|(ix, st)| {
                                                            Button::new(("set-cstyle", ix))
                                                                .small()
                                                                .with_variant(if self.commit_style == st {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                })
                                                                .label(st.label())
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    this.commit_style = st;
                                                                    this.settings.commit_style = st.into();
                                                                    this.persist_settings_and_sync(cx);
                                                                }))
                                                        }),
                                                    )
                                                    .child(
                                                        Button::new("set-clang-en")
                                                            .small()
                                                            .with_variant(
                                                                if self.commit_language == CommitLanguage::English {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                },
                                                            )
                                                            .label("EN")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.commit_language = CommitLanguage::English;
                                                                this.settings.commit_language =
                                                                    CommitLanguage::English.into();
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("set-clang-vi")
                                                            .small()
                                                            .with_variant(
                                                                if self.commit_language == CommitLanguage::Vietnamese {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                },
                                                            )
                                                            .label("VI")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.commit_language = CommitLanguage::Vietnamese;
                                                                this.settings.commit_language =
                                                                    CommitLanguage::Vietnamese.into();
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    ),
                                            ),
                                    )
                                    // Local Commit Model
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child("Commit Model"),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .flex_wrap()
                                                    .children(commit_model_choices.into_iter().enumerate().map(
                                                        |(ix, (model_id, label))| {
                                                            let is_sel = active_commit_model == model_id;
                                                            Button::new(("set-cmodel", ix))
                                                                .small()
                                                                .with_variant(if is_sel {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                })
                                                                .label(SharedString::from(label))
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    this.select_ai_model(model_id.clone(), cx);
                                                                }))
                                                        },
                                                    )),
                                            ),
                                    )
                                    // Local Engine + Free Memory
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child("Local Runtime"),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .child(
                                                        Button::new("eng-auto")
                                                            .small()
                                                            .with_variant(
                                                                if self.settings.backend_mode
                                                                    == AiBackendSetting::Auto
                                                                {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                },
                                                            )
                                                            .label("Auto")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.settings.backend_mode =
                                                                    AiBackendSetting::Auto;
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("eng-ollama")
                                                            .small()
                                                            .with_variant(
                                                                if self.settings.backend_mode
                                                                    == AiBackendSetting::Ollama
                                                                {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                },
                                                            )
                                                            .label("Ollama")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.settings.backend_mode =
                                                                    AiBackendSetting::Ollama;
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("eng-standalone")
                                                            .small()
                                                            .with_variant(
                                                                if self.settings.backend_mode
                                                                    == AiBackendSetting::ManagedSidecar
                                                                {
                                                                    gpui_kit::component::button::ButtonVariant::Primary
                                                                } else {
                                                                    gpui_kit::component::button::ButtonVariant::Secondary
                                                                },
                                                            )
                                                            .label("Standalone")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.settings.backend_mode =
                                                                    AiBackendSetting::ManagedSidecar;
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("eng-free-vram")
                                                            .secondary()
                                                            .small()
                                                            .label("Free Memory")
                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                this.free_ai_vram_now(window, cx);
                                                            })),
                                                    ),
                                            ),
                                    )
                                    // Idle Unload Timeout
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child(format!("Auto-Unload After Idle: {keep_alive}s")),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .child(
                                                        Button::new("ka-15")
                                                            .small()
                                                            .with_variant(if keep_alive == 15 {
                                                                gpui_kit::component::button::ButtonVariant::Primary
                                                            } else {
                                                                gpui_kit::component::button::ButtonVariant::Secondary
                                                            })
                                                            .label("15s")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.settings.keep_alive_secs = 15;
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("ka-30")
                                                            .small()
                                                            .with_variant(if keep_alive == 30 {
                                                                gpui_kit::component::button::ButtonVariant::Primary
                                                            } else {
                                                                gpui_kit::component::button::ButtonVariant::Secondary
                                                            })
                                                            .label("30s")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.settings.keep_alive_secs = 30;
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("ka-120")
                                                            .small()
                                                            .with_variant(if keep_alive == 120 {
                                                                gpui_kit::component::button::ButtonVariant::Primary
                                                            } else {
                                                                gpui_kit::component::button::ButtonVariant::Secondary
                                                            })
                                                            .label("2m")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.settings.keep_alive_secs = 120;
                                                                this.persist_settings_and_sync(cx);
                                                            })),
                                                    ),
                                            ),
                                    ),
                            )
                            .into_any_element(),
                    }),
            )
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .truncate()
                            .child(format!(
                                "Config: {}",
                                tylos_config_dir().display()
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("settings-open-accounts-quota")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::Gauge)
                                    .label("Agent Accounts & Quota")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_agent_accounts_modal(None, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("open-settings-toml")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::FileCode)
                                    .label("Edit settings.toml")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.overlay = OverlayMode::None;
                                        let path = tylos_config_dir().join("settings.toml");
                                        if !path.exists() {
                                            let _ = save_settings(&this.settings);
                                        }
                                        this.open_file_in_tab(path, None, window, cx);
                                    })),
                            ),
                    ),
            )
    }

    pub fn refresh_studio_schedules(&mut self, cx: &mut Context<Self>) {
        let rt = std::sync::Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let list = rt
                .spawn(async {
                    let client = tylos_ipc::IpcClient::new(tylos_ipc::IpcEndpoint::default());
                    if let Ok(tylos_ipc::DaemonResponse::ScheduleList { schedules }) = client
                        .request_timeout(
                            tylos_ipc::DaemonRequest::ListSchedules,
                            std::time::Duration::from_millis(800),
                        )
                        .await
                    {
                        return Some(schedules);
                    }
                    tokio::task::spawn_blocking(|| {
                        tylos_workspace::TylosDatabase::open_default()
                            .ok()
                            .and_then(|db| db.load_schedules().ok())
                    })
                    .await
                    .ok()
                    .flatten()
                })
                .await
                .ok()
                .flatten();
            if let Some(schedules) = list {
                let _ = this.update(cx, |view, cx| {
                    view.studio_schedules = schedules;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn upsert_studio_schedule(
        &mut self,
        mut rec: tylos_workspace::ScheduledTaskRecord,
        notice: &'static str,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if rec.next_run_unix == 0 {
            rec.next_run_unix = tylos_workspace::compute_next_schedule_run_unix(&rec, now);
        }
        let rt = std::sync::Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let updated_list = rt
                .spawn(async move {
                    let client = tylos_ipc::IpcClient::new(tylos_ipc::IpcEndpoint::default());
                    let mut ipc_rec = rec.clone();
                    ipc_rec.next_run_unix = 0; // let tylosd compute authoritative schedule time
                    if let Ok(tylos_ipc::DaemonResponse::ScheduleList { schedules }) = client
                        .request_timeout(
                            tylos_ipc::DaemonRequest::UpsertSchedule { schedule: ipc_rec },
                            std::time::Duration::from_millis(1200),
                        )
                        .await
                    {
                        return Ok(schedules);
                    }
                    tokio::task::spawn_blocking(move || {
                        let db = tylos_workspace::TylosDatabase::open_default()?;
                        db.upsert_schedule(&rec)?;
                        db.load_schedules()
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("schedule task panicked: {e}"))?
                })
                .await;
            let _ = this.update(cx, |view, cx| match updated_list {
                Ok(Ok(schedules)) => {
                    view.studio_schedules = schedules;
                    view.set_notice(notice, false, cx);
                    cx.notify();
                }
                Ok(Err(err)) => {
                    view.set_notice(format!("Schedule update failed: {err}"), true, cx);
                }
                Err(err) => {
                    view.set_notice(format!("Schedule task failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    fn delete_studio_schedule(&mut self, schedule_id: String, cx: &mut Context<Self>) {
        let rt = std::sync::Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let updated_list = rt
                .spawn(async move {
                    let client = tylos_ipc::IpcClient::new(tylos_ipc::IpcEndpoint::default());
                    if let Ok(tylos_ipc::DaemonResponse::ScheduleList { schedules }) = client
                        .request_timeout(
                            tylos_ipc::DaemonRequest::DeleteSchedule {
                                schedule_id: schedule_id.clone(),
                            },
                            std::time::Duration::from_millis(1200),
                        )
                        .await
                    {
                        return Ok(schedules);
                    }
                    tokio::task::spawn_blocking(move || {
                        let db = tylos_workspace::TylosDatabase::open_default()?;
                        db.delete_schedule(&schedule_id)?;
                        db.load_schedules()
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("schedule task panicked: {e}"))?
                })
                .await;
            let _ = this.update(cx, |view, cx| match updated_list {
                Ok(Ok(schedules)) => {
                    view.studio_schedules = schedules;
                    view.set_notice("Deleted scheduled automation", false, cx);
                    cx.notify();
                }
                Ok(Err(err)) => {
                    view.set_notice(format!("Delete failed: {err}"), true, cx);
                }
                Err(err) => {
                    view.set_notice(format!("Delete task failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    fn studio_workspace_root(&self) -> std::path::PathBuf {
        self.workspace
            .as_ref()
            .and_then(|w| w.roots.first())
            .map(|r| r.path.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")))
    }

    pub fn refresh_studio_project_cache(&mut self) {
        let proj_root = self.studio_workspace_root();
        self.studio_cached_project_mcp = tylos_workspace::ProjectConfig::load_for_project(&proj_root)
            .map(|c| c.mcp_servers)
            .unwrap_or_default();
        self.studio_cached_rules = tylos_workspace::load_effective_rules(&proj_root, None, true);
        self.studio_cached_skills = tylos_workspace::discover_skills(&proj_root);
        self.studio_cached_memories = tylos_workspace::read_memories(&proj_root);
        self.studio_cached_hooks = tylos_workspace::load_project_hooks(&proj_root);
        self.studio_cached_root = Some(proj_root);
    }

    fn render_studio_providers_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use tylos_workspace::AiProviderKindSetting;
        let providers = self.settings.agent_providers.clone();
        let selected_kind = self.studio_prov_kind;
        let kinds = [
            (AiProviderKindSetting::OpenAi, "OpenAI"),
            (AiProviderKindSetting::Anthropic, "Anthropic"),
            (AiProviderKindSetting::Gemini, "Gemini"),
            (AiProviderKindSetting::OpenAiCompatible, "OpenAI-Compat"),
            (AiProviderKindSetting::Ollama, "Ollama"),
        ];

        v_flex()
            .gap_3()
            .child(
                div()
                    .text_size(text_body())
                    .text_color(text_muted())
                    .child("Configure coding LLM providers used by Tylos Native AI, Ctrl+I Inline Edit, and Tab AI autocomplete. API keys are stored using OS-protected encryption."),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .when(providers.is_empty(), |el| {
                        el.child(
                            div()
                                .p_3()
                                .rounded(px(6.))
                                .bg(bg_rail())
                                .border_1()
                                .border_color(border_subtle())
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("No coding providers configured yet. Add one below (or add an API-key account in Agent Accounts & Quota)."),
                        )
                    })
                    .children(providers.into_iter().enumerate().map(|(ix, p)| {
                        let has_key = p.api_key.as_deref().is_some_and(|k| !k.trim().is_empty())
                            || p.api_key_env.as_deref().is_some_and(|k| !k.trim().is_empty());
                        h_flex()
                            .id(("studio-prov-row", ix))
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.))
                            .bg(bg_rail())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .child(SharedString::from(p.name)),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(bg_surface())
                                                    .font_family(mono_font_family())
                                                    .text_size(text_badge())
                                                    .text_color(accent())
                                                    .child(SharedString::from(p.model)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_badge())
                                                    .text_color(if has_key { success() } else { text_muted() })
                                                    .child(if has_key { "Key set" } else { "No key" }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(format!("{:?} · {}", p.kind, p.base_url))),
                                    ),
                            )
                            .child(
                                Button::new(("studio-prov-del", ix))
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(LucideIcon::Trash).size(px(12.)).text_color(danger()))
                                    .tooltip("Remove provider")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if ix < this.settings.agent_providers.len() {
                                            this.settings.agent_providers.remove(ix);
                                            this.persist_settings_and_sync(cx);
                                        }
                                    })),
                            )
                    })),
            )
            // Inline Add Provider Form
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(6.))
                    .bg(bg_rail())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child("Add Coding Provider"),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(kinds.iter().enumerate().map(|(kix, (kind, label))| {
                                let k = *kind;
                                Button::new(("studio-prov-kind", kix))
                                    .small()
                                    .with_variant(if selected_kind == k {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(*label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.studio_prov_kind = k;
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.studio_prov_name_input).small()))
                            .child(div().flex_1().child(Input::new(&self.studio_prov_model_input).small())),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.studio_prov_url_input).small()))
                            .child(div().flex_1().child(Input::new(&self.studio_prov_key_input).small())),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .child(
                                Button::new("studio-prov-add-btn")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("Save Provider")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let kind = this.studio_prov_kind;
                                        let raw_name = this.studio_prov_name_input.read(cx).value().trim().to_string();
                                        let raw_model = this.studio_prov_model_input.read(cx).value().trim().to_string();
                                        let raw_url = this.studio_prov_url_input.read(cx).value().trim().to_string();
                                        let raw_key = this.studio_prov_key_input.read(cx).value().trim().to_string();
                                        if raw_model.is_empty() {
                                            this.set_notice("Please enter a Model ID (e.g. gpt-4.1 or claude-sonnet-4-5)", true, cx);
                                            return;
                                        }
                                        let default_url = match kind {
                                            AiProviderKindSetting::OpenAi => "https://api.openai.com/v1",
                                            AiProviderKindSetting::Anthropic => "https://api.anthropic.com/v1",
                                            AiProviderKindSetting::Gemini => "https://generativelanguage.googleapis.com/v1beta",
                                            AiProviderKindSetting::Ollama => "http://127.0.0.1:11434",
                                            _ => "https://openrouter.ai/api/v1",
                                        };
                                        let name = if raw_name.is_empty() {
                                            format!("{kind:?} ({raw_model})")
                                        } else {
                                            raw_name
                                        };
                                        let id_slug: String = name
                                            .chars()
                                            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                                            .collect();
                                        let protected_key = if raw_key.is_empty() {
                                            None
                                        } else {
                                            Some(
                                                tylos_workspace::protect_secret_string(&raw_key)
                                                    .unwrap_or(raw_key),
                                            )
                                        };
                                        this.settings.agent_providers.push(
                                            tylos_workspace::AiProviderProfileConfig {
                                                id: format!("prov-{id_slug}-{}", this.settings.agent_providers.len() + 1),
                                                name,
                                                kind,
                                                base_url: if raw_url.is_empty() { default_url.to_string() } else { raw_url },
                                                api_key_env: None,
                                                api_key: protected_key,
                                                model: raw_model,
                                                temperature: Some(0.2),
                                                max_tokens: Some(4096),
                                                keep_alive_secs: 60,
                                            },
                                        );
                                        this.studio_prov_name_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_prov_model_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_prov_url_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_prov_key_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.persist_settings_and_sync(cx);
                                        this.set_notice("Saved coding provider (API key encrypted)", false, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_studio_mcp_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let global_servers = self.settings.mcp_servers.clone();
        let project_servers = self.studio_cached_project_mcp.clone();
        let test_status = self.studio_mcp_test_status.clone();

        v_flex()
            .gap_3()
            .child(
                div()
                    .text_size(text_body())
                    .text_color(text_muted())
                    .child("MCP servers are shared across Native AI and ACP agents. Add Stdio commands or HTTP/SSE endpoints below."),
            )
            .when_some(test_status, |el, (srv_name, msg, is_err)| {
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded(px(5.))
                        .bg(bg_rail())
                        .border_1()
                        .border_color(if is_err { danger() } else { success() })
                        .text_size(text_body())
                        .text_color(if is_err { danger() } else { success() })
                        .child(SharedString::from(format!("MCP `{srv_name}`: {msg}"))),
                )
            })
            .child(
                v_flex()
                    .gap_1p5()
                    .when(global_servers.is_empty() && project_servers.is_empty(), |el| {
                        el.child(
                            div()
                                .p_3()
                                .rounded(px(6.))
                                .bg(bg_rail())
                                .border_1()
                                .border_color(border_subtle())
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("No MCP servers configured yet."),
                        )
                    })
                    .children(global_servers.into_iter().enumerate().map(|(ix, srv)| {
                        let srv_for_test = srv.clone();
                        let summary = match srv.transport {
                            tylos_workspace::McpTransportKind::Http => {
                                format!("HTTP · {}", srv.url.clone().unwrap_or_default())
                            }
                            tylos_workspace::McpTransportKind::Stdio => format!(
                                "Stdio · {} {}",
                                srv.command.clone().unwrap_or_default(),
                                srv.args.join(" ")
                            ),
                        };
                        h_flex()
                            .id(("studio-mcp-row", ix))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(bg_rail())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child(SharedString::from(srv.name.clone())),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(summary)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(("studio-mcp-test", ix))
                                            .ghost()
                                            .small()
                                            .label("Test")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let cfg = srv_for_test.clone();
                                                let name = cfg.name.clone();
                                                this.studio_mcp_test_status = Some((
                                                    name.clone(),
                                                    "Connecting...".to_string(),
                                                    false,
                                                ));
                                                cx.notify();
                                                let rt = std::sync::Arc::clone(&this.tokio_rt);
                                                cx.spawn_in(window, async move |view, cx| {
                                                    let res: Result<usize, String> = rt
                                                        .spawn(async move {
                                                            let client = tokio::time::timeout(
                                                                std::time::Duration::from_secs(10),
                                                                tylos_agent::McpClient::connect_from_config(&cfg),
                                                            )
                                                            .await
                                                            .map_err(|_| "Timed out after 10s".to_string())?
                                                            .map_err(|e| format!("{e:#}"))?;
                                                            let tools = client.list_tools().await.map_err(|e| format!("{e:#}"))?;
                                                            let n = tools.len();
                                                            let _ = client.close().await;
                                                            Ok(n)
                                                        })
                                                        .await
                                                        .unwrap_or_else(|e| Err(e.to_string()));
                                                    let _ = view.update(cx, |v, cx| {
                                                        v.studio_mcp_test_status = Some(match res {
                                                            Ok(n) => (name, format!("Connected ({n} tools discovered)"), false),
                                                            Err(err) => (name, err, true),
                                                        });
                                                        cx.notify();
                                                    });
                                                })
                                                .detach();
                                            })),
                                    )
                                    .child(
                                        Button::new(("studio-mcp-tog", ix))
                                            .small()
                                            .with_variant(if srv.enabled {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if srv.enabled { "On" } else { "Off" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(s) = this.settings.mcp_servers.get_mut(ix) {
                                                    s.enabled = !s.enabled;
                                                    this.persist_settings_and_sync(cx);
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("studio-mcp-del", ix))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Trash).size(px(11.5)).text_color(danger()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if ix < this.settings.mcp_servers.len() {
                                                    this.settings.mcp_servers.remove(ix);
                                                    this.persist_settings_and_sync(cx);
                                                }
                                            })),
                                    ),
                            )
                    }))
                    .children(project_servers.into_iter().enumerate().map(|(pix, psrv)| {
                        h_flex()
                            .id(("studio-proj-mcp-row", pix))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(bg_rail())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_secondary())
                                    .child(SharedString::from(format!(
                                        "{} (.tylos/project.toml · {})",
                                        psrv.name,
                                        if psrv.enabled { "enabled" } else { "disabled" }
                                    ))),
                            )
                    })),
            )
            // Add MCP Server Form
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(6.))
                    .bg(bg_rail())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child("Add Global MCP Server"),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(170.)).child(Input::new(&self.studio_mcp_name_input).small()))
                            .child(div().flex_1().child(Input::new(&self.studio_mcp_cmd_input).small())),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.studio_mcp_args_input).small()))
                            .child(
                                Button::new("studio-mcp-add-btn")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("Add Server")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let name = this.studio_mcp_name_input.read(cx).value().trim().to_string();
                                        let cmd_or_url = this.studio_mcp_cmd_input.read(cx).value().trim().to_string();
                                        let raw_args = this.studio_mcp_args_input.read(cx).value().trim().to_string();
                                        if name.is_empty() || cmd_or_url.is_empty() {
                                            this.set_notice("MCP server name and command/URL are required", true, cx);
                                            return;
                                        }
                                        let is_http = cmd_or_url.starts_with("http://") || cmd_or_url.starts_with("https://");
                                        let cfg = tylos_workspace::McpServerConfig {
                                            name,
                                            transport: if is_http {
                                                tylos_workspace::McpTransportKind::Http
                                            } else {
                                                tylos_workspace::McpTransportKind::Stdio
                                            },
                                            command: (!is_http).then_some(cmd_or_url.clone()),
                                            args: if is_http || raw_args.is_empty() {
                                                Vec::new()
                                            } else {
                                                raw_args.split_whitespace().map(String::from).collect()
                                            },
                                            env: std::collections::HashMap::new(),
                                            url: is_http.then_some(cmd_or_url),
                                            headers: std::collections::HashMap::new(),
                                            enabled: true,
                                        };
                                        this.settings.mcp_servers.push(cfg);
                                        this.studio_mcp_name_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_mcp_cmd_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_mcp_args_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.persist_settings_and_sync(cx);
                                        this.set_notice("Added MCP server", false, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_studio_rules_memory_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loaded_rules = self.studio_cached_rules.clone();
        let skills = self.studio_cached_skills.clone();
        let memories = self.studio_cached_memories.clone();
        let is_global = self.studio_mem_scope_global;

        v_flex()
            .gap_3()
            // Rules section
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child(format!("Active Rules Files ({})", loaded_rules.files.len())),
                    )
                    .when(loaded_rules.files.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("No AGENTS.md, CLAUDE.md, .tylos/rules.md, or .cursor/rules files found."),
                        )
                    })
                    .children(loaded_rules.files.into_iter().enumerate().map(|(ix, rf)| {
                        let p = rf.path.clone();
                        h_flex()
                            .id(("studio-rule-row", ix))
                            .px_2p5()
                            .py_1()
                            .rounded(px(5.))
                            .bg(bg_rail())
                            .items_center()
                            .justify_between()
                            .cursor_pointer()
                            .hover(|s| s.bg(bg_elevated()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.overlay = OverlayMode::None;
                                this.open_file_in_tab(p.clone(), None, window, cx);
                            }))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(text_body())
                                    .text_color(text_primary())
                                    .child(SharedString::from(rf.source_name)),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child(format!("{} B · Edit", rf.content.len())),
                            )
                    })),
            )
            // Skills section
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child(format!("Discovered Skills ({}) — invoke via /skill-name", skills.len())),
                    )
                    .when(skills.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("Place SKILL.md files under .agents/skills/, .tylos/skills/, or ~/.tylos/skills/."),
                        )
                    })
                    .children(skills.into_iter().take(12).enumerate().map(|(ix, sk)| {
                        let p = sk.path.clone();
                        h_flex()
                            .id(("studio-skill-row", ix))
                            .px_2p5()
                            .py_1()
                            .rounded(px(5.))
                            .bg(bg_rail())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .cursor_pointer()
                            .hover(|s| s.bg(bg_elevated()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.overlay = OverlayMode::None;
                                this.open_file_in_tab(p.clone(), None, window, cx);
                            }))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(text_body())
                                    .text_color(accent())
                                    .flex_shrink_0()
                                    .child(SharedString::from(format!("/{}", sk.name))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .truncate()
                                    .child(SharedString::from(sk.description)),
                            )
                    })),
            )
            // Persistent Memory section
            .child(
                v_flex()
                    .p_2p5()
                    .gap_2()
                    .rounded(px(6.))
                    .bg(bg_rail())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("Persistent Memory (.tylos/MEMORY.md & ~/.tylos/MEMORY.md)"),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("studio-mem-scope-proj")
                                            .small()
                                            .with_variant(if !is_global {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label("Project")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.studio_mem_scope_global = false;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("studio-mem-scope-glob")
                                            .small()
                                            .with_variant(if is_global {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label("Global")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.studio_mem_scope_global = true;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .children(memories.into_iter().enumerate().map(|(mix, (scope, path, text))| {
                        let open_p = path.clone();
                        let preview: String = text.lines().take(6).collect::<Vec<_>>().join("\n");
                        v_flex()
                            .p_2()
                            .gap_1()
                            .rounded(px(5.))
                            .bg(bg_canvas())
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(accent())
                                            .child(SharedString::from(format!("{scope} · {}", path.display()))),
                                    )
                                    .child(
                                        Button::new(("studio-mem-edit", mix))
                                            .ghost()
                                            .small()
                                            .label("Open File")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.overlay = OverlayMode::None;
                                                this.open_file_in_tab(open_p.clone(), None, window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(text_meta())
                                    .text_color(text_secondary())
                                    .child(SharedString::from(preview)),
                            )
                    }))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.studio_mem_input).small()))
                            .child(
                                Button::new("studio-mem-add")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("Add Memory")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let entry = this.studio_mem_input.read(cx).value().trim().to_string();
                                        if entry.is_empty() {
                                            return;
                                        }
                                        let root = this.studio_workspace_root();
                                        let scope = if this.studio_mem_scope_global { "global" } else { "project" };
                                        match tylos_workspace::append_memory_entry(&root, scope, &entry) {
                                            Ok(_) => {
                                                this.studio_mem_input.update(cx, |i, cx| i.set_value("", window, cx));
                                                this.refresh_studio_project_cache();
                                                this.set_notice(format!("Saved {scope} memory"), false, cx);
                                            }
                                            Err(err) => {
                                                this.set_notice(format!("Save memory failed: {err}"), true, cx);
                                            }
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }

    fn render_studio_permissions_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use tylos_workspace::PermissionPolicyMode;
        let policy = self.settings.permission_policy.clone();
        let hooks = self.studio_cached_hooks.clone();
        let modes = [
            (PermissionPolicyMode::AlwaysProceed, "Auto-Proceed"),
            (PermissionPolicyMode::RequestReview, "Request Review"),
            (PermissionPolicyMode::Strict, "Strict"),
        ];

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("Tool Execution Policy"),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child("Dangerous commands & .env/.git/hooks writes are always blocked."),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .children(modes.iter().enumerate().map(|(mix, (m, lbl))| {
                                let target = *m;
                                Button::new(("studio-perm-mode", mix))
                                    .small()
                                    .with_variant(if policy.mode == target {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(*lbl)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings.permission_policy.mode = target;
                                        this.persist_settings_and_sync(cx);
                                    }))
                            })),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_secondary())
                            .child("Strip sensitive API/cloud secrets from agent subshell env"),
                    )
                    .child(
                        Button::new("studio-perm-sandbox")
                            .small()
                            .with_variant(if policy.enable_terminal_sandbox {
                                gpui_kit::component::button::ButtonVariant::Primary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            })
                            .label(if policy.enable_terminal_sandbox {
                                "Sandbox: On"
                            } else {
                                "Sandbox: Off"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.permission_policy.enable_terminal_sandbox =
                                    !this.settings.permission_policy.enable_terminal_sandbox;
                                this.persist_settings_and_sync(cx);
                            })),
                    ),
            )
            // Command Allowlist & Denylist
            .child(
                v_flex()
                    .p_2p5()
                    .gap_2()
                    .rounded(px(6.))
                    .bg(bg_rail())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child("Command Allowlist & Denylist Patterns"),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(div().flex_1().child(Input::new(&self.studio_perm_pattern_input).small()))
                            .child(
                                Button::new("studio-perm-add-allow")
                                    .secondary()
                                    .small()
                                    .label("+ Allow")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let pat = this.studio_perm_pattern_input.read(cx).value().trim().to_string();
                                        if !pat.is_empty() && !this.settings.permission_policy.command_allowlist.contains(&pat) {
                                            this.settings.permission_policy.command_allowlist.push(pat);
                                            this.studio_perm_pattern_input.update(cx, |i, cx| i.set_value("", window, cx));
                                            this.persist_settings_and_sync(cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("studio-perm-add-deny")
                                    .secondary()
                                    .small()
                                    .label("+ Deny")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let pat = this.studio_perm_pattern_input.read(cx).value().trim().to_string();
                                        if !pat.is_empty() && !this.settings.permission_policy.command_denylist.contains(&pat) {
                                            this.settings.permission_policy.command_denylist.push(pat);
                                            this.studio_perm_pattern_input.update(cx, |i, cx| i.set_value("", window, cx));
                                            this.persist_settings_and_sync(cx);
                                        }
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(policy.command_allowlist.into_iter().enumerate().map(|(ix, pat)| {
                                Button::new(("studio-allow-chip", ix))
                                    .secondary()
                                    .small()
                                    .label(format!("✓ {pat} ×"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if ix < this.settings.permission_policy.command_allowlist.len() {
                                            this.settings.permission_policy.command_allowlist.remove(ix);
                                            this.persist_settings_and_sync(cx);
                                        }
                                    }))
                            }))
                            .children(policy.command_denylist.into_iter().enumerate().map(|(ix, pat)| {
                                Button::new(("studio-deny-chip", ix))
                                    .secondary()
                                    .small()
                                    .label(format!("✕ {pat} ×"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if ix < this.settings.permission_policy.command_denylist.len() {
                                            this.settings.permission_policy.command_denylist.remove(ix);
                                            this.persist_settings_and_sync(cx);
                                        }
                                    }))
                            })),
                    ),
            )
            // Lifecycle Hooks viewer
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child(format!("Configured Lifecycle Hooks ({})", hooks.len())),
                    )
                    .when(hooks.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("Define PreToolUse, PostToolUse, PostTurn, PreMerge, WorktreeSetup, or WorktreeTeardown hooks in .tylos/hooks.json or .tylos/project.toml."),
                        )
                    })
                    .children(hooks.into_iter().enumerate().map(|(hix, h)| {
                        h_flex()
                            .id(("studio-hook-row", hix))
                            .px_2p5()
                            .py_1()
                            .rounded(px(5.))
                            .bg(bg_rail())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(text_meta())
                                    .text_color(accent())
                                    .child(SharedString::from(format!("{:?}", h.event))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(mono_font_family())
                                    .text_size(text_meta())
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(SharedString::from(h.command)),
                            )
                            .child(
                                div()
                                    .text_size(text_badge())
                                    .text_color(text_muted())
                                    .child(if h.blocking { "blocking" } else { "async" }),
                            )
                    })),
            )
    }

    fn render_studio_automations_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let schedules = self.studio_schedules.clone();
        v_flex()
            .gap_3()
            .child(
                div()
                    .text_size(text_body())
                    .text_color(text_muted())
                    .child("Recurring background automations executed by tylosd on a 5-field UTC cron schedule (e.g. `0 9 * * 1-5` or `*/30 * * * *`)."),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .when(schedules.is_empty(), |el| {
                        el.child(
                            div()
                                .p_3()
                                .rounded(px(6.))
                                .bg(bg_rail())
                                .border_1()
                                .border_color(border_subtle())
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("No scheduled automations yet. Create one below."),
                        )
                    })
                    .children(schedules.into_iter().enumerate().map(|(six, sched)| {
                        let sched_toggle = sched.clone();
                        let sched_del_id = sched.id.clone();
                        let run_prompt = sched.prompt.clone();
                        let expr = sched
                            .cron_expr
                            .clone()
                            .or_else(|| sched.interval_secs.map(|s| format!("every {s}s")))
                            .unwrap_or_else(|| "manual".to_string());
                        h_flex()
                            .id(("studio-sched-row", six))
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.))
                            .bg(bg_rail())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .child(SharedString::from(sched.name)),
                                            )
                                            .child(
                                                div()
                                                    .font_family(mono_font_family())
                                                    .text_size(text_badge())
                                                    .text_color(accent())
                                                    .child(SharedString::from(expr)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(sched.prompt)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(("studio-sched-run", six))
                                            .secondary()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Play).size(px(10.5)))
                                            .label("Run Now")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.overlay = OverlayMode::None;
                                                this.send_prompt_to_ai_drawer(
                                                    run_prompt.clone(),
                                                    true,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("studio-sched-tog", six))
                                            .small()
                                            .with_variant(if sched.enabled {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            })
                                            .label(if sched.enabled { "On" } else { "Off" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut updated = sched_toggle.clone();
                                                updated.enabled = !updated.enabled;
                                                updated.next_run_unix = 0;
                                                this.upsert_studio_schedule(
                                                    updated,
                                                    "Updated scheduled automation",
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("studio-sched-del", six))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Trash).size(icon_xs()).text_color(danger()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_studio_schedule(sched_del_id.clone(), cx);
                                            })),
                                    ),
                            )
                    })),
            )
            // Add Schedule Form
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(6.))
                    .bg(bg_rail())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child("New Scheduled Automation"),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.studio_sched_name_input).small()))
                            .child(div().w(px(210.)).child(Input::new(&self.studio_sched_cron_input).small())),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.studio_sched_prompt_input).small()))
                            .child(
                                Button::new("studio-sched-add-btn")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("Add")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let name = this.studio_sched_name_input.read(cx).value().trim().to_string();
                                        let cron = this.studio_sched_cron_input.read(cx).value().trim().to_string();
                                        let prompt = this.studio_sched_prompt_input.read(cx).value().trim().to_string();
                                        if name.is_empty() || prompt.is_empty() {
                                            this.set_notice("Automation name and prompt are required", true, cx);
                                            return;
                                        }
                                        let effective_cron = if cron.is_empty() {
                                            "0 9 * * 1-5".to_string()
                                        } else {
                                            cron
                                        };
                                        let now = std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_secs())
                                            .unwrap_or(0);
                                        let Some(next_run) =
                                            tylos_workspace::next_cron_match_unix(&effective_cron, now)
                                        else {
                                            this.set_notice(
                                                "Invalid 5-field cron expression (expected: min hour dom month dow, e.g. 0 9 * * 1-5)",
                                                true,
                                                cx,
                                            );
                                            return;
                                        };
                                        let rec = tylos_workspace::ScheduledTaskRecord {
                                            id: format!("sched-{now}"),
                                            name,
                                            project_root: this.studio_workspace_root(),
                                            prompt,
                                            agent_profile_id: Some(this.settings.default_agent_profile.clone()),
                                            cron_expr: Some(effective_cron),
                                            interval_secs: None,
                                            use_worktree: true,
                                            enabled: true,
                                            last_run_unix: None,
                                            next_run_unix: next_run,
                                            last_task_id: None,
                                        };
                                        this.studio_sched_name_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_sched_cron_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.studio_sched_prompt_input.update(cx, |i, cx| i.set_value("", window, cx));
                                        this.upsert_studio_schedule(
                                            rec,
                                            "Saved scheduled automation",
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
    }
}
