//! Tylos dynamic color theme palettes (Obsidian, Midnight, Nord, Light, and Extensions),
//! WCAG-verified readability contrast, global UI scale tokens, safe font resolution,
//! and Git status color helpers.

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Image, ImageFormat, Pixels, Rems, SharedString, font, px, rems, rgb};
use std::sync::{Arc, OnceLock, RwLock};
use tylos_debug::CustomThemeDef;
use tylos_git::FileStatus;
use tylos_workspace::{DEFAULT_UI_SCALE, MAX_UI_SCALE, MIN_UI_SCALE, ThemePreset, TylosSettings};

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
/// Every text tier meets WCAG AA contrast (>= 4.5:1) against all canvas, sidebar, surface, and elevated layers.
pub const fn obsidian_palette() -> ThemePalette {
    ThemePalette {
        is_light: false,
        bg_canvas: 0x0E0E10,
        bg_rail: 0x131316,
        bg_sidebar: 0x151519,
        bg_surface: 0x1C1C21,
        bg_elevated: 0x25252C,
        bg_active_tab: 0x0E0E10,
        border_subtle: 0x2A2A32,
        border_strong: 0x3E3E48,
        text_primary: 0xF4F4F6,
        text_secondary: 0xC6C6D0,
        text_muted: 0x9E9EA9,
        accent: 0x93B4E8,
        accent_bg: 0x1E2530,
        primary_btn: 0xF0F0F3,
        primary_btn_hover: 0xFFFFFF,
        primary_btn_active: 0xD8D8DE,
        primary_btn_fg: 0x0E0E10,
        secondary_btn: 0x212127,
        secondary_btn_hover: 0x2C2C34,
        input_bg: 0x141418,
        success: 0x56D394,
        warning: 0xEAB95C,
        danger: 0xEB7272,
        info: 0x84B0F0,
    }
}

/// Deep OLED-inspired dark theme with warm bronze-amber signal accent and high-legibility typography.
pub const fn midnight_palette() -> ThemePalette {
    ThemePalette {
        is_light: false,
        bg_canvas: 0x0A0A0C,
        bg_rail: 0x0F0F12,
        bg_sidebar: 0x121216,
        bg_surface: 0x19191E,
        bg_elevated: 0x23232A,
        bg_active_tab: 0x0A0A0C,
        border_subtle: 0x26262F,
        border_strong: 0x3B3B46,
        text_primary: 0xF5F5F8,
        text_secondary: 0xC8C8D2,
        text_muted: 0x9F9FAB,
        accent: 0xE2B278,
        accent_bg: 0x272018,
        primary_btn: 0xF4F4F6,
        primary_btn_hover: 0xFFFFFF,
        primary_btn_active: 0xDCDCE2,
        primary_btn_fg: 0x0A0A0C,
        secondary_btn: 0x1E1E24,
        secondary_btn_hover: 0x2A2A32,
        input_bg: 0x121216,
        success: 0x56D394,
        warning: 0xEAB95C,
        danger: 0xEB7272,
        info: 0x84B0F0,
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
        border_subtle: 0x41495B,
        border_strong: 0x545F75,
        text_primary: 0xF2F5F9,
        text_secondary: 0xDCE2EC,
        text_muted: 0xB2BDCE,
        accent: 0x8EC7D8,
        accent_bg: 0x2E4250,
        primary_btn: 0x486A94,
        primary_btn_hover: 0x5477A3,
        primary_btn_active: 0x3D5B80,
        primary_btn_fg: 0xF8FAFC,
        secondary_btn: 0x3B4252,
        secondary_btn_hover: 0x465064,
        input_bg: 0x384050,
        success: 0xA8C691,
        warning: 0xEED091,
        danger: 0xCF6E77,
        info: 0x88AED0,
    }
}

