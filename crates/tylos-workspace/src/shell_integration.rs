//! Windows Explorer shell context menu integration (`Open with Tylos`) in user scope (`HKCU`).
//!
//! Registers user-level shell verbs under `HKCU\Software\Classes` (no Administrator / UAC
//! privileges required), mirroring VS Code and Cursor:
//! - `Directory\shell\Tylos` (right-click on any folder)
//! - `Directory\Background\shell\Tylos` (right-click empty background inside a folder)
//! - `*\shell\Tylos` (right-click any file, including `.code-workspace`)

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Current installation state of Windows Explorer `"Open with Tylos"` context menu entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsContextMenuStatus {
    pub supported: bool,
    pub installed: bool,
    pub directory_registered: bool,
    pub background_registered: bool,
    pub file_registered: bool,
    pub registered_exe: Option<PathBuf>,
    pub current_exe: Option<PathBuf>,
    pub matches_current_exe: bool,
}

/// Sanitizes a launch path passed from Windows Explorer (`"%V"` / `"%1"`).
///
/// On Windows drive roots such as `D:\`, Explorer expands `"%V"` into `"D:\"`,
/// which MSVC/Rust argv splitting can pass as `D:\"` (a stray trailing quote).
pub fn sanitize_explorer_launch_path(raw: PathBuf) -> PathBuf {
    let s = raw.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.ends_with('"') && !raw.exists() {
        let cleaned = trimmed.trim_end_matches('"');
        if !cleaned.is_empty() {
            return PathBuf::from(cleaned);
        }
    }
    raw
}

/// Returns true when `path` is a workspace manifest file (`.code-workspace`, `.sublime-project`,
/// `.tylos-workspace`) rather than a regular source file.
pub fn is_workspace_manifest_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(ext.as_str(), "code-workspace" | "sublime-project" | "tylos-workspace")
}

/// Resolves the preferred `tylos.exe` GUI executable path for shell integration.
///
/// If invoked from `tylos-cli.exe` alongside `tylos.exe`, returns the sibling `tylos.exe`
/// rather than the CLI binary.
pub fn resolve_tylos_gui_exe() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let current = crate::dunce_canonicalize(&current);
    let fname = current
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname == "tylos.exe" || fname == "tylos" {
        return Some(current);
    }
    if let Some(dir) = current.parent() {
        for candidate in ["tylos.exe", "Tylos.exe", "tylos"] {
            let p = dir.join(candidate);
            if p.is_file() {
                return Some(crate::dunce_canonicalize(&p));
            }
        }
    }
    Some(current)
}

