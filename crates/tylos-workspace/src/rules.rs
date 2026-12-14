//! Project instruction / rules discovery and prompt assembly.
//!
//! Automatically loads project rule files (`AGENTS.md`, `CLAUDE.md`,
//! `.tylos/rules.md`, `.cursorrules`, `.cursor/rules/*.{md,mdc}`,
//! `.agents/rules/*.md`, and `.tylos/MEMORY.md`) in deterministic order,
//! capped at 64 KB total. Also supports global `~/.tylos/rules.md` and
//! recursive monorepo `AGENTS.md` discovery via [`load_effective_rules`].

use std::fs;
use std::path::{Path, PathBuf};

/// Hard cap on total project rules size (64 KB).
pub const MAX_PROJECT_RULES_BYTES: usize = 64 * 1024;

const TRUNCATION_MARKER: &str = "\n...[truncated at 64 KB limit]";

/// A single project rule file discovered under a project root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRuleFile {
    pub source_name: String,
    pub path: PathBuf,
    pub content: String,
}

/// Aggregated project rules ready for injection into agent system prompts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectRules {
    pub files: Vec<LoadedRuleFile>,
    pub combined_system_prompt: String,
    pub truncated: bool,
}

impl ProjectRules {
    /// Returns `true` if no non-empty rule files were discovered.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Truncates `s` to at most `max_bytes` along a valid UTF-8 character boundary.
fn truncate_utf8_to_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Discovers and loads project rule files from `project_root` in deterministic order:
/// 1. `AGENTS.md`
/// 2. `CLAUDE.md`
/// 3. `.tylos/rules.md`
/// 4. `.cursorrules`
/// 5. `.cursor/rules/*.{md,mdc}` (sorted lexicographically by filename)
/// 6. `.agents/rules/*.md` (sorted lexicographically by filename)
/// 7. `.tylos/MEMORY.md` (persistent project memory)
///
/// Total combined prompt output is capped at `MAX_PROJECT_RULES_BYTES` (64 KB).
pub fn load_project_rules(project_root: &Path) -> ProjectRules {
    load_effective_rules(project_root, None, false)
}

/// Discovers rules combining optional user-global `~/.tylos/rules.md`, project root rules,
/// recursive nested `AGENTS.md` files along `active_subpath`, and `.tylos/MEMORY.md`.
pub fn load_effective_rules(
    project_root: &Path,
    active_subpath: Option<&Path>,
    include_global: bool,
) -> ProjectRules {
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();

    if include_global && let Some(home) = dirs::home_dir() {
        candidates.push((
            "~/.tylos/rules.md".to_string(),
            home.join(".tylos").join("rules.md"),
        ));
        candidates.push((
            "~/.tylos/MEMORY.md".to_string(),
            home.join(".tylos").join("MEMORY.md"),
        ));
    }

    candidates.extend([
        ("AGENTS.md".to_string(), project_root.join("AGENTS.md")),
        ("CLAUDE.md".to_string(), project_root.join("CLAUDE.md")),
        (
            ".tylos/rules.md".to_string(),
            project_root.join(".tylos").join("rules.md"),
        ),
        (
            ".cursorrules".to_string(),
            project_root.join(".cursorrules"),
        ),
    ]);

    collect_dir_rules(
        &project_root.join(".cursor").join("rules"),
        ".cursor/rules",
        &["md", "mdc"],
        &mut candidates,
    );
    collect_dir_rules(
        &project_root.join(".agents").join("rules"),
        ".agents/rules",
        &["md", "mdc"],
        &mut candidates,
    );

    // Recursive monorepo `AGENTS.md` discovery from project_root down to active_subpath
    if let Some(sub) = active_subpath {
        let rel = sub.strip_prefix(project_root).unwrap_or(sub);
        let mut cur = project_root.to_path_buf();
        let mut rel_accum = PathBuf::new();
        for comp in rel.components() {
            if let std::path::Component::Normal(seg) = comp {
                cur.push(seg);
                rel_accum.push(seg);
                let dir_to_check = if cur.is_file() {
                    continue;
                } else {
                    cur.as_path()
                };
                let nested = dir_to_check.join("AGENTS.md");
                if nested.is_file() {
                    let display = format!(
                        "{}/AGENTS.md",
                        rel_accum.to_string_lossy().replace('\\', "/")
                    );
                    candidates.push((display, nested));
                }
            }
        }
    }

    candidates.push((
        ".tylos/MEMORY.md".to_string(),
        project_root.join(".tylos").join("MEMORY.md"),
    ));

    assemble_rules(candidates)
}

fn collect_dir_rules(
    dir: &Path,
    prefix: &str,
    allowed_exts: &[&str],
    out: &mut Vec<(String, PathBuf)>,
) {
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut found: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !allowed_exts.iter().any(|a| ext.eq_ignore_ascii_case(a)) {
                return None;
            }
            let file_name = entry.file_name().to_string_lossy().to_string();
            Some((format!("{prefix}/{file_name}"), path))
        })
        .collect();

    found.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });
    out.extend(found);
}

