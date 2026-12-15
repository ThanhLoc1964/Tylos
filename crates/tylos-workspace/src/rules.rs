//! Project instruction / rules discovery and prompt assembly.
//!
//! Automatically loads project rule files (`AGENTS.md`, `CLAUDE.md`,
//! `.tylos/rules.md`, `.cursorrules`, `.cursor/rules/*.{md,mdc}`,
//! `.agents/rules/*.md`, and `.tylos/MEMORY.md`) in deterministic order,
//! capped at 64 KB total. Also supports global `~/.tylos/rules.md` and
//! recursive monorepo `AGENTS.md` discovery via [`load_effective_rules`].

use crate::agent_store::{ProjectRegistry, atomic_write_bytes};
use crate::tylos_config_dir;
use serde::{Deserialize, Serialize};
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

    let imported_ctx_path = project_imported_context_path(project_root);
    if imported_ctx_path.is_file() {
        candidates.push((
            "Imported Project Chat Context".to_string(),
            imported_ctx_path,
        ));
    }

    assemble_rules(project_root, active_subpath, candidates)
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

/// Persisted external chat context entry saved for a project so every new chat
/// automatically inherits prior context from Antigravity, Cursor, Codex, Claude, etc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportedProjectContextEntry {
    pub id: String,
    pub source_label: String,
    pub title: String,
    pub updated_at_unix: u64,
    pub body: String,
}

impl Default for ImportedProjectContextEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            source_label: String::new(),
            title: String::new(),
            updated_at_unix: 0,
            body: String::new(),
        }
    }
}

const MAX_IMPORTED_CONTEXT_ENTRIES: usize = 16;
const MAX_IMPORTED_CONTEXT_MD_BYTES: usize = 24 * 1024;

/// Directory under `%APPDATA%\Tylos\project-context` holding per-project imported chat contexts
/// (kept outside git repositories so importing never dirties `git status`).
pub fn project_imported_context_dir() -> PathBuf {
    tylos_config_dir().join("project-context")
}

/// Rendered Markdown context file auto-injected by [`load_effective_rules`] for `project_root`.
pub fn project_imported_context_path(project_root: &Path) -> PathBuf {
    let pid = ProjectRegistry::project_id_for_root(project_root);
    project_imported_context_dir().join(format!("{pid}.md"))
}

fn project_imported_context_index_path(project_root: &Path) -> PathBuf {
    let pid = ProjectRegistry::project_id_for_root(project_root);
    project_imported_context_dir().join(format!("{pid}.json"))
}

