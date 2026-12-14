//! Integrated GPU-rendered terminal panel backed by ConPTY / `tylos-terminal`,
//! with dynamic glyph metrics, mouse drag text selection, and Ctrl+Click file:line jump.

use crate::state::{OverlayMode, TerminalTab, TylosAppView};
use crate::theme::*;
use futures_util::StreamExt as _;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClipboardItem, Context, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, ScrollDelta, ScrollEvent,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, canvas, div, font,
    prelude::FluentBuilder as _, px, rems, rgb,
};
use regex::Regex;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use tylos_terminal::{TerminalColor, TerminalSession, TerminalSnapshot, open_external_terminal};

fn ansi_to_hsla(color: TerminalColor, is_fg: bool) -> Hsla {
    match color {
        TerminalColor::Default => {
            if is_fg {
                text_primary()
            } else {
                bg_canvas()
            }
        }
        TerminalColor::Indexed(idx) => indexed_color_to_hsla(idx),
        TerminalColor::Rgb(r, g, b) => {
            let hex = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            rgb(hex).into()
        }
    }
}

fn indexed_color_to_hsla(idx: u8) -> Hsla {
    const ANSI_16: [u32; 16] = [
        0x161B22, // 0 Black
        0xF85149, // 1 Red
        0x3FB950, // 2 Green
        0xD29922, // 3 Yellow
        0x58A6FF, // 4 Blue
        0xBC8CFF, // 5 Magenta
        0x39C5CF, // 6 Cyan
        0xD0D7DE, // 7 White
        0x6E7681, // 8 Bright Black
        0xFF7B72, // 9 Bright Red
        0x56D364, // 10 Bright Green
        0xE3B341, // 11 Bright Yellow
        0x79C0FF, // 12 Bright Blue
        0xD2A8FF, // 13 Bright Magenta
        0x56D4DD, // 14 Bright Cyan
        0xF0F6FC, // 15 Bright White
    ];

    if (idx as usize) < ANSI_16.len() {
        return rgb(ANSI_16[idx as usize]).into();
    }

    if idx >= 232 {
        let gray = 8 + (idx - 232) * 10;
        let hex = ((gray as u32) << 16) | ((gray as u32) << 8) | (gray as u32);
        return rgb(hex).into();
    }

    let n = idx - 16;
    let r_idx = n / 36;
    let g_idx = (n % 36) / 6;
    let b_idx = n % 6;
    let to_chan = |v: u8| -> u32 {
        if v == 0 {
            0
        } else {
            55 + (v as u32) * 40
        }
    };
    let hex = (to_chan(r_idx) << 16) | (to_chan(g_idx) << 8) | to_chan(b_idx);
    rgb(hex).into()
}

fn normalized_selection(
    sel: ((usize, usize), (usize, usize)),
) -> ((usize, usize), (usize, usize)) {
    let (a, b) = sel;
    if a.0 < b.0 || (a.0 == b.0 && a.1 <= b.1) {
        (a, b)
    } else {
        (b, a)
    }
}

fn row_selection_cols(
    row_idx: usize,
    sel: Option<((usize, usize), (usize, usize))>,
) -> Option<(usize, usize)> {
    let (start, end) = normalized_selection(sel?);
    if start == end || row_idx < start.0 || row_idx > end.0 {
        return None;
    }
    let c_start = if row_idx == start.0 { start.1 } else { 0 };
    let c_end = if row_idx == end.0 {
        end.1
    } else {
        usize::MAX
    };
    if c_start >= c_end {
        None
    } else {
        Some((c_start, c_end))
    }
}

