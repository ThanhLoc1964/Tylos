//! Commit message prompt construction and output cleanup.

use crate::diff_prep::PreparedDiff;
use serde::{Deserialize, Serialize};
use tylos_workspace::{CommitLanguageSetting, CommitStyleSetting};

/// Commit message generation formatting style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CommitStyle {
    #[default]
    Conventional,
    ConciseOneLine,
    DetailedBullets,
}

impl CommitStyle {
    pub fn label(self) -> &'static str {
        match self {
            Self::Conventional => "Conventional",
            Self::ConciseOneLine => "1-Line",
            Self::DetailedBullets => "Bullets",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Conventional => Self::ConciseOneLine,
            Self::ConciseOneLine => Self::DetailedBullets,
            Self::DetailedBullets => Self::Conventional,
        }
    }
}

impl From<CommitStyleSetting> for CommitStyle {
    fn from(value: CommitStyleSetting) -> Self {
        match value {
            CommitStyleSetting::Conventional => Self::Conventional,
            CommitStyleSetting::ConciseOneLine => Self::ConciseOneLine,
            CommitStyleSetting::DetailedBullets => Self::DetailedBullets,
        }
    }
}

impl From<CommitStyle> for CommitStyleSetting {
    fn from(value: CommitStyle) -> Self {
        match value {
            CommitStyle::Conventional => Self::Conventional,
            CommitStyle::ConciseOneLine => Self::ConciseOneLine,
            CommitStyle::DetailedBullets => Self::DetailedBullets,
        }
    }
}

/// Output language for generated commit messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CommitLanguage {
    #[default]
    English,
    Vietnamese,
}

impl CommitLanguage {
    pub fn label(self) -> &'static str {
        match self {
            Self::English => "EN",
            Self::Vietnamese => "VI",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::English => Self::Vietnamese,
            Self::Vietnamese => Self::English,
        }
    }
}

impl From<CommitLanguageSetting> for CommitLanguage {
    fn from(value: CommitLanguageSetting) -> Self {
        match value {
            CommitLanguageSetting::English => Self::English,
            CommitLanguageSetting::Vietnamese => Self::Vietnamese,
        }
    }
}

impl From<CommitLanguage> for CommitLanguageSetting {
    fn from(value: CommitLanguage) -> Self {
        match value {
            CommitLanguage::English => Self::English,
            CommitLanguage::Vietnamese => Self::Vietnamese,
        }
    }
}

/// Builds `(system_prompt, user_prompt)` tailored for compact coding LLMs.
pub fn build_commit_messages(
    prepared: &PreparedDiff,
    style: CommitStyle,
    lang: CommitLanguage,
) -> (String, String) {
    let style_rule = match style {
        CommitStyle::Conventional => {
            "Use Conventional Commits format: `<type>(<optional-scope>): <imperative summary>` under 72 chars. Types: feat, fix, refactor, perf, docs, style, test, chore, build. Return ONLY the commit message without markdown fences or explanations."
        }
        CommitStyle::ConciseOneLine => {
            "Write a single concise imperative commit subject line under 72 characters. Return ONLY the commit line with no quotes, no bullets, and no explanations."
        }
        CommitStyle::DetailedBullets => {
            "Use Conventional Commits for the first line (<72 chars), then a blank line, followed by 2-4 brief `- ` bullet points summarizing the key code changes. Return ONLY the commit message."
        }
    };

    let lang_rule = match lang {
        CommitLanguage::English => "Write the commit description in clear, technical English.",
        CommitLanguage::Vietnamese => {
            "Write the commit description in clear, concise Vietnamese (keep conventional type prefix like `feat:`, `fix:` in English if using Conventional Commits)."
        }
    };

    let system_prompt = format!(
        "You are an expert software engineer writing clean git commit messages from git diffs.\n{style_rule}\n{lang_rule}\nNever wrap output in ``` code blocks."
    );

    let files_summary = if prepared.included_files.is_empty() {
        String::new()
    } else {
        format!("Changed files: {}\n\n", prepared.included_files.join(", "))
    };

    let user_prompt = format!("{files_summary}Git diff:\n{}", prepared.content);
    (system_prompt, user_prompt)
}

/// Removes `<think>...</think>` reasoning traces, markdown fences, wrapping quotes,
/// and chatty preamble from raw LLM output.
pub fn clean_commit_output(raw: &str) -> String {
    let without_think = strip_thinking_blocks(raw);
    let trimmed = without_think.trim();
    let without_fence = if trimmed.starts_with("```") {
        let mut lines: Vec<&str> = trimmed.lines().collect();
        if !lines.is_empty() && lines[0].starts_with("```") {
            lines.remove(0);
        }
        if !lines.is_empty() && lines[lines.len() - 1].trim() == "```" {
            lines.pop();
        }
        lines.join("\n")
    } else {
        trimmed.to_string()
    };

    let cleaned = without_fence.trim();
    let cleaned = cleaned
        .strip_prefix("Commit message:")
        .or_else(|| cleaned.strip_prefix("Here is the commit message:"))
        .unwrap_or(cleaned)
        .trim();

    let cleaned = cleaned.trim_matches('"').trim_matches('`').trim();
    cleaned.to_string()
}

/// Strips `<think>...</think>` reasoning blocks emitted by models like DeepSeek-R1 and Qwen3.
pub fn strip_thinking_blocks(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find("<think>") {
        result.push_str(&rest[..open]);
        let after_open = &rest[open + "<think>".len()..];
        if let Some(close) = after_open.find("</think>") {
            rest = &after_open[close + "</think>".len()..];
        } else {
            // Unclosed leading `<think>` block: drop remaining thinking trace.
            return result;
        }
    }
    result.push_str(rest);
    result
}

/// Derives a concise single-line title from a user prompt or task request.
pub fn derive_concise_task_title(prompt: &str, max_chars: usize) -> String {
    let cleaned = strip_thinking_blocks(prompt);
    let first = cleaned
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('['))
        .unwrap_or("Agent Task");
    let stripped = first
        .trim_start_matches(['#', '-', '*', '/', ' '])
        .trim();
    let cap = max_chars.max(8);
    let count = stripped.chars().count();
    if count <= cap {
        stripped.to_string()
    } else {
        let head: String = stripped.chars().take(cap.saturating_sub(3)).collect();
        format!("{}...", head.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_think_tags_and_derives_concise_titles() {
        let raw = "<think>\nAnalyzing diff...\n</think>\n```text\nfeat(ai): strip reasoning blocks\n```";
        assert_eq!(clean_commit_output(raw), "feat(ai): strip reasoning blocks");
        assert_eq!(
            derive_concise_task_title("[PLAN MODE]\nRefactor authentication middleware cleanly", 28),
            "Refactor authentication m..."
        );
    }
}
