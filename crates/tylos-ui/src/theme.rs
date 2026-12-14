//! Tylos dynamic color theme palettes (Obsidian, Midnight, Nord, Light, and Extensions)
//! and Git status color helpers.

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Image, ImageFormat, rgb};
use std::sync::{Arc, OnceLock, RwLock};
use tylos_debug::CustomThemeDef;
use tylos_git::FileStatus;
use tylos_workspace::ThemePreset;

/// Returns Tylos's optimized transparent PNG logo decoded once from embedded bytes.
pub fn tylos_logo_image() -> Arc<Image> {
    static LOGO: OnceLock<Arc<Image>> = OnceLock::new();
    LOGO.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/tylos-logo.png").to_vec(),
        ))
    })
    .clone()
}

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub is_light: bool,
    pub bg_canvas: u32,
    pub bg_rail: u32,
    pub bg_sidebar: u32,
    pub bg_surface: u32,
    pub bg_elevated: u32,
    pub bg_active_tab: u32,
    pub border_subtle: u32,
    pub border_strong: u32,
    pub text_primary: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub accent: u32,
    pub accent_bg: u32,
    pub primary_btn: u32,
    pub primary_btn_hover: u32,
    pub primary_btn_active: u32,
    pub primary_btn_fg: u32,
    pub secondary_btn: u32,
    pub secondary_btn_hover: u32,
    pub input_bg: u32,
    pub success: u32,
    pub warning: u32,
    pub danger: u32,
    pub info: u32,
}

/// Precision neutral graphite dark theme (inspired by Zed, Cursor & Linear — zero navy/indigo cast).
pub const fn obsidian_palette() -> ThemePalette {
    ThemePalette {
        is_light: false,
        bg_canvas: 0x0E0E10,
        bg_rail: 0x131315,
        bg_sidebar: 0x151518,
        bg_surface: 0x1B1B1E,
        bg_elevated: 0x242429,
        bg_active_tab: 0x0E0E10,
        border_subtle: 0x25252A,
        border_strong: 0x36363D,
        text_primary: 0xEFEFF1,
        text_secondary: 0xA8A8B2,
        text_muted: 0x7E7E88,
        accent: 0x8BA8D6,
        accent_bg: 0x1E232C,
        primary_btn: 0xECECEF,
        primary_btn_hover: 0xFFFFFF,
        primary_btn_active: 0xD4D4D8,
        primary_btn_fg: 0x0E0E10,
        secondary_btn: 0x1E1E22,
        secondary_btn_hover: 0x28282E,
        input_bg: 0x141417,
        success: 0x4EC98B,
        warning: 0xE2B154,
        danger: 0xE36868,
        info: 0x7CA7E8,
    }
}

/// Deep OLED true-black theme with warm bronze-amber signal accent.
pub const fn midnight_palette() -> ThemePalette {
    ThemePalette {
        is_light: false,
        bg_canvas: 0x080809,
        bg_rail: 0x0C0C0E,
        bg_sidebar: 0x101012,
        bg_surface: 0x17171A,
        bg_elevated: 0x212126,
        bg_active_tab: 0x080809,
        border_subtle: 0x222227,
        border_strong: 0x33333A,
        text_primary: 0xF3F3F5,
        text_secondary: 0xA6A6B0,
        text_muted: 0x7A7A84,
        accent: 0xD8A76E,
        accent_bg: 0x241E17,
        primary_btn: 0xF2F2F4,
        primary_btn_hover: 0xFFFFFF,
        primary_btn_active: 0xD8D8DC,
        primary_btn_fg: 0x080809,
        secondary_btn: 0x1B1B1F,
        secondary_btn_hover: 0x26262C,
        input_bg: 0x121215,
        success: 0x4EC98B,
        warning: 0xE2B154,
        danger: 0xE36868,
        info: 0x7CA7E8,
    }
}

pub const fn nord_palette() -> ThemePalette {
    ThemePalette {
        is_light: false,
        bg_canvas: 0x2E3440,
        bg_rail: 0x242933,
        bg_sidebar: 0x272C36,
        bg_surface: 0x323946,
        bg_elevated: 0x3B4252,
        bg_active_tab: 0x2E3440,
        border_subtle: 0x3B4252,
        border_strong: 0x4C566A,
        text_primary: 0xECEFF4,
        text_secondary: 0xD8DEE9,
        text_muted: 0x95A2B7,
        accent: 0x88C0D0,
        accent_bg: 0x2E404D,
        primary_btn: 0x5E81AC,
        primary_btn_hover: 0x81A1C1,
        primary_btn_active: 0x4C6B91,
        primary_btn_fg: 0xF8FAFC,
        secondary_btn: 0x3B4252,
        secondary_btn_hover: 0x434C5E,
        input_bg: 0x3B4252,
        success: 0xA3BE8C,
        warning: 0xEBCB8B,
        danger: 0xBF616A,
        info: 0x81A1C1,
    }
}

