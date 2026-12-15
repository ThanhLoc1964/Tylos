//! Fast `.gitignore`-aware file indexing, fuzzy Quick Open (`Ctrl+P`),
//! symbol extraction (`Ctrl+Shift+O` / `Ctrl+T`), and
//! parallel project-wide search & replace (`Ctrl+Shift+F`) for Tylos.

pub mod symbols;
pub use symbols::{
    RankedSymbol, SymbolEntry, SymbolKind, extract_document_symbols, fuzzy_filter_symbols,
    index_workspace_symbols,
};

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tylos_workspace::{WorkspaceRoot, is_default_ignored_dir};

const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// A single workspace file candidate for Quick Open (`Ctrl+P`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub root_name: String,
    pub full_path: PathBuf,
    pub relative_path: PathBuf,
    pub display_path: String,
}

/// Ranked Quick Open match with fuzzy score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedFile {
    pub entry: FileEntry,
    pub score: u32,
}

/// A line match returned by project-wide search (`Ctrl+Shift+F`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub root_name: String,
    pub full_path: PathBuf,
    pub relative_path: PathBuf,
    pub line_number: usize,
    pub column: usize,
    pub match_len: usize,
    pub line_text: String,
}

/// Configurable search query options supporting Regex, Whole Word, Case, and Globs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    pub query: String,
    pub case_sensitive: bool,
    pub use_regex: bool,
    pub whole_word: bool,
    pub include_glob: String,
    pub exclude_glob: String,
    pub show_ignored: bool,
    pub max_results: usize,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            case_sensitive: false,
            use_regex: false,
            whole_word: false,
            include_glob: String::new(),
            exclude_glob: String::new(),
            show_ignored: false,
            max_results: 500,
        }
    }
}

/// Summary returned after running workspace-wide Find & Replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplaceSummary {
    pub files_modified: usize,
    pub replacements: usize,
}

/// Walks all workspace roots respecting `.gitignore` and default directory exclusions.
pub fn index_workspace_files(
    roots: &[WorkspaceRoot],
    show_ignored: bool,
    max_files: usize,
) -> Vec<FileEntry> {
    let mut results = Vec::new();

    for root in roots {
        if !root.path.exists() {
            continue;
        }
        let walker = build_walker(&root.path, show_ignored).build();
        for dent in walker.flatten() {
            if results.len() >= max_files {
                return results;
            }
            let path = dent.path();
            if !path.is_file() {
                continue;
            }
            let rel = path
                .strip_prefix(&root.path)
                .unwrap_or(path)
                .to_path_buf();
            let rel_slash = rel.to_string_lossy().replace('\\', "/");
            let display_path = if roots.len() > 1 {
                format!("{}/{}", root.name, rel_slash)
            } else {
                rel_slash
            };
            results.push(FileEntry {
                root_name: root.name.clone(),
                full_path: path.to_path_buf(),
                relative_path: rel,
                display_path,
            });
        }
    }

    results
}

/// Ranks indexed workspace files against `query` using `nucleo-matcher`.
pub fn fuzzy_filter_files(files: &[FileEntry], query: &str, limit: usize) -> Vec<RankedFile> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return files
            .iter()
            .take(limit)
            .cloned()
            .map(|entry| RankedFile { entry, score: 0 })
            .collect();
    }

    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::new(
        trimmed,
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let mut buf = Vec::new();
    let mut ranked = Vec::new();

    for entry in files {
        let haystack = Utf32Str::new(&entry.display_path, &mut buf);
        if let Some(score) = pattern.score(haystack, &mut matcher) {
            ranked.push(RankedFile {
                entry: entry.clone(),
                score,
            });
        }
    }

    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.entry.display_path.len().cmp(&b.entry.display_path.len()))
    });
    ranked.truncate(limit);
    ranked
}

/// Compiles a `Regex` from `SearchOptions`, applying literal escaping, whole-word boundaries,
/// and case sensitivity.
pub fn compile_search_regex(opts: &SearchOptions) -> Result<Regex> {
    let raw = opts.query.as_str();
    let base = if opts.use_regex {
        raw.to_string()
    } else {
        regex::escape(raw)
    };
    let pattern = if opts.whole_word {
        format!(r"\b(?:{base})\b")
    } else {
        base
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!opts.case_sensitive)
        .build()
        .context("invalid search regular expression")
}

/// Compiles a comma-separated glob string (e.g. `*.rs, src/**/*.ts`) into a `GlobSet`.
pub fn compile_glob_matcher(pattern: &str) -> Result<Option<GlobSet>> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut builder = GlobSetBuilder::new();
    let mut count = 0usize;
    for part in trimmed.split(',') {
        let pat = part.trim().replace('\\', "/");
        if pat.is_empty() {
            continue;
        }
        builder.add(Glob::new(&pat).with_context(|| format!("invalid glob pattern '{pat}'"))?);
        count += 1;
    }
    if count == 0 {
        return Ok(None);
    }
    Ok(Some(builder.build()?))
}