pub(crate) fn extract_selected_text(
    snap: &TerminalSnapshot,
    sel: ((usize, usize), (usize, usize)),
) -> String {
    let (start, end) = normalized_selection(sel);
    if start == end {
        return String::new();
    }
    let mut lines = Vec::new();
    for (r_ix, row) in snap.rows.iter().enumerate() {
        if r_ix < start.0 || r_ix > end.0 {
            continue;
        }
        let full_line: String = row.spans.iter().map(|s| s.text.as_str()).collect();
        let chars: Vec<char> = full_line.chars().collect();
        let from = if r_ix == start.0 {
            start.1.min(chars.len())
        } else {
            0
        };
        let to = if r_ix == end.0 {
            end.1.min(chars.len())
        } else {
            chars.len()
        };
        if from < to {
            let slice: String = chars[from..to].iter().collect();
            lines.push(slice.trim_end().to_string());
        } else {
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

fn detect_file_location_at_col(
    line_text: &str,
    target_col: usize,
    term_cwd: &Path,
    workspace_roots: &[PathBuf],
) -> Option<(PathBuf, usize, usize)> {
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    let re = PATH_RE.get_or_init(|| {
        Regex::new(r#"((?:[A-Za-z]:[\\/])?[\w.\-/\\]+\.[A-Za-z0-9]{1,10}):(\d+)(?::(\d+))?"#)
            .expect("valid path regex")
    });

    for caps in re.captures_iter(line_text) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let start_col = line_text[..full.start()].chars().count();
        let end_col = start_col + full.as_str().chars().count();
        if target_col < start_col || target_col > end_col {
            continue;
        }
        let raw_path = caps.get(1)?.as_str();
        let line_num = caps.get(2)?.as_str().parse::<usize>().ok()?;
        let col_num = caps
            .get(3)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(1);

        let p = PathBuf::from(raw_path);
        if p.is_absolute() && p.is_file() {
            return Some((p, line_num, col_num));
        }
        let cand_cwd = term_cwd.join(&p);
        if cand_cwd.is_file() {
            return Some((cand_cwd, line_num, col_num));
        }
        for root in workspace_roots {
            let cand_root = root.join(&p);
            if cand_root.is_file() {
                return Some((cand_root, line_num, col_num));
            }
        }
    }
    None
}

impl TylosAppView {
    pub fn preferred_terminal_cwd(&self) -> PathBuf {
        if let Some(repo) = self.repos.get(self.selected_repo)
            && repo.summary.root.is_dir()
        {
            return repo.summary.root.clone();
        }
        if let Some(ws) = &self.workspace
            && let Some(first) = ws.roots.first()
            && first.path.is_dir()
        {
            return first.path.clone();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_visible {
            self.terminal_visible = false;
            self.root_focus.focus(window, cx);
            cx.notify();
            return;
        }

        self.terminal_visible = true;
        if self.terminals.is_empty() && self.bottom_tab == crate::state::BottomTab::Terminal {
            self.spawn_terminal_tab(None, window, cx);
        } else {
            if self.bottom_tab == crate::state::BottomTab::Terminal {
                self.terminal_focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub fn spawn_terminal_tab(
        &mut self,
        cwd_override: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = cwd_override.unwrap_or_else(|| self.preferred_terminal_cwd());
        let folder_name = cwd
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("shell")
            .to_string();

        match TerminalSession::spawn(cwd.clone(), 16, 100) {
            Ok((session, mut rx)) => {
                let id = self.next_terminal_id;
                self.next_terminal_id += 1;
                let title = format!("{folder_name} · {}", session.shell_name());
                self.terminals.push(TerminalTab {
                    id,
                    title,
                    cwd,
                    session,
                });
                self.active_terminal = Some(self.terminals.len() - 1);
                self.bottom_tab = crate::state::BottomTab::Terminal;
                self.terminal_visible = true;
                self.term_selection = None;
                self.terminal_focus.focus(window, cx);

                cx.spawn_in(window, async move |this, cx| {
                    while rx.next().await.is_some() {
                        while rx.try_recv().is_ok() {}
                        if this
                            .update(cx, |_, cx| {
                                cx.notify();
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();

                cx.notify();
            }
            Err(err) => {
                self.set_notice(format!("Failed to start terminal: {err}"), true, cx);
            }
        }
    }

    pub fn close_terminal_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.terminals.len() {
            return;
        }
        self.terminals.remove(ix);
        self.term_selection = None;
        if self.terminals.is_empty() {
            self.active_terminal = None;
            self.terminal_visible = false;
            self.root_focus.focus(window, cx);
        } else {
            let next_ix = ix.min(self.terminals.len() - 1);
            self.active_terminal = Some(next_ix);
            self.terminal_focus.focus(window, cx);
        }
        cx.notify();
    }

    fn copy_terminal_selection_or_visible(&mut self, cx: &mut Context<Self>) {
        let Some((_, tab)) = self.active_terminal_session() else {
            return;
        };
        let snap = tab.session.snapshot();
        let selected = self
            .term_selection
            .map(|sel| extract_selected_text(&snap, sel))
            .unwrap_or_default();
        let has_sel = !selected.trim().is_empty();
        let text = if has_sel {
            selected
        } else {
            tab.session.visible_plain_text()
        };
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.set_notice(
                if has_sel {
                    "Copied selected terminal text"
                } else {
                    "Copied terminal output"
                },
                false,
                cx,
            );
        }
    }

    pub(crate) fn active_terminal_session(&self) -> Option<(usize, &TerminalTab)> {
        let ix = self
            .active_terminal?
            .min(self.terminals.len().saturating_sub(1));
        self.terminals.get(ix).map(|tab| (ix, tab))
    }

    fn handle_terminal_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let mods = &ks.modifiers;
        let key = ks.key.as_str();

        // Allow global IDE shell shortcuts to bubble up untouched.
        if key == "f1" {
            return;
        }
        if mods.control && !mods.alt {
            let is_global_shortcut = (!mods.shift
                && matches!(
                    key,
                    "`" | "j" | "p" | "b" | "," | "tab" | "pagedown" | "f4" | "=" | "+" | "-" | "0"
                ))
                || (mods.shift
                    && matches!(
                        key,
                        "`" | "p"
                            | "P"
                            | "e"
                            | "E"
                            | "f"
                            | "F"
                            | "h"
                            | "H"
                            | "g"
                            | "G"
                            | "d"
                            | "D"
                            | "x"
                            | "X"
                            | "m"
                            | "M"
                            | "u"
                            | "U"
                            | "y"
                            | "Y"
                            | "tab"
                            | "pageup"
                            | "="
                    ));
            if is_global_shortcut {
                return;
            }
        }

        if mods.control && mods.shift && matches!(key, "c" | "C") {
            self.copy_terminal_selection_or_visible(cx);
            cx.stop_propagation();
            return;
        }

        let Some((_, tab)) = self.active_terminal_session() else {
            return;
        };
        let session = tab.session.clone();

        // Ctrl+V / Ctrl+Shift+V pastes clipboard text into PTY.
        if mods.control && matches!(key, "v" | "V") {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
            {
                let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
                session.write_bytes(normalized.as_bytes());
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        // Ctrl+A..Ctrl+Z control bytes (excluding handled clipboard shortcuts).
        if mods.control && !mods.alt && key.len() == 1 {
            let b = key.as_bytes()[0].to_ascii_lowercase();
            if (b'a'..=b'z').contains(&b) {
                session.write_bytes(&[b - b'a' + 1]);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }

        let seq: Option<&'static [u8]> = match key {
            "enter" => Some(b"\r"),
            "backspace" => Some(b"\x7f"),
            "tab" => {
                if mods.shift {
                    Some(b"\x1b[Z")
                } else {
                    Some(b"\t")
                }
            }
            "escape" => Some(b"\x1b"),
            "up" => Some(b"\x1b[A"),
            "down" => Some(b"\x1b[B"),
            "right" => Some(b"\x1b[C"),
            "left" => Some(b"\x1b[D"),
            "home" => Some(b"\x1b[H"),
            "end" => Some(b"\x1b[F"),
            "pageup" => Some(b"\x1b[5~"),
            "pagedown" => Some(b"\x1b[6~"),
            "delete" => Some(b"\x1b[3~"),
            "insert" => Some(b"\x1b[2~"),
            _ => None,
        };

        if let Some(bytes) = seq {
            session.write_bytes(bytes);
            self.term_selection = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if let Some(ch) = &ks.key_char
            && !ch.is_empty()
        {
            session.write_bytes(ch.as_bytes());
            self.term_selection = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if key == "space" {
            session.write_bytes(b" ");
            self.term_selection = None;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn terminal_font_px(&self) -> f32 {
        ((self.settings.font_size - 1.0).clamp(13.0, 24.0) * ui_scale()).round()
    }

    fn measure_term_cell_size(&mut self, window: &Window) -> (f32, f32) {
        let term_px = self.terminal_font_px();
        let font_spec = font(mono_font_family());
        let font_id = window.text_system().resolve_font(&font_spec);
        let measured_w = f32::from(window.text_system().layout_width(font_id, px(term_px), 'M'));
        let cell_w = if measured_w > 4.0 && measured_w < 30.0 {
            measured_w
        } else {
            (term_px * 0.6).max(7.5)
        };
        let cell_h = (term_px * 1.42).round().max(18.0);
        self.term_cell_size = (cell_w, cell_h);
        (cell_w, cell_h)
    }

    pub fn render_terminal_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_ix = self
            .active_terminal
            .map(|ix| ix.min(self.terminals.len().saturating_sub(1)));
        let active_tab = active_ix.and_then(|ix| self.terminals.get(ix)).cloned();
        let focused = self.terminal_focus.is_focused(window);
        let term_font_px = self.terminal_font_px();
        let (cell_w, cell_h) = self.measure_term_cell_size(window);
        let font_family = mono_font_family();

        let header = h_flex()
            .h(rems(2.25))
            .w_full()
            .px_2p5()
            .bg(bg_surface())
            .border_b_1()
            .border_color(border_subtle())
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .items_center()
                    .overflow_hidden()
                    .children(self.terminals.iter().enumerate().map(|(ix, tab)| {
                        let is_active = active_ix == Some(ix);
                        let is_exited = tab.session.is_exited();
                        let label = if is_exited {
                            format!("{} [exited]", tab.title)
                        } else {
                            tab.title.clone()
                        };

                        h_flex()
                            .id(("term-tab", ix))
                            .px_2()
                            .py_0p5()
                            .gap_1p5()
                            .rounded(px(5.))
                            .items_center()
                            .cursor_pointer()
                            .bg(if is_active {
                                bg_elevated()
                            } else {
                                bg_surface()
                            })
                            .hover(|s| s.bg(bg_elevated()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.active_terminal = Some(ix);
                                this.term_selection = None;
                                this.terminal_focus.focus(window, cx);
                                cx.notify();
                            }))
                            .child(
                                Icon::new(LucideIcon::Terminal)
                                    .size(icon_sm())
                                    .text_color(if is_active { accent() } else { text_muted() }),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(if is_active {
                                        text_primary()
                                    } else {
                                        text_secondary()
                                    })
                                    .truncate()
                                    .child(SharedString::from(label)),
                            )
                            .child(
                                Button::new(("term-tab-close", ix))
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_terminal_tab(ix, window, cx);
                                    })),
                            )
                    })),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Button::new("term-fix-ai")
                            .secondary()
                            .small()
                            .icon(Icon::new(LucideIcon::Sparkles).size(icon_xs()))
                            .label("Fix with AI")
                            .tooltip("Send recent terminal output to Agent Chat for diagnosis")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.fix_terminal_with_ai(window, cx);
                            })),
                    )
                    .child(
                        Button::new("term-pick-folder")
                            .secondary()
                            .small()
                            .icon(LucideIcon::FolderOpen)
                            .label("Folder ▾")
                            .tooltip("Open Terminal in Another Folder / Repo")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay_selected_index = 0;
                                this.overlay = OverlayMode::TerminalFolderPicker;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("term-new")
                            .ghost()
                            .small()
                            .icon(LucideIcon::Plus)
                            .tooltip("New Terminal (Ctrl+Shift+`)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.spawn_terminal_tab(None, window, cx);
                            })),
                    )
                    .child(
                        Button::new("term-copy")
                            .ghost()
                            .small()
                            .icon(LucideIcon::Copy)
                            .tooltip("Copy Selection or Visible Output (Ctrl+Shift+C)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_terminal_selection_or_visible(cx);
                            })),
                    )
                    .child(
                        Button::new("term-external")
                            .ghost()
                            .small()
                            .icon(LucideIcon::ExternalLink)
                            .tooltip("Open External Terminal Window")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cwd = this
                                    .active_terminal_session()
                                    .map(|(_, tab)| tab.cwd.clone())
                                    .unwrap_or_else(|| this.preferred_terminal_cwd());
                                if let Err(err) = open_external_terminal(&cwd) {
                                    this.set_notice(
                                        format!("External terminal failed: {err}"),
                                        true,
                                        cx,
                                    );
                                }
                            })),
                    ),
            );

        let body = if let Some(tab) = active_tab {
            let session_scroll = tab.session.clone();
            let session_reset = tab.session.clone();
            let session_resize = tab.session.clone();
            let term_cwd = tab.cwd.clone();
            let snap = tab.session.snapshot();
            let surface_origin = Rc::new(Cell::new((0.0_f32, 0.0_f32)));
            let origin_canvas = Rc::clone(&surface_origin);
            let origin_down = Rc::clone(&surface_origin);
            let origin_move = Rc::clone(&surface_origin);
            let sel = self.term_selection;

            let snap_for_click = snap.clone();

            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(bg_canvas())
                .when(snap.scrollback_offset > 0, |el| {
                    el.child(
                        h_flex()
                            .px_3()
                            .py_1()
                            .bg(accent_bg())
                            .border_b_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(accent())
                                    .child(format!("Scrollback (+{} lines)", snap.scrollback_offset)),
                            )
                            .child(
                                Button::new("term-jump-bottom")
                                    .secondary()
                                    .small()
                                    .label("Jump to bottom")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        session_reset.reset_scrollback();
                                        cx.notify();
                                    })),
                            ),
                    )
                })
                .child(
                    div()
                        .id("tylos-terminal-surface")
                        .track_focus(&self.terminal_focus)
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .relative()
                        .overflow_hidden()
                        .bg(bg_canvas())
                        .px_2()
                        .py_1p5()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                this.terminal_focus.focus(window, cx);
                                let (ox, oy) = origin_down.get();
                                let rel_x = (f32::from(ev.position.x) - ox - 8.0).max(0.0);
                                let rel_y = (f32::from(ev.position.y) - oy - 6.0).max(0.0);
                                let row = (rel_y / cell_h).floor() as usize;
                                let col = (rel_x / cell_w).floor() as usize;

                                if ev.modifiers.control {
                                    if let Some(row_data) = snap_for_click.rows.get(row) {
                                        let line_str: String = row_data
                                            .spans
                                            .iter()
                                            .map(|s| s.text.as_str())
                                            .collect();
                                        let ws_roots: Vec<PathBuf> = this
                                            .workspace
                                            .as_ref()
                                            .map(|w| w.roots.iter().map(|r| r.path.clone()).collect())
                                            .unwrap_or_default();
                                        if let Some((path, l, c)) = detect_file_location_at_col(
                                            &line_str,
                                            col,
                                            &term_cwd,
                                            &ws_roots,
                                        ) {
                                            this.open_file_in_tab_at(
                                                path,
                                                Some((l, c)),
                                                window,
                                                cx,
                                            );
                                            return;
                                        }
                                    }
                                }

                                this.term_selection = Some(((row, col), (row, col)));
                                this.term_dragging = true;
                                cx.notify();
                            }),
                        )
                        .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                            if !this.term_dragging {
                                return;
                            }
                            let (ox, oy) = origin_move.get();
                            let rel_x = (f32::from(ev.position.x) - ox - 8.0).max(0.0);
                            let rel_y = (f32::from(ev.position.y) - oy - 6.0).max(0.0);
                            let row = (rel_y / cell_h).floor() as usize;
                            let col = (rel_x / cell_w).round() as usize;
                            if let Some((start, _)) = this.term_selection {
                                this.term_selection = Some((start, (row, col)));
                                cx.notify();
                            }
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseUpEvent, _, _| {
                                this.term_dragging = false;
                            }),
                        )
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                            this.handle_terminal_key_down(event, window, cx);
                        }))
                        .on_scroll(cx.listener(
                            move |_, event: &ScrollEvent, _, cx| {
                                let delta_lines = match event.delta {
                                    ScrollDelta::Lines(p) => (p.y * 3.0).round() as isize,
                                    ScrollDelta::Pixels(p) => {
                                        (f32::from(p.y) / cell_h).round() as isize
                                    }
                                };
                                if delta_lines != 0 {
                                    session_scroll.scroll_by(delta_lines);
                                    cx.notify();
                                }
                            },
                        ))
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    origin_canvas.set((
                                        f32::from(bounds.origin.x),
                                        f32::from(bounds.origin.y),
                                    ));
                                    let w = (f32::from(bounds.size.width) - 16.0).max(0.0);
                                    let h = (f32::from(bounds.size.height) - 12.0).max(0.0);
                                    if w > 40.0 && h > 24.0 {
                                        let cols =
                                            ((w / cell_w).floor() as u16).clamp(30, 260);
                                        let rows =
                                            ((h / cell_h).floor() as u16).clamp(4, 120);
                                        session_resize.resize(rows, cols);
                                    }
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .children(snap.rows.into_iter().enumerate().map(|(r_ix, row)| {
                                    let row_sel = row_selection_cols(r_ix, sel);
                                    let mut col_cursor = 0usize;
                                    let ff = font_family.clone();

                                    h_flex()
                                        .h(px(cell_h))
                                        .w_full()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .font_family(ff)
                                        .text_size(px(term_font_px))
                                        .children(row.spans.into_iter().map(|span| {
                                            let span_chars = span.text.chars().count();
                                            let span_start = col_cursor;
                                            let span_end = col_cursor + span_chars;
                                            col_cursor = span_end;

                                            let is_selected = row_sel.is_some_and(|(s, e)| {
                                                span_end > s && span_start < e
                                            });

                                            let fg = ansi_to_hsla(span.fg, true);
                                            let bg = ansi_to_hsla(span.bg, false);
                                            let has_explicit_bg =
                                                span.bg != TerminalColor::Default;

                                            let mut cell = div()
                                                .h(px(cell_h))
                                                .flex()
                                                .items_center()
                                                .whitespace_nowrap();

                                            if span.is_cursor {
                                                if focused {
                                                    cell = cell
                                                        .bg(accent())
                                                        .text_color(bg_canvas());
                                                } else {
                                                    cell = cell
                                                        .border_1()
                                                        .border_color(accent())
                                                        .text_color(fg);
                                                }
                                            } else if is_selected {
                                                cell = cell.bg(accent_bg()).text_color(text_primary());
                                            } else {
                                                if has_explicit_bg {
                                                    cell = cell.bg(bg);
                                                }
                                                cell = cell.text_color(fg);
                                            }

                                            if span.bold {
                                                cell = cell.font_weight(
                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                );
                                            }
                                            if span.underline {
                                                cell = cell.underline();
                                            }

                                            cell.child(SharedString::from(span.text))
                                        }))
                                })),
                        ),
                )
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(bg_canvas())
                .child(
                    div()
                        .text_size(text_body())
                        .text_color(text_muted())
                        .child("No active terminal session"),
                )
                .child(
                    Button::new("term-empty-start")
                        .secondary()
                        .small()
                        .icon(LucideIcon::Terminal)
                        .label("New Terminal")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.spawn_terminal_tab(None, window, cx);
                        })),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(bg_canvas())
            .child(header)
            .child(body)
    }

    fn handle_job_key_down(
        &mut self,
        job_id: String,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let mods = &ks.modifiers;
        let key = ks.key.as_str();

        if key == "f1" {
            return;
        }
        if mods.control && !mods.alt {
            let is_global_shortcut = (!mods.shift
                && matches!(
                    key,
                    "`" | "j" | "p" | "b" | "," | "tab" | "pagedown" | "f4" | "=" | "+" | "-" | "0"
                ))
                || (mods.shift
                    && matches!(
                        key,
                        "`" | "p" | "P" | "e" | "E" | "f" | "F" | "h" | "H" | "g" | "G" | "d"
                            | "D" | "x" | "X" | "m" | "M" | "u" | "U" | "y" | "Y" | "tab"
                            | "pageup" | "="
                    ));
            if is_global_shortcut {
                return;
            }
        }

        let Some(session) = tylos_terminal::AgentJobRegistry::global().get_session(&job_id) else {
            return;
        };

        if mods.control && mods.shift && matches!(key, "c" | "C") {
            let text = session.visible_plain_text();
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.set_notice("Copied job terminal output", false, cx);
            }
            cx.stop_propagation();
            return;
        }

        if mods.control && matches!(key, "v" | "V") {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
            {
                let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
                session.write_bytes(normalized.as_bytes());
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        if mods.control && !mods.alt && key.len() == 1 {
            let b = key.as_bytes()[0].to_ascii_lowercase();
            if (b'a'..=b'z').contains(&b) {
                session.write_bytes(&[b - b'a' + 1]);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }

        let seq: Option<&'static [u8]> = match key {
            "enter" => Some(b"\r"),
            "backspace" => Some(b"\x7f"),
            "tab" => Some(if mods.shift { b"\x1b[Z" } else { b"\t" }),
            "escape" => Some(b"\x1b"),
            "up" => Some(b"\x1b[A"),
            "down" => Some(b"\x1b[B"),
            "right" => Some(b"\x1b[C"),
            "left" => Some(b"\x1b[D"),
            "home" => Some(b"\x1b[H"),
            "end" => Some(b"\x1b[F"),
            "pageup" => Some(b"\x1b[5~"),
            "pagedown" => Some(b"\x1b[6~"),
            "delete" => Some(b"\x1b[3~"),
            _ => None,
        };
        if let Some(bytes) = seq {
            session.write_bytes(bytes);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(ch) = &ks.key_char
            && !ch.is_empty()
        {
            session.write_bytes(ch.as_bytes());
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if key == "space" {
            session.write_bytes(b" ");
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub fn render_jobs_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reg = tylos_terminal::AgentJobRegistry::global();
        let jobs = reg.list_jobs();
        let running_count = jobs.iter().filter(|j| j.status.is_running()).count();
        let finished_count = jobs.len().saturating_sub(running_count);

        // Keep selected job synced to a valid entry (default to most recent running/latest job).
        let active_id = self
            .selected_job_id
            .as_ref()
            .filter(|id| jobs.iter().any(|j| &j.job_id == *id))
            .cloned()
            .or_else(|| jobs.first().map(|j| j.job_id.clone()));
        if active_id != self.selected_job_id {
            self.selected_job_id = active_id.clone();
        }

        let term_font_px = self.terminal_font_px();
        let (cell_w, cell_h) = self.measure_term_cell_size(window);
        let font_family = mono_font_family();
        let focused = self.jobs_focus.is_focused(window);

        let left_list = v_flex()
            .w(scaled_px(300.))
            .h_full()
            .flex_shrink_0()
            .bg(bg_rail())
            .border_r_1()
            .border_color(border_subtle())
            .child(
                h_flex()
                    .h(rems(2.25))
                    .px_3()
                    .items_center()
                    .justify_between()
                    .bg(bg_surface())
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(text_primary())
                                    .child(SharedString::from(if running_count > 0 {
                                        format!("Agent Jobs ({running_count} running)")
                                    } else {
                                        format!("Agent Jobs ({})", jobs.len())
                                    })),
                            ),
                    )
                    .when(finished_count > 0, |el| {
                        el.child(
                            Button::new("jobs-clear-finished")
                                .ghost()
                                .small()
                                .label("Clear")
                                .tooltip("Remove finished jobs from list")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    tylos_terminal::AgentJobRegistry::global().clear_finished();
                                    this.selected_job_id = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("agent-jobs-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_1p5()
                    .child(
                        v_flex()
                            .gap_1()
                            .when(jobs.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px_2()
                                        .py_4()
                                        .text_size(text_body())
                                        .text_color(text_muted())
                                        .child("No AI agent commands or background dev servers have run yet. Commands started by ACP or Native AI appear here live."),
                                )
                            })
                            .children(jobs.iter().enumerate().map(|(ix, job)| {
                                let is_sel = active_id.as_deref() == Some(job.job_id.as_str());
                                let is_running = job.status.is_running();
                                let dot_color = match job.status {
                                    tylos_terminal::AgentJobStatus::Running => success(),
                                    tylos_terminal::AgentJobStatus::Exited(Some(0)) => text_muted(),
                                    tylos_terminal::AgentJobStatus::Exited(Some(_)) => danger(),
                                    _ => text_muted(),
                                };
                                let jid_select = job.job_id.clone();
                                let jid_stop = job.job_id.clone();
                                let jid_restart = job.job_id.clone();
                                let folder = job
                                    .cwd
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or(".")
                                    .to_string();
                                let elapsed = format_job_elapsed(
                                    job.started_at_unix,
                                    job.finished_at_unix,
                                );
                                let source_badge = if job.source == "acp" { "ACP" } else { "Native" };
                                let urls = job.detected_urls.clone();

                                v_flex()
                                    .id(("agent-job-row", ix))
                                    .w_full()
                                    .px_2()
                                    .py_1p5()
                                    .gap_1()
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .bg(if is_sel { bg_elevated() } else { bg_rail() })
                                    .border_1()
                                    .border_color(if is_sel {
                                        border_subtle()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .hover(|s| s.bg(bg_surface()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.selected_job_id = Some(jid_select.clone());
                                        this.jobs_focus.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_1p5()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .w(px(7.))
                                                            .h(px(7.))
                                                            .rounded(px(99.))
                                                            .flex_shrink_0()
                                                            .bg(dot_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .font_family(mono_font_family())
                                                            .text_size(text_meta())
                                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                            .text_color(text_primary())
                                                            .truncate()
                                                            .child(SharedString::from(
                                                                job.command.clone(),
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_0p5()
                                                    .flex_shrink_0()
                                                    .when(is_running, |el| {
                                                        el.child(
                                                            Button::new(("job-row-stop", ix))
                                                                .ghost()
                                                                .small()
                                                                .icon(
                                                                    Icon::new(LucideIcon::Square)
                                                                        .size(icon_xs())
                                                                        .text_color(danger()),
                                                                )
                                                                .tooltip("Stop job")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        if let Err(err) = tylos_terminal::AgentJobRegistry::global().stop_job(&jid_stop) {
                                                                            this.set_notice(format!("Stop failed: {err}"), true, cx);
                                                                        }
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new(("job-row-restart", ix))
                                                            .ghost()
                                                            .small()
                                                            .icon(
                                                                Icon::new(LucideIcon::RefreshCw)
                                                                    .size(icon_xs()),
                                                            )
                                                            .tooltip("Restart job")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    match tylos_terminal::AgentJobRegistry::global().restart_job(&jid_restart) {
                                                                        Ok(new_id) => {
                                                                            this.selected_job_id = Some(new_id);
                                                                        }
                                                                        Err(err) => {
                                                                            this.set_notice(format!("Restart failed: {err}"), true, cx);
                                                                        }
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_1()
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .child(
                                                div()
                                                    .truncate()
                                                    .child(SharedString::from(format!(
                                                        "{folder} · {source_badge} · {elapsed}"
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_color(if is_running {
                                                        success()
                                                    } else {
                                                        text_muted()
                                                    })
                                                    .child(SharedString::from(job.status.label())),
                                            ),
                                    )
                                    .when(!urls.is_empty(), |el| {
                                        el.child(
                                            h_flex()
                                                .flex_wrap()
                                                .gap_1()
                                                .children(urls.into_iter().enumerate().map(|(u_ix, url)| {
                                                    let short = url
                                                        .trim_start_matches("http://")
                                                        .trim_start_matches("https://")
                                                        .to_string();
                                                    let url_open = url.clone();
                                                    h_flex()
                                                        .id(("job-url-pill", ix * 16 + u_ix))
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .gap_1()
                                                        .rounded(px(4.))
                                                        .bg(accent_bg())
                                                        .cursor_pointer()
                                                        .items_center()
                                                        .text_size(text_badge())
                                                        .text_color(accent())
                                                        .hover(|s| s.opacity(0.85))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                if let Err(err) =
                                                                    open_url_in_default_browser(
                                                                        &url_open,
                                                                    )
                                                                {
                                                                    this.set_notice(
                                                                        format!("Open URL failed: {err}"),
                                                                        true,
                                                                        cx,
                                                                    );
                                                                }
                                                            },
                                                        ))
                                                        .child(
                                                            Icon::new(LucideIcon::ExternalLink)
                                                                .size(icon_xs()),
                                                        )
                                                        .child(SharedString::from(short))
                                                })),
                                        )
                                    })
                            })),
                    ),
            );

        let right_pane = if let Some((info, session)) =
            active_id.as_deref().and_then(|id| reg.get_job(id))
        {
            let jid_stop = info.job_id.clone();
            let jid_restart = info.job_id.clone();
            let jid_fix = info.job_id.clone();
            let jid_keys = info.job_id.clone();
            let jid_ctrlc = info.job_id.clone();
            let session_copy = Arc::clone(&session);
            let session_scroll = Arc::clone(&session);
            let session_reset = Arc::clone(&session);
            let session_resize = Arc::clone(&session);
            let job_cwd = info.cwd.clone();
            let snap = session.snapshot();
            let snap_for_click = snap.clone();
            let is_running = info.status.is_running();
            let urls_hdr = info.detected_urls.clone();

            let surface_origin = Rc::new(Cell::new((0.0_f32, 0.0_f32)));
            let origin_canvas = Rc::clone(&surface_origin);
            let origin_down = Rc::clone(&surface_origin);

            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .bg(bg_canvas())
                .child(
                    h_flex()
                        .h(rems(2.25))
                        .px_3()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(bg_surface())
                        .border_b_1()
                        .border_color(border_subtle())
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Icon::new(LucideIcon::Terminal)
                                        .size(icon_sm())
                                        .text_color(if is_running { success() } else { text_muted() }),
                                )
                                .child(
                                    div()
                                        .font_family(mono_font_family())
                                        .text_size(text_body())
                                        .text_color(text_primary())
                                        .truncate()
                                        .child(SharedString::from(info.command.clone())),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_elevated())
                                        .text_size(text_badge())
                                        .text_color(if is_running { success() } else { text_secondary() })
                                        .flex_shrink_0()
                                        .child(SharedString::from(info.status.label())),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .flex_shrink_0()
                                .children(urls_hdr.into_iter().take(2).enumerate().map(
                                    |(u_ix, url)| {
                                        let short = url
                                            .trim_start_matches("http://")
                                            .trim_start_matches("https://")
                                            .to_string();
                                        let url_open = url.clone();
                                        Button::new(("job-hdr-url", u_ix))
                                            .secondary()
                                            .small()
                                            .icon(Icon::new(LucideIcon::ExternalLink).size(icon_xs()))
                                            .label(short)
                                            .tooltip(format!("Open {url} in browser"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(err) =
                                                    open_url_in_default_browser(&url_open)
                                                {
                                                    this.set_notice(
                                                        format!("Open URL failed: {err}"),
                                                        true,
                                                        cx,
                                                    );
                                                }
                                            }))
                                    },
                                ))
                                .when(is_running, |el| {
                                    el.child(
                                        Button::new("job-hdr-ctrlc")
                                            .ghost()
                                            .small()
                                            .label("Ctrl+C")
                                            .tooltip("Send SIGINT (Ctrl+C) to job stdin")
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                let _ = tylos_terminal::AgentJobRegistry::global()
                                                    .send_input(&jid_ctrlc, "\x03");
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("job-hdr-stop")
                                            .secondary()
                                            .small()
                                            .icon(
                                                Icon::new(LucideIcon::Square)
                                                    .size(icon_xs())
                                                    .text_color(danger()),
                                            )
                                            .label("Stop")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(err) =
                                                    tylos_terminal::AgentJobRegistry::global()
                                                        .stop_job(&jid_stop)
                                                {
                                                    this.set_notice(
                                                        format!("Stop failed: {err}"),
                                                        true,
                                                        cx,
                                                    );
                                                }
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("job-hdr-restart")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::RefreshCw).size(icon_xs()))
                                        .tooltip("Restart job")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            match tylos_terminal::AgentJobRegistry::global()
                                                .restart_job(&jid_restart)
                                            {
                                                Ok(new_id) => {
                                                    this.selected_job_id = Some(new_id);
                                                }
                                                Err(err) => {
                                                    this.set_notice(
                                                        format!("Restart failed: {err}"),
                                                        true,
                                                        cx,
                                                    );
                                                }
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("job-hdr-fix")
                                        .secondary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::Wrench).size(icon_xs()))
                                        .label("Fix with AI")
                                        .tooltip("Send job output to Agent Chat for diagnosis")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.fix_job_with_ai(&jid_fix, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("job-hdr-copy")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::Copy).size(icon_xs()))
                                        .tooltip("Copy visible output")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let text = session_copy.visible_plain_text();
                                            if !text.is_empty() {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    text,
                                                ));
                                                this.set_notice("Copied job output", false, cx);
                                            }
                                        })),
                                ),
                        ),
                )
                .when(snap.scrollback_offset > 0, |el| {
                    el.child(
                        h_flex()
                            .px_3()
                            .py_1()
                            .bg(accent_bg())
                            .border_b_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(accent())
                                    .child(format!("Scrollback (+{} lines)", snap.scrollback_offset)),
                            )
                            .child(
                                Button::new("job-jump-bottom")
                                    .secondary()
                                    .small()
                                    .label("Jump to bottom")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        session_reset.reset_scrollback();
                                        cx.notify();
                                    })),
                            ),
                    )
                })
                .child(
                    div()
                        .id("tylos-job-terminal-surface")
                        .track_focus(&self.jobs_focus)
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .relative()
                        .overflow_hidden()
                        .bg(bg_canvas())
                        .px_2()
                        .py_1p5()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                this.jobs_focus.focus(window, cx);
                                if ev.modifiers.control {
                                    let (ox, oy) = origin_down.get();
                                    let rel_x = (f32::from(ev.position.x) - ox - 8.0).max(0.0);
                                    let rel_y = (f32::from(ev.position.y) - oy - 6.0).max(0.0);
                                    let row = (rel_y / cell_h).floor() as usize;
                                    let col = (rel_x / cell_w).floor() as usize;
                                    if let Some(row_data) = snap_for_click.rows.get(row) {
                                        let line_str: String = row_data
                                            .spans
                                            .iter()
                                            .map(|s| s.text.as_str())
                                            .collect();
                                        let ws_roots: Vec<PathBuf> = this
                                            .workspace
                                            .as_ref()
                                            .map(|w| w.roots.iter().map(|r| r.path.clone()).collect())
                                            .unwrap_or_default();
                                        if let Some((path, l, c)) = detect_file_location_at_col(
                                            &line_str,
                                            col,
                                            &job_cwd,
                                            &ws_roots,
                                        ) {
                                            this.open_file_in_tab_at(
                                                path,
                                                Some((l, c)),
                                                window,
                                                cx,
                                            );
                                            return;
                                        }
                                    }
                                }
                                cx.notify();
                            }),
                        )
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                            this.handle_job_key_down(jid_keys.clone(), event, window, cx);
                        }))
                        .on_scroll(cx.listener(move |_, event: &ScrollEvent, _, cx| {
                            let delta_lines = match event.delta {
                                ScrollDelta::Lines(p) => (p.y * 3.0).round() as isize,
                                ScrollDelta::Pixels(p) => (f32::from(p.y) / cell_h).round() as isize,
                            };
                            if delta_lines != 0 {
                                session_scroll.scroll_by(delta_lines);
                                cx.notify();
                            }
                        }))
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    origin_canvas.set((
                                        f32::from(bounds.origin.x),
                                        f32::from(bounds.origin.y),
                                    ));
                                    let w = (f32::from(bounds.size.width) - 16.0).max(0.0);
                                    let h = (f32::from(bounds.size.height) - 12.0).max(0.0);
                                    if w > 40.0 && h > 24.0 {
                                        let cols = ((w / cell_w).floor() as u16).clamp(30, 260);
                                        let rows = ((h / cell_h).floor() as u16).clamp(4, 120);
                                        session_resize.resize(rows, cols);
                                    }
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .children(snap.rows.into_iter().map(|row| {
                                    let ff = font_family.clone();
                                    h_flex()
                                        .h(px(cell_h))
                                        .w_full()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .font_family(ff)
                                        .text_size(px(term_font_px))
                                        .children(row.spans.into_iter().map(|span| {
                                            let fg = ansi_to_hsla(span.fg, true);
                                            let bg = ansi_to_hsla(span.bg, false);
                                            let has_explicit_bg =
                                                span.bg != TerminalColor::Default;
                                            let mut cell = div()
                                                .h(px(cell_h))
                                                .flex()
                                                .items_center()
                                                .whitespace_nowrap();
                                            if span.is_cursor && is_running {
                                                if focused {
                                                    cell = cell.bg(accent()).text_color(bg_canvas());
                                                } else {
                                                    cell = cell
                                                        .border_1()
                                                        .border_color(accent())
                                                        .text_color(fg);
                                                }
                                            } else {
                                                if has_explicit_bg {
                                                    cell = cell.bg(bg);
                                                }
                                                cell = cell.text_color(fg);
                                            }
                                            if span.bold {
                                                cell = cell
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD);
                                            }
                                            if span.underline {
                                                cell = cell.underline();
                                            }
                                            cell.child(SharedString::from(span.text))
                                        }))
                                })),
                        ),
                )
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(bg_canvas())
                .child(
                    Icon::new(LucideIcon::Terminal)
                        .size(px(22.))
                        .text_color(text_muted()),
                )
                .child(
                    div()
                        .text_size(text_body())
                        .text_color(text_muted())
                        .child("Select an Agent Job to inspect live output or type into its stdin"),
                )
                .into_any_element()
        };

        h_flex()
            .size_full()
            .bg(bg_canvas())
            .child(left_list)
            .child(right_pane)
    }
}

fn format_job_elapsed(started_at_unix: u64, finished_at_unix: Option<u64>) -> String {
    let end = finished_at_unix.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(started_at_unix)
    });
    let secs = end.saturating_sub(started_at_unix);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Opens an `http://` or `https://` URL in the user's default OS web browser.
pub(crate) fn open_url_in_default_browser(url: &str) -> anyhow::Result<()> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        anyhow::bail!("refusing to open non-http(s) URL");
    }
    #[cfg(windows)]
    {
        std::process::Command::new("cmd.exe")
            .args(["/C", "start", "", trimmed])
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(trimmed).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(trimmed).spawn()?;
    }
    Ok(())
}

/// Plays a subtle native OS notification chime when an agent completes a turn or requests approval.
pub(crate) fn notify_agent_attention_sound() {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn MessageBeep(u_type: u32) -> i32;
        }
        // MB_ICONASTERISK (0x00000040): gentle Windows notification chime.
        unsafe {
            let _ = MessageBeep(0x0000_0040);
        }
    }
}
