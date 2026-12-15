//! Agent Skill (`SKILL.md`) discovery and catalog formatting.
//!
//! Discovers skills from:
//! 1. `<workspace>/.agents/skills/*/SKILL.md`
//! 2. `<workspace>/.tylos/skills/*/SKILL.md`
//! 3. `~/.tylos/skills/*/SKILL.md` (user-global fallback; project skills override same-named globals)

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Origin scope of a discovered skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    Project,
    Global,
}

/// Parsed metadata for a discovered `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: SkillScope,
}

/// Discovers all project and user-global skills, deduplicated by name (project wins).
pub fn discover_skills(workspace_root: &Path) -> Vec<SkillMetadata> {
    discover_skills_with_global(workspace_root, true)
}

/// Discovers skills under `workspace_root`, optionally scanning user-global `~/.tylos/skills`.
pub fn discover_skills_with_global(
    workspace_root: &Path,
    include_global: bool,
) -> Vec<SkillMetadata> {
    let mut roots: Vec<(SkillScope, PathBuf)> = vec![
        (
            SkillScope::Project,
            workspace_root.join(".agents").join("skills"),
        ),
        (
            SkillScope::Project,
            workspace_root.join(".tylos").join("skills"),
        ),
    ];

    if include_global && let Some(home) = dirs::home_dir() {
        roots.push((SkillScope::Global, home.join(".tylos").join("skills")));
        roots.push((SkillScope::Global, home.join(".agents").join("skills")));
        roots.push((SkillScope::Global, home.join(".claude").join("skills")));
        roots.push((
            SkillScope::Global,
            home.join(".gemini").join("config").join("skills"),
        ));
    }

    let mut seen = HashSet::new();
    let mut skills = Vec::new();

    for (scope, dir) in roots {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();

        for sub in subdirs {
            let skill_file = sub.join("SKILL.md");
            if !skill_file.is_file() {
                continue;
            }
            if let Some(meta) = parse_skill_file(&skill_file, scope) {
                let key = meta.name.to_ascii_lowercase();
                if seen.insert(key) {
                    skills.push(meta);
                }
            }
        }
    }

    skills.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    skills
}

fn parse_skill_file(path: &Path, scope: SkillScope) -> Option<SkillMetadata> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let fallback_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut body_start = 0usize;

    if let Some(after_open) = trimmed.strip_prefix("---") {
        let after_newline = after_open
            .strip_prefix("\r\n")
            .or_else(|| after_open.strip_prefix('\n'));
        if let Some(fm_and_rest) = after_newline
            && let Some(close_idx) = find_yaml_frontmatter_end(fm_and_rest)
        {
            let frontmatter = &fm_and_rest[..close_idx];
            for line in frontmatter.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = strip_yaml_quotes(v.trim());
                    if val.is_empty() {
                        continue;
                    }
                    match key.as_str() {
                        "name" => name = Some(val.to_string()),
                        "description" => description = Some(val.to_string()),
                        _ => {}
                    }
                }
            }
            // Advance body_start past frontmatter delimiter
            let prefix_len = trimmed.len() - fm_and_rest.len() + close_idx;
            body_start = trimmed[prefix_len..]
                .find('\n')
                .map(|i| prefix_len + i + 1)
                .unwrap_or(trimmed.len());
        }
    }

    let final_desc = description.unwrap_or_else(|| {
        trimmed[body_start..]
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("Custom workspace skill.")
            .chars()
            .take(200)
            .collect()
    });

    Some(SkillMetadata {
        name: name.unwrap_or(fallback_name),
        description: final_desc,
        path: path.to_path_buf(),
        scope,
    })
}

fn find_yaml_frontmatter_end(text: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let stripped = line.trim();
        if stripped == "---" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn strip_yaml_quotes(val: &str) -> &str {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        &val[1..val.len() - 1]
    } else {
        val
    }
}

/// Formats discovered skills into a concise system-prompt catalog section.
pub fn format_skills_catalog_prompt(skills: &[SkillMetadata]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## Available Skills\nRead the corresponding `SKILL.md` via `read_file` when a task matches a skill:\n",
    );
    for s in skills {
        out.push_str(&format!(
            "- **{}** (`{}`): {}\n",
            s.name,
            s.path.display(),
            s.description
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn discovers_skills_and_parses_frontmatter() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("tylos_skills_{nanos}"));
        let s1 = root.join(".agents").join("skills").join("deploy-rust");
        let s2 = root.join(".tylos").join("skills").join("audit-sql");
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();

        fs::write(
            s1.join("SKILL.md"),
            "---\nname: deploy-rust\ndescription: \"Build and release Rust crates safely\"\n---\n# Deploy\nRun cargo build --release.",
        )
        .unwrap();
        fs::write(
            s2.join("SKILL.md"),
            "# SQL Audit\nInspect SQLite WAL schemas for index coverage.\n",
        )
        .unwrap();

        let skills = discover_skills_with_global(&root, false);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "audit-sql");
        assert!(skills[0].description.contains("SQLite WAL"));
        assert_eq!(skills[1].name, "deploy-rust");
        assert_eq!(skills[1].description, "Build and release Rust crates safely");

        let prompt = format_skills_catalog_prompt(&skills);
        assert!(prompt.contains("## Available Skills"));
        assert!(prompt.contains("deploy-rust"));

        let _ = fs::remove_dir_all(root);
    }
}
