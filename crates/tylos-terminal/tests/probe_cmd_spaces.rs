#[cfg(windows)]
#[test]
fn cmd_shim_in_path_with_spaces_and_spaced_args_executes_cleanly() {
    use std::fs;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tylos_terminal::{
        TerminalSession, TerminalSpawnOptions, TerminalStatus, read_persisted_log_from,
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "tylos_reg_cmd_spaces_{}_{nanos}",
        std::process::id()
    ));
    let space_dir = base.join("dir with spaces");
    fs::create_dir_all(&space_dir).unwrap();

    let cmd_path = space_dir.join("my tool.cmd");
    fs::write(&cmd_path, "@echo off\r\necho CMD_OK:%~1^|%~2\r\n").unwrap();

    let log_path = base.join("cmd.log");
    let (session, _rx) = TerminalSession::spawn_command(TerminalSpawnOptions {
        log_path_override: Some(log_path.clone()),
        cwd: space_dir.clone(),
        program: cmd_path.to_string_lossy().into_owned(),
        args: vec!["arg one".to_string(), "arg two".to_string()],
        rows: 24,
        cols: 120,
        ..Default::default()
    })
    .expect("spawn_command for .cmd shim in path with spaces");

    let mut status_rx = session.subscribe_status();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && session.status() != TerminalStatus::Exited {
        std::thread::sleep(Duration::from_millis(40));
    }
    let mut exit_code = None;
    while let Ok(ev) = status_rx.try_recv() {
        if ev.status == TerminalStatus::Exited {
            exit_code = ev.exit_code;
        }
    }

    let out = read_persisted_log_from(&log_path, 50).unwrap();
    drop(session);
    let _ = fs::remove_dir_all(&base);

    assert_eq!(
        exit_code,
        Some(0),
        "expected exit code 0 for .cmd shim with spaces, got {exit_code:?}; output={out:?}"
    );
    assert!(
        out.contains("CMD_OK:arg one|arg two"),
        "expected .cmd shim with spaces + spaced args to receive intact args, got: {out:?}"
    );
}