/// Crisp neutral paper light theme (Zed One Light / Linear Light) with AA-compliant muted inks.
pub const fn light_palette() -> ThemePalette {
    ThemePalette {
        is_light: true,
        bg_canvas: 0xFFFFFF,
        bg_rail: 0xF4F4F6,
        bg_sidebar: 0xF7F7F9,
        bg_surface: 0xFFFFFF,
        bg_elevated: 0xEAEAEF,
        bg_active_tab: 0xFFFFFF,
        border_subtle: 0xDFDFE6,
        border_strong: 0xC6C6D0,
        text_primary: 0x111114,
        text_secondary: 0x3B3B44,
        text_muted: 0x565660,
        accent: 0x255794,
        accent_bg: 0xE7EFF9,
        primary_btn: 0x18181B,
        primary_btn_hover: 0x27272A,
        primary_btn_active: 0x09090B,
        primary_btn_fg: 0xFAFAFA,
        secondary_btn: 0xF0F0F3,
        secondary_btn_hover: 0xE4E4EA,
        input_bg: 0xF4F4F7,
        success: 0x1B7045,
        warning: 0x9C620C,
        danger: 0xBA2A2E,
        info: 0x255794,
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

fn ui_scale_lock() -> &'static RwLock<f32> {
    static UI_SCALE: OnceLock<RwLock<f32>> = OnceLock::new();
    UI_SCALE.get_or_init(|| RwLock::new(DEFAULT_UI_SCALE))
}

fn mono_font_lock() -> &'static RwLock<SharedString> {
    static MONO_FONT: OnceLock<RwLock<SharedString>> = OnceLock::new();
    MONO_FONT.get_or_init(|| {
        let initial: SharedString = if cfg!(target_os = "macos") {
            "Menlo".into()
        } else if cfg!(target_os = "windows") {
            "Consolas".into()
        } else {
            "DejaVu Sans Mono".into()
        };
        RwLock::new(initial)
    })
}

/// Active global UI scale multiplier (`0.85..=1.50`, default `1.0`).
pub fn ui_scale() -> f32 {
    ui_scale_lock()
        .read()
        .map(|g| *g)
        .unwrap_or(DEFAULT_UI_SCALE)
}

/// Scales a logical pixel dimension (e.g., resizable panel widths) by the active `ui_scale()`.
pub fn scaled_px(base: f32) -> Pixels {
    px((base * ui_scale()).round())
}

/// Active resolved monospace font family installed on this machine.
pub fn mono_font_family() -> SharedString {
    mono_font_lock()
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "Consolas".into())
}

// =============================================================================
// Semantic Typography & Icon Scale Tokens (rem-based, auto-scaling with UI Zoom)
// At ui_scale = 1.0 (1rem = 16px):
//   text_badge()   = 12.0px  (absolute floor: badges, chips, kbd shortcuts)
//   text_meta()    = 13.0px  (status bar, breadcrumbs, paths, timestamps, headers)
//   text_body()    = 14.0px  (primary UI body: tree rows, tabs, lists, forms, chat)
//   text_prose()   = 15.0px  (long-form reading & AI markdown responses)
//   text_heading() = 16.0px  (modal titles, prominent section titles)
//   text_display() = 22.0px  (brand wordmark / hero headers)
// =============================================================================

pub const fn text_badge() -> Rems {
    rems(0.75)
}

pub const fn text_meta() -> Rems {
    rems(0.8125)
}

pub const fn text_body() -> Rems {
    rems(0.875)
}

pub const fn text_prose() -> Rems {
    rems(0.9375)
}

pub const fn text_heading() -> Rems {
    rems(1.0)
}

pub const fn text_display() -> Rems {
    rems(1.375)
}

pub const fn icon_xs() -> Rems {
    rems(0.8125)
}

pub const fn icon_sm() -> Rems {
    rems(0.9375)
}

pub const fn icon_md() -> Rems {
    rems(1.0625)
}

/// Shared border-radius design tokens.
pub fn radius_sm() -> Pixels {
    px(5.)
}

pub fn radius_md() -> Pixels {
    px(7.)
}

pub fn radius_lg() -> Pixels {
    px(10.)
}

pub const CANDIDATE_MONO_FONTS: &[&str] = &[
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "JetBrains Mono",
    "Fira Code",
    "Menlo",
    "Monaco",
    "DejaVu Sans Mono",
    "Courier New",
];

const MISSING_PROBE_FONT: &str = "tylos-nonexistent-font-probe-9f7e";

/// Cheaply probes whether `family` is installed on this host without enumerating every font.
pub fn is_font_installed(cx: &App, family: &str) -> bool {
    let trimmed = family.trim();
    if trimmed.is_empty() {
        return false;
    }
    let ts = cx.text_system();
    let candidate = ts.resolve_font(&font(trimmed.to_string()));
    let missing = ts.resolve_font(&font(MISSING_PROBE_FONT));
    candidate != missing
}

