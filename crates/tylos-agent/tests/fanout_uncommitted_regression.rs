use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tylos_agent::{FanOutBranchInfo, pick_fan_out_winner};
use tylos_git::{MergeStrategy, WorktreeSetupOptions, create_worktree, list_worktrees};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_temp_repo(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tylos_reg_fanout_{prefix}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.email", "test@tylos.dev"]);
    run_git(&dir, &["config", "user.name", "Tylos Test"]);
    fs::write(dir.join("lib.rs"), "pub fn value() -> i32 { 1 }\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);
    dir
}

#[test]
fn pick_fan_out_winner_commits_uncommitted_winner_changes_before_merge() {
    let repo = init_temp_repo("uncommitted");
    let wt_a_dir = repo.join(".tylos-worktrees").join("wt-a");
    let wt_b_dir = repo.join(".tylos-worktrees").join("wt-b");
    let wt_a = create_worktree(
        &repo,
        "fanout/g1/0-a",
        Some("main"),
        Some(&wt_a_dir),
        &WorktreeSetupOptions::default(),
    )
    .unwrap();
    let wt_b = create_worktree(
        &repo,
        "fanout/g1/1-b",
        Some("main"),
        Some(&wt_b_dir),
        &WorktreeSetupOptions::default(),
    )
    .unwrap();

    // Tier 3 NativeAi / Tier 1 ACP tools edit files in the worktree without running `git commit`.
    fs::write(wt_a.path.join("lib.rs"), "pub fn value() -> i32 { 42 }\n").unwrap();
    fs::write(wt_a.path.join("new_file.txt"), "winner content\n").unwrap();

    let branches = vec![
        FanOutBranchInfo {
            task_id: "t1".into(),
            thread_id: "th1".into(),
            agent_profile_id: "tylos-native".into(),
            branch: "fanout/g1/0-a".into(),
            base_branch: "main".into(),
            worktree_path: wt_a.path.clone(),
        },
        FanOutBranchInfo {
            task_id: "t2".into(),
            thread_id: "th2".into(),
            agent_profile_id: "codex-pty".into(),
            branch: "fanout/g1/1-b".into(),
            base_branch: "main".into(),
            worktree_path: wt_b.path.clone(),
        },
    ];

    let outcome = pick_fan_out_winner(
        &repo,
        "main",
        "fanout/g1/0-a",
        &branches,
        MergeStrategy::Merge,
        Some("winner commit"),
        true,
    )
    .unwrap();
    assert_eq!(outcome.removed_branches.len(), 2);
    assert_eq!(list_worktrees(&repo).unwrap().len(), 1);

    let main_lib = fs::read_to_string(repo.join("lib.rs")).unwrap();
    let new_file_exists = repo.join("new_file.txt").is_file();
    let _ = fs::remove_dir_all(&repo);

    assert!(
        main_lib.contains("42"),
        "expected winner's uncommitted lib.rs edit to be merged into main, got: {main_lib}"
    );
    assert!(
        new_file_exists,
        "expected winner's untracked new_file.txt to be merged into main"
    );
}
