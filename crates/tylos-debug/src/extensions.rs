//! Declarative Extension/Plugin manifest loader for Tylos (`extension.toml`).

use crate::tasks::{TaskGroup, TaskSpec};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tylos_workspace::{WorkspaceRoot, tylos_config_dir};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomThemeDef {
    pub name: String,
    #[serde(default)]
    pub is_light: bool,
    pub bg_canvas: Option<String>,
    pub bg_rail: Option<String>,
    pub bg_sidebar: Option<String>,
    pub bg_surface: Option<String>,
    pub bg_elevated: Option<String>,
    pub border_subtle: Option<String>,
    pub border_strong: Option<String>,
    pub text_primary: Option<String>,
    pub text_secondary: Option<String>,
    pub text_muted: Option<String>,
    pub accent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionLspServer {
    pub id: String,
    pub display_name: Option<String>,
    pub languages: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionTaskDef {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub themes: Vec<CustomThemeDef>,
    #[serde(default)]
    pub lsp_servers: Vec<ExtensionLspServer>,
    #[serde(default)]
    pub tasks: Vec<ExtensionTaskDef>,
    #[serde(default)]
    pub keybindings: HashMap<String, String>,
}

/// Loaded extension together with the directory it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedExtension {
    pub manifest: ExtensionManifest,
    pub root_dir: PathBuf,
    pub scope: String,
}

impl LoadedExtension {
    pub fn to_task_specs(&self, default_cwd: &Path) -> Vec<TaskSpec> {
        self.manifest
            .tasks
            .iter()
            .enumerate()
            .map(|(ix, t)| {
                let group = match t.group.as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
                    Some("build") => TaskGroup::Build,
                    Some("test") => TaskGroup::Test,
                    Some("run") => TaskGroup::Run,
                    _ => TaskGroup::Custom,
                };
                TaskSpec {
                    id: format!("ext:{}:{ix}:{}", self.manifest.id, t.name),
                    name: format!("[{}] {}", self.manifest.name, t.name),
                    command: t.command.clone(),
                    args: t.args.clone(),
                    cwd: default_cwd.to_path_buf(),
                    group,
                    source: self.manifest.name.clone(),
                }
            })
            .collect()
    }
}

/// Global extension directory (`%APPDATA%\Tylos\extensions`).
pub fn global_extensions_dir() -> PathBuf {
    tylos_config_dir().join("extensions")
}

/// Scans global `%APPDATA%\Tylos\extensions` and `<workspace_root>\.tylos\extensions`
/// for `extension.toml` manifests.
pub fn load_all_extensions(roots: &[WorkspaceRoot]) -> Vec<LoadedExtension> {
    let mut loaded = Vec::new();
    let global_dir = global_extensions_dir();
    scan_extensions_dir(&global_dir, "Global", &mut loaded);

    for root in roots {
        let ws_ext = root.path.join(".tylos").join("extensions");
        scan_extensions_dir(&ws_ext, &root.name, &mut loaded);
    }
    loaded
}

fn scan_extensions_dir(dir: &Path, scope: &str, out: &mut Vec<LoadedExtension>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let ext_dir = entry.path();
        if !ext_dir.is_dir() {
            continue;
        }
        let manifest_path = ext_dir.join("extension.toml");
        if !manifest_path.is_file() {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&manifest_path)
            && let Ok(manifest) = toml::from_str::<ExtensionManifest>(&raw)
        {
            out.push(LoadedExtension {
                manifest,
                root_dir: ext_dir,
                scope: scope.to_string(),
            });
        }
    }
}

/// Creates a clean starter extension in `%APPDATA%\Tylos\extensions\tylos-sample-pack\extension.toml`
/// if it does not already exist, returning its path.
pub fn create_sample_extension() -> Result<PathBuf> {
    let ext_dir = global_extensions_dir().join("tylos-sample-pack");
    fs::create_dir_all(&ext_dir)?;
    let manifest_path = ext_dir.join("extension.toml");
    if !manifest_path.exists() {
        let sample = r##"id = "tylos-sample-pack"
name = "Tylos Sample Pack"
version = "0.1.0"
description = "Starter extension contributing a custom Tokyo Night theme and sample task."
author = "Tylos"

[[themes]]
name = "Tokyo Night"
is_light = false
bg_canvas = "#1A1B26"
bg_rail = "#16161E"
bg_sidebar = "#16161E"
bg_surface = "#1F2335"
bg_elevated = "#292E42"
border_subtle = "#24283B"
border_strong = "#3B4261"
text_primary = "#C0CAF5"
text_secondary = "#A9B1D6"
text_muted = "#565F89"
accent = "#7AA2F7"

[[tasks]]
name = "Echo Tylos Info"
command = "git"
args = ["--version"]
group = "run"
"##;
        fs::write(&manifest_path, sample)?;
    }
    Ok(manifest_path)
}