/// Loads all saved imported chat context entries for `project_root`.
pub fn load_project_imported_context_entries(
    project_root: &Path,
) -> Vec<ImportedProjectContextEntry> {
    let idx_path = project_imported_context_index_path(project_root);
    let Ok(raw) = fs::read_to_string(&idx_path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<ImportedProjectContextEntry>>(&raw).unwrap_or_default()
}

fn persist_project_imported_context_entries(
    project_root: &Path,
    entries: &[ImportedProjectContextEntry],
) -> anyhow::Result<()> {
    let idx_path = project_imported_context_index_path(project_root);
    let md_path = project_imported_context_path(project_root);
    if entries.is_empty() {
        let _ = fs::remove_file(&idx_path);
        let _ = fs::remove_file(&md_path);
        return Ok(());
    }

    let json = serde_json::to_string_pretty(entries)?;
    atomic_write_bytes(&idx_path, json.as_bytes())?;

    let per_entry_bytes = (MAX_IMPORTED_CONTEXT_MD_BYTES / entries.len().max(1)).max(1_200);
    let mut md = String::from(
        "The user imported the following prior conversation context(s) for this project from external AI tools. Use them as authoritative background context so the user does not have to repeat prior decisions or architecture:\n",
    );
    for entry in entries {
        let snippet = truncate_utf8_to_bytes(entry.body.trim(), per_entry_bytes.saturating_sub(120));
        let section = format!(
            "\n## [{}] {}\n{}\n",
            entry.source_label.trim(),
            entry.title.trim(),
            snippet
        );
        if md.len() + section.len() > MAX_IMPORTED_CONTEXT_MD_BYTES {
            let remaining = MAX_IMPORTED_CONTEXT_MD_BYTES.saturating_sub(md.len() + 32);
            if remaining > 120 {
                md.push_str(truncate_utf8_to_bytes(&section, remaining));
                md.push_str("\n...[truncated]");
            }
            break;
        }
        md.push_str(&section);
    }
    atomic_write_bytes(&md_path, md.as_bytes())?;
    Ok(())
}

/// Inserts or updates imported chat context entries for `project_root` (deduplicated by `id`).
pub fn upsert_project_imported_context_entries(
    project_root: &Path,
    incoming: Vec<ImportedProjectContextEntry>,
) -> anyhow::Result<Vec<ImportedProjectContextEntry>> {
    let mut existing = load_project_imported_context_entries(project_root);
    for item in incoming {
        if item.id.trim().is_empty() || item.body.trim().is_empty() {
            continue;
        }
        if let Some(pos) = existing.iter().position(|e| e.id == item.id) {
            existing[pos] = item;
        } else {
            existing.push(item);
        }
    }
    existing.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
    existing.truncate(MAX_IMPORTED_CONTEXT_ENTRIES);
    persist_project_imported_context_entries(project_root, &existing)?;
    Ok(existing)
}

/// Removes a single saved imported chat context entry by `id`.
pub fn remove_project_imported_context_entry(
    project_root: &Path,
    id: &str,
) -> anyhow::Result<Vec<ImportedProjectContextEntry>> {
    let mut existing = load_project_imported_context_entries(project_root);
    existing.retain(|e| e.id != id);
    persist_project_imported_context_entries(project_root, &existing)?;
    Ok(existing)
}

/// Clears all persistent imported chat contexts for `project_root`.
pub fn clear_project_imported_context(project_root: &Path) -> anyhow::Result<()> {
    persist_project_imported_context_entries(project_root, &[])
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

struct ParsedRuleText {
    text: String,
    globs: Option<String>,
    always_apply: bool,
}

/// Glob matcher supporting `**` (any path segments), `*` (within segment), and `?` (single char).
fn rule_glob_matches(pattern: &str, rel_path: &str) -> bool {
    let pat = pattern
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .replace('\\', "/");
    let pat = pat.strip_prefix("./").unwrap_or(&pat);
    if pat.is_empty() {
        return true;
    }
    let path = rel_path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);

    let p: Vec<char> = pat.to_ascii_lowercase().chars().collect();
    let s: Vec<char> = path.to_ascii_lowercase().chars().collect();

    fn go(p: &[char], s: &[char], pi: usize, si: usize) -> bool {
        if pi == p.len() {
            return si == s.len();
        }
        // `**` matches across `/` boundaries; optional following `/` can also match zero dirs.
        if pi + 1 < p.len() && p[pi] == '*' && p[pi + 1] == '*' {
            let mut next_pi = pi + 2;
            while next_pi < p.len() && p[next_pi] == '*' {
                next_pi += 1;
            }
            if next_pi < p.len() && p[next_pi] == '/' {
                // `**/` matches zero directories OR one char + recurse
                if go(p, s, next_pi + 1, si) {
                    return true;
                }
            }
            for k in si..=s.len() {
                if go(p, s, next_pi, k) {
                    return true;
                }
            }
            return false;
        }
        if p[pi] == '*' {
            // Single `*` matches zero or more non-'/' characters
            let mut k = si;
            loop {
                if go(p, s, pi + 1, k) {
                    return true;
                }
                if k >= s.len() || s[k] == '/' {
                    break;
                }
                k += 1;
            }
            return false;
        }
        if si < s.len() && (p[pi] == '?' || p[pi] == s[si]) {
            return go(p, s, pi + 1, si + 1);
        }
        false
    }

    if go(&p, &s, 0, 0) {
        return true;
    }
    // Convenience: bare extension / filename patterns without `/` (like `*.rs`) match basename too.
    if !pat.contains('/')
        && let Some(file_name) = path.rsplit('/').next()
    {
        let f: Vec<char> = file_name.to_ascii_lowercase().chars().collect();
        return go(&p, &f, 0, 0);
    }
    false
}

fn globs_match_active_file(globs_spec: &str, rel_path: &str) -> bool {
    let cleaned = globs_spec.trim().trim_start_matches('[').trim_end_matches(']');
    let patterns: Vec<&str> = cleaned
        .split(|c| c == ',' || c == ';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|pat| rule_glob_matches(pat, rel_path))
}

/// Strips optional YAML frontmatter from `.mdc`/`.md` rule files while preserving `globs:` & `alwaysApply:`.
fn parse_rule_text(raw: &str) -> ParsedRuleText {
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
                let mut always_apply = false;
                for line in fm.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim();
                        let val = v.trim().trim_matches('"').trim_matches('\'');
                        if key.eq_ignore_ascii_case("globs") && !val.is_empty() {
                            globs_hint = Some(val.to_string());
                        } else if key.eq_ignore_ascii_case("alwaysApply") {
                            always_apply = val.eq_ignore_ascii_case("true");
                        }
                    }
                }
                if body.is_empty() {
                    return ParsedRuleText {
                        text: String::new(),
                        globs: globs_hint,
                        always_apply,
                    };
                }
                let text = match &globs_hint {
                    Some(g) => format!("[Applies to: {g}]\n{body}"),
                    None => body.to_string(),
                };
                return ParsedRuleText {
                    text,
                    globs: globs_hint,
                    always_apply,
                };
            }
        }
    }
    ParsedRuleText {
        text: trimmed.to_string(),
        globs: None,
        always_apply: false,
    }
}