/// Extracts the executable path from a Windows registry shell command string such as
/// `"D:\Tools\Tylos\tylos.exe" "%V"`.
pub fn parse_registered_exe_from_command(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = rest[..end].trim();
        return (!exe.is_empty()).then(|| PathBuf::from(exe));
    }
    trimmed
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const KEY_DIRECTORY: &str = r"HKCU\Software\Classes\Directory\shell\Tylos";
    const KEY_BACKGROUND: &str = r"HKCU\Software\Classes\Directory\Background\shell\Tylos";
    const KEY_FILE: &str = r"HKCU\Software\Classes\*\shell\Tylos";

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHChangeNotify(
            wEventId: i32,
            uFlags: u32,
            dwItem1: *const core::ffi::c_void,
            dwItem2: *const core::ffi::c_void,
        );
    }

    fn notify_explorer_shell() {
        const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
        const SHCNF_IDLIST: u32 = 0x0000;
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED,
                SHCNF_IDLIST,
                core::ptr::null(),
                core::ptr::null(),
            );
        }
    }

    fn run_reg(args: &[&str]) -> Result<std::process::Output> {
        Command::new("reg.exe")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("failed to execute reg.exe")
    }

    fn reg_add_default(key: &str, value: &str) -> Result<()> {
        let out = run_reg(&["add", key, "/ve", "/t", "REG_SZ", "/d", value, "/f"])?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("reg add default failed for {key}: {}", err.trim());
        }
        Ok(())
    }

    fn reg_add_value(key: &str, name: &str, value: &str) -> Result<()> {
        let out = run_reg(&["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("reg add {name} failed for {key}: {}", err.trim());
        }
        Ok(())
    }

    fn reg_query_default(key: &str) -> Option<String> {
        let out = run_reg(&["query", key, "/ve"]).ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some(idx) = line.find("REG_SZ") {
                let val = line[idx + "REG_SZ".len()..].trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
        None
    }

    fn reg_delete_tree(key: &str) -> Result<()> {
        let out = run_reg(&["delete", key, "/f"])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            // Ignore "unable to find the specified registry key or value".
            if !stderr.contains("unable to find") && !stderr.contains("cannot find") {
                bail!("reg delete failed for {key}: {}", stderr.trim());
            }
        }
        Ok(())
    }

    fn register_verb(key: &str, exe_str: &str, arg_token: &str) -> Result<()> {
        let icon = format!("{exe_str},0");
        let cmd_key = format!(r"{key}\command");
        let cmd_val = format!("\"{exe_str}\" \"{arg_token}\"");
        reg_add_default(key, "Open with Tylos")?;
        reg_add_value(key, "Icon", &icon)?;
        reg_add_default(&cmd_key, &cmd_val)?;
        Ok(())
    }

    pub fn status() -> WindowsContextMenuStatus {
        let dir_cmd = reg_query_default(&format!(r"{KEY_DIRECTORY}\command"));
        let bg_cmd = reg_query_default(&format!(r"{KEY_BACKGROUND}\command"));
        let file_cmd = reg_query_default(&format!(r"{KEY_FILE}\command"));

        let registered_exe = dir_cmd
            .as_deref()
            .or(bg_cmd.as_deref())
            .or(file_cmd.as_deref())
            .and_then(parse_registered_exe_from_command);
        let current_exe = resolve_tylos_gui_exe();
        let matches_current_exe = match (&registered_exe, &current_exe) {
            (Some(reg), Some(cur)) => {
                crate::dunce_canonicalize(reg)
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&crate::dunce_canonicalize(cur).to_string_lossy())
            }
            _ => false,
        };

        let directory_registered = dir_cmd.is_some();
        let background_registered = bg_cmd.is_some();
        let file_registered = file_cmd.is_some();

        WindowsContextMenuStatus {
            supported: true,
            installed: directory_registered && background_registered && file_registered,
            directory_registered,
            background_registered,
            file_registered,
            registered_exe,
            current_exe,
            matches_current_exe,
        }
    }

    pub fn install(exe_path: &Path) -> Result<()> {
        let canon = crate::dunce_canonicalize(exe_path);
        if !canon.is_file() {
            bail!("Tylos executable not found at '{}'", canon.display());
        }
        let exe_str = canon
            .to_str()
            .context("executable path contains invalid UTF-8")?;
        register_verb(KEY_DIRECTORY, exe_str, "%V")?;
        register_verb(KEY_BACKGROUND, exe_str, "%V")?;
        register_verb(KEY_FILE, exe_str, "%1")?;
        notify_explorer_shell();
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        reg_delete_tree(KEY_DIRECTORY)?;
        reg_delete_tree(KEY_BACKGROUND)?;
        reg_delete_tree(KEY_FILE)?;
        notify_explorer_shell();
        Ok(())
    }
}

/// Checks whether Windows Explorer `"Open with Tylos"` context menu entries are registered.
pub fn windows_context_menu_status() -> WindowsContextMenuStatus {
    #[cfg(windows)]
    {
        win_impl::status()
    }
    #[cfg(not(windows))]
    {
        WindowsContextMenuStatus {
            supported: false,
            ..Default::default()
        }
    }
}

/// Registers `"Open with Tylos"` in Windows Explorer for folders, folder backgrounds, and files.
pub fn install_windows_context_menu(exe_path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        win_impl::install(exe_path)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_path;
        bail!("Windows Explorer context menu integration is only supported on Windows.")
    }
}

/// Removes `"Open with Tylos"` entries from Windows Explorer context menus.
pub fn uninstall_windows_context_menu() -> Result<()> {
    #[cfg(windows)]
    {
        win_impl::uninstall()
    }
    #[cfg(not(windows))]
    {
        bail!("Windows Explorer context menu integration is only supported on Windows.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_and_unquoted_registry_commands() {
        assert_eq!(
            parse_registered_exe_from_command(
                r#""D:\NguyenThanhLoc\Tools\Tylos\target\release\tylos.exe" "%V""#
            ),
            Some(PathBuf::from(
                r"D:\NguyenThanhLoc\Tools\Tylos\target\release\tylos.exe"
            ))
        );
        assert_eq!(
            parse_registered_exe_from_command(r#"C:\Tylos\tylos.exe %1"#),
            Some(PathBuf::from(r"C:\Tylos\tylos.exe"))
        );
        assert_eq!(parse_registered_exe_from_command(""), None);
    }

    #[test]
    fn sanitizes_explorer_drive_root_trailing_quote() {
        let p = sanitize_explorer_launch_path(PathBuf::from("D:\\\""));
        assert_eq!(p, PathBuf::from("D:\\"));
    }

    #[test]
    fn recognizes_workspace_manifests_vs_regular_files() {
        assert!(is_workspace_manifest_file(Path::new(
            "portal-workspace.code-workspace"
        )));
        assert!(is_workspace_manifest_file(Path::new("app.tylos-workspace")));
        assert!(!is_workspace_manifest_file(Path::new("src/main.rs")));
        assert!(!is_workspace_manifest_file(Path::new("Cargo.toml")));
    }
}
