//! Multi-repo File Explorer sidebar panel with lazy directory loading and smart exclusions.

use crate::state::{ContextMenuState, ContextMenuTarget, FsPromptState, OpenTab, TylosAppView, VisibleTreeRow};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClipboardItem, Context, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, Pixels, Point, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, hsla,
    prelude::FluentBuilder as _, px, rems,
};
use std::fs;
use std::path::{Path, PathBuf};
use tylos_editor::move_to_trash;
use tylos_terminal::open_external_terminal;
use tylos_workspace::list_directory;

fn normalize_tree_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn reveal_in_file_explorer(path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn()?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()?;
        return Ok(());
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
        Ok(())
    }
}

fn context_menu_item(
    id: impl Into<gpui_kit::ElementId>,
    icon: LucideIcon,
    label: &'static str,
    danger_style: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let icon_color = if danger_style { danger() } else { text_muted() };
    let label_color = if danger_style { danger() } else { text_primary() };

    h_flex()
        .id(id)
        .w_full()
        .px_3()
        .py_2()
        .rounded(px(5.))
        .gap_2p5()
        .items_center()
        .cursor_pointer()
        .hover(|s| s.bg(bg_elevated()))
        .on_click(on_click)
        .child(Icon::new(icon).size(icon_sm()).text_color(icon_color))
        .child(
            div()
                .text_size(text_body())
                .text_color(label_color)
                .child(label),
        )
        .into_any_element()
}

impl TylosAppView {
    /// Flattens expanded directories across all workspace roots for rendering.
    pub fn build_visible_tree_rows(&mut self) -> Vec<VisibleTreeRow> {
        let Some(ws) = self.workspace.clone() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for root in &ws.roots {
            let expanded = self.expanded_dirs.contains(&root.path);
            rows.push(VisibleTreeRow {
                path: root.path.clone(),
                name: root.name.clone(),
                depth: 0,
                is_dir: true,
                is_root: true,
                is_git_repo: root.is_git_repo,
                is_expanded: expanded,
            });
            if expanded {
                self.append_tree_children(&root.path, 1, &mut rows);
            }
        }
        rows
    }

    fn append_tree_children(
        &mut self,
        dir: &PathBuf,
        depth: usize,
        out: &mut Vec<VisibleTreeRow>,
    ) {
        if !self.dir_cache.contains_key(dir) {
            let entries = list_directory(dir, self.settings.show_ignored_files).unwrap_or_default();
            self.dir_cache.insert(dir.clone(), entries);
        }
        let entries = self.dir_cache.get(dir).cloned().unwrap_or_default();
        for entry in entries {
            let expanded = entry.is_dir && self.expanded_dirs.contains(&entry.path);
            out.push(VisibleTreeRow {
                path: entry.path.clone(),
                name: entry.name,
                depth,
                is_dir: entry.is_dir,
                is_root: false,
                is_git_repo: false,
                is_expanded: expanded,
            });
            if expanded && depth < 14 {
                self.append_tree_children(&entry.path, depth + 1, out);
            }
        }
    }