/// Returns the project-level persistent memory file path (`<project>/.tylos/MEMORY.md`).
pub fn project_memory_path(project_root: &Path) -> PathBuf {
    project_root.join(".tylos").join("MEMORY.md")
}

/// Returns the user-global persistent memory file path (`~/.tylos/MEMORY.md`).
pub fn global_memory_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".tylos").join("MEMORY.md"))
}

/// Appends a persistent memory entry to `.tylos/MEMORY.md` (`scope == "project"`)
/// or `~/.tylos/MEMORY.md` (`scope == "global"`), creating parent folders as needed.
pub fn append_memory_entry(
    project_root: &Path,
    scope: &str,
    content: &str,
) -> anyhow::Result<PathBuf> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        anyhow::bail!("memory content must not be empty");
    }
    let path = if scope.eq_ignore_ascii_case("global") {
        global_memory_path().ok_or_else(|| anyhow::anyhow!("cannot locate home directory"))?
    } else {
        project_memory_path(project_root)
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut existing = fs::read_to_string(&path).unwrap_or_default();
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    if existing.trim().is_empty() {
        existing.push_str("# Tylos Persistent Memory\n\n");
    }
    let formatted = if trimmed.starts_with("- ") || trimmed.starts_with("## ") {
        format!("{trimmed}\n")
    } else {
        format!("- {trimmed}\n")
    };
    existing.push_str(&formatted);
    fs::write(&path, existing)?;
    Ok(path)
}

/// Reads project and global memory files as `(scope_label, path, content)` tuples.
pub fn read_memories(project_root: &Path) -> Vec<(String, PathBuf, String)> {
    let mut out = Vec::new();
    let proj_path = project_memory_path(project_root);
    if proj_path.is_file()
        && let Ok(text) = fs::read_to_string(&proj_path)
        && !text.trim().is_empty()
    {
        out.push(("project".to_string(), proj_path, text));
    }
    if let Some(glob_path) = global_memory_path()
        && glob_path.is_file()
        && let Ok(text) = fs::read_to_string(&glob_path)
        && !text.trim().is_empty()
    {
        out.push(("global".to_string(), glob_path, text));
    }
    out
}

/// Searches persistent project and global memory lines case-insensitively.
pub fn search_memories(project_root: &Path, query: &str) -> Vec<(String, String)> {
    let needle = query.trim().to_ascii_lowercase();
    let mut hits = Vec::new();
    for (scope, _, text) in read_memories(project_root) {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("# ") {
                continue;
            }
            if needle.is_empty() || trimmed.to_ascii_lowercase().contains(&needle) {
                hits.push((scope.clone(), trimmed.to_string()));
            }
        }
    }
    hits
}

/// Strips optional YAML frontmatter from `.mdc`/`.md` rule files while preserving any `globs:` scope.
fn normalize_rule_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("---") {
        let after_nl = after_open
            .strip_prefix("\r\n")
            .or_else(|| after_open.strip_prefix('\n'));
        if let Some(rest) = after_nl {
            let mut offset = 0usize;
            let mut end_idx = None;
            for line in rest.split_inclusive('\n') {
                if line.trim() == "---" {
                    end_idx = Some((offset, offset + line.len()));
                    break;
                }
                offset += line.len();
            }
            if let Some((fm_end, body_start)) = end_idx {
                let fm = &rest[..fm_end];
                let body = rest[body_start..].trim();
                let mut globs_hint: Option<String> = None;
                for line in fm.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("globs")
                    {
                        let cleaned = v.trim().trim_matches('"').trim_matches('\'');
                        if !cleaned.is_empty() {
                            globs_hint = Some(cleaned.to_string());
                        }
                    }
                }
                if body.is_empty() {
                    return String::new();
                }
                return match globs_hint {
                    Some(g) => format!("[Applies to: {g}]\n{body}"),
                    None => body.to_string(),
                };
            }
        }
    }
    trimmed.to_string()
}

