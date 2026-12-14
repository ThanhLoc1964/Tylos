use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tylos_workspace::{MAX_PROJECT_RULES_BYTES, load_project_rules};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tylos_reg_ws_{label}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn project_rules_never_exceed_64kb_when_remaining_budget_smaller_than_marker() {
    let base = temp_dir("rules_cap");
    // "# AGENTS.md\n" is 12 bytes; leave 16 bytes below MAX_PROJECT_RULES_BYTES.
    let first_len = MAX_PROJECT_RULES_BYTES - 12 - 16;
    let mut first = "a".repeat(first_len - 4);
    first.push('🚀'); // 4-byte UTF-8 char
    assert_eq!(first.len(), first_len);

    fs::write(base.join("AGENTS.md"), &first).unwrap();
    // "\n\n# CLAUDE.md\n" is 14 bytes -> available = 2 (< 30-byte TRUNCATION_MARKER).
    fs::write(base.join("CLAUDE.md"), "Second rule file exceeding 2 bytes.").unwrap();

    let rules = load_project_rules(&base);
    let _ = fs::remove_dir_all(&base);

    assert!(rules.truncated);
    assert!(
        rules.combined_system_prompt.len() <= MAX_PROJECT_RULES_BYTES,
        "combined_system_prompt exceeded 64 KB cap: {} > {}",
        rules.combined_system_prompt.len(),
        MAX_PROJECT_RULES_BYTES
    );
}