    pub fn render_explorer_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.workspace.is_none() {
            let recents = self.session.recent_workspaces.clone();
            return v_flex()
                .flex_1()
                .min_h_0()
                .p_3()
                .gap_3()
                .child(
                    div()
                        .text_size(text_body())
                        .text_color(text_secondary())
                        .child("Open a project folder, .code-workspace, or .sublime-project."),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            Button::new("exp-open-folder")
                                .primary()
                                .small()
                                .icon(LucideIcon::FolderOpen)
                                .label("Open Folder...")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pick_and_open_folder(window, cx);
                                })),
                        )
                        .child(
                            Button::new("exp-open-ws")
                                .secondary()
                                .small()
                                .icon(LucideIcon::Folders)
                                .label("Open Workspace File...")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pick_and_open_workspace_file(window, cx);
                                })),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1p5()
                        .pt_2()
                        .border_t_1()
                        .border_color(border_subtle())
                        .child(
                            div()
                                .text_size(text_meta())
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(text_muted())
                                .child("RECENT WORKSPACES"),
                        )
                        .children(if recents.is_empty() {
                            vec![div()
                                .text_size(text_body())
                                .text_color(text_muted())
                                .child("No recent workspaces yet.")
                                .into_any_element()]
                        } else {
                            recents
                                .into_iter()
                                .enumerate()
                                .map(|(ix, path)| {
                                    let label = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("workspace")
                                        .to_string();
                                    let full_text = path.to_string_lossy().to_string();
                                    div()
                                        .id(("recent-ws", ix))
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded(px(6.))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(bg_elevated()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_workspace_path(path.clone(), window, cx);
                                        }))
                                        .child(
                                            v_flex()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_size(text_body())
                                                        .text_color(text_primary())
                                                        .child(label),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .truncate()
                                                        .child(full_text),
                                                ),
                                        )
                                        .into_any_element()
                                })
                                .collect()
                        }),
                )
                .into_any_element();
        }

        let rows = self.build_visible_tree_rows();
        let dirty_by_root: std::collections::HashMap<PathBuf, usize> = self
            .repos
            .iter()
            .filter_map(|r| {
                let count = r.staged.len() + r.unstaged.len();
                (count > 0).then(|| (r.summary.root.clone(), count))
            })
            .collect();
        let mut git_file_statuses: std::collections::HashMap<String, tylos_git::FileStatus> =
            std::collections::HashMap::new();
        for repo in &self.repos {
            for cf in &repo.unstaged {
                let full = repo.summary.root.join(&cf.path);
                git_file_statuses.insert(normalize_tree_key(&full), cf.status);
            }
            for cf in &repo.staged {
                let full = repo.summary.root.join(&cf.path);
                git_file_statuses
                    .entry(normalize_tree_key(&full))
                    .or_insert(cf.status);
            }
        }
        let active_file_key = self
            .focused_tab_index()
            .and_then(|ix| self.tabs.get(ix))
            .and_then(|t| match t {
                OpenTab::Editor { path: Some(p), .. } => Some(normalize_tree_key(p)),
                _ => None,
            });
        let active_ctx_path = self.context_menu.as_ref().and_then(|cm| match &cm.target {
            ContextMenuTarget::ExplorerItem { path, .. } => Some(path.clone()),
            _ => None,
        });

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("explorer-tree-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .py_1()
                    .children(rows.into_iter().enumerate().map(|(ix, row)| {
                        let row_key = normalize_tree_key(&row.path);
                        let is_active_file =
                            !row.is_dir && active_file_key.as_deref() == Some(row_key.as_str());
                        let git_status = if !row.is_dir {
                            git_file_statuses.get(&row_key).copied()
                        } else {
                            None
                        };
                        let row_path = row.path.clone();
                        let row_path_rclick = row.path.clone();
                        let is_dir = row.is_dir;
                        let is_root = row.is_root;
                        let is_ctx_target = active_ctx_path.as_ref() == Some(&row.path);
                        let dirty_count = if row.is_root {
                            dirty_by_root.get(&row.path).copied().unwrap_or(0)
                        } else {
                            0
                        };
                        let name_color = if is_active_file {
                            text_primary()
                        } else if let Some(st) = git_status {
                            git_status_color(st)
                        } else if row.is_dir {
                            text_primary()
                        } else {
                            text_secondary()
                        };
                        let (file_icon, file_icon_color) = if row.is_dir {
                            (
                                if row.is_expanded {
                                    LucideIcon::ChevronDown
                                } else {
                                    LucideIcon::ChevronRight
                                },
                                text_muted(),
                            )
                        } else {
                            file_icon_and_color(&row.name)
                        };

                        h_flex()
                            .id(("tree-row", ix))
                            .relative()
                            .w_full()
                            .h(rems(1.875))
                            .pl_2p5()
                            .pr_2p5()
                            .gap_2()
                            .items_center()
                            .cursor_pointer()
                            .when(is_active_file || is_ctx_target, |el| el.bg(bg_elevated()))
                            .hover(|s| s.bg(bg_elevated()))
                            .when(is_active_file, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(3.))
                                        .bottom(px(3.))
                                        .w(px(2.))
                                        .rounded_r(px(2.))
                                        .bg(accent()),
                                )
                            })
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.open_context_menu(
                                        ev.position,
                                        ContextMenuTarget::ExplorerItem {
                                            path: row_path_rclick.clone(),
                                            is_dir,
                                            is_root,
                                        },
                                        cx,
                                    );
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if is_dir {
                                    this.toggle_dir_expanded(row_path.clone(), cx);
                                } else {
                                    this.open_file_in_tab(row_path.clone(), None, window, cx);
                                }
                            }))
                            .when(row.depth > 0, |el| {
                                el.children((0..row.depth).map(|_| {
                                    div()
                                        .w(rems(0.875))
                                        .h_full()
                                        .flex_shrink_0()
                                        .flex()
                                        .justify_center()
                                        .child(div().w(px(1.)).h_full().bg(border_subtle()))
                                }))
                            })
                            .child(
                                Icon::new(file_icon)
                                    .size(icon_sm())
                                    .text_color(file_icon_color),
                            )
                            .when(row.is_dir, |el| {
                                el.child(
                                    Icon::new(if row.is_git_repo {
                                        LucideIcon::FolderGit2
                                    } else if row.is_expanded {
                                        LucideIcon::FolderOpen
                                    } else {
                                        LucideIcon::Folder
                                    })
                                    .size(icon_sm())
                                    .text_color(if row.is_git_repo {
                                        text_secondary()
                                    } else {
                                        text_muted()
                                    }),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(text_body())
                                    .font_weight(if row.is_root || is_active_file {
                                        gpui_kit::FontWeight::MEDIUM
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .text_color(name_color)
                                    .truncate()
                                    .child(SharedString::from(row.name)),
                            )
                            .when_some(git_status, |el, st| {
                                el.child(
                                    div()
                                        .text_size(text_badge())
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(git_status_color(st))
                                        .flex_shrink_0()
                                        .child(git_status_letter(st)),
                                )
                            })
                            .when(dirty_count > 0, |el| {
                                el.child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(
                                            div()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .rounded(px(99.))
                                                .bg(warning()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .child(dirty_count.to_string()),
                                        ),
                                )
                            })
                    })),
            )
            .into_any_element()
    }

    pub fn open_context_menu(
        &mut self,
        position: Point<Pixels>,
        target: ContextMenuTarget,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(ContextMenuState { position, target });
        cx.notify();
    }

    pub fn compute_relative_path(&self, path: &Path) -> String {
        if let Some(ws) = &self.workspace {
            for root in &ws.roots {
                if let Ok(rel) = path.strip_prefix(&root.path) {
                    if rel.as_os_str().is_empty() {
                        return root.name.clone();
                    }
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    return if ws.roots.len() > 1 {
                        format!("{}/{}", root.name, rel_str)
                    } else {
                        rel_str
                    };
                }
            }
        }
        path.to_string_lossy().replace('\\', "/")
    }

    pub fn start_fs_prompt(
        &mut self,
        prompt: FsPromptState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        let prefill = match &prompt {
            FsPromptState::NewFile { .. } | FsPromptState::NewFolder { .. } => String::new(),
            FsPromptState::Rename { target, .. } => target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string(),
            FsPromptState::Delete { .. } => String::new(),
        };

        let needs_input = !matches!(prompt, FsPromptState::Delete { .. });
        self.fs_prompt = Some(prompt);
        if needs_input {
            self.fs_prompt_input.update(cx, |inp, cx| {
                inp.set_value(prefill, window, cx);
                inp.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub fn submit_fs_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.fs_prompt.clone() else {
            return;
        };

        match prompt {
            FsPromptState::NewFile { parent_dir } => {
                let raw = self.fs_prompt_input.read(cx).value().trim().to_string();
                let rel = raw.replace('\\', "/");
                if rel.is_empty()
                    || rel.starts_with('/')
                    || rel.split('/').any(|s| s.is_empty() || s == "." || s == "..")
                {
                    self.set_notice("Invalid file name.", true, cx);
                    return;
                }
                let target = parent_dir.join(&rel);
                if target.exists() {
                    self.set_notice(format!("Already exists: {rel}"), true, cx);
                    return;
                }
                if let Some(parent) = target.parent()
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    self.set_notice(format!("Failed to create folders: {err}"), true, cx);
                    return;
                }
                if let Err(err) = fs::write(&target, "") {
                    self.set_notice(format!("Failed to create file: {err}"), true, cx);
                    return;
                }

                self.expanded_dirs.insert(parent_dir);
                self.dir_cache.clear();
                self.reindex_workspace_files(cx);
                self.refresh_all_repos(window, cx);
                self.fs_prompt = None;
                self.set_notice(format!("Created {rel}"), false, cx);
                self.open_file_in_tab(target, None, window, cx);
            }
            FsPromptState::NewFolder { parent_dir } => {
                let raw = self.fs_prompt_input.read(cx).value().trim().to_string();
                let rel = raw.replace('\\', "/");
                if rel.is_empty()
                    || rel.starts_with('/')
                    || rel.split('/').any(|s| s.is_empty() || s == "." || s == "..")
                {
                    self.set_notice("Invalid folder name.", true, cx);
                    return;
                }
                let target = parent_dir.join(&rel);
                if target.exists() {
                    self.set_notice(format!("Already exists: {rel}"), true, cx);
                    return;
                }
                if let Err(err) = fs::create_dir_all(&target) {
                    self.set_notice(format!("Failed to create folder: {err}"), true, cx);
                    return;
                }

                self.expanded_dirs.insert(parent_dir);
                self.expanded_dirs.insert(target);
                self.dir_cache.clear();
                self.reindex_workspace_files(cx);
                self.fs_prompt = None;
                self.set_notice(format!("Created folder {rel}"), false, cx);
                cx.notify();
            }
            FsPromptState::Rename { target, is_dir } => {
                let name = self.fs_prompt_input.read(cx).value().trim().to_string();
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || name.contains('\\')
                {
                    self.set_notice("Invalid name (cannot contain path separators).", true, cx);
                    return;
                }
                let Some(parent) = target.parent() else {
                    self.set_notice("Cannot rename root directory.", true, cx);
                    return;
                };
                let new_path = parent.join(&name);
                if new_path == target {
                    self.fs_prompt = None;
                    cx.notify();
                    return;
                }
                if new_path.exists() {
                    self.set_notice(format!("Target already exists: {name}"), true, cx);
                    return;
                }
                if let Err(err) = fs::rename(&target, &new_path) {
                    self.set_notice(format!("Rename failed: {err}"), true, cx);
                    return;
                }

                for tab in &mut self.tabs {
                    if let OpenTab::Editor {
                        path: Some(tab_path),
                        title,
                        ..
                    } = tab
                    {
                        if *tab_path == target {
                            *tab_path = new_path.clone();
                            *title = name.clone();
                        } else if is_dir && let Ok(suffix) = tab_path.strip_prefix(&target) {
                            *tab_path = new_path.join(suffix);
                        }
                    }
                }
                if is_dir && self.expanded_dirs.remove(&target) {
                    self.expanded_dirs.insert(new_path);
                }

                self.dir_cache.clear();
                self.reindex_workspace_files(cx);
                self.refresh_all_repos(window, cx);
                self.fs_prompt = None;
                self.set_notice(format!("Renamed to {name}"), false, cx);
                cx.notify();
            }
            FsPromptState::Delete { target, is_dir } => {
                if let Err(err) = move_to_trash(&target) {
                    self.set_notice(format!("Move to Recycle Bin failed: {err}"), true, cx);
                    return;
                }

                let mut ix = 0;
                while ix < self.tabs.len() {
                    let remove_tab = match &self.tabs[ix] {
                        OpenTab::Editor {
                            path: Some(p), ..
                        } => *p == target || (is_dir && p.starts_with(&target)),
                        _ => false,
                    };
                    if remove_tab {
                        self.force_close_tab(ix, cx);
                    } else {
                        ix += 1;
                    }
                }
                if is_dir {
                    self.expanded_dirs.retain(|p| !p.starts_with(&target));
                }

                let display_name = target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("item")
                    .to_string();
                self.dir_cache.clear();
                self.reindex_workspace_files(cx);
                self.refresh_all_repos(window, cx);
                self.fs_prompt = None;
                self.set_notice(format!("Deleted {display_name}"), false, cx);
                cx.notify();
            }
        }
    }

    pub fn render_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.context_menu.as_ref()?;
        let vp = window.viewport_size();
        let vp_w = f32::from(vp.width);
        let vp_h = f32::from(vp.height);
        let menu_w = 240.0_f32;
        let est_h = match &menu.target {
            ContextMenuTarget::ExplorerItem { is_root, .. } => {
                if *is_root {
                    245.0_f32
                } else {
                    315.0_f32
                }
            }
            ContextMenuTarget::GitRepo { .. } => 155.0_f32,
        };
        let left = f32::from(menu.position.x)
            .min((vp_w - menu_w - 8.0).max(8.0))
            .max(8.0);
        let top = f32::from(menu.position.y)
            .min((vp_h - est_h - 8.0).max(8.0))
            .max(8.0);

        let mut items: Vec<AnyElement> = Vec::new();
        match &menu.target {
            ContextMenuTarget::ExplorerItem {
                path,
                is_dir,
                is_root,
            } => {
                let target_dir = if *is_dir {
                    path.clone()
                } else {
                    path.parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| path.clone())
                };
                let p_term = target_dir.clone();
                let p_ext = target_dir.clone();
                let p_rev = path.clone();
                let p_new_file = target_dir.clone();
                let p_new_folder = target_dir;
                let p_rename = path.clone();
                let p_delete = path.clone();
                let p_copy = path.clone();
                let p_copy_rel = path.clone();
                let item_is_dir = *is_dir;

                items.push(context_menu_item(
                    "ctx-open-int-term",
                    LucideIcon::Terminal,
                    "Open in Integrated Terminal",
                    false,
                    cx.listener(move |this, _, window, cx| {
                        this.context_menu = None;
                        this.spawn_terminal_tab(Some(p_term.clone()), window, cx);
                    }),
                ));
                items.push(context_menu_item(
                    "ctx-open-ext-term",
                    LucideIcon::ExternalLink,
                    "Open in External Terminal",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        if let Err(err) = open_external_terminal(&p_ext) {
                            this.set_notice(format!("External terminal failed: {err}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    }),
                ));
                items.push(context_menu_item(
                    "ctx-reveal",
                    LucideIcon::FolderOpen,
                    "Reveal in File Explorer",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        if let Err(err) = reveal_in_file_explorer(&p_rev) {
                            this.set_notice(format!("Reveal failed: {err}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    }),
                ));
                items.push(
                    div()
                        .my_1()
                        .h(px(1.))
                        .w_full()
                        .bg(border_subtle())
                        .into_any_element(),
                );
                items.push(context_menu_item(
                    "ctx-new-file",
                    LucideIcon::FilePlus,
                    "New File...",
                    false,
                    cx.listener(move |this, _, window, cx| {
                        this.start_fs_prompt(
                            FsPromptState::NewFile {
                                parent_dir: p_new_file.clone(),
                            },
                            window,
                            cx,
                        );
                    }),
                ));
                items.push(context_menu_item(
                    "ctx-new-folder",
                    LucideIcon::FolderPlus,
                    "New Folder...",
                    false,
                    cx.listener(move |this, _, window, cx| {
                        this.start_fs_prompt(
                            FsPromptState::NewFolder {
                                parent_dir: p_new_folder.clone(),
                            },
                            window,
                            cx,
                        );
                    }),
                ));
                if !*is_root {
                    items.push(context_menu_item(
                        "ctx-rename",
                        LucideIcon::Pencil,
                        "Rename...",
                        false,
                        cx.listener(move |this, _, window, cx| {
                            this.start_fs_prompt(
                                FsPromptState::Rename {
                                    target: p_rename.clone(),
                                    is_dir: item_is_dir,
                                },
                                window,
                                cx,
                            );
                        }),
                    ));
                    items.push(context_menu_item(
                        "ctx-delete",
                        LucideIcon::Trash,
                        "Delete...",
                        true,
                        cx.listener(move |this, _, window, cx| {
                            this.start_fs_prompt(
                                FsPromptState::Delete {
                                    target: p_delete.clone(),
                                    is_dir: item_is_dir,
                                },
                                window,
                                cx,
                            );
                        }),
                    ));
                }
                items.push(
                    div()
                        .my_1()
                        .h(px(1.))
                        .w_full()
                        .bg(border_subtle())
                        .into_any_element(),
                );
                items.push(context_menu_item(
                    "ctx-copy-path",
                    LucideIcon::Copy,
                    "Copy Path",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        let full = p_copy.to_string_lossy().to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(full));
                        this.set_notice("Copied path", false, cx);
                    }),
                ));
                items.push(context_menu_item(
                    "ctx-copy-rel",
                    LucideIcon::Copy,
                    "Copy Relative Path",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        let rel = this.compute_relative_path(&p_copy_rel);
                        cx.write_to_clipboard(ClipboardItem::new_string(rel));
                        this.set_notice("Copied relative path", false, cx);
                    }),
                ));
            }
            ContextMenuTarget::GitRepo { root } => {
                let p_term = root.clone();
                let p_ext = root.clone();
                let p_rev = root.clone();
                let p_copy = root.clone();

                items.push(context_menu_item(
                    "ctx-git-term",
                    LucideIcon::Terminal,
                    "Open in Integrated Terminal",
                    false,
                    cx.listener(move |this, _, window, cx| {
                        this.context_menu = None;
                        this.spawn_terminal_tab(Some(p_term.clone()), window, cx);
                    }),
                ));
                items.push(context_menu_item(
                    "ctx-git-ext",
                    LucideIcon::ExternalLink,
                    "Open in External Terminal",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        if let Err(err) = open_external_terminal(&p_ext) {
                            this.set_notice(format!("External terminal failed: {err}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    }),
                ));
                items.push(context_menu_item(
                    "ctx-git-reveal",
                    LucideIcon::FolderOpen,
                    "Reveal in File Explorer",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        if let Err(err) = reveal_in_file_explorer(&p_rev) {
                            this.set_notice(format!("Reveal failed: {err}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    }),
                ));
                items.push(
                    div()
                        .my_1()
                        .h(px(1.))
                        .w_full()
                        .bg(border_subtle())
                        .into_any_element(),
                );
                items.push(context_menu_item(
                    "ctx-git-copy",
                    LucideIcon::Copy,
                    "Copy Repo Path",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        let full = p_copy.to_string_lossy().to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(full));
                        this.set_notice("Copied repository path", false, cx);
                    }),
                ));
            }
        }

        Some(
            div()
                .id("tylos-ctx-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("tylos-ctx-card")
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(menu_w))
                        .p_1()
                        .rounded(px(7.))
                        .bg(bg_surface())
                        .border_1()
                        .border_color(border_strong())
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(v_flex().gap(px(1.)).children(items)),
                )
                .into_any_element(),
        )
    }

    pub fn render_fs_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.fs_prompt.as_ref()?;

        let body = match prompt {
            FsPromptState::NewFile { parent_dir } | FsPromptState::NewFolder { parent_dir } => {
                let is_folder = matches!(prompt, FsPromptState::NewFolder { .. });
                let title = if is_folder { "NEW FOLDER" } else { "NEW FILE" };
                let btn_label = if is_folder { "Create Folder" } else { "Create File" };
                let parent_rel = self.compute_relative_path(parent_dir);

                v_flex()
                    .w(rems(28.))
                    .p_5()
                    .gap_3()
                    .rounded(px(9.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_meta())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(accent())
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .truncate()
                            .child(SharedString::from(format!("In: {parent_rel}"))),
                    )
                    .child(Input::new(&self.fs_prompt_input).cleanable(true))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("fs-prompt-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fs_prompt = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("fs-prompt-submit")
                                    .primary()
                                    .small()
                                    .label(btn_label)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_fs_prompt(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            FsPromptState::Rename { target, is_dir } => {
                let title = if *is_dir {
                    "RENAME FOLDER"
                } else {
                    "RENAME FILE"
                };
                let rel = self.compute_relative_path(target);

                v_flex()
                    .w(rems(28.))
                    .p_5()
                    .gap_3()
                    .rounded(px(9.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_meta())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(accent())
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .truncate()
                            .child(SharedString::from(rel)),
                    )
                    .child(Input::new(&self.fs_prompt_input).cleanable(true))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("fs-rename-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fs_prompt = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("fs-rename-submit")
                                    .primary()
                                    .small()
                                    .label("Rename")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_fs_prompt(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            FsPromptState::Delete { target, is_dir } => {
                let title = if *is_dir {
                    "DELETE FOLDER"
                } else {
                    "DELETE FILE"
                };
                let name = target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("item")
                    .to_string();
                let full_path = target.to_string_lossy().to_string();

                v_flex()
                    .w(rems(28.))
                    .p_5()
                    .gap_3()
                    .rounded(px(9.))
                    .bg(bg_surface())
                    .border_1()
                    .border_color(border_strong())
                    .shadow_lg()
                    .child(
                        div()
                            .text_size(text_meta())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(danger())
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_primary())
                            .child(SharedString::from(format!(
                                "Move '{}'{} to Recycle Bin?",
                                name,
                                if *is_dir { " and all its contents" } else { "" }
                            ))),
                    )
                    .child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .truncate()
                            .child(SharedString::from(full_path)),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("fs-delete-cancel")
                                    .secondary()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fs_prompt = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("fs-delete-confirm")
                                    .danger()
                                    .small()
                                    .icon(LucideIcon::Trash)
                                    .label("Delete")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_fs_prompt(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            }
        };

        Some(
            div()
                .id("tylos-fs-prompt-backdrop")
                .absolute()
                .inset_0()
                .bg(hsla(0., 0., 0., 0.55))
                .flex()
                .items_start()
                .justify_center()
                .pt(px(96.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.fs_prompt = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("tylos-fs-prompt-card")
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(body),
                )
                .into_any_element(),
        )
    }
}
