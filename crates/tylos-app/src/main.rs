#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use gpui_kit::assets::AllAssets;
use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::{
    AppContext as _, Bounds, Size, TaskExt as _, WindowBounds, px,
};
use std::collections::HashMap;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;
use tylos_debug::load_all_extensions;
use tylos_ui::{
    TylosAppView, apply_theme_and_typography, register_keybindings_with_overrides,
};
use std::io::Write as _;
use tylos_workspace::{TYLOS_WINDOWS_AUMID, load_settings, tylos_config_dir};

fn install_crash_panic_logger() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let log_path = tylos_config_dir().join("crash.log");
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_string()
            };
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let bt = std::backtrace::Backtrace::force_capture();
            let _ = writeln!(
                file,
                "=== TYLOS PANIC (unix={secs}) ===\nlocation: {location}\nmessage: {msg}\nbacktrace:\n{bt}\n"
            );
        }
        if cfg!(debug_assertions) {
            default_hook(info);
        }
    }));
}

#[cfg(windows)]
fn attach_parent_console_if_needed() {
    use core::ffi::c_void;

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const INVALID_HANDLE: *mut c_void = (-1isize) as *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> *mut c_void;
        fn SetStdHandle(nStdHandle: u32, hHandle: *mut c_void) -> i32;
        fn AttachConsole(dwProcessId: u32) -> i32;
        fn CreateFileW(
            lpFileName: *const u16,
            dwDesiredAccess: u32,
            dwShareMode: u32,
            lpSecurityAttributes: *const c_void,
            dwCreationDisposition: u32,
            dwFlagsAndAttributes: u32,
            hTemplateFile: *mut c_void,
        ) -> *mut c_void;
    }

    let is_missing = |h: *mut c_void| h.is_null() || h == INVALID_HANDLE;

    unsafe {
        let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
        let h_err = GetStdHandle(STD_ERROR_HANDLE);
        let h_in = GetStdHandle(STD_INPUT_HANDLE);

        let need_out = is_missing(h_out);
        let need_err = is_missing(h_err);
        let need_in = is_missing(h_in);

        if !need_out && !need_err {
            return;
        }

        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }

        let wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(core::iter::once(0)).collect()
        };
        let conout = wide("CONOUT$");
        let conin = wide("CONIN$");

        if need_out {
            let new_out = CreateFileW(
                conout.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                core::ptr::null(),
                OPEN_EXISTING,
                0,
                core::ptr::null_mut(),
            );
            if !is_missing(new_out) {
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, new_out);
            }
        }
        if need_err {
            let new_err = CreateFileW(
                conout.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                core::ptr::null(),
                OPEN_EXISTING,
                0,
                core::ptr::null_mut(),
            );
            if !is_missing(new_err) {
                let _ = SetStdHandle(STD_ERROR_HANDLE, new_err);
            }
        }
        if need_in {
            let new_in = CreateFileW(
                conin.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                core::ptr::null(),
                OPEN_EXISTING,
                0,
                core::ptr::null_mut(),
            );
            if !is_missing(new_in) {
                let _ = SetStdHandle(STD_INPUT_HANDLE, new_in);
            }
        }
    }
}

fn should_dispatch_cli(args: &[String]) -> bool {
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--endpoint" {
            i += 2;
            continue;
        }
        if arg.starts_with("--endpoint=") {
            i += 1;
            continue;
        }
        if matches!(arg, "--json" | "--ndjson") {
            i += 1;
            continue;
        }
        return matches!(
            arg,
            "run"
                | "mcp-serve"
                | "task"
                | "daemon"
                | "worktree"
                | "pr"
                | "schedule"
                | "projects"
                | "profiles"
                | "skill"
                | "shell-integration"
                | "update"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
        );
    }
    false
}