fn path_matches_glob(set: &GlobSet, rel_slash: &str, file_name: &str) -> bool {
    set.is_match(rel_slash) || set.is_match(file_name)
}

/// Multi-threaded workspace search supporting regex, whole word, case sensitivity, and globs.
pub fn search_workspace(roots: &[WorkspaceRoot], opts: &SearchOptions) -> Result<Vec<SearchMatch>> {
    if opts.query.trim().is_empty() {
        return Ok(Vec::new());
    }

    let regex = compile_search_regex(opts)?;
    let include_set = compile_glob_matcher(&opts.include_glob)?;
    let exclude_set = compile_glob_matcher(&opts.exclude_glob)?;
    let max_results = opts.max_results.max(1);

    let results = Arc::new(Mutex::new(Vec::<SearchMatch>::new()));
    let hit_count = Arc::new(AtomicUsize::new(0));

    for root in roots {
        if !root.path.exists() || hit_count.load(Ordering::Relaxed) >= max_results {
            continue;
        }
        let root_path = root.path.clone();
        let root_name = root.name.clone();
        let regex = regex.clone();
        let include_set = include_set.clone();
        let exclude_set = exclude_set.clone();
        let results = Arc::clone(&results);
        let hit_count = Arc::clone(&hit_count);

        build_walker(&root.path, opts.show_ignored)
            .build_parallel()
            .run(|| {
                let root_path = root_path.clone();
                let root_name = root_name.clone();
                let regex = regex.clone();
                let include_set = include_set.clone();
                let exclude_set = exclude_set.clone();
                let results = Arc::clone(&results);
                let hit_count = Arc::clone(&hit_count);

                Box::new(move |dent| {
                    if hit_count.load(Ordering::Relaxed) >= max_results {
                        return WalkState::Quit;
                    }
                    let Ok(dent) = dent else {
                        return WalkState::Continue;
                    };
                    let path = dent.path();
                    if !path.is_file() {
                        return WalkState::Continue;
                    }

                    let rel = path
                        .strip_prefix(&root_path)
                        .unwrap_or(path)
                        .to_path_buf();
                    let rel_slash = rel.to_string_lossy().replace('\\', "/");
                    let file_name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");

                    if let Some(inc) = &include_set
                        && !path_matches_glob(inc, &rel_slash, file_name)
                    {
                        return WalkState::Continue;
                    }
                    if let Some(exc) = &exclude_set
                        && path_matches_glob(exc, &rel_slash, file_name)
                    {
                        return WalkState::Continue;
                    }

                    let Ok(meta) = fs::metadata(path) else {
                        return WalkState::Continue;
                    };
                    if meta.len() > MAX_SEARCH_FILE_BYTES {
                        return WalkState::Continue;
                    }
                    let Ok(bytes) = fs::read(path) else {
                        return WalkState::Continue;
                    };
                    let probe = bytes.len().min(2048);
                    if bytes[..probe].contains(&0) {
                        return WalkState::Continue;
                    }
                    let Ok(text) = String::from_utf8(bytes) else {
                        return WalkState::Continue;
                    };

                    let mut local_hits = Vec::new();
                    for (idx, line) in text.lines().enumerate() {
                        let preview = line.trim();
                        let mut clipped: Option<String> = None;
                        for m in regex.find_iter(line) {
                            let column = line[..m.start()].chars().count() + 1;
                            let match_len = m.as_str().chars().count().max(1);
                            let line_text = clipped
                                .get_or_insert_with(|| {
                                    if preview.chars().count() > 160 {
                                        let head: String = preview.chars().take(160).collect();
                                        format!("{head}…")
                                    } else {
                                        preview.to_string()
                                    }
                                })
                                .clone();
                            local_hits.push(SearchMatch {
                                root_name: root_name.clone(),
                                full_path: path.to_path_buf(),
                                relative_path: rel.clone(),
                                line_number: idx + 1,
                                column,
                                match_len,
                                line_text,
                            });
                            if hit_count.load(Ordering::Relaxed) + local_hits.len() >= max_results {
                                break;
                            }
                        }
                        if hit_count.load(Ordering::Relaxed) + local_hits.len() >= max_results {
                            break;
                        }
                    }

                    if !local_hits.is_empty()
                        && let Ok(mut guard) = results.lock()
                    {
                        let remaining = max_results.saturating_sub(guard.len());
                        if remaining > 0 {
                            let take = remaining.min(local_hits.len());
                            guard.extend(local_hits.into_iter().take(take));
                            hit_count.store(guard.len(), Ordering::Relaxed);
                        }
                    }

                    if hit_count.load(Ordering::Relaxed) >= max_results {
                        WalkState::Quit
                    } else {
                        WalkState::Continue
                    }
                })
            });
    }

    let mut out = results.lock().map(|g| g.clone()).unwrap_or_default();
    out.sort_by(|a, b| {
        a.root_name
            .cmp(&b.root_name)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
            .then_with(|| a.line_number.cmp(&b.line_number))
    });
    out.truncate(max_results);
    Ok(out)
}