fn assemble_rules(candidates: Vec<(String, PathBuf)>) -> ProjectRules {
    let mut files = Vec::new();
    let mut combined = String::new();
    let mut truncated = false;

    for (source_name, path) in candidates {
        if !path.is_file() {
            continue;
        }
        let Ok(raw_bytes) = fs::read(&path) else {
            continue;
        };
        let raw_text = String::from_utf8_lossy(&raw_bytes);
        let normalized = normalize_rule_text(&raw_text);
        let trimmed = normalized.as_str();
        if trimmed.is_empty() {
            continue;
        }

        let sep = if combined.is_empty() { "" } else { "\n\n" };
        let header = format!("# {source_name}\n");
        let fixed_overhead = sep.len() + header.len();

        if combined.len() + fixed_overhead >= MAX_PROJECT_RULES_BYTES {
            truncated = true;
            break;
        }

        let available = MAX_PROJECT_RULES_BYTES - combined.len() - fixed_overhead;
        if trimmed.len() <= available {
            combined.push_str(sep);
            combined.push_str(&header);
            combined.push_str(trimmed);
            files.push(LoadedRuleFile {
                source_name,
                path,
                content: trimmed.to_string(),
            });
        } else if available <= TRUNCATION_MARKER.len() {
            // Remaining budget cannot fit both content and the truncation marker.
            truncated = true;
            break;
        } else {
            let content_budget = available - TRUNCATION_MARKER.len();
            let snippet = truncate_utf8_to_bytes(trimmed, content_budget);
            let mut final_content = String::with_capacity(snippet.len() + TRUNCATION_MARKER.len());
            final_content.push_str(snippet);
            final_content.push_str(TRUNCATION_MARKER);

            combined.push_str(sep);
            combined.push_str(&header);
            combined.push_str(&final_content);
            files.push(LoadedRuleFile {
                source_name,
                path,
                content: final_content,
            });
            truncated = true;
            break;
        }
    }

    debug_assert!(combined.len() <= MAX_PROJECT_RULES_BYTES);

    ProjectRules {
        files,
        combined_system_prompt: combined,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_rules_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_rule_files_in_deterministic_order() {
        let base = temp_dir("order");
        fs::create_dir_all(base.join(".tylos")).unwrap();
        fs::create_dir_all(base.join(".cursor").join("rules")).unwrap();

        fs::write(base.join("AGENTS.md"), "Rule 1: AGENTS").unwrap();
        fs::write(base.join("CLAUDE.md"), "Rule 2: CLAUDE").unwrap();
        fs::write(base.join(".tylos").join("rules.md"), "Rule 3: TYLOS").unwrap();
        fs::write(base.join(".cursorrules"), "Rule 4: CURSORRULES").unwrap();
        fs::write(base.join(".cursor").join("rules").join("z-last.md"), "Rule Z").unwrap();
        fs::write(base.join(".cursor").join("rules").join("a-first.md"), "Rule A").unwrap();
        fs::write(base.join(".cursor").join("rules").join("ignored.txt"), "Not markdown").unwrap();
        // Empty file should be skipped
        fs::write(base.join(".cursor").join("rules").join("empty.md"), "   \n  ").unwrap();

        let rules = load_project_rules(&base);
        assert!(!rules.is_empty());
        assert!(!rules.truncated);
        let names: Vec<_> = rules.files.iter().map(|f| f.source_name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "AGENTS.md",
                "CLAUDE.md",
                ".tylos/rules.md",
                ".cursorrules",
                ".cursor/rules/a-first.md",
                ".cursor/rules/z-last.md",
            ]
        );
        assert!(rules.combined_system_prompt.contains("# AGENTS.md\nRule 1: AGENTS"));
        assert!(rules.combined_system_prompt.contains("# .cursor/rules/a-first.md\nRule A"));
        assert!(!rules.combined_system_prompt.contains("Not markdown"));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn enforces_64kb_total_cap_on_utf8_boundaries() {
        let base = temp_dir("cap");
        // Multi-byte UTF-8 characters near the boundary
        let chunk = "Xin chào Việt Nam! ".repeat(4000);
        assert!(chunk.len() > MAX_PROJECT_RULES_BYTES);
        fs::write(base.join("AGENTS.md"), &chunk).unwrap();
        fs::write(base.join("CLAUDE.md"), "Should not be loaded after cap").unwrap();

        let rules = load_project_rules(&base);
        assert!(rules.truncated);
        assert_eq!(rules.files.len(), 1);
        assert!(rules.combined_system_prompt.len() <= MAX_PROJECT_RULES_BYTES);
        assert!(rules.combined_system_prompt.contains("...[truncated at 64 KB limit]"));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn loads_mdc_globs_agents_rules_memory_and_nested_monorepo_agents_md() {
        let base = temp_dir("monorepo");
        fs::create_dir_all(base.join(".cursor").join("rules")).unwrap();
        fs::create_dir_all(base.join(".agents").join("rules")).unwrap();
        fs::create_dir_all(base.join(".tylos")).unwrap();
        fs::create_dir_all(base.join("crates").join("api")).unwrap();

        fs::write(
            base.join(".cursor").join("rules").join("rust.mdc"),
            "---\nglobs: \"**/*.rs\"\n---\nPrefer Result over unwrap.",
        )
        .unwrap();
        fs::write(
            base.join(".agents").join("rules").join("style.md"),
            "Keep functions concise.",
        )
        .unwrap();
        fs::write(
            base.join("crates").join("api").join("AGENTS.md"),
            "API crate uses axum.",
        )
        .unwrap();
        fs::write(
            base.join(".tylos").join("MEMORY.md"),
            "SQLite WAL lives at tylos.db.",
        )
        .unwrap();

        let rules = load_effective_rules(
            &base,
            Some(Path::new("crates/api/src/main.rs")),
            false,
        );
        assert!(rules.combined_system_prompt.contains("[Applies to: **/*.rs]"));
        assert!(rules.combined_system_prompt.contains("Prefer Result over unwrap."));
        assert!(rules.combined_system_prompt.contains("Keep functions concise."));
        assert!(rules.combined_system_prompt.contains("# crates/api/AGENTS.md"));
        assert!(rules.combined_system_prompt.contains("API crate uses axum."));
        assert!(rules.combined_system_prompt.contains("# .tylos/MEMORY.md"));

        let _ = fs::remove_dir_all(base);
    }
}
