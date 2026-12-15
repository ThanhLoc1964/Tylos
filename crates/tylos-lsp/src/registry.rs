//! Language server discovery, built-in specs, and user/extension overrides.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tylos_workspace::LspServerConfig;

/// Specification for launching a stdio Language Server for one or more editor languages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageServerSpec {
    pub id: String,
    pub display_name: String,
    pub languages: Vec<String>,
    pub command: String,
    pub args: Vec<String>,
    pub fallback_commands: Vec<(String, Vec<String>)>,
}

/// Returns built-in LSP server specifications merged with user `settings.toml` and extension overrides.
pub fn build_server_registry(
    user_overrides: &HashMap<String, LspServerConfig>,
    extra_specs: &[LanguageServerSpec],
) -> Vec<LanguageServerSpec> {
    let mut specs = builtin_server_specs();
    for extra in extra_specs {
        if let Some(existing) = specs.iter_mut().find(|s| s.id == extra.id) {
            *existing = extra.clone();
        } else {
            specs.push(extra.clone());
        }
    }

    for (id, cfg) in user_overrides {
        if let Some(existing) = specs.iter_mut().find(|s| &s.id == id) {
            if !cfg.enabled {
                existing.command.clear();
                existing.fallback_commands.clear();
            } else if !cfg.command.trim().is_empty() {
                existing.command = cfg.command.clone();
                existing.args = cfg.args.clone();
            }
        } else if cfg.enabled && !cfg.command.trim().is_empty() {
            specs.push(LanguageServerSpec {
                id: id.clone(),
                display_name: id.clone(),
                languages: vec![id.clone()],
                command: cfg.command.clone(),
                args: cfg.args.clone(),
                fallback_commands: Vec::new(),
            });
        }
    }

    specs
}

pub fn builtin_server_specs() -> Vec<LanguageServerSpec> {
    vec![
        LanguageServerSpec {
            id: "rust-analyzer".to_string(),
            display_name: "rust-analyzer".to_string(),
            languages: vec!["rust".to_string()],
            command: "rust-analyzer".to_string(),
            args: vec![],
            fallback_commands: vec![],
        },
        LanguageServerSpec {
            id: "typescript".to_string(),
            display_name: "TypeScript / JS Language Server".to_string(),
            languages: vec![
                "typescript".to_string(),
                "tsx".to_string(),
                "javascript".to_string(),
            ],
            command: "typescript-language-server".to_string(),
            args: vec!["--stdio".to_string()],
            fallback_commands: vec![(
                "vtsls".to_string(),
                vec!["--stdio".to_string()],
            )],
        },
        LanguageServerSpec {
            id: "python".to_string(),
            display_name: "Pyright / Python LSP".to_string(),
            languages: vec!["python".to_string()],
            command: "pyright-langserver".to_string(),
            args: vec!["--stdio".to_string()],
            fallback_commands: vec![
                ("basedpyright-langserver".to_string(), vec!["--stdio".to_string()]),
                ("pylsp".to_string(), vec![]),
            ],
        },
        LanguageServerSpec {
            id: "gopls".to_string(),
            display_name: "gopls".to_string(),
            languages: vec!["go".to_string()],
            command: "gopls".to_string(),
            args: vec![],
            fallback_commands: vec![],
        },
        LanguageServerSpec {
            id: "clangd".to_string(),
            display_name: "clangd (C/C++)".to_string(),
            languages: vec!["c".to_string(), "cpp".to_string()],
            command: "clangd".to_string(),
            args: vec![],
            fallback_commands: vec![],
        },
        LanguageServerSpec {
            id: "csharp".to_string(),
            display_name: "C# Language Server".to_string(),
            languages: vec!["csharp".to_string()],
            command: "csharp-ls".to_string(),
            args: vec![],
            fallback_commands: vec![("omnisharp".to_string(), vec!["-lsp".to_string()])],
        },
        LanguageServerSpec {
            id: "php".to_string(),
            display_name: "Intelephense (PHP)".to_string(),
            languages: vec!["php".to_string()],
            command: "intelephense".to_string(),
            args: vec!["--stdio".to_string()],
            fallback_commands: vec![],
        },
        LanguageServerSpec {
            id: "json".to_string(),
            display_name: "JSON Language Server".to_string(),
            languages: vec!["json".to_string()],
            command: "vscode-json-language-server".to_string(),
            args: vec!["--stdio".to_string()],
            fallback_commands: vec![],
        },
        LanguageServerSpec {
            id: "html".to_string(),
            display_name: "HTML Language Server".to_string(),
            languages: vec!["html".to_string()],
            command: "vscode-html-language-server".to_string(),
            args: vec!["--stdio".to_string()],
            fallback_commands: vec![],
        },
        LanguageServerSpec {
            id: "css".to_string(),
            display_name: "CSS Language Server".to_string(),
            languages: vec!["css".to_string()],
            command: "vscode-css-language-server".to_string(),
            args: vec!["--stdio".to_string()],
            fallback_commands: vec![],
        },
    ]
}

