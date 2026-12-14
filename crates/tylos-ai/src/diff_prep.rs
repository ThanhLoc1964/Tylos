//! Smart unified diff preprocessor that strips lockfiles/minified noise and enforces token budgets.

use serde::{Deserialize, Serialize};

const NOISY_FILENAMES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "cargo.lock",
    "composer.lock",
    "poetry.lock",
    "gemfile.lock",
    "bun.lock",
    "bun.lockb",
];

const NOISY_SUFFIXES: &[&str] = &[
    ".min.js",
    ".min.css",
    ".map",
    ".svg",
    ".png",
    ".jpg",
    ".jpeg",
    ".webp",
    ".ico",
    ".woff",
    ".woff2",
    ".ttf",
    ".eot",
    ".exe",
    ".dll",
    ".pdf",
];

/// Preprocessed diff ready for a compact local LLM commit prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedDiff {
    pub content: String,
    pub included_files: Vec<String>,
    pub skipped_files: Vec<String>,
    pub truncated: bool,
}

/// Filters noisy lockfiles/assets and trims the unified diff cleanly to `max_chars`.
pub fn prepare_diff_for_prompt(raw_diff: &str, max_chars: usize) -> PreparedDiff {
    let sections = split_diff_sections(raw_diff);
    let mut included_sections = Vec::new();
    let mut included_files = Vec::new();
    let mut skipped_files = Vec::new();

    for section in sections {
        let path = extract_diff_path(&section);
        let is_binary = section.contains("GIT binary patch")
            || (section.contains("Binary files ") && section.contains(" differ"));

        if is_binary || is_noisy_path(&path) {
            if !path.is_empty() {
                skipped_files.push(path);
            }
            continue;
        }

        if !path.is_empty() {
            included_files.push(path);
        }
        included_sections.push(section);
    }

    let mut content = String::new();
    if !skipped_files.is_empty() {
        content.push_str(&format!(
            "[Skipped noisy/binary files: {}]\n\n",
            skipped_files.join(", ")
        ));
    }

    let mut truncated = false;
    for section in included_sections {
        if content.len() >= max_chars {
            truncated = true;
            break;
        }
        let remaining = max_chars.saturating_sub(content.len());
        if section.len() <= remaining {
            content.push_str(&section);
            if !content.ends_with('\n') {
                content.push('\n');
            }
        } else {
            let mut take_bytes = remaining;
            while take_bytes > 0 && !section.is_char_boundary(take_bytes) {
                take_bytes -= 1;
            }
            let slice = &section[..take_bytes];
            if let Some(last_nl) = slice.rfind('\n') {
                content.push_str(&slice[..last_nl]);
            } else {
                content.push_str(slice);
            }
            content.push_str("\n[...diff truncated to fit local model context...]\n");
            truncated = true;
            break;
        }
    }

    PreparedDiff {
        content: content.trim().to_string(),
        included_files,
        skipped_files,
        truncated,
    }
}

fn split_diff_sections(raw: &str) -> Vec<String> {
    let mut sections = Vec::new();
    let mut current = String::new();
    for line in raw.lines() {
        if line.starts_with("diff --git ") && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        current.push('\n');
    }
    if !current.trim().is_empty() {
        sections.push(current);
    }
    sections
}

fn extract_diff_path(section: &str) -> String {
    let first = section.lines().next().unwrap_or("");
    if let Some(rest) = first.strip_prefix("diff --git ")
        && let Some((_, b_part)) = rest.rsplit_once(" b/")
    {
        return b_part.trim().to_string();
    }
    String::new()
}

fn is_noisy_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if NOISY_FILENAMES.contains(&file_name) {
        return true;
    }
    NOISY_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}