/// Crisp neutral paper light theme (Zed One Light / Linear Light).
pub const fn light_palette() -> ThemePalette {
    ThemePalette {
        is_light: true,
        bg_canvas: 0xFFFFFF,
        bg_rail: 0xF5F5F6,
        bg_sidebar: 0xF8F8F9,
        bg_surface: 0xFFFFFF,
        bg_elevated: 0xEAEAEF,
        bg_active_tab: 0xFFFFFF,
        border_subtle: 0xE6E6EA,
        border_strong: 0xCFCFD6,
        text_primary: 0x111113,
        text_secondary: 0x4E4E56,
        text_muted: 0x6E6E78,
        accent: 0x2D5F9A,
        accent_bg: 0xEBF1F8,
        primary_btn: 0x18181B,
        primary_btn_hover: 0x27272A,
        primary_btn_active: 0x09090B,
        primary_btn_fg: 0xFAFAFA,
        secondary_btn: 0xF2F2F4,
        secondary_btn_hover: 0xE6E6EA,
        input_bg: 0xF5F5F7,
        success: 0x1F7A4C,
        warning: 0xB47412,
        danger: 0xC43235,
        info: 0x2D5F9A,
    }
}

fn parse_hex_color(raw: Option<&String>, fallback: u32) -> u32 {
    let Some(s) = raw else {
        return fallback;
    };
    let clean = s.trim().trim_start_matches('#');
    u32::from_str_radix(clean, 16).unwrap_or(fallback)
}

pub fn palette_from_custom(def: &CustomThemeDef) -> ThemePalette {
    let mut base = if def.is_light {
        light_palette()
    } else {
        obsidian_palette()
    };
    base.bg_canvas = parse_hex_color(def.bg_canvas.as_ref(), base.bg_canvas);
    base.bg_rail = parse_hex_color(def.bg_rail.as_ref(), base.bg_rail);
    base.bg_sidebar = parse_hex_color(def.bg_sidebar.as_ref(), base.bg_sidebar);
    base.bg_surface = parse_hex_color(def.bg_surface.as_ref(), base.bg_surface);
    base.bg_elevated = parse_hex_color(def.bg_elevated.as_ref(), base.bg_elevated);
    base.border_subtle = parse_hex_color(def.border_subtle.as_ref(), base.border_subtle);
    base.border_strong = parse_hex_color(def.border_strong.as_ref(), base.border_strong);
    base.text_primary = parse_hex_color(def.text_primary.as_ref(), base.text_primary);
    base.text_secondary = parse_hex_color(def.text_secondary.as_ref(), base.text_secondary);
    base.text_muted = parse_hex_color(def.text_muted.as_ref(), base.text_muted);
    base.accent = parse_hex_color(def.accent.as_ref(), base.accent);
    base
}

fn palette_lock() -> &'static RwLock<ThemePalette> {
    static PALETTE: OnceLock<RwLock<ThemePalette>> = OnceLock::new();
    PALETTE.get_or_init(|| RwLock::new(obsidian_palette()))
}

fn current_palette() -> ThemePalette {
    palette_lock()
        .read()
        .map(|g| *g)
        .unwrap_or_else(|_| obsidian_palette())
}