fn assemble_rules(
    project_root: &Path,
    active_subpath: Option<&Path>,
    candidates: Vec<(String, PathBuf)>,
) -> ProjectRules {
    let mut files = Vec::new();
    let mut combined = String::new();
    let mut truncated = false;
    let active_rel: Option<String> = active_subpath.map(|sub| {
        sub.strip_prefix(project_root)
            .unwrap_or(sub)
            .to_string_lossy()
            .replace('\\', "/")
    });

    for (source_name, path) in candidates {
        if !path.is_file() {
            continue;
        }
        let Ok(raw_bytes) = fs::read(&path) else {
            continue;
        };
        let raw_text = String::from_utf8_lossy(&raw_bytes);
        let parsed = parse_rule_text(&raw_text);
        if !parsed.always_apply
            && let (Some(globs), Some(rel)) = (parsed.globs.as_deref(), active_rel.as_deref())
            && !globs_match_active_file(globs, rel)
        {
            continue;
        }
        let trimmed = parsed.text.as_str();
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

    #[test]
    fn imported_project_context_persists_dedups_and_loads_into_effective_rules() {
        let base = temp_dir("imported_ctx");
        let _ = clear_project_imported_context(&base);

        let entries = upsert_project_imported_context_entries(
            &base,
            vec![
                ImportedProjectContextEntry {
                    id: "antigravity:conv-1".into(),
                    source_label: "Antigravity".into(),
                    title: "Auth Migration Plan".into(),
                    updated_at_unix: 100,
                    body: "[User]: Migrate JWT refresh flow\n[Assistant]: Implemented rotation.".into(),
                },
                ImportedProjectContextEntry {
                    id: "cursor:comp-2".into(),
                    source_label: "Cursor".into(),
                    title: "DB Pool Tuning".into(),
                    updated_at_unix: 200,
                    body: "[User]: Fix connection leak\n[Assistant]: Set max_connections = 16.".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "cursor:comp-2");

        // Re-upserting same ID updates in place instead of duplicating.
        let updated = upsert_project_imported_context_entries(
            &base,
            vec![ImportedProjectContextEntry {
                id: "antigravity:conv-1".into(),
                source_label: "Antigravity".into(),
                title: "Auth Migration Plan v2".into(),
                updated_at_unix: 300,
                body: "[User]: Added sliding session support.".into(),
            }],
        )
        .unwrap();
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0].title, "Auth Migration Plan v2");

        // Verify load_effective_rules automatically injects it without creating files in `base`.
        let rules = load_effective_rules(&base, None, false);
        assert!(rules.combined_system_prompt.contains("Imported Project Chat Context"));
        assert!(rules.combined_system_prompt.contains("Auth Migration Plan v2"));
        assert!(rules.combined_system_prompt.contains("DB Pool Tuning"));
        assert!(!base.join(".tylos").exists());

        // Remove single entry then clear all.
        let after_rm = remove_project_imported_context_entry(&base, "cursor:comp-2").unwrap();
        assert_eq!(after_rm.len(), 1);
        clear_project_imported_context(&base).unwrap();
        assert!(load_project_imported_context_entries(&base).is_empty());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn mdc_glob_filtering_respects_active_file_and_always_apply() {
        let base = temp_dir("mdc_globs");
        let rules_dir = base.join(".cursor").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(
            rules_dir.join("rust.mdc"),
            "---\nglobs: **/*.rs\nalwaysApply: false\n---\nUse Result in Rust files.\n",
        )
        .unwrap();
        fs::write(
            rules_dir.join("frontend.mdc"),
            "---\nglobs: web/**/*.tsx, web/**/*.ts\n---\nUse strict TypeScript.\n",
        )
        .unwrap();
        fs::write(
            rules_dir.join("global.mdc"),
            "---\nglobs: **/*.py\nalwaysApply: true\n---\nAlways run CI checks.\n",
        )
        .unwrap();

        let rs_rules = load_effective_rules(&base, Some(Path::new("crates/core/src/lib.rs")), false);
        assert!(rs_rules.combined_system_prompt.contains("Use Result in Rust files."));
        assert!(!rs_rules.combined_system_prompt.contains("Use strict TypeScript."));
        assert!(rs_rules.combined_system_prompt.contains("Always run CI checks."));

        let ts_rules = load_effective_rules(&base, Some(Path::new("web/src/App.tsx")), false);
        assert!(!ts_rules.combined_system_prompt.contains("Use Result in Rust files."));
        assert!(ts_rules.combined_system_prompt.contains("Use strict TypeScript."));
        assert!(ts_rules.combined_system_prompt.contains("Always run CI checks."));

        let _ = fs::remove_dir_all(base);
    }
}