/// Resolves `preferred` to an installed monospace font, falling back safely to prevent GPUI font panics.
pub fn resolve_installed_mono_font(preferred: &str, cx: &App) -> SharedString {
    if is_font_installed(cx, preferred) {
        return SharedString::from(preferred.trim().to_string());
    }
    for &fallback in CANDIDATE_MONO_FONTS {
        if is_font_installed(cx, fallback) {
            return SharedString::from(fallback);
        }
    }
    SharedString::from(".SystemUIFont")
}

/// Lists coding monospace fonts actually installed on the user's machine for the Settings selector.
pub fn available_mono_fonts(cx: &App) -> Vec<&'static str> {
    let mut found: Vec<&'static str> = CANDIDATE_MONO_FONTS
        .iter()
        .copied()
        .filter(|f| is_font_installed(cx, f))
        .collect();
    if found.is_empty() {
        found.push("Consolas");
    }
    found
}

/// Applies `ui_scale`, monospace font family, and monospace font size onto `gpui-component`'s `Theme`.
/// Because `gpui-component`'s `Root` calls `window.set_rem_size(cx.theme().font_size)` every frame,
/// updating `theme.font_size` cleanly scales every `rems(...)` text size, control, padding, and icon.
pub fn apply_typography(settings: &TylosSettings, cx: &mut App) {
    let scale = settings.clamped_ui_scale().clamp(MIN_UI_SCALE, MAX_UI_SCALE);
    let resolved_mono = resolve_installed_mono_font(&settings.font_family, cx);
    let mono_size = settings.font_size.clamp(11.0, 26.0);

    if let Ok(mut g) = ui_scale_lock().write() {
        *g = scale;
    }
    if let Ok(mut g) = mono_font_lock().write() {
        *g = resolved_mono.clone();
    }

    Theme::update(cx, |theme| {
        theme.font_size = px((16.0 * scale).round());
        theme.mono_font_family = resolved_mono;
        theme.mono_font_size = px((mono_size * scale).round());
    });
}