/// Searches UTF-8 text files across workspace roots for `query`.
pub fn search_workspace_text(
    roots: &[WorkspaceRoot],
    query: &str,
    case_sensitive: bool,
    show_ignored: bool,
    max_results: usize,
) -> Vec<SearchMatch> {
    let opts = SearchOptions {
        query: query.to_string(),
        case_sensitive,
        show_ignored,
        max_results,
        ..Default::default()
    };
    search_workspace(roots, &opts).unwrap_or_default()
}

/// Replaces all matches in `path` preserving the original LF or CRLF line ending.
/// Returns the number of replacements applied.
pub fn replace_in_file(
    path: &Path,
    regex: &Regex,
    use_regex: bool,
    replacement: &str,
) -> Result<usize> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        return Ok(0);
    }
    let bytes = fs::read(path)?;
    let probe = bytes.len().min(2048);
    if bytes[..probe].contains(&0) {
        return Ok(0);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(0);
    };

    let has_crlf = text.contains("\r\n");
    let normalized = text.replace("\r\n", "\n");
    let count = regex.find_iter(&normalized).count();
    if count == 0 {
        return Ok(0);
    }

    let replaced = if use_regex {
        regex.replace_all(&normalized, replacement).into_owned()
    } else {
        regex
            .replace_all(&normalized, regex::NoExpand(replacement))
            .into_owned()
    };

    let final_text = if has_crlf {
        replaced.replace('\n', "\r\n")
    } else {
        replaced
    };
    fs::write(path, final_text.as_bytes())?;
    Ok(count)
}

/// Replaces all matches of `opts` inside an in-memory string (used for dirty open editor tabs).
pub fn replace_in_text(
    text: &str,
    opts: &SearchOptions,
    replacement: &str,
) -> Result<(String, usize)> {
    if opts.query.trim().is_empty() {
        return Ok((text.to_string(), 0));
    }
    let regex = compile_search_regex(opts)?;
    let count = regex.find_iter(text).count();
    if count == 0 {
        return Ok((text.to_string(), 0));
    }
    let replaced = if opts.use_regex {
        regex.replace_all(text, replacement).into_owned()
    } else {
        regex
            .replace_all(text, regex::NoExpand(replacement))
            .into_owned()
    };
    Ok((replaced, count))
}

/// Replaces all matches of `opts` in a single file on disk, returning the replacement count.
pub fn replace_in_single_file(
    path: &Path,
    opts: &SearchOptions,
    replacement: &str,
) -> Result<usize> {
    if opts.query.trim().is_empty() {
        return Ok(0);
    }
    let regex = compile_search_regex(opts)?;
    replace_in_file(path, &regex, opts.use_regex, replacement)
}

/// Replaces a single specific occurrence at 1-based `(line_number, column)` with char length `match_len`.
pub fn replace_single_match_in_file(
    path: &Path,
    line_number: usize,
    column: usize,
    match_len: usize,
    replacement: &str,
) -> Result<bool> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8(bytes)?;
    let has_crlf = text.contains("\r\n");
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(ToString::to_string).collect();
    let idx = line_number.saturating_sub(1);
    if idx >= lines.len() {
        return Ok(false);
    }
    let line = &lines[idx];
    let start_char = column.saturating_sub(1);
    let end_char = start_char.saturating_add(match_len);
    let start_byte = line
        .char_indices()
        .nth(start_char)
        .map(|(b, _)| b)
        .unwrap_or(line.len());
    let end_byte = line
        .char_indices()
        .nth(end_char)
        .map(|(b, _)| b)
        .unwrap_or(line.len());
    if start_byte > end_byte || end_byte > line.len() {
        return Ok(false);
    }
    let mut updated_line = String::with_capacity(line.len() + replacement.len());
    updated_line.push_str(&line[..start_byte]);
    updated_line.push_str(replacement);
    updated_line.push_str(&line[end_byte..]);
    lines[idx] = updated_line;

    let joined = lines.join("\n");
    let final_text = if has_crlf {
        joined.replace('\n', "\r\n")
    } else {
        joined
    };
    fs::write(path, final_text.as_bytes())?;
    Ok(true)
}

