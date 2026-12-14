#[cfg(windows)]
#[test]
fn remove_worktree_unlinks_nested_ntfs_junctions_without_deleting_target() {
    use std::fs;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tylos_git::{WorktreeSetupOptions, commit, create_worktree, remove_worktree, stage_all};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn run_git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base: PathBuf = std::env::temp_dir().join(format!(
        "tylos_reg_nested_junc_{}_{nanos}",
        std::process::id()
    ));
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.name", "Tester"]);
    run_git(&repo, &["config", "user.email", "tester@tylos.dev"]);
    fs::write(repo.join(".gitignore"), "node_modules/\npackages/\n").unwrap();
    fs::write(repo.join("README.md"), "# Test\n").unwrap();
    stage_all(&repo).unwrap();
    commit(&repo, "init").unwrap();

    let nm_marker = repo.join("node_modules").join("pkg").join("index.js");
    fs::create_dir_all(nm_marker.parent().unwrap()).unwrap();
    fs::write(&nm_marker, "export default 42;\n").unwrap();

    let wt_dest = base.join("wt_nested");
    create_worktree(
        &repo,
        "feat/nested-junction",
        Some("main"),
        Some(&wt_dest),
        &WorktreeSetupOptions::default(),
    )
    .unwrap();

    // Simulate a monorepo nested NTFS junction inside the worktree
    let nested_junc = wt_dest.join("packages").join("app").join("node_modules");
    fs::create_dir_all(nested_junc.parent().unwrap()).unwrap();
    let mk_out = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&nested_junc)
        .arg(repo.join("node_modules"))
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    assert!(mk_out.status.success(), "mklink /J failed: {:?}", mk_out);

    remove_worktree(&repo, &wt_dest, true, Some("feat/nested-junction")).unwrap();
    let marker_intact = nm_marker.is_file();
    let _ = fs::remove_dir_all(&base);

    assert!(
        marker_intact,
        "remove_worktree deleted target contents through nested NTFS junction packages/app/node_modules!"
    );
}