/// Finds the first matching language server spec and resolved executable on PATH.
pub fn resolve_server_for_language(
    registry: &[LanguageServerSpec],
    language: &str,
) -> Option<(LanguageServerSpec, String, Vec<String>)> {
    resolve_server_for_language_in_workspace(registry, language, None)
}

/// Finds the first matching language server spec, preferring workspace-local
/// `node_modules/.bin` executables before falling back to `PATH`.
pub fn resolve_server_for_language_in_workspace(
    registry: &[LanguageServerSpec],
    language: &str,
    workspace_root: Option<&Path>,
) -> Option<(LanguageServerSpec, String, Vec<String>)> {
    let lang = language.to_ascii_lowercase();
    for spec in registry {
        if !spec.languages.iter().any(|l| l.eq_ignore_ascii_case(&lang)) {
            continue;
        }
        if !spec.command.is_empty()
            && let Some(resolved) = resolve_executable_in_workspace(&spec.command, workspace_root)
        {
            return Some((
                spec.clone(),
                resolved.to_string_lossy().into_owned(),
                spec.args.clone(),
            ));
        }
        for (alt_cmd, alt_args) in &spec.fallback_commands {
            if let Some(resolved) = resolve_executable_in_workspace(alt_cmd, workspace_root) {
                return Some((
                    spec.clone(),
                    resolved.to_string_lossy().into_owned(),
                    alt_args.clone(),
                ));
            }
        }
    }
    None
}

/// Detects all installed language servers available in `PATH`.
pub fn detect_installed_servers(registry: &[LanguageServerSpec]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for spec in registry {
        if !spec.command.is_empty() && resolve_executable(&spec.command).is_some() {
            found.push((spec.id.clone(), spec.command.clone()));
            continue;
        }
        for (alt_cmd, _) in &spec.fallback_commands {
            if resolve_executable(alt_cmd).is_some() {
                found.push((spec.id.clone(), alt_cmd.clone()));
                break;
            }
        }
    }
    found
}

/// Resolves an executable name on `PATH` (handling Windows `.exe`/`.cmd`/`.bat`).
pub fn resolve_executable(cmd: &str) -> Option<PathBuf> {
    resolve_executable_in_workspace(cmd, None)
}

/// Resolves an executable name, checking `<workspace_root>/node_modules/.bin` before `PATH`.
pub fn resolve_executable_in_workspace(cmd: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    let p = PathBuf::from(cmd);
    if p.is_absolute() && p.is_file() {
        return Some(p);
    }

    #[cfg(windows)]
    let exts: &[&str] = if p.extension().is_some() {
        &[""]
    } else {
        &[".exe", ".cmd", ".bat", ""]
    };
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    if let Some(root) = workspace_root {
        let local_bin = root.join("node_modules").join(".bin");
        if local_bin.is_dir() {
            for ext in exts {
                let candidate = local_bin.join(format!("{cmd}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for ext in exts {
            let candidate = dir.join(format!("{cmd}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
