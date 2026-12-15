//! Cross-platform OS runtime helpers for Tylos:
//! - Keep-awake power assertion while long-running AI agents are active (`SetThreadExecutionState` on Windows)
//! - Non-blocking native desktop notifications (Windows Toast / macOS osascript / Linux notify-send)
//! - Free/total disk space telemetry for Workspace Cleanup warnings.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static KEEP_AWAKE_ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
const ES_CONTINUOUS: u32 = 0x8000_0000;
#[cfg(windows)]
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

#[cfg(windows)]
unsafe extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
    fn GetDiskFreeSpaceExW(
        lp_directory_name: *const u16,
        lp_free_bytes_available_to_caller: *mut u64,
        lp_total_number_of_bytes: *mut u64,
        lp_total_number_of_free_bytes: *mut u64,
    ) -> i32;
}

/// Enables or disables the OS keep-awake assertion so Windows/macOS will not sleep mid-agent-turn.
/// Safe to call repeatedly from UI event handlers; skips redundant OS calls when state is unchanged.
pub fn set_keep_awake(active: bool) -> bool {
    let prev = KEEP_AWAKE_ACTIVE.swap(active, Ordering::SeqCst);
    if prev == active {
        return active;
    }

    #[cfg(windows)]
    {
        let flags = if active {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            let _ = SetThreadExecutionState(flags);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if active {
            let pid = std::process::id().to_string();
            let _ = std::process::Command::new("caffeinate")
                .args(["-i", "-w", &pid])
                .spawn();
        }
    }

    active
}

/// Returns whether the keep-awake assertion is currently held by Tylos.
pub fn is_keep_awake_active() -> bool {
    KEEP_AWAKE_ACTIVE.load(Ordering::SeqCst)
}

/// Dispatches a non-blocking native OS desktop notification on a background thread.
/// Never blocks the UI thread and silently ignores environments without notification daemons.
pub fn send_os_notification(title: &str, body: &str) {
    let title = title.trim().chars().take(120).collect::<String>();
    let body = body.trim().chars().take(280).collect::<String>();
    if title.is_empty() && body.is_empty() {
        return;
    }

    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let esc_xml = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
                    .replace('\'', "&apos;")
            };
            let t_xml = esc_xml(&title);
            let b_xml = esc_xml(&body);
            let aumid = crate::TYLOS_WINDOWS_AUMID;
            let script = format!(
                "$ErrorActionPreference='SilentlyContinue';\
                 [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;\
                 [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;\
                 $xml = New-Object Windows.Data.Xml.Dom.XmlDocument;\
                 $xml.LoadXml('<toast><visual><binding template=\"ToastText02\"><text id=\"1\">{t_xml}</text><text id=\"2\">{b_xml}</text></binding></visual></toast>');\
                 $toast = [Windows.UI.Notifications.ToastNotification]::new($xml);\
                 [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{aumid}').Show($toast)"
            );
            let _ = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &script,
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }

        #[cfg(target_os = "macos")]
        {
            let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!(
                "display notification \"{}\" with title \"{}\"",
                esc(&body),
                esc(&title)
            );
            let _ = std::process::Command::new("osascript")
                .args(["-e", &script])
                .output();
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("notify-send")
                .args([&title, &body])
                .output();
        }
    });
}

/// Returns `(free_bytes_available, total_bytes)` for the volume hosting `path`.
pub fn query_disk_space_bytes(path: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut avail as *mut u64,
                &mut total as *mut u64,
                &mut total_free as *mut u64,
            )
        };
        if ok != 0 && total > 0 {
            Some((avail, total))
        } else {
            None
        }
    }

    #[cfg(not(windows))]
    {
        let out = std::process::Command::new("df")
            .args(["-k", &path.to_string_lossy()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().nth(1)?;
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 {
            let total_kb: u64 = cols[1].parse().ok()?;
            let avail_kb: u64 = cols[3].parse().ok()?;
            return Some((avail_kb.saturating_mul(1024), total_kb.saturating_mul(1024)));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_toggles_cleanly() {
        assert!(set_keep_awake(true));
        assert!(is_keep_awake_active());
        assert!(!set_keep_awake(false));
        assert!(!is_keep_awake_active());
    }

    #[test]
    fn queries_local_temp_disk_space() {
        let tmp = std::env::temp_dir();
        let space = query_disk_space_bytes(&tmp);
        assert!(space.is_some());
        let (free, total) = space.unwrap();
        assert!(total > 0);
        assert!(free <= total);
    }
}
