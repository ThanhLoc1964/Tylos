//! Integrated GPU-rendered terminal panel backed by ConPTY / `tylos-terminal`,
//! with dynamic glyph metrics, mouse drag text selection, and Ctrl+Click file:line jump.

use crate::actions::{
    TerminalBackTabKey, TerminalEscapeKey, TerminalInterruptOrCopy, TerminalNextPane,
    TerminalPrevPane, TerminalTabKey,
};
use crate::state::{OverlayMode, TerminalTab, TylosAppView};
use crate::theme::*;
use futures_util::StreamExt as _;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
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
use tylos_terminal::{
    TerminalColor, TerminalSession, TerminalSnapshot, TerminalSpawnOptions,
    encode_bracketed_paste, encode_terminal_key, open_external_terminal,
};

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

fn detect_url_at_col(line_text: &str, target_col: usize) -> Option<String> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_RE.get_or_init(|| {
        Regex::new(r#"https?://[^\s<>'"()\[\]]+"#).expect("valid url regex")
    });
    for m in re.find_iter(line_text) {
        let start_col = line_text[..m.start()].chars().count();
        let end_col = start_col + m.as_str().chars().count();
        if target_col >= start_col && target_col <= end_col {
            let trimmed = m
                .as_str()
                .trim_end_matches(['.', ',', ';', ':', ')', ']', '!']);
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_osc7_cwd(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some(after_scheme) = trimmed.strip_prefix("file://") {
        // Strip optional host segment (`file://hostname/C:/path` or `file:///home/user`)
        let path_part = match after_scheme.find('/') {
            Some(slash_idx) => &after_scheme[slash_idx..],
            None => after_scheme,
        };
        let decoded = percent_decode_path(path_part);
        #[cfg(windows)]
        let normalized = {
            let stripped = decoded.strip_prefix('/').unwrap_or(&decoded);
            if stripped.len() >= 2 && stripped.as_bytes()[1] == b':' {
                stripped.replace('/', "\\")
            } else {
                decoded
            }
        };
        #[cfg(not(windows))]
        let normalized = decoded;
        PathBuf::from(normalized)
    } else {
        PathBuf::from(trimmed)
    };
    if candidate.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_search_match_cols(line_text: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    if needle_lower.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = line_text.chars().collect();
    let lower_chars: Vec<char> = chars
        .iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let pat: Vec<char> = needle_lower.chars().collect();
    if pat.is_empty() || pat.len() > lower_chars.len() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut i = 0usize;
    while i + pat.len() <= lower_chars.len() {
        if lower_chars[i..i + pat.len()] == pat[..] {
            hits.push((i, i + pat.len()));
            i += pat.len();
        } else {
            i += 1;
        }
    }
    hits
}

/// Splits a styled terminal span at exact selection and search-match column boundaries
/// so highlighting never bleeds across an entire style run.
fn slice_span_by_highlights(
    text: &str,
    span_start: usize,
    row_sel: Option<(usize, usize)>,
    search_cols: &[(usize, usize)],
) -> Vec<(String, bool, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if len == 0 {
        return Vec::new();
    }
    let span_end = span_start + len;

    let mut cuts = vec![0usize, len];
    if let Some((s, e)) = row_sel {
        if s > span_start && s < span_end {
            cuts.push(s - span_start);
        }
        if e > span_start && e < span_end {
            cuts.push(e - span_start);
        }
    }
    for &(s, e) in search_cols {
        if s > span_start && s < span_end {
            cuts.push(s - span_start);
        }
        if e > span_start && e < span_end {
            cuts.push(e - span_start);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut out = Vec::with_capacity(cuts.len().saturating_sub(1));
    for win in cuts.windows(2) {
        let a = win[0];
        let b = win[1];
        if a >= b {
            continue;
        }
        let abs_a = span_start + a;
        let abs_b = span_start + b;
        let is_sel = row_sel.is_some_and(|(s, e)| abs_a >= s && abs_b <= e);
        let is_hit = search_cols.iter().any(|&(s, e)| abs_a >= s && abs_b <= e);
        let seg: String = chars[a..b].iter().collect();
        out.push((seg, is_sel, is_hit));
    }
    out
}

fn available_shell_profiles() -> &'static [(&'static str, &'static str, &'static str, &'static [&'static str])] {
    #[cfg(windows)]
    {
        &[
            ("default", "Default", "", &[]),
            ("pwsh", "PowerShell 7", "pwsh", &["-NoLogo"]),
            ("powershell", "PowerShell", "powershell.exe", &["-NoLogo"]),
            ("cmd", "CMD", "cmd.exe", &[]),
            ("git-bash", "Git Bash", "C:\\Program Files\\Git\\bin\\bash.exe", &["--login", "-i"]),
            ("wsl", "WSL", "wsl.exe", &[]),
        ]
    }
    #[cfg(not(windows))]
    {
        &[
            ("default", "Default", "", &[]),
            ("zsh", "zsh", "zsh", &["-l"]),
            ("bash", "bash", "bash", &["-l"]),
            ("sh", "sh", "sh", &[]),
        ]
    }
}

fn shell_profile_label(id: &str) -> &'static str {
    available_shell_profiles()
        .iter()
        .find(|(pid, _, _, _)| *pid == id)
        .map(|(_, lbl, _, _)| *lbl)
        .unwrap_or("Default")
}

fn next_shell_profile_id(current: &str) -> &'static str {
    let profiles = available_shell_profiles();
    let idx = profiles
        .iter()
        .position(|(pid, _, _, _)| *pid == current)
        .unwrap_or(0);
    profiles[(idx + 1) % profiles.len()].0
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalDisplayLabels {
    /// Compact primary title (folder name or running command — never a raw `C:\WINDOWS\...\powershell.exe` path).
    primary: String,
    /// Short shell tag (e.g. `PS`, `pwsh`, `WSL`, `Bash`, `cmd`, `zsh`).
    shell_tag: String,
    /// Folder name when `primary` shows a running command instead of the folder.
    folder_hint: Option<String>,
}

fn short_shell_tag(raw: &str) -> String {
    let file_part = raw
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(raw)
        .trim();
    let stem = file_part
        .strip_suffix(".exe")
        .or_else(|| file_part.strip_suffix(".EXE"))
        .or_else(|| file_part.strip_suffix(".cmd"))
        .or_else(|| file_part.strip_suffix(".bat"))
        .unwrap_or(file_part);
    match stem.to_ascii_lowercase().as_str() {
        "powershell" => "PS".to_string(),
        "pwsh" => "pwsh".to_string(),
        "cmd" => "cmd".to_string(),
        "wsl" => "WSL".to_string(),
        "bash" | "git-bash" | "sh" => "Bash".to_string(),
        "zsh" => "zsh".to_string(),
        "fish" => "fish".to_string(),
        "nu" | "nushell" => "nu".to_string(),
        "" => "shell".to_string(),
        _ => stem.to_string(),
    }
}

fn is_shell_binary_title(cleaned: &str) -> bool {
    let lower = cleaned.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    let last_seg = lower
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&lower)
        .trim_end_matches(".exe")
        .trim_end_matches(".cmd")
        .trim_end_matches(".bat");
    let is_known_shell = matches!(
        last_seg,
        "powershell"
            | "pwsh"
            | "cmd"
            | "wsl"
            | "bash"
            | "git-bash"
            | "sh"
            | "zsh"
            | "fish"
            | "nu"
            | "windows powershell"
            | "command prompt"
    );
    // Match either a pure shell name ("powershell.exe") or an executable path ending in a shell binary.
    is_known_shell
        && (!lower.contains(' ')
            || lower.contains(":\\")
            || lower.starts_with('/')
            || lower == "windows powershell"
            || lower == "command prompt")
}

/// Derives crisp, human-friendly terminal tab & sidebar labels from live OSC title, shell name,
/// and working directory, preventing raw system binary paths like
/// `C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe` from bloating terminal tabs.
fn format_terminal_display_labels(
    osc_title: Option<&str>,
    shell_name: &str,
    cwd: &Path,
) -> TerminalDisplayLabels {
    let raw_cwd = cwd.to_string_lossy();
    let trimmed_cwd = raw_cwd.trim();
    let folder_name = trimmed_cwd
        .trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if trimmed_cwd.is_empty() {
                "shell".to_string()
            } else {
                trimmed_cwd.to_string()
            }
        });

    let raw_osc = osc_title.map(str::trim).filter(|s| !s.is_empty());
    let mut shell_tag = short_shell_tag(shell_name);

    let primary = if let Some(osc) = raw_osc {
        let (is_admin, rest) = if let Some(stripped) = osc
            .strip_prefix("Administrator:")
            .or_else(|| osc.strip_prefix("Administrator :"))
        {
            (true, stripped.trim())
        } else {
            (false, osc)
        };

        if is_shell_binary_title(rest) {
            // Update shell tag from OSC binary if shell_name was generic.
            let osc_tag = short_shell_tag(rest);
            if !osc_tag.is_empty() && osc_tag != "shell" {
                shell_tag = osc_tag;
            }
            if is_admin {
                format!("Admin · {folder_name}")
            } else {
                folder_name.clone()
            }
        } else {
            // If OSC starts with a full executable path followed by args (e.g. `C:\...\node.exe dev.js`),
            // shorten the executable path to its clean basename (`node dev.js`).
            let compact = if let Some((first, tail)) = rest.split_once(' ')
                && (first.contains('\\') || first.contains('/'))
            {
                let bin = short_shell_tag(first);
                let tail_clean = tail.trim();
                if tail_clean.is_empty() {
                    bin
                } else {
                    format!("{bin} {tail_clean}")
                }
            } else if rest.contains('\\') || rest.contains('/') {
                // Single path-like OSC title (e.g. a directory path): show trailing folder/file name.
                let trimmed_slash = rest.trim_end_matches(['\\', '/']);
                let leaf = trimmed_slash
                    .rsplit(['\\', '/'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(rest);
                leaf.strip_suffix(".exe")
                    .or_else(|| leaf.strip_suffix(".EXE"))
                    .unwrap_or(leaf)
                    .to_string()
            } else {
                rest.to_string()
            };
            if is_admin {
                format!("Admin · {compact}")
            } else {
                compact
            }
        }
    } else {
        folder_name.clone()
    };

    let folder_hint = if primary.eq_ignore_ascii_case(&folder_name)
        || primary.ends_with(&format!("· {folder_name}"))
    {
        None
    } else {
        Some(folder_name)
    };

    TerminalDisplayLabels {
        primary,
        shell_tag,
        folder_hint,
    }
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
        let profile = self.term_shell_profile.clone();
        self.spawn_terminal_tab_with_profile(cwd_override, &profile, false, window, cx);
    }

    pub fn spawn_terminal_tab_with_profile(
        &mut self,
        cwd_override: Option<PathBuf>,
        profile_id: &str,
        open_in_split: bool,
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

        let spawn_result = if let Some((_, _, prog, args)) = available_shell_profiles()
            .iter()
            .find(|(pid, _, prog, _)| *pid == profile_id && !prog.is_empty())
        {
            match TerminalSession::spawn_command(TerminalSpawnOptions {
                cwd: cwd.clone(),
                program: (*prog).to_string(),
                args: args.iter().map(|s| (*s).to_string()).collect(),
                rows: 16,
                cols: 100,
                ..Default::default()
            }) {
                Ok(ok) => Ok(ok),
                Err(err) => {
                    self.set_notice(
                        format!("Shell '{profile_id}' unavailable ({err}); falling back to default shell."),
                        true,
                        cx,
                    );
                    TerminalSession::spawn(cwd.clone(), 16, 100)
                }
            }
        } else {
            TerminalSession::spawn(cwd.clone(), 16, 100)
        };

        match spawn_result {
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
                let new_ix = self.terminals.len() - 1;
                if open_in_split && self.active_terminal.is_some() {
                    self.split_terminal = Some(new_ix);
                } else {
                    self.active_terminal = Some(new_ix);
                }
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
        if let Some(split_ix) = self.split_terminal {
            if split_ix == ix {
                self.split_terminal = None;
            } else if split_ix > ix {
                self.split_terminal = Some(split_ix - 1);
            }
        }
        if self.terminals.is_empty() {
            self.active_terminal = None;
            self.split_terminal = None;
            self.terminal_visible = false;
            self.root_focus.focus(window, cx);
        } else {
            let next_ix = ix.min(self.terminals.len() - 1);
            self.active_terminal = Some(next_ix);
            if self.split_terminal == self.active_terminal {
                self.split_terminal = None;
            }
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

    pub fn cycle_active_terminal(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let len = self.terminals.len();
        if len <= 1 {
            return;
        }
        let cur = self.active_terminal.unwrap_or(0).min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        if self.split_terminal == Some(next) {
            self.split_terminal = self.active_terminal;
        }
        self.active_terminal = Some(next);
        self.term_selection = None;
        self.terminal_focus.focus(window, cx);
        cx.notify();
    }

    fn handle_terminal_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let mods = &ks.modifiers;
        let key = ks.key.as_str();

        // Ctrl+PageUp / Ctrl+PageDown cycles between open terminal tabs when terminal is focused.
        if mods.control
            && !mods.alt
            && !mods.shift
            && self.terminals.len() > 1
            && matches!(key, "pageup" | "pagedown")
        {
            let delta = if key == "pageup" { -1 } else { 1 };
            self.cycle_active_terminal(delta, window, cx);
            cx.stop_propagation();
            return;
        }

        // Allow only non-conflicting IDE shell shortcuts to bubble up untouched;
        // keep Ctrl+B (tmux), Ctrl+P (shell history), Ctrl+J (newline), F1..F12 flowing to PTY!
        if mods.control && !mods.alt {
            let is_global_shortcut = (!mods.shift
                && matches!(
                    key,
                    "`" | "," | "tab" | "pagedown" | "f4" | "=" | "+" | "-" | "0"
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

        // Ctrl+F opens in-terminal search bar.
        if (mods.control || mods.platform) && !mods.shift && !mods.alt && matches!(key, "f" | "F") {
            self.term_search_open = !self.term_search_open;
            if self.term_search_open {
                self.term_search_input
                    .update(cx, |inp, cx| inp.focus(window, cx));
            }
            cx.stop_propagation();
            cx.notify();
            return;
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

        // Ctrl+V / Ctrl+Shift+V pastes clipboard text into PTY (honoring bracketed paste mode).
        if (mods.control || mods.platform) && matches!(key, "v" | "V") {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
            {
                let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
                let encoded = encode_bracketed_paste(&normalized, session.bracketed_paste());
                session.write_bytes(&encoded);
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        if key == "tab" && mods.shift {
            session.write_bytes(b"\x1b[Z");
            self.term_selection = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if let Some(bytes) = encode_terminal_key(
            key,
            mods.control,
            mods.alt,
            mods.shift,
            session.application_cursor(),
        ) {
            session.write_bytes(&bytes);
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

        let show_term_sidebar = self
            .term_list_sidebar_open
            .unwrap_or(self.terminals.len() > 1);
        let term_count = self.terminals.len();

        // Precompute clean display metadata once for both the compact top tab strip and right sidebar.
        let tab_meta: Vec<(TerminalDisplayLabels, bool, bool, bool)> = self
            .terminals
            .iter()
            .enumerate()
            .map(|(ix, tab)| {
                let is_active = active_ix == Some(ix);
                let is_split = self.split_terminal == Some(ix);
                let is_exited = tab.session.is_exited();
                let osc = tab.session.osc_state();
                let live_cwd = osc
                    .cwd_osc7
                    .as_deref()
                    .and_then(parse_osc7_cwd)
                    .unwrap_or_else(|| tab.cwd.clone());
                let labels = format_terminal_display_labels(
                    osc.title.as_deref(),
                    tab.session.shell_name(),
                    &live_cwd,
                );
                (labels, is_active, is_split, is_exited)
            })
            .collect();

        let header = h_flex()
            .h(rems(2.15))
            .w_full()
            .px_2()
            .bg(bg_surface())
            .border_b_1()
            .border_color(border_subtle())
            .items_center()
            .justify_between()
            .gap_1p5()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .items_center()
                    .child(
                        h_flex()
                            .id("term-tabs-strip")
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .items_center()
                            .overflow_x_scroll()
                            .children(tab_meta.iter().enumerate().map(
                                |(ix, (labels, is_active, is_split, is_exited))| {
                                    let is_active = *is_active;
                                    let is_split = *is_split;
                                    let is_exited = *is_exited;
                                    let primary_label = labels.primary.clone();
                                    let shell_tag = labels.shell_tag.clone();
                                    let status_color = if is_exited {
                                        danger()
                                    } else if is_active {
                                        accent()
                                    } else if is_split {
                                        info()
                                    } else {
                                        text_muted()
                                    };

                                    h_flex()
                                        .id(("term-tab", ix))
                                        .flex_shrink_0()
                                        .min_w(px(76.))
                                        .max_w(px(164.))
                                        .h(px(24.))
                                        .px_2()
                                        .gap_1()
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(if is_active {
                                            border_strong()
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .items_center()
                                        .cursor_pointer()
                                        .bg(if is_active {
                                            bg_elevated()
                                        } else {
                                            bg_surface()
                                        })
                                        .hover(|s| s.bg(bg_elevated()))
                                        .on_mouse_down(
                                            MouseButton::Middle,
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.close_terminal_tab(ix, window, cx);
                                            }),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.split_terminal == Some(ix) {
                                                this.split_terminal = this.active_terminal;
                                            }
                                            this.active_terminal = Some(ix);
                                            this.term_selection = None;
                                            this.terminal_focus.focus(window, cx);
                                            cx.notify();
                                        }))
                                        .child(
                                            div()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .rounded(px(99.))
                                                .flex_shrink_0()
                                                .bg(status_color),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_size(text_meta())
                                                .font_weight(if is_active {
                                                    gpui_kit::FontWeight::MEDIUM
                                                } else {
                                                    gpui_kit::FontWeight::NORMAL
                                                })
                                                .text_color(if is_active {
                                                    text_primary()
                                                } else {
                                                    text_secondary()
                                                })
                                                .truncate()
                                                .child(SharedString::from(primary_label)),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(text_badge())
                                                .text_color(if is_exited {
                                                    danger()
                                                } else if is_split {
                                                    info()
                                                } else {
                                                    text_muted()
                                                })
                                                .whitespace_nowrap()
                                                .child(SharedString::from(if is_exited {
                                                    "exited".to_string()
                                                } else if is_split {
                                                    format!("{shell_tag}·split")
                                                } else {
                                                    shell_tag
                                                })),
                                        )
                                        .child(
                                            Button::new(("term-tab-close", ix))
                                                .ghost()
                                                .small()
                                                .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.close_terminal_tab(ix, window, cx);
                                                    },
                                                )),
                                        )
                                },
                            )),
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
                    .when(term_count > 1, |el| {
                        el.child(
                            Button::new("term-prev")
                                .ghost()
                                .small()
                                .icon(LucideIcon::ChevronLeft)
                                .tooltip("Previous Terminal (Ctrl+PageUp)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cycle_active_terminal(-1, window, cx);
                                })),
                        )
                        .child(
                            Button::new("term-next")
                                .ghost()
                                .small()
                                .icon(LucideIcon::ChevronRight)
                                .tooltip("Next Terminal (Ctrl+PageDown)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cycle_active_terminal(1, window, cx);
                                })),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Button::new("term-shell-profile")
                            .secondary()
                            .small()
                            .icon(Icon::new(LucideIcon::Terminal).size(icon_xs()))
                            .label(SharedString::from(shell_profile_label(
                                &self.term_shell_profile,
                            )))
                            .tooltip(SharedString::from(format!(
                                "New terminal shell: {} (click to switch)",
                                shell_profile_label(&self.term_shell_profile)
                            )))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.term_shell_profile =
                                    next_shell_profile_id(&this.term_shell_profile).to_string();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("term-pick-folder")
                            .ghost()
                            .small()
                            .icon(LucideIcon::FolderOpen)
                            .tooltip("Open New Terminal in Another Folder / Repo")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.overlay_selected_index = 0;
                                this.overlay = OverlayMode::TerminalFolderPicker;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("term-split-toggle")
                            .with_variant(if self.split_terminal.is_some() {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .small()
                            .icon(LucideIcon::Columns2)
                            .tooltip(if self.split_terminal.is_some() {
                                "Close Split Terminal Pane"
                            } else {
                                "Split Terminal Side-by-Side"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.split_terminal.is_some() {
                                    this.split_terminal = None;
                                    cx.notify();
                                } else {
                                    let profile = this.term_shell_profile.clone();
                                    this.spawn_terminal_tab_with_profile(
                                        None,
                                        &profile,
                                        true,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("term-search-toggle")
                            .with_variant(if self.term_search_open {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .small()
                            .icon(LucideIcon::Search)
                            .tooltip("Find in Terminal (Ctrl+F)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.term_search_open = !this.term_search_open;
                                if this.term_search_open {
                                    this.term_search_input
                                        .update(cx, |inp, cx| inp.focus(window, cx));
                                } else {
                                    this.terminal_focus.focus(window, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("term-fix-ai")
                            .secondary()
                            .small()
                            .icon(Icon::new(LucideIcon::Sparkles).size(icon_xs()))
                            .label("AI Fix")
                            .tooltip("Send recent terminal output to Agent Chat for diagnosis")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.fix_terminal_with_ai(window, cx);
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
                    )
                    .child(
                        Button::new("term-list-sidebar-toggle")
                            .with_variant(if show_term_sidebar {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .small()
                            .icon(LucideIcon::PanelRight)
                            .label(SharedString::from(if term_count > 1 {
                                format!("{term_count}")
                            } else {
                                String::new()
                            }))
                            .tooltip("Toggle Terminal List Sidebar (VS Code style)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.term_list_sidebar_open = Some(!show_term_sidebar);
                                cx.notify();
                            })),
                    ),
            );

        let search_query_lower = if self.term_search_open {
            self.term_search_input
                .read(cx)
                .value()
                .trim()
                .to_ascii_lowercase()
        } else {
            String::new()
        };

        let render_pane = |pane_ix: usize,
                           tab: TerminalTab,
                           is_primary_focused_pane: bool,
                           sel_for_pane: Option<((usize, usize), (usize, usize))>,
                           search_needle: &str,
                           cx: &mut Context<Self>|
         -> gpui_kit::AnyElement {
            let session_scroll = tab.session.clone();
            let session_reset = tab.session.clone();
            let session_resize = tab.session.clone();
            let live_cwd = tab
                .session
                .osc_state()
                .cwd_osc7
                .as_deref()
                .and_then(parse_osc7_cwd)
                .unwrap_or_else(|| tab.cwd.clone());
            let snap = tab.session.snapshot();
            let surface_origin = Rc::new(Cell::new((0.0_f32, 0.0_f32)));
            let origin_canvas = Rc::clone(&surface_origin);
            let origin_down = Rc::clone(&surface_origin);
            let origin_move = Rc::clone(&surface_origin);
            let snap_for_click = snap.clone();
            let needle_owned = search_needle.to_string();
            let pane_focused = focused && is_primary_focused_pane;

            v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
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
                                Button::new(("term-jump-bottom", pane_ix))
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
                        .id(("tylos-terminal-surface", pane_ix))
                        .key_context("Terminal")
                        .when(is_primary_focused_pane, |el| {
                            el.track_focus(&self.terminal_focus)
                        })
                        .on_action(cx.listener(|this, _: &TerminalTabKey, _, cx| {
                            if let Some((_, tab)) = this.active_terminal_session() {
                                let session = tab.session.clone();
                                session.write_bytes(b"\t");
                                this.term_selection = None;
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .on_action(cx.listener(|this, _: &TerminalBackTabKey, _, cx| {
                            if let Some((_, tab)) = this.active_terminal_session() {
                                let session = tab.session.clone();
                                session.write_bytes(b"\x1b[Z");
                                this.term_selection = None;
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .on_action(cx.listener(|this, _: &TerminalInterruptOrCopy, _, cx| {
                            let has_drag_selection = this
                                .term_selection
                                .is_some_and(|(a, b)| a != b);
                            if has_drag_selection {
                                this.copy_terminal_selection_or_visible(cx);
                                this.term_selection = None;
                                cx.stop_propagation();
                                cx.notify();
                            } else if let Some((_, tab)) = this.active_terminal_session() {
                                let session = tab.session.clone();
                                session.write_bytes(b"\x03");
                                this.term_selection = None;
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .on_action(cx.listener(|this, _: &TerminalEscapeKey, window, cx| {
                            if this.term_search_open {
                                this.term_search_open = false;
                                this.terminal_focus.focus(window, cx);
                                cx.stop_propagation();
                                cx.notify();
                            } else if this.overlay != OverlayMode::None {
                                cx.propagate();
                            } else if let Some((_, tab)) = this.active_terminal_session() {
                                let session = tab.session.clone();
                                session.write_bytes(b"\x1b");
                                this.term_selection = None;
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .on_action(cx.listener(|this, _: &TerminalPrevPane, window, cx| {
                            if this.terminals.len() > 1 {
                                this.cycle_active_terminal(-1, window, cx);
                                cx.stop_propagation();
                            } else {
                                cx.propagate();
                            }
                        }))
                        .on_action(cx.listener(|this, _: &TerminalNextPane, window, cx| {
                            if this.terminals.len() > 1 {
                                this.cycle_active_terminal(1, window, cx);
                                cx.stop_propagation();
                            } else {
                                cx.propagate();
                            }
                        }))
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
                                if this.active_terminal != Some(pane_ix) {
                                    // Clicking the split pane makes it the active keyboard target
                                    if this.split_terminal == Some(pane_ix) {
                                        this.split_terminal = this.active_terminal;
                                    }
                                    this.active_terminal = Some(pane_ix);
                                }
                                this.terminal_focus.focus(window, cx);
                                let (ox, oy) = origin_down.get();
                                let rel_x = (f32::from(ev.position.x) - ox - 8.0).max(0.0);
                                let rel_y = (f32::from(ev.position.y) - oy - 6.0).max(0.0);
                                let row = (rel_y / cell_h).floor() as usize;
                                let col = (rel_x / cell_w).floor() as usize;

                                if ev.modifiers.control || ev.modifiers.platform {
                                    if let Some(row_data) = snap_for_click.rows.get(row) {
                                        let line_str: String = row_data
                                            .spans
                                            .iter()
                                            .map(|s| s.text.as_str())
                                            .collect();
                                        if let Some(url) = detect_url_at_col(&line_str, col) {
                                            let _ = open_url_in_default_browser(&url);
                                            return;
                                        }
                                        let ws_roots: Vec<PathBuf> = this
                                            .workspace
                                            .as_ref()
                                            .map(|w| w.roots.iter().map(|r| r.path.clone()).collect())
                                            .unwrap_or_default();
                                        if let Some((path, l, c)) = detect_file_location_at_col(
                                            &line_str,
                                            col,
                                            &live_cwd,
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
                            if !this.term_dragging || this.active_terminal != Some(pane_ix) {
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
                                .children(snap.rows.into_iter().enumerate().map(|(r_ix, row)| {
                                    let row_sel = row_selection_cols(r_ix, sel_for_pane);
                                    let search_cols = if needle_owned.is_empty() {
                                        Vec::new()
                                    } else {
                                        let full_line: String =
                                            row.spans.iter().map(|s| s.text.as_str()).collect();
                                        find_search_match_cols(&full_line, &needle_owned)
                                    };
                                    let mut col_cursor = 0usize;
                                    let ff = font_family.clone();

                                    let mut seg_elements = Vec::new();
                                    for span in row.spans {
                                        let span_chars = span.text.chars().count();
                                        let span_start = col_cursor;
                                        col_cursor += span_chars;

                                        let fg = ansi_to_hsla(span.fg, true);
                                        let bg = ansi_to_hsla(span.bg, false);
                                        let has_explicit_bg = span.bg != TerminalColor::Default;

                                        let segments = if span.is_cursor
                                            || (row_sel.is_none() && search_cols.is_empty())
                                        {
                                            vec![(span.text, false, false)]
                                        } else {
                                            slice_span_by_highlights(
                                                &span.text,
                                                span_start,
                                                row_sel,
                                                &search_cols,
                                            )
                                        };

                                        for (seg_text, is_selected, is_search_hit) in segments {
                                            let mut cell = div()
                                                .h(px(cell_h))
                                                .flex()
                                                .items_center()
                                                .whitespace_nowrap();

                                            if span.is_cursor {
                                                if pane_focused {
                                                    cell = cell.bg(accent()).text_color(bg_canvas());
                                                } else {
                                                    cell = cell
                                                        .border_1()
                                                        .border_color(accent())
                                                        .text_color(fg);
                                                }
                                            } else if is_search_hit {
                                                cell = cell
                                                    .bg(warning())
                                                    .text_color(bg_canvas());
                                            } else if is_selected {
                                                cell = cell
                                                    .bg(accent_bg())
                                                    .text_color(text_primary());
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
                                            seg_elements.push(cell.child(SharedString::from(seg_text)));
                                        }
                                    }

                                    h_flex()
                                        .h(px(cell_h))
                                        .w_full()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .font_family(ff)
                                        .text_size(px(term_font_px))
                                        .children(seg_elements)
                                })),
                        ),
                )
                .into_any_element()
        };

        let split_tab = self
            .split_terminal
            .filter(|&six| Some(six) != active_ix)
            .and_then(|six| self.terminals.get(six).cloned().map(|t| (six, t)));

        let search_bar = if self.term_search_open {
            let match_count = if search_query_lower.is_empty() {
                0usize
            } else {
                active_tab
                    .as_ref()
                    .map(|t| {
                        t.session
                            .visible_plain_text()
                            .lines()
                            .map(|l| find_search_match_cols(l, &search_query_lower).len())
                            .sum()
                    })
                    .unwrap_or(0)
            };
            Some(
                h_flex()
                    .px_2p5()
                    .py_1()
                    .gap_2()
                    .bg(bg_elevated())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .child(
                        div()
                            .w(px(240.))
                            .child(Input::new(&self.term_search_input).small().cleanable(true)),
                    )
                    .child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child(SharedString::from(if search_query_lower.is_empty() {
                                "Type to highlight terminal output".to_string()
                            } else {
                                format!("{match_count} match(es) visible")
                            })),
                    )
                    .child(
                        Button::new("term-search-close")
                            .ghost()
                            .small()
                            .icon(LucideIcon::X)
                            .tooltip("Close Search")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.term_search_open = false;
                                this.terminal_focus.focus(window, cx);
                                cx.notify();
                            })),
                    ),
            )
        } else {
            None
        };

        let body = if let (Some(aix), Some(tab)) = (active_ix, active_tab) {
            let left = render_pane(aix, tab, true, self.term_selection, &search_query_lower, cx);
            if let Some((six, right_tab)) = split_tab {
                let right = render_pane(six, right_tab, false, None, &search_query_lower, cx);
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(left)
                    .child(div().w(px(1.)).h_full().bg(border_subtle()))
                    .child(right)
                    .into_any_element()
            } else {
                left
            }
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

        let terminal_sidebar = if show_term_sidebar && !self.terminals.is_empty() {
            Some(
                h_flex()
                    .h_full()
                    .flex_shrink_0()
                    .child(div().w(px(1.)).h_full().bg(border_subtle()))
                    .child(
                        v_flex()
                            .w(px(192.))
                            .h_full()
                            .bg(bg_rail())
                            .child(
                                h_flex()
                                    .h(px(28.))
                                    .px_2()
                                    .border_b_1()
                                    .border_color(border_subtle())
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_badge())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_muted())
                                            .child(SharedString::from(format!(
                                                "TERMINALS ({term_count})"
                                            ))),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_0p5()
                                            .items_center()
                                            .child(
                                                Button::new("term-sb-new")
                                                    .ghost()
                                                    .small()
                                                    .icon(Icon::new(LucideIcon::Plus).size(icon_xs()))
                                                    .tooltip("New Terminal")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.spawn_terminal_tab(None, window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("term-sb-folder")
                                                    .ghost()
                                                    .small()
                                                    .icon(
                                                        Icon::new(LucideIcon::FolderOpen)
                                                            .size(icon_xs()),
                                                    )
                                                    .tooltip("New Terminal in Folder / Repo")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.overlay_selected_index = 0;
                                                        this.overlay =
                                                            OverlayMode::TerminalFolderPicker;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("term-sidebar-list")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .p_1()
                                    .child(v_flex().w_full().gap_0p5().children(
                                        tab_meta.into_iter().enumerate().map(
                                            |(ix, (labels, is_active, is_split, is_exited))| {
                                                let status_color = if is_exited {
                                                    danger()
                                                } else if is_active {
                                                    accent()
                                                } else if is_split {
                                                    info()
                                                } else {
                                                    text_muted()
                                                };
                                                h_flex()
                                                    .id(("term-sb-row", ix))
                                                    .w_full()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .px_1p5()
                                                    .py_1()
                                                    .gap_1p5()
                                                    .rounded(px(5.))
                                                    .items_center()
                                                    .justify_between()
                                                    .cursor_pointer()
                                                    .border_l_2()
                                                    .border_color(if is_active {
                                                        accent()
                                                    } else if is_split {
                                                        info()
                                                    } else {
                                                        gpui_kit::transparent_black()
                                                    })
                                                    .bg(if is_active {
                                                        bg_elevated()
                                                    } else {
                                                        bg_rail()
                                                    })
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_mouse_down(
                                                        MouseButton::Middle,
                                                        cx.listener(move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.close_terminal_tab(ix, window, cx);
                                                        }),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            if this.split_terminal == Some(ix) {
                                                                this.split_terminal =
                                                                    this.active_terminal;
                                                            }
                                                            this.active_terminal = Some(ix);
                                                            this.term_selection = None;
                                                            this.terminal_focus.focus(window, cx);
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child(
                                                        h_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .overflow_hidden()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                Icon::new(LucideIcon::Terminal)
                                                                    .size(icon_xs())
                                                                    .text_color(status_color),
                                                            )
                                                            .child(
                                                                v_flex()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .overflow_hidden()
                                                                    .child(
                                                                        div()
                                                                            .w_full()
                                                                            .min_w_0()
                                                                            .overflow_hidden()
                                                                            .text_size(text_meta())
                                                                            .font_weight(if is_active {
                                                                                gpui_kit::FontWeight::MEDIUM
                                                                            } else {
                                                                                gpui_kit::FontWeight::NORMAL
                                                                            })
                                                                            .text_color(if is_active {
                                                                                text_primary()
                                                                            } else {
                                                                                text_secondary()
                                                                            })
                                                                            .truncate()
                                                                            .child(SharedString::from(
                                                                                labels.primary,
                                                                            )),
                                                                    )
                                                                    .when_some(labels.folder_hint, |el, folder| {
                                                                        el.child(
                                                                            div()
                                                                                .w_full()
                                                                                .min_w_0()
                                                                                .overflow_hidden()
                                                                                .text_size(text_badge())
                                                                                .text_color(text_muted())
                                                                                .truncate()
                                                                                .child(SharedString::from(folder)),
                                                                        )
                                                                    }),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_0p5()
                                                            .items_center()
                                                            .flex_shrink_0()
                                                            .child(
                                                                div()
                                                                    .text_size(text_badge())
                                                                    .text_color(if is_exited {
                                                                        danger()
                                                                    } else if is_split {
                                                                        info()
                                                                    } else {
                                                                        text_muted()
                                                                    })
                                                                    .whitespace_nowrap()
                                                                    .child(SharedString::from(
                                                                        if is_exited {
                                                                            "exit".to_string()
                                                                        } else {
                                                                            labels.shell_tag
                                                                        },
                                                                    )),
                                                            )
                                                            .when(!is_active, |el| {
                                                                el.child(
                                                                    Button::new((
                                                                        "term-sb-split",
                                                                        ix,
                                                                    ))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(
                                                                        Icon::new(
                                                                            LucideIcon::Columns2,
                                                                        )
                                                                        .size(icon_xs())
                                                                        .text_color(if is_split {
                                                                            info()
                                                                        } else {
                                                                            text_muted()
                                                                        }),
                                                                    )
                                                                    .tooltip(if is_split {
                                                                        "Unsplit this terminal"
                                                                    } else {
                                                                        "View side-by-side with active terminal"
                                                                    })
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            cx.stop_propagation();
                                                                            if this.split_terminal
                                                                                == Some(ix)
                                                                            {
                                                                                this.split_terminal =
                                                                                    None;
                                                                            } else {
                                                                                this.split_terminal =
                                                                                    Some(ix);
                                                                            }
                                                                            this.terminal_focus
                                                                                .focus(window, cx);
                                                                            cx.notify();
                                                                        },
                                                                    )),
                                                                )
                                                            })
                                                            .child(
                                                                Button::new(("term-sb-close", ix))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(
                                                                        Icon::new(LucideIcon::X)
                                                                            .size(icon_xs()),
                                                                    )
                                                                    .tooltip("Kill terminal")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            cx.stop_propagation();
                                                                            this.close_terminal_tab(
                                                                                ix, window, cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            ),
                                                    )
                                            },
                                        ),
                                    )),
                            ),
                    ),
            )
        } else {
            None
        };

        v_flex()
            .size_full()
            .bg(bg_canvas())
            .child(header)
            .when_some(search_bar, |el, bar| el.child(bar))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(div().flex_1().min_w_0().min_h_0().h_full().child(body))
                    .when_some(terminal_sidebar, |el, sb| el.child(sb)),
            )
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
                        .key_context("Terminal")
                        .track_focus(&self.jobs_focus)
                        .on_action(cx.listener({
                            let jid = jid_keys.clone();
                            move |_, _: &TerminalTabKey, _, cx| {
                                if let Some(session) =
                                    tylos_terminal::AgentJobRegistry::global().get_session(&jid)
                                {
                                    session.write_bytes(b"\t");
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }
                        }))
                        .on_action(cx.listener({
                            let jid = jid_keys.clone();
                            move |_, _: &TerminalBackTabKey, _, cx| {
                                if let Some(session) =
                                    tylos_terminal::AgentJobRegistry::global().get_session(&jid)
                                {
                                    session.write_bytes(b"\x1b[Z");
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }
                        }))
                        .on_action(cx.listener({
                            let jid = jid_keys.clone();
                            move |_, _: &TerminalInterruptOrCopy, _, cx| {
                                if let Some(session) =
                                    tylos_terminal::AgentJobRegistry::global().get_session(&jid)
                                {
                                    session.write_bytes(b"\x03");
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }
                        }))
                        .on_action(cx.listener({
                            let jid = jid_keys.clone();
                            move |this, _: &TerminalEscapeKey, _, cx| {
                                if this.overlay != OverlayMode::None {
                                    cx.propagate();
                                } else if let Some(session) =
                                    tylos_terminal::AgentJobRegistry::global().get_session(&jid)
                                {
                                    session.write_bytes(b"\x1b");
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }
                        }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_terminal_span_at_exact_selection_and_search_bounds() {
        let segs = slice_span_by_highlights("hello world", 10, Some((12, 17)), &[(16, 21)]);
        // 10..12 "he" (none), 12..16 "llo " (sel), 16..17 "w" (sel+hit), 17..21 "orld" (hit)
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[0], ("he".to_string(), false, false));
        assert_eq!(segs[1], ("llo ".to_string(), true, false));
        assert_eq!(segs[2], ("w".to_string(), true, true));
        assert_eq!(segs[3], ("orld".to_string(), false, true));
    }

    #[test]
    fn detects_http_url_at_cursor_column() {
        let line = "Server listening at https://example.com/docs/api. (ready)";
        assert_eq!(
            detect_url_at_col(line, 24).as_deref(),
            Some("https://example.com/docs/api")
        );
        assert_eq!(detect_url_at_col(line, 2), None);
    }

    #[test]
    fn cycles_shell_profiles_cleanly() {
        let first = next_shell_profile_id("default");
        assert_ne!(first, "default");
        assert!(!shell_profile_label(first).is_empty());
    }

    #[test]
    fn formats_terminal_titles_without_raw_system_binary_paths() {
        let cwd = Path::new(r"D:\VAA\Source\vaa-hr-be");

        // Windows PowerShell OSC binary path collapses cleanly to folder + PS tag.
        let ps = format_terminal_display_labels(
            Some(r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe"),
            "powershell.exe",
            cwd,
        );
        assert_eq!(ps.primary, "vaa-hr-be");
        assert_eq!(ps.shell_tag, "PS");

        // Elevated Administrator PowerShell path stays short and informative.
        let admin_ps = format_terminal_display_labels(
            Some(r"Administrator: C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe"),
            "powershell.exe",
            cwd,
        );
        assert_eq!(admin_ps.primary, "Admin · vaa-hr-be");
        assert_eq!(admin_ps.shell_tag, "PS");

        // Running command in OSC title is preserved cleanly; leading binary path is shortened.
        let running = format_terminal_display_labels(
            Some(r"C:\nvm4w\nodejs\node.exe server.js"),
            "pwsh.exe",
            cwd,
        );
        assert_eq!(running.primary, "node server.js");
        assert_eq!(running.shell_tag, "pwsh");

        // Empty OSC title falls back to folder name + shell tag.
        let wsl = format_terminal_display_labels(None, "wsl.exe", cwd);
        assert_eq!(wsl.primary, "vaa-hr-be");
        assert_eq!(wsl.shell_tag, "WSL");

        // POSIX paths & Unix shells format cleanly cross-platform.
        let posix_cwd = Path::new("/Users/dev/vaa-hr-be");
        let zsh = format_terminal_display_labels(Some("/bin/zsh"), "zsh", posix_cwd);
        assert_eq!(zsh.primary, "vaa-hr-be");
        assert_eq!(zsh.shell_tag, "zsh");
    }
}