/// Applies the requested `ThemePreset` (or extension custom theme) onto the active palette
/// and updates `gpui-component`'s underlying `Theme`.
pub fn apply_theme(preset: &ThemePreset, custom_themes: &[CustomThemeDef], cx: &mut App) {
    let palette = match preset {
        ThemePreset::Obsidian => obsidian_palette(),
        ThemePreset::Midnight => midnight_palette(),
        ThemePreset::Nord => nord_palette(),
        ThemePreset::Light => light_palette(),
        ThemePreset::Custom(name) => custom_themes
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
            .map(palette_from_custom)
            .unwrap_or_else(obsidian_palette),
    };

    if let Ok(mut guard) = palette_lock().write() {
        *guard = palette;
    }

    Theme::change(
        if palette.is_light {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        },
        None,
        cx,
    );

    Theme::update(cx, |theme| {
        let colors = &mut theme.colors;
        colors.background = rgb(palette.bg_canvas).into();
        colors.foreground = rgb(palette.text_primary).into();
        colors.muted = rgb(palette.bg_surface).into();
        colors.muted_foreground = rgb(palette.text_muted).into();
        colors.border = rgb(palette.border_subtle).into();
        colors.input = rgb(palette.input_bg).into();
        colors.caret = rgb(palette.accent).into();
        colors.popover = rgb(palette.bg_surface).into();
        colors.popover_foreground = rgb(palette.text_primary).into();
        colors.list = rgb(palette.bg_sidebar).into();
        colors.list_hover = rgb(palette.bg_elevated).into();
        colors.list_active = rgb(palette.accent_bg).into();
        colors.list_active_border = rgb(palette.accent).into();

        colors.primary = rgb(palette.primary_btn).into();
        colors.primary_hover = rgb(palette.primary_btn_hover).into();
        colors.primary_active = rgb(palette.primary_btn_active).into();
        colors.primary_foreground = rgb(palette.primary_btn_fg).into();

        let btn_fg: Hsla = if palette.is_light {
            rgb(palette.text_primary).into()
        } else {
            rgb(0xD8D8DF).into()
        };
        colors.button = rgb(palette.secondary_btn).into();
        colors.button_hover = rgb(palette.secondary_btn_hover).into();
        colors.button_active = rgb(palette.bg_rail).into();
        colors.button_foreground = btn_fg;

        colors.button_primary = rgb(palette.primary_btn).into();
        colors.button_primary_hover = rgb(palette.primary_btn_hover).into();
        colors.button_primary_active = rgb(palette.primary_btn_active).into();
        colors.button_primary_foreground = rgb(palette.primary_btn_fg).into();

        colors.secondary = rgb(palette.secondary_btn).into();
        colors.secondary_hover = rgb(palette.secondary_btn_hover).into();
        colors.secondary_active = rgb(palette.bg_rail).into();
        colors.secondary_foreground = btn_fg;

        colors.button_secondary = rgb(palette.secondary_btn).into();
        colors.button_secondary_hover = rgb(palette.secondary_btn_hover).into();
        colors.button_secondary_active = rgb(palette.bg_rail).into();
        colors.button_secondary_foreground = btn_fg;

        colors.title_bar = rgb(palette.bg_rail).into();
        colors.title_bar_border = rgb(palette.border_subtle).into();
        colors.status_bar = rgb(palette.bg_rail).into();
        colors.status_bar_border = rgb(palette.border_subtle).into();
        colors.ring = rgb(palette.accent).into();
        colors.accent = rgb(palette.bg_elevated).into();
        colors.accent_foreground = rgb(palette.text_primary).into();
        colors.tab_bar = rgb(palette.bg_rail).into();
        colors.tab_active = rgb(palette.bg_active_tab).into();
        colors.tab_active_foreground = rgb(palette.text_primary).into();
        colors.tab_foreground = rgb(palette.text_secondary).into();
    });
}

/// Applies Tylos's default Obsidian dark palette over `gpui-component`.
pub fn apply_obsidian_theme(cx: &mut App) {
    apply_theme(&ThemePreset::Obsidian, &[], cx);
}

pub fn bg_canvas() -> Hsla {
    rgb(current_palette().bg_canvas).into()
}

pub fn bg_rail() -> Hsla {
    rgb(current_palette().bg_rail).into()
}

pub fn bg_sidebar() -> Hsla {
    rgb(current_palette().bg_sidebar).into()
}

pub fn bg_surface() -> Hsla {
    rgb(current_palette().bg_surface).into()
}

pub fn bg_elevated() -> Hsla {
    rgb(current_palette().bg_elevated).into()
}

pub fn bg_active_tab() -> Hsla {
    rgb(current_palette().bg_active_tab).into()
}

pub fn border_subtle() -> Hsla {
    rgb(current_palette().border_subtle).into()
}

pub fn border_strong() -> Hsla {
    rgb(current_palette().border_strong).into()
}

pub fn text_primary() -> Hsla {
    rgb(current_palette().text_primary).into()
}

pub fn text_secondary() -> Hsla {
    rgb(current_palette().text_secondary).into()
}

pub fn text_muted() -> Hsla {
    rgb(current_palette().text_muted).into()
}

pub fn accent() -> Hsla {
    rgb(current_palette().accent).into()
}

pub fn accent_bg() -> Hsla {
    rgb(current_palette().accent_bg).into()
}

pub fn success() -> Hsla {
    rgb(current_palette().success).into()
}

pub fn warning() -> Hsla {
    rgb(current_palette().warning).into()
}

pub fn danger() -> Hsla {
    rgb(current_palette().danger).into()
}

pub fn info() -> Hsla {
    rgb(current_palette().info).into()
}

pub fn is_light_theme() -> bool {
    current_palette().is_light
}

