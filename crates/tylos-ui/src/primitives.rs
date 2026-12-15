//! Shared UI primitives for Tylos: floating toast notifications (rendered above modals),
//! viewport-responsive modal bounds, fuzzy scoring, segmented switches, and actionable empty states.

use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px, rems,
};
use std::rc::Rc;

/// Severity level for a floating toast notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

/// Active floating toast item rendered above all overlays and modal backdrops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastItem {
    pub id: u64,
    pub message: String,
    pub kind: ToastKind,
}

/// Computes viewport-safe `(width, height)` in pixels for any modal given preferred `rem` dimensions.
/// Ensures modals never clip on `960x620` minimum windows or at `120%–150%` UI scale.
pub fn modal_viewport_size(
    window: &Window,
    preferred_w_rems: f32,
    preferred_h_rems: f32,
) -> (Pixels, Pixels) {
    let rem_px = 16.0 * ui_scale();
    let vp = window.viewport_size();
    let max_w = (f32::from(vp.width) - 48.0).max(340.0);
    let max_h = (f32::from(vp.height) - 96.0).max(280.0);
    let w = (preferred_w_rems * rem_px).min(max_w).max(320.0);
    let h = (preferred_h_rems * rem_px).min(max_h).max(240.0);
    (px(w.round()), px(h.round()))
}

/// Computes a fuzzy match score for Command Palette / quick filter lists.
/// Returns `Some(score)` (higher is better) when every query character matches in order,
/// prioritizing exact prefix, word-boundary, and contiguous matches.
pub fn fuzzy_score_command(query: &str, title: &str, category: &str) -> Option<i32> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let hay = format!("{title} {category}").to_ascii_lowercase();
    if let Some(pos) = hay.find(&q) {
        // Exact contiguous match ranks highest, especially near start of title.
        let bonus = if pos == 0 {
            1000
        } else {
            600 - (pos as i32).min(400)
        };
        return Some(bonus + (q.len() as i32) * 10);
    }

    let q_chars: Vec<char> = q.chars().filter(|c| !c.is_whitespace()).collect();
    if q_chars.is_empty() {
        return Some(0);
    }
    let h_chars: Vec<char> = hay.chars().collect();
    let mut qi = 0usize;
    let mut score: i32 = 0;
    let mut prev_match: Option<usize> = None;

    for (hi, &hc) in h_chars.iter().enumerate() {
        if qi < q_chars.len() && hc == q_chars[qi] {
            score += 12;
            if hi == 0 || matches!(h_chars.get(hi.saturating_sub(1)), Some(' ' | ':' | '/' | '-' | '_')) {
                score += 18;
            }
            if prev_match.is_some_and(|p| p + 1 == hi) {
                score += 15;
            }
            prev_match = Some(hi);
            qi += 1;
        }
    }

    if qi == q_chars.len() {
        Some(score - (h_chars.len() as i32 / 8))
    } else {
        None
    }
}

/// Renders a dismissible floating toast stack pinned to the top-right corner above modal backdrops.
pub fn render_toast_stack(
    toasts: &[ToastItem],
    on_dismiss: Rc<dyn Fn(u64, &mut Window, &mut App)>,
) -> Option<AnyElement> {
    if toasts.is_empty() {
        return None;
    }

    let cards: Vec<AnyElement> = toasts
        .iter()
        .map(|t| {
            let tid = t.id;
            let dismiss_cb = on_dismiss.clone();
            let (icon, accent_col) = match t.kind {
                ToastKind::Success => (LucideIcon::CircleCheck, success()),
                ToastKind::Warning => (LucideIcon::TriangleAlert, warning()),
                ToastKind::Error => (LucideIcon::CircleAlert, danger()),
                ToastKind::Info => (LucideIcon::Info, info()),
            };
            h_flex()
                .id(("tylos-toast", tid as usize))
                .w(rems(24.))
                .max_w(rems(28.))
                .px_3()
                .py_2()
                .gap_2()
                .rounded(radius_md())
                .bg(bg_elevated())
                .border_1()
                .border_color(if t.kind == ToastKind::Error {
                    danger()
                } else {
                    border_strong()
                })
                .shadow_lg()
                .items_start()
                .child(
                    div()
                        .pt(px(2.))
                        .flex_shrink_0()
                        .child(Icon::new(icon).size(icon_sm()).text_color(accent_col)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(text_meta())
                        .text_color(text_primary())
                        .child(SharedString::from(t.message.clone())),
                )
                .child(
                    Button::new(("tylos-toast-close", tid as usize))
                        .ghost()
                        .small()
                        .icon(Icon::new(LucideIcon::X).size(icon_xs()).text_color(text_muted()))
                        .tooltip("Dismiss")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            dismiss_cb(tid, window, cx);
                        }),
                )
                .into_any_element()
        })
        .collect();

    Some(
        v_flex()
            .id("tylos-toast-layer")
            .absolute()
            .top(rems(3.125))
            .right(px(16.))
            .gap_2()
            .children(cards)
            .into_any_element(),
    )
}

/// Renders a quiet, actionable empty-state card with an optional primary CTA button.
pub fn render_empty_state_box(
    id: &'static str,
    icon: LucideIcon,
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    cta: Option<(&'static str, Rc<dyn Fn(&mut Window, &mut App)>)>,
) -> AnyElement {
    v_flex()
        .id(id)
        .w_full()
        .p_4()
        .gap_2()
        .rounded(radius_md())
        .bg(bg_surface())
        .border_1()
        .border_color(border_subtle())
        .items_start()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(icon).size(icon_sm()).text_color(accent()))
                .child(
                    div()
                        .text_size(text_body())
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(text_primary())
                        .child(title.into()),
                ),
        )
        .child(
            div()
                .text_size(text_meta())
                .text_color(text_muted())
                .child(subtitle.into()),
        )
        .when_some(cta, |el, (label, cb)| {
            el.child(
                div().pt_1().child(
                    Button::new((id, 1usize))
                        .primary()
                        .small()
                        .label(label)
                        .on_click(move |_, window, cx| cb(window, cx)),
                ),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_command_matching_ranks_subsequences_and_prefixes() {
        let exact = fuzzy_score_command("split", "View: Toggle Split Editor Right", "View").unwrap();
        let fuzzy = fuzzy_score_command("vts", "View: Toggle Sidebar", "View").unwrap();
        assert!(exact > fuzzy);
        assert!(fuzzy_score_command("zzznotfound", "File: Save", "File").is_none());
    }
}