/// Replaces all workspace matches for `opts` with `replacement`, returning counts.
pub fn replace_in_workspace(
    roots: &[WorkspaceRoot],
    opts: &SearchOptions,
    replacement: &str,
) -> Result<ReplaceSummary> {
    replace_in_workspace_excluding(roots, opts, replacement, &HashSet::new())
}

/// Replaces all workspace matches for `opts` with `replacement`, skipping any paths in `skip_paths`
/// (e.g., dirty open tabs handled in-memory by the editor).
pub fn replace_in_workspace_excluding(
    roots: &[WorkspaceRoot],
    opts: &SearchOptions,
    replacement: &str,
    skip_paths: &HashSet<PathBuf>,
) -> Result<ReplaceSummary> {
    if opts.query.trim().is_empty() {
        return Ok(ReplaceSummary::default());
    }

    let regex = compile_search_regex(opts)?;
    let include_set = compile_glob_matcher(&opts.include_glob)?;
    let exclude_set = compile_glob_matcher(&opts.exclude_glob)?;

    let mut summary = ReplaceSummary::default();
    let mut visited = HashSet::<PathBuf>::new();

    for root in roots {
        if !root.path.exists() {
            continue;
        }
        let walker = build_walker(&root.path, opts.show_ignored).build();
        for dent in walker.flatten() {
            let path = dent.path();
            if !path.is_file() || !visited.insert(path.to_path_buf()) {
                continue;
            }
            if skip_paths.contains(path) {
                continue;
            }
            let rel = path
                .strip_prefix(&root.path)
                .unwrap_or(path)
                .to_path_buf();
            let rel_slash = rel.to_string_lossy().replace('\\', "/");
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");

            if let Some(inc) = &include_set
                && !path_matches_glob(inc, &rel_slash, file_name)
            {
                continue;
            }
            if let Some(exc) = &exclude_set
                && path_matches_glob(exc, &rel_slash, file_name)
            {
                continue;
            }

            if let Ok(count) = replace_in_file(path, &regex, opts.use_regex, replacement)
                && count > 0
            {
                summary.files_modified += 1;
                summary.replacements += count;
            }
        }
    }

    Ok(summary)
}

fn build_walker(root: &Path, show_ignored: bool) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(!show_ignored)
        .git_global(false)
        .git_exclude(!show_ignored)
        .filter_entry(move |entry| {
            if show_ignored {
                return true;
            }
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !is_default_ignored_dir(&name)
        });
    builder
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn indexes_filters_and_searches_workspace() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("tylos_search_{nanos}"));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("node_modules/pkg")).unwrap();
        fs::write(base.join("src/commit_ai.rs"), "pub fn generate_commit() {}\n").unwrap();
        fs::write(base.join("src/main.rs"), "fn main() { println!(\"Tylos\"); }\n").unwrap();
        fs::write(
            base.join("node_modules/pkg/index.js"),
            "function generate_commit() {}\n",
        )
        .unwrap();

        let roots = vec![WorkspaceRoot {
            name: "tylos".to_string(),
            path: base.clone(),
            is_git_repo: false,
        }];

        let files = index_workspace_files(&roots, false, 1000);
        assert_eq!(files.len(), 2);

        let ranked = fuzzy_filter_files(&files, "cmai", 10);
        assert!(!ranked.is_empty());
        assert!(ranked[0].entry.display_path.contains("commit_ai.rs"));

        let hits = search_workspace_text(&roots, "generate_commit", false, false, 50);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 1);
        assert_eq!(hits[0].column, 8);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn supports_regex_whole_word_globs_and_replace() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("tylos_replace_{nanos}"));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(
            base.join("src/app.rs"),
            "let foo = 1;\r\nlet foobar = 2;\r\n",
        )
        .unwrap();
        fs::write(base.join("src/notes.md"), "foo in markdown\n").unwrap();

        let roots = vec![WorkspaceRoot {
            name: "tylos".to_string(),
            path: base.clone(),
            is_git_repo: false,
        }];

        let opts = SearchOptions {
            query: "foo".to_string(),
            case_sensitive: true,
            use_regex: false,
            whole_word: true,
            include_glob: "*.rs".to_string(),
            exclude_glob: String::new(),
            show_ignored: false,
            max_results: 50,
        };
        let hits = search_workspace(&roots, &opts).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 1);

        let summary = replace_in_workspace(&roots, &opts, "baz").unwrap();
        assert_eq!(summary.files_modified, 1);
        assert_eq!(summary.replacements, 1);

        let raw = fs::read_to_string(base.join("src/app.rs")).unwrap();
        assert_eq!(raw, "let baz = 1;\r\nlet foobar = 2;\r\n");
        let md = fs::read_to_string(base.join("src/notes.md")).unwrap();
        assert_eq!(md, "foo in markdown\n");

        let _ = fs::remove_dir_all(base);
    }
}