/// Applies both color theme palette and typography / UI scale settings atomically.
pub fn apply_theme_and_typography(
    settings: &TylosSettings,
    custom_themes: &[CustomThemeDef],
    cx: &mut App,
) {
    apply_theme(&settings.theme, custom_themes, cx);
    apply_typography(settings, cx);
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
            rgb(0xECECF2).into()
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
        theme.font_size = px((16.0 * ui_scale()).round());
        theme.mono_font_family = mono_font_family();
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

/// Maps a filename or extension to an appropriate icon and contrast-safe tint for Dark & Light themes.
pub fn file_icon_and_color(filename: &str) -> (LucideIcon, Hsla) {
    let lower = filename.trim().to_ascii_lowercase();
    let ext = lower
        .rsplit_once('.')
        .map(|(_, e)| e)
        .unwrap_or(lower.as_str());
    let light = is_light_theme();
    let tint = |dark_hex: u32, light_hex: u32| -> Hsla {
        rgb(if light { light_hex } else { dark_hex }).into()
    };

    if lower == "dockerfile" || lower.starts_with("dockerfile.") {
        return (LucideIcon::FileCog, tint(0x38BDF8, 0x0369A1));
    }
    if lower == "cargo.lock" || lower == "package-lock.json" || lower == "yarn.lock" || lower == "pnpm-lock.yaml" {
        return (LucideIcon::FileCog, text_muted());
    }

    match ext {
        "rs" => (LucideIcon::FileCode, tint(0xE58A54, 0xB45309)),
        "ts" | "tsx" | "mts" | "cts" => (LucideIcon::FileCode, tint(0x5EA4F7, 0x1D4ED8)),
        "js" | "jsx" | "mjs" | "cjs" => (LucideIcon::FileCode, tint(0xEAB308, 0xA16207)),
        "py" | "pyw" => (LucideIcon::FileCode, tint(0x60A5FA, 0x2563EB)),
        "go" => (LucideIcon::FileCode, tint(0x38BDF8, 0x0284C7)),
        "html" | "htm" | "svelte" | "astro" | "vue" => (LucideIcon::FileCode, tint(0xF97316, 0xC2410C)),
        "css" | "scss" | "sass" | "less" => (LucideIcon::FileCode, tint(0xA78BFA, 0x6D28D9)),
        "c" | "cpp" | "cc" | "h" | "hpp" | "cs" | "java" | "kt" | "swift" | "zig" | "php" | "rb" | "lua" => {
            (LucideIcon::FileCode, tint(0x7C9CFF, 0x3730A3))
        }
        "json" | "jsonc" | "json5" => (LucideIcon::FileBraces, tint(0xFBBF24, 0xB45309)),
        "yaml" | "yml" | "toml" | "ini" | "conf" | "env" => {
            (LucideIcon::FileCog, tint(0x56D4DD, 0x0E7490))
        }
        "md" | "mdx" | "txt" | "rst" => (LucideIcon::FileText, tint(0x93A8FF, 0x4338CA)),
        "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" => {
            (LucideIcon::FileTerminal, tint(0x34D399, 0x047857))
        }
        "png" | "jpg" | "jpeg" | "svg" | "gif" | "webp" | "ico" => {
            (LucideIcon::FileImage, tint(0xC084FC, 0x7E22CE))
        }
        "lock" | "gitignore" | "gitattributes" | "dockerignore" | "editorconfig" => {
            (LucideIcon::FileCog, text_muted())
        }
        _ => (LucideIcon::File, text_secondary()),
    }
}

/// Maps a Git `FileStatus` to an unmistakable status color (adapted for Light and Dark themes).
pub fn git_status_color(status: FileStatus) -> Hsla {
    let light = is_light_theme();
    match status {
        FileStatus::Modified => warning(),
        FileStatus::Added => success(),
        FileStatus::Deleted => danger(),
        FileStatus::Renamed => info(),
        FileStatus::Untracked => rgb(if light { 0x0E7490 } else { 0x56D4DD }).into(),
        FileStatus::Conflicted => rgb(if light { 0xB91C1C } else { 0xFF7B72 }).into(),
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

    fn srgb_channel_to_linear(channel: u8) -> f64 {
        let c = f64::from(channel) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(hex: u32) -> f64 {
        let r = ((hex >> 16) & 0xFF) as u8;
        let g = ((hex >> 8) & 0xFF) as u8;
        let b = (hex & 0xFF) as u8;
        0.2126 * srgb_channel_to_linear(r)
            + 0.7152 * srgb_channel_to_linear(g)
            + 0.0722 * srgb_channel_to_linear(b)
    }

    fn contrast_ratio(fg: u32, bg: u32) -> f64 {
        let l1 = relative_luminance(fg);
        let l2 = relative_luminance(bg);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn all_builtin_palettes_meet_wcag_aa_text_contrast() {
        let palettes = [
            ("Obsidian", obsidian_palette()),
            ("Midnight", midnight_palette()),
            ("Nord", nord_palette()),
            ("Light", light_palette()),
        ];

        for (name, p) in palettes {
            let surfaces = [
                ("bg_canvas", p.bg_canvas),
                ("bg_rail", p.bg_rail),
                ("bg_sidebar", p.bg_sidebar),
                ("bg_surface", p.bg_surface),
                ("bg_elevated", p.bg_elevated),
            ];
            let texts = [
                ("text_primary", p.text_primary),
                ("text_secondary", p.text_secondary),
                ("text_muted", p.text_muted),
            ];
            for (text_name, fg) in texts {
                for (surf_name, bg) in surfaces {
                    let ratio = contrast_ratio(fg, bg);
                    assert!(
                        ratio >= 4.5,
                        "{name}: {text_name} (#{fg:06X}) on {surf_name} (#{bg:06X}) has contrast {ratio:.2}:1 (< 4.5:1)"
                    );
                }
            }
            let primary_btn_ratio = contrast_ratio(p.primary_btn_fg, p.primary_btn);
            assert!(
                primary_btn_ratio >= 4.5,
                "{name}: primary_btn_fg on primary_btn has contrast {primary_btn_ratio:.2}:1 (< 4.5:1)"
            );
            let accent_canvas_ratio = contrast_ratio(p.accent, p.bg_canvas);
            assert!(
                accent_canvas_ratio >= 4.5,
                "{name}: accent on bg_canvas has contrast {accent_canvas_ratio:.2}:1 (< 4.5:1)"
            );
        }
    }

    #[test]
    fn typography_and_icon_scale_are_monotonic_with_safe_floor() {
        assert!(text_badge().0 >= 0.75);
        assert!(text_badge().0 < text_meta().0);
        assert!(text_meta().0 < text_body().0);
        assert!(text_body().0 < text_prose().0);
        assert!(text_prose().0 < text_heading().0);
        assert!(text_heading().0 < text_display().0);

        assert!(icon_xs().0 < icon_sm().0);
        assert!(icon_sm().0 < icon_md().0);
    }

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
