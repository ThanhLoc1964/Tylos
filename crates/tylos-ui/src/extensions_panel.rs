//! Extensions sidebar panel: discovers and manages declarative `extension.toml` packs
//! contributing Themes, LSP Servers, Tasks, and Keybindings.

use crate::state::TylosAppView;
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, px,
};
use tylos_debug::{create_sample_extension, global_extensions_dir};

impl TylosAppView {
    pub fn render_extensions_panel(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ext_count = self.loaded_extensions.len();

        v_flex()
            .flex_1()
            .min_h_0()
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
                                    .text_color(text_secondary())
                                    .child(SharedString::from(format!(
                                        "{ext_count} extension(s) active"
                                    ))),
                            )
                            .child(
                                Button::new("ext-reload")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::RefreshCw)
                                    .tooltip("Reload Extensions")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_tasks_and_extensions(cx);
                                        this.apply_active_theme_and_notify(window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("ext-sample")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("Create Sample")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        match create_sample_extension() {
                                            Ok(path) => {
                                                this.refresh_tasks_and_extensions(cx);
                                                this.open_file_in_tab(path, None, window, cx);
                                                this.set_notice(
                                                    "Created sample extension pack.",
                                                    false,
                                                    cx,
                                                );
                                            }
                                            Err(err) => {
                                                this.set_notice(
                                                    format!("Failed to create extension: {err}"),
                                                    true,
                                                    cx,
                                                );
                                            }
                                        }
                                    })),
                            )
                            .child(
                                Button::new("ext-open-dir")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::FolderOpen)
                                    .label("Open Folder")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let dir = global_extensions_dir();
                                        let _ = std::fs::create_dir_all(&dir);
                                        #[cfg(windows)]
                                        {
                                            let _ = std::process::Command::new("explorer.exe")
                                                .arg(&dir)
                                                .spawn();
                                        }
                                        #[cfg(target_os = "macos")]
                                        {
                                            let _ = std::process::Command::new("open")
                                                .arg(&dir)
                                                .spawn();
                                        }
                                        #[cfg(all(not(windows), not(target_os = "macos")))]
                                        {
                                            let _ = std::process::Command::new("xdg-open")
                                                .arg(&dir)
                                                .spawn();
                                        }
                                        this.set_notice(
                                            format!("Extensions dir: {}", dir.display()),
                                            false,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("extensions-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_2p5()
                    .children(if self.loaded_extensions.is_empty() {
                        vec![div()
                            .p_2()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .child("No extensions installed. Click 'Create Sample' to generate an extension.toml pack (themes, LSP servers, tasks, keybindings).")
                            .into_any_element()]
                    } else {
                        self.loaded_extensions
                            .iter()
                            .enumerate()
                            .map(|(ix, ext)| {
                                let m = &ext.manifest;
                                let manifest_file = ext.root_dir.join("extension.toml");
                                let summary = format!(
                                    "{} theme(s) · {} LSP · {} task(s) · {} key(s)",
                                    m.themes.len(),
                                    m.lsp_servers.len(),
                                    m.tasks.len(),
                                    m.keybindings.len()
                                );
                                v_flex()
                                    .id(("ext-card", ix))
                                    .p_3()
                                    .mb_2()
                                    .gap_1p5()
                                    .rounded(px(7.))
                                    .bg(bg_surface())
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
                                                    .child(SharedString::from(format!(
                                                        "{} v{}",
                                                        m.name, m.version
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .bg(accent_bg())
                                                    .text_size(text_badge())
                                                    .text_color(accent())
                                                    .child(SharedString::from(ext.scope.clone())),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child(SharedString::from(m.description.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child(SharedString::from(summary)),
                                    )
                                    .child(
                                        h_flex()
                                            .pt_1()
                                            .justify_end()
                                            .child(
                                                Button::new(("ext-edit", ix))
                                                    .secondary()
                                                    .small()
                                                    .label("Edit Manifest")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_file_in_tab(
                                                                manifest_file.clone(),
                                                                None,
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
            )
    }
}
