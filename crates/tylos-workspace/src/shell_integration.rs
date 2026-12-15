//! Windows Explorer shell context menu integration (`Open with Tylos`) in user scope (`HKCU`).
//!
//! Registers user-level shell verbs under `HKCU\Software\Classes` (no Administrator / UAC
//! privileges required), mirroring VS Code and Cursor:
//! - `Directory\shell\Tylos` (right-click on any folder)
//! - `Directory\Background\shell\Tylos` (right-click empty background inside a folder)
//! - `*\shell\Tylos` (right-click any file, including `.code-workspace`)

#[cfg(windows)]
use anyhow::Context;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Canonical Windows AppUserModelID shared across the running process, Start Menu shortcut,
/// Desktop shortcut, Taskbar pinning, and Windows Toast notifications.
pub const TYLOS_WINDOWS_AUMID: &str = "Tylos.IDE";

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

/// Current installation state of Tylos as a registered Windows Desktop App
/// (Start Menu shortcut for Windows Search, Desktop shortcut, `Win+R` App Paths,
/// `Open with...` entry, and Windows Settings -> Installed Apps registration).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsDesktopAppStatus {
    pub supported: bool,
    pub start_menu_shortcut: bool,
    pub desktop_shortcut: bool,
    pub app_paths_registered: bool,
    pub installed_app_registered: bool,
    pub start_menu_path: Option<PathBuf>,
    pub desktop_path: Option<PathBuf>,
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
    const KEY_APP_PATHS: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\App Paths\tylos.exe";
    const KEY_APPLICATIONS: &str = r"HKCU\Software\Classes\Applications\tylos.exe";
    const KEY_AUMID: &str = r"HKCU\Software\Classes\AppUserModelId\Tylos.IDE";
    const KEY_UNINSTALL: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Tylos";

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

    fn reg_add_dword(key: &str, name: &str, value: u32) -> Result<()> {
        let val_str = value.to_string();
        let out = run_reg(&["add", key, "/v", name, "/t", "REG_DWORD", "/d", &val_str, "/f"])?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("reg add dword {name} failed for {key}: {}", err.trim());
        }
        Ok(())
    }

    fn start_menu_shortcut_path() -> Option<PathBuf> {
        let appdata = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("Tylos.lnk"),
        )
    }

    fn desktop_shortcut_path() -> Option<PathBuf> {
        dirs::desktop_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Desktop")))
            .map(|d| d.join("Tylos.lnk"))
    }

    fn create_windows_shortcuts_with_aumid(
        exe_path: &Path,
        start_menu_lnk: &Path,
        desktop_lnk: Option<&Path>,
    ) -> Result<()> {
        let exe_str = exe_path
            .to_str()
            .context("executable path contains invalid UTF-8")?;
        let work_dir = exe_path
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        let sm_str = start_menu_lnk
            .to_str()
            .context("Start Menu shortcut path contains invalid UTF-8")?;
        let dt_str = desktop_lnk.and_then(|p| p.to_str()).unwrap_or("");

        // Creates `.lnk` files via native Windows Shell COM (`IShellLinkW` + `IPropertyStore`)
        // so `System.AppUserModel.ID` = `Tylos.IDE` is embedded directly into the shortcut.
        let ps_script = r#"
$ErrorActionPreference = 'Stop'
$code = @'
using System;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text;

public static class TylosShortcutHelper {
    [ComImport, Guid("00021401-0000-0000-C000-000000000046")]
    private class ShellLink {}

    [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("000214F9-0000-0000-C000-000000000046")]
    private interface IShellLinkW {
        void GetPath([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder pszFile, int cchMaxPath, IntPtr pfd, uint fFlags);
        void GetIDList(out IntPtr ppidl);
        void SetIDList(IntPtr pidl);
        void GetDescription([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder pszName, int cchMaxName);
        void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string pszName);
        void GetWorkingDirectory([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder pszDir, int cchMaxPath);
        void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string pszDir);
        void GetArguments([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder pszArgs, int cchMaxPath);
        void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string pszArgs);
        void GetHotkey(out short pwHotkey);
        void SetHotkey(short wHotkey);
        void GetShowCmd(out int piShowCmd);
        void SetShowCmd(int iShowCmd);
        void GetIconLocation([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder pszIconPath, int cchIconPath, out int piIcon);
        void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string pszIconPath, int iIcon);
        void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string pszPathRel, uint dwReserved);
        void Resolve(IntPtr hwnd, uint fFlags);
        void SetPath([MarshalAs(UnmanagedType.LPWStr)] string pszFile);
    }

    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    private struct PropertyKey {
        public Guid fmtid;
        public uint pid;
    }

    [StructLayout(LayoutKind.Explicit)]
    private struct PropVariant : IDisposable {
        [FieldOffset(0)] public ushort vt;
        [FieldOffset(8)] public IntPtr ptrVal;
        public static PropVariant FromString(string val) {
            return new PropVariant { vt = 31, ptrVal = Marshal.StringToCoTaskMemUni(val) };
        }
        public void Dispose() {
            if (vt == 31 && ptrVal != IntPtr.Zero) {
                Marshal.FreeCoTaskMem(ptrVal);
                ptrVal = IntPtr.Zero;
            }
        }
    }

    [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99")]
    private interface IPropertyStore {
        void GetCount(out uint cProps);
        void GetAt(uint iProp, out PropertyKey pkey);
        void GetValue(ref PropertyKey key, out PropVariant pv);
        void SetValue(ref PropertyKey key, ref PropVariant pv);
        void Commit();
    }

    public static void Create(string lnkPath, string targetPath, string workDir, string description, string iconPath, string aumid) {
        var dir = System.IO.Path.GetDirectoryName(lnkPath);
        if (!string.IsNullOrEmpty(dir)) System.IO.Directory.CreateDirectory(dir);
        var link = (IShellLinkW)new ShellLink();
        link.SetPath(targetPath);
        if (!string.IsNullOrEmpty(workDir)) link.SetWorkingDirectory(workDir);
        link.SetDescription(description);
        link.SetIconLocation(iconPath, 0);
        var store = (IPropertyStore)link;
        var key = new PropertyKey { fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), pid = 5 };
        var pv = PropVariant.FromString(aumid);
        try {
            store.SetValue(ref key, ref pv);
        } finally {
            pv.Dispose();
        }
        store.Commit();
        var file = (IPersistFile)link;
        file.Save(lnkPath, true);
    }
}
'@
Add-Type -TypeDefinition $code
[TylosShortcutHelper]::Create($env:TYLOS_SM_LNK, $env:TYLOS_EXE, $env:TYLOS_WD, 'Tylos - Native Multi-Agent IDE', $env:TYLOS_EXE, $env:TYLOS_AUMID)
if ($env:TYLOS_DT_LNK) {
    [TylosShortcutHelper]::Create($env:TYLOS_DT_LNK, $env:TYLOS_EXE, $env:TYLOS_WD, 'Tylos - Native Multi-Agent IDE', $env:TYLOS_EXE, $env:TYLOS_AUMID)
}
"#;

        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                ps_script,
            ])
            .env("TYLOS_EXE", exe_str)
            .env("TYLOS_WD", work_dir)
            .env("TYLOS_SM_LNK", sm_str)
            .env("TYLOS_DT_LNK", dt_str)
            .env("TYLOS_AUMID", TYLOS_WINDOWS_AUMID)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("failed to launch powershell.exe to create Windows shortcuts")?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            bail!(
                "failed to create Windows desktop/Start Menu shortcut: {} {}",
                err.trim(),
                stdout.trim()
            );
        }
        Ok(())
    }

    pub fn desktop_app_status() -> WindowsDesktopAppStatus {
        let start_menu_path = start_menu_shortcut_path();
        let desktop_path = desktop_shortcut_path();
        let start_menu_shortcut = start_menu_path.as_ref().is_some_and(|p| p.is_file());
        let desktop_shortcut = desktop_path.as_ref().is_some_and(|p| p.is_file());

        let app_path_exe = reg_query_default(KEY_APP_PATHS).map(PathBuf::from);
        let uninstall_cmd = reg_query_default(KEY_UNINSTALL).or_else(|| {
            let out = run_reg(&["query", KEY_UNINSTALL, "/v", "DisplayName"]).ok()?;
            out.status.success().then(|| "Tylos".to_string())
        });
        let app_paths_registered = app_path_exe.is_some();
        let installed_app_registered = uninstall_cmd.is_some();

        let current_exe = resolve_tylos_gui_exe();
        let matches_current_exe = match (&app_path_exe, &current_exe) {
            (Some(reg), Some(cur)) => crate::dunce_canonicalize(reg)
                .to_string_lossy()
                .eq_ignore_ascii_case(&crate::dunce_canonicalize(cur).to_string_lossy()),
            _ => false,
        };

        WindowsDesktopAppStatus {
            supported: true,
            start_menu_shortcut,
            desktop_shortcut,
            app_paths_registered,
            installed_app_registered,
            start_menu_path,
            desktop_path,
            registered_exe: app_path_exe,
            current_exe,
            matches_current_exe,
        }
    }

    pub fn install_desktop_app(
        exe_path: &Path,
        create_desktop_shortcut: bool,
    ) -> Result<WindowsDesktopAppStatus> {
        let canon = crate::dunce_canonicalize(exe_path);
        if !canon.is_file() {
            bail!("Tylos executable not found at '{}'", canon.display());
        }
        let exe_str = canon
            .to_str()
            .context("executable path contains invalid UTF-8")?;
        let exe_dir = canon
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        let icon_spec = format!("{exe_str},0");

        let sm_lnk = start_menu_shortcut_path()
            .context("unable to resolve Windows Start Menu Programs directory")?;
        let dt_lnk = if create_desktop_shortcut {
            desktop_shortcut_path()
        } else {
            None
        };
        create_windows_shortcuts_with_aumid(&canon, &sm_lnk, dt_lnk.as_deref())?;

        // 1. Register AppUserModelID for Taskbar identity & Windows notifications
        reg_add_value(KEY_AUMID, "DisplayName", "Tylos")?;
        reg_add_value(KEY_AUMID, "IconBackgroundColor", "FF0E0E10")?;
        let ico_sibling = canon.parent().map(|d| d.join("tylos.ico")).filter(|p| p.is_file());
        let icon_uri = ico_sibling
            .as_deref()
            .and_then(|p| p.to_str())
            .unwrap_or(exe_str);
        reg_add_value(KEY_AUMID, "IconUri", icon_uri)?;

        // 2. Register App Paths so Win+R -> `tylos` launches immediately
        reg_add_default(KEY_APP_PATHS, exe_str)?;
        if !exe_dir.is_empty() {
            reg_add_value(KEY_APP_PATHS, "Path", exe_dir)?;
        }

        // 3. Register Applications\tylos.exe so Windows "Open with..." shows Tylos + logo
        reg_add_value(KEY_APPLICATIONS, "FriendlyAppName", "Tylos")?;
        reg_add_default(&format!(r"{KEY_APPLICATIONS}\DefaultIcon"), &icon_spec)?;
        reg_add_default(
            &format!(r"{KEY_APPLICATIONS}\shell\open\command"),
            &format!("\"{exe_str}\" \"%1\""),
        )?;

        // 4. Register in Windows Settings -> Apps -> Installed Apps (HKCU, no UAC)
        reg_add_value(KEY_UNINSTALL, "DisplayName", "Tylos")?;
        reg_add_value(KEY_UNINSTALL, "DisplayIcon", &icon_spec)?;
        reg_add_value(KEY_UNINSTALL, "DisplayVersion", env!("CARGO_PKG_VERSION"))?;
        reg_add_value(KEY_UNINSTALL, "Publisher", "Tylos Project")?;
        if !exe_dir.is_empty() {
            reg_add_value(KEY_UNINSTALL, "InstallLocation", exe_dir)?;
        }
        reg_add_value(
            KEY_UNINSTALL,
            "UninstallString",
            &format!("\"{exe_str}\" shell-integration uninstall-app"),
        )?;
        reg_add_dword(KEY_UNINSTALL, "NoModify", 1)?;
        reg_add_dword(KEY_UNINSTALL, "NoRepair", 1)?;

        // 5. Also ensure Explorer right-click "Open with Tylos" is updated to the same exe
        let _ = install(&canon);

        notify_explorer_shell();
        Ok(desktop_app_status())
    }

    pub fn uninstall_desktop_app() -> Result<()> {
        if let Some(sm) = start_menu_shortcut_path()
            && sm.is_file()
        {
            let _ = std::fs::remove_file(sm);
        }
        if let Some(dt) = desktop_shortcut_path()
            && dt.is_file()
        {
            let _ = std::fs::remove_file(dt);
        }
        reg_delete_tree(KEY_APP_PATHS)?;
        reg_delete_tree(KEY_APPLICATIONS)?;
        reg_delete_tree(KEY_AUMID)?;
        reg_delete_tree(KEY_UNINSTALL)?;
        let _ = uninstall();
        notify_explorer_shell();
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

/// Checks whether Tylos is registered as a Windows Desktop App (Start Menu shortcut,
/// Desktop shortcut, App Paths, and Windows Installed Apps).
pub fn windows_desktop_app_status() -> WindowsDesktopAppStatus {
    #[cfg(windows)]
    {
        win_impl::desktop_app_status()
    }
    #[cfg(not(windows))]
    {
        WindowsDesktopAppStatus {
            supported: false,
            ..Default::default()
        }
    }
}

/// Registers Tylos as a native Windows Desktop App (user scope, zero Admin/UAC):
/// creates Start Menu & optional Desktop shortcuts with `AppUserModelID = Tylos.IDE`,
/// registers `Win+R` App Paths, `"Open with..."`, Installed Apps, and Explorer context menu.
pub fn install_windows_desktop_app(
    exe_path: &Path,
    create_desktop_shortcut: bool,
) -> Result<WindowsDesktopAppStatus> {
    #[cfg(windows)]
    {
        win_impl::install_desktop_app(exe_path, create_desktop_shortcut)
    }
    #[cfg(not(windows))]
    {
        let _ = (exe_path, create_desktop_shortcut);
        bail!("Windows desktop app registration is only supported on Windows.")
    }
}

/// Removes Tylos Start Menu/Desktop shortcuts, App Paths, Installed Apps entry, and context menu.
pub fn uninstall_windows_desktop_app() -> Result<()> {
    #[cfg(windows)]
    {
        win_impl::uninstall_desktop_app()
    }
    #[cfg(not(windows))]
    {
        bail!("Windows desktop app registration is only supported on Windows.")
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
