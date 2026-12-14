use std::path::PathBuf;
use tylos_agent::AgentStatus;
use tylos_search::FileEntry;
use tylos_ui::agent_chat::{compose_prompt_with_attachments, resolve_at_file_mentions};
use tylos_ui::agent_inbox::{InboxBucket, classify_inbox_bucket};
use tylos_workspace::PersistedTaskStatus;

fn sample_files() -> Vec<FileEntry> {
    vec![
        FileEntry {
            root_name: "repo".to_string(),
            full_path: PathBuf::from(r"d:\repo\src\main.rs"),
            relative_path: PathBuf::from(r"src\main.rs"),
            display_path: "src/main.rs".to_string(),
        },
        FileEntry {
            root_name: "repo".to_string(),
            full_path: PathBuf::from(r"d:\repo\src\agent_hub.rs"),
            relative_path: PathBuf::from(r"src\agent_hub.rs"),
            display_path: "src/agent_hub.rs".to_string(),
        },
    ]
}

#[test]
fn at_file_mentions_match_windows_backslash_queries() {
    let files = sample_files();
    let (q, hits) = resolve_at_file_mentions(&files, r"Check @src\agent_hub", 5).unwrap();
    assert_eq!(q, r"src\agent_hub");
    assert!(
        !hits.is_empty(),
        "expected Windows backslash @src\\agent_hub query to match src/agent_hub.rs"
    );
    assert_eq!(hits[0].display_path, "src/agent_hub.rs");
}

#[test]
fn compose_prompt_normalizes_slashes_and_checks_token_boundaries() {
    let composed = compose_prompt_with_attachments(
        "Inspect @src/main.rs please",
        &[r"src\main.rs".to_string()],
    );
    assert!(
        !composed.contains("Attached files:"),
        "backslash vs forward slash attachment duplicated in prompt:\n{composed}"
    );

    let composed_prefix = compose_prompt_with_attachments(
        "Compare against @src/main.rs.bak",
        &["src/main.rs".to_string()],
    );
    assert!(
        composed_prefix.contains("- `src/main.rs`"),
        "prefix match `@src/main.rs` falsely matched `@src/main.rs.bak`:\n{composed_prefix}"
    );
}

#[test]
fn inbox_live_status_overrides_stale_persisted_status() {
    assert_eq!(
        classify_inbox_bucket(
            PersistedTaskStatus::Running,
            Some(AgentStatus::Failed),
            0,
            0
        ),
        InboxBucket::FailedOrExited
    );
    assert_eq!(
        classify_inbox_bucket(
            PersistedTaskStatus::Running,
            Some(AgentStatus::Exited),
            0,
            0
        ),
        InboxBucket::FailedOrExited
    );
    assert_eq!(
        classify_inbox_bucket(
            PersistedTaskStatus::WaitingForInput,
            Some(AgentStatus::Working),
            0,
            0
        ),
        InboxBucket::Running
    );
}