/// Maps a filename or extension to an appropriate icon and subtle syntax-inspired tint.
pub fn file_icon_and_color(filename: &str) -> (LucideIcon, Hsla) {
    let lower = filename.trim().to_ascii_lowercase();
    let ext = lower
        .rsplit_once('.')
        .map(|(_, e)| e)
        .unwrap_or(lower.as_str());

    if lower == "dockerfile" || lower.starts_with("dockerfile.") {
        return (LucideIcon::FileCog, rgb(0x38BDF8).into());
    }
    if lower == "cargo.lock" || lower == "package-lock.json" || lower == "yarn.lock" || lower == "pnpm-lock.yaml" {
        return (LucideIcon::FileCog, text_muted());
    }

    match ext {
        "rs" => (LucideIcon::FileCode, rgb(0xE58A54).into()),
        "ts" | "tsx" | "mts" | "cts" => (LucideIcon::FileCode, rgb(0x5EA4F7).into()),
        "js" | "jsx" | "mjs" | "cjs" => (LucideIcon::FileCode, rgb(0xEAB308).into()),
        "py" | "pyw" => (LucideIcon::FileCode, rgb(0x60A5FA).into()),
        "go" => (LucideIcon::FileCode, rgb(0x38BDF8).into()),
        "html" | "htm" | "svelte" | "astro" | "vue" => (LucideIcon::FileCode, rgb(0xF97316).into()),
        "css" | "scss" | "sass" | "less" => (LucideIcon::FileCode, rgb(0xA78BFA).into()),
        "c" | "cpp" | "cc" | "h" | "hpp" | "cs" | "java" | "kt" | "swift" | "zig" | "php" | "rb" | "lua" => {
            (LucideIcon::FileCode, rgb(0x7C9CFF).into())
        }
        "json" | "jsonc" | "json5" => (LucideIcon::FileBraces, rgb(0xFBBF24).into()),
        "yaml" | "yml" | "toml" | "ini" | "conf" | "env" => {
            (LucideIcon::FileCog, rgb(0x56D4DD).into())
        }
        "md" | "mdx" | "txt" | "rst" => (LucideIcon::FileText, rgb(0x93A8FF).into()),
        "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" => {
            (LucideIcon::FileTerminal, rgb(0x34D399).into())
        }
        "png" | "jpg" | "jpeg" | "svg" | "gif" | "webp" | "ico" => {
            (LucideIcon::FileImage, rgb(0xC084FC).into())
        }
        "lock" | "gitignore" | "gitattributes" | "dockerignore" | "editorconfig" => {
            (LucideIcon::FileCog, text_muted())
        }
        _ => (LucideIcon::File, text_secondary()),
    }
}

/// Maps a Git `FileStatus` to an unmistakable status color.
pub fn git_status_color(status: FileStatus) -> Hsla {
    match status {
        FileStatus::Modified => warning(),
        FileStatus::Added => success(),
        FileStatus::Deleted => danger(),
        FileStatus::Renamed => info(),
        FileStatus::Untracked => rgb(0x56D4DD).into(),
        FileStatus::Conflicted => rgb(0xFF7B72).into(),
    }
}

/// Returns a compact single-character Git status badge (`M`, `A`, `D`, `R`, `U`, `!`).
pub fn git_status_letter(status: FileStatus) -> &'static str {
    match status {
        FileStatus::Modified => "M",
        FileStatus::Added => "A",
        FileStatus::Deleted => "D",
        FileStatus::Renamed => "R",
        FileStatus::Untracked => "U",
        FileStatus::Conflicted => "!",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_file_icons_and_git_letters() {
        assert_eq!(file_icon_and_color("main.rs").0, LucideIcon::FileCode);
        assert_eq!(file_icon_and_color("package.json").0, LucideIcon::FileBraces);
        assert_eq!(file_icon_and_color("Cargo.toml").0, LucideIcon::FileCog);
        assert_eq!(file_icon_and_color("README.md").0, LucideIcon::FileText);
        assert_eq!(file_icon_and_color("build.ps1").0, LucideIcon::FileTerminal);
        assert_eq!(file_icon_and_color("logo.png").0, LucideIcon::FileImage);
        assert_eq!(file_icon_and_color("unknown.bin").0, LucideIcon::File);

        assert_eq!(git_status_letter(FileStatus::Modified), "M");
        assert_eq!(git_status_letter(FileStatus::Added), "A");
        assert_eq!(git_status_letter(FileStatus::Deleted), "D");
        assert_eq!(git_status_letter(FileStatus::Renamed), "R");
        assert_eq!(git_status_letter(FileStatus::Untracked), "U");
        assert_eq!(git_status_letter(FileStatus::Conflicted), "!");
    }
}