fn try_run_cli_subcommand() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if !should_dispatch_cli(&args) {
        return None;
    }

    #[cfg(windows)]
    attach_parent_console_if_needed();

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_env("TYLOS_LOG")
                .or_else(|_| EnvFilter::try_from_default_env())
                .unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    match tylos_cli::run_cli(&args) {
        Ok(code) => Some(code),
        Err(err) => {
            eprintln!("tylos error: {err:#}");
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_dispatch_cli;

    #[test]
    fn cli_dispatch_recognizes_task_daemon_and_leading_endpoint() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(should_dispatch_cli(&s(&["tylos", "task", "list"])));
        assert!(should_dispatch_cli(&s(&["tylos", "daemon", "status"])));
        assert!(should_dispatch_cli(&s(&["tylos", "worktree", "list"])));
        assert!(should_dispatch_cli(&s(&["tylos", "pr", "checks", "t-1"])));
        assert!(should_dispatch_cli(&s(&["tylos", "schedule", "list"])));
        assert!(should_dispatch_cli(&s(&["tylos", "--json", "projects"])));
        assert!(should_dispatch_cli(&s(&["tylos", "profiles"])));
        assert!(should_dispatch_cli(&s(&["tylos", "skill"])));
        assert!(should_dispatch_cli(&s(&["tylos", "shell-integration", "status"])));
        assert!(should_dispatch_cli(&s(&["tylos", "update"])));
        assert!(should_dispatch_cli(&s(&["tylos", "run", "fix tests"])));
        assert!(should_dispatch_cli(&s(&["tylos", "mcp-serve"])));
        assert!(should_dispatch_cli(&s(&["tylos", "--help"])));
        assert!(should_dispatch_cli(&s(&["tylos", "--version"])));
        assert!(should_dispatch_cli(&s(&[
            "tylos",
            "--endpoint",
            r"\\.\pipe\custom",
            "task",
            "list"
        ])));
        assert!(should_dispatch_cli(&s(&[
            "tylos",
            r"--endpoint=\\.\pipe\custom",
            "daemon",
            "stop"
        ])));
        assert!(!should_dispatch_cli(&s(&["tylos"])));
        assert!(!should_dispatch_cli(&s(&["tylos", "D:\\repo\\project"])));
        assert!(!should_dispatch_cli(&s(&[
            "tylos",
            "--endpoint",
            r"\\.\pipe\custom"
        ])));
    }
}

fn main() {
    if let Some(code) = try_run_cli_subcommand() {
        std::process::exit(code);
    }

    install_crash_panic_logger();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("tylos=info")),
        )
        .init();

    let cli_workspace = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .map(tylos_workspace::sanitize_explorer_launch_path);
    let settings = load_settings();
    let global_extensions = load_all_extensions(&[]);
    let mut custom_themes = Vec::new();
    let mut keybinding_overrides: HashMap<String, String> = HashMap::new();
    for ext in &global_extensions {
        custom_themes.extend(ext.manifest.themes.clone());
        for (k, v) in &ext.manifest.keybindings {
            keybinding_overrides.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &settings.custom_keybindings {
        keybinding_overrides.insert(k.clone(), v.clone());
    }

    gpui_kit::application()
        .with_assets(AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_app_identity(TYLOS_WINDOWS_AUMID, "Tylos");
            Theme::change(ThemeMode::Dark, None, cx);
            apply_theme_and_typography(&settings, &custom_themes, cx);
            register_keybindings_with_overrides(cx, &keybinding_overrides);

            let (init_w, init_h) = if let Some(display) = cx.primary_display() {
                let ds = display.bounds().size;
                let w = (f32::from(ds.width) * 0.92).clamp(1120.0, 1680.0);
                let h = (f32::from(ds.height) * 0.90).clamp(720.0, 960.0);
                (px(w), px(h))
            } else {
                (px(1480.), px(900.))
            };
            let bounds = Bounds::centered(
                None,
                Size {
                    width: init_w,
                    height: init_h,
                },
                cx,
            );
            let mut options = TitleBar::window_options();
            options.window_bounds = Some(WindowBounds::Windowed(bounds));
            options.window_min_size = Some(Size {
                width: px(960.),
                height: px(620.),
            });
            options.app_id = Some(TYLOS_WINDOWS_AUMID.to_string());
            if let Some(ref mut tb) = options.titlebar {
                tb.title = Some("Tylos".into());
            }

            gpui_kit::open_window(options, cx, move |window, cx| {
                let view = cx.new(|cx| TylosAppView::new(cli_workspace, window, cx));
                let view_for_close = view.clone();
                window.on_window_should_close(cx, move |_window, cx| {
                    view_for_close.update(cx, |v, cx| v.handle_window_close_request(cx))
                });
                view
            })
            .detach_and_log_err(cx);
        });
}
