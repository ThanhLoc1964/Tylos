//! Fast multi-language Document Symbols (`Ctrl+Shift+O`) and Workspace Symbols (`Ctrl+T`)
//! extraction and fuzzy filtering for Tylos.

use crate::FileEntry;
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_SYMBOL_FILE_BYTES: u64 = 512 * 1024;

/// Coarse language-agnostic symbol category for icons and badges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Class,
    Enum,
    Trait,
    Interface,
    TypeAlias,
    Constant,
    Module,
    Impl,
}

impl SymbolKind {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Method => "m",
            Self::Struct => "S",
            Self::Class => "C",
            Self::Enum => "E",
            Self::Trait => "T",
            Self::Interface => "I",
            Self::TypeAlias => "ty",
            Self::Constant => "K",
            Self::Module => "mod",
            Self::Impl => "imp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Class => "class",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Interface => "interface",
            Self::TypeAlias => "type",
            Self::Constant => "const",
            Self::Module => "module",
            Self::Impl => "impl",
        }
    }
}

/// Extracted outline symbol with 1-based line and column coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: SymbolKind,
    pub file_path: PathBuf,
    pub display_path: String,
    pub line: usize,
    pub column: usize,
    pub detail: String,
}

/// Ranked symbol match for fuzzy symbol pickers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedSymbol {
    pub entry: SymbolEntry,
    pub score: u32,
}

struct SymbolPatterns {
    rust_fn: Regex,
    rust_struct: Regex,
    rust_enum: Regex,
    rust_trait: Regex,
    rust_type: Regex,
    rust_const: Regex,
    rust_mod: Regex,
    rust_impl: Regex,

    ts_fn: Regex,
    ts_class: Regex,
    ts_iface: Regex,
    ts_type: Regex,
    ts_enum: Regex,
    ts_arrow: Regex,
    ts_method: Regex,

    py_def: Regex,
    py_class: Regex,

    go_func: Regex,
    go_method: Regex,
    go_type_struct: Regex,
    go_type_iface: Regex,
    go_type_alias: Regex,

    c_like_class: Regex,
    c_like_enum: Regex,
    c_like_fn: Regex,

    php_class: Regex,
    php_fn: Regex,
}

fn patterns() -> &'static SymbolPatterns {
    static PATTERNS: OnceLock<SymbolPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| SymbolPatterns {
        rust_fn: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+\S+\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        rust_struct: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        rust_enum: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?enum\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        rust_trait: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        rust_type: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?type\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        rust_const: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+(?:mut\s+)?([A-Z_][A-Z0-9_]*)",
        )
        .unwrap(),
        rust_mod: Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)")
            .unwrap(),
        rust_impl: Regex::new(
            r"^\s*(?:unsafe\s+)?impl(?:<[^>]*>)?\s+([A-Za-z_][A-Za-z0-9_:<> ]+?)(?:\s+where|\s*\{)",
        )
        .unwrap(),

        ts_fn: Regex::new(
            r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        ts_class: Regex::new(
            r"^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap(),
        ts_iface: Regex::new(r"^\s*(?:export\s+)?interface\s+([A-Za-z_$][A-Za-z0-9_$]*)")
            .unwrap(),
        ts_type: Regex::new(r"^\s*(?:export\s+)?type\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?:<|=)")
            .unwrap(),
        ts_enum: Regex::new(r"^\s*(?:export\s+)?(?:const\s+)?enum\s+([A-Za-z_$][A-Za-z0-9_$]*)")
            .unwrap(),
        ts_arrow: Regex::new(
            r"^\s*(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]+)?=\s*(?:async\s+)?(?:\([^)]*\)|[A-Za-z_$][A-Za-z0-9_$]*)\s*=>",
        )
        .unwrap(),
        ts_method: Regex::new(
            r"^\s+(?:public|private|protected|static|readonly|override|async|\s)*([A-Za-z_$][A-Za-z0-9_$]*)\s*(?:<[^>]*>)?\([^)]*\)\s*(?::[^{;]+)?\{",
        )
        .unwrap(),

        py_def: Regex::new(r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap(),
        py_class: Regex::new(r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),

        go_func: Regex::new(r"^func\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:\[|\()").unwrap(),
        go_method: Regex::new(r"^func\s*\([^)]+\)\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap(),
        go_type_struct: Regex::new(r"^type\s+([A-Za-z_][A-Za-z0-9_]*)\s+struct\b").unwrap(),
        go_type_iface: Regex::new(r"^type\s+([A-Za-z_][A-Za-z0-9_]*)\s+interface\b").unwrap(),
        go_type_alias: Regex::new(r"^type\s+([A-Za-z_][A-Za-z0-9_]*)\s+").unwrap(),

        c_like_class: Regex::new(
            r"^\s*(?:public|private|protected|internal|abstract|sealed|static|final|partial|\s)*(?:class|struct|interface|record)\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        c_like_enum: Regex::new(
            r"^\s*(?:public|private|protected|internal|\s)*enum\s+(?:class\s+)?([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        c_like_fn: Regex::new(
            r"^\s*(?:public|private|protected|internal|static|virtual|override|async|inline|extern|const|\s)*(?:[A-Za-z_][A-Za-z0-9_<>:\*&\[\],\s]+?)\s+([A-Za-z_][A-Za-z0-9_]*)\s*\([^;]*\)\s*(?:const\s*)?(?:\{|$)",
        )
        .unwrap(),

        php_class: Regex::new(
            r"^\s*(?:abstract\s+|final\s+|readonly\s+)?(?:class|interface|trait|enum)\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap(),
        php_fn: Regex::new(
            r"^\s*(?:public|private|protected|static|final|abstract|\s)*function\s+&?\s*([A-Za-z_][A-Za-z0-9_]*)\s*\(",
        )
        .unwrap(),
    })
}

fn is_control_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "else"
            | "for"
            | "while"
            | "switch"
            | "catch"
            | "return"
            | "sizeof"
            | "match"
            | "loop"
            | "new"
            | "delete"
            | "throw"
            | "typeof"
    )
}

fn push_match(
    out: &mut Vec<SymbolEntry>,
    caps: &regex::Captures<'_>,
    kind: SymbolKind,
    line_idx: usize,
    line: &str,
    file_path: &Path,
    display_path: &str,
) {
    let Some(m) = caps.get(1) else {
        return;
    };
    let name = m.as_str().trim();
    if name.is_empty() || is_control_keyword(name) {
        return;
    }
    let detail = line.trim().chars().take(120).collect();
    out.push(SymbolEntry {
        name: name.to_string(),
        kind,
        file_path: file_path.to_path_buf(),
        display_path: display_path.to_string(),
        line: line_idx + 1,
        column: m.start() + 1,
        detail,
    });
}

/// Extracts outline symbols from a single source file using language-aware matchers.
pub fn extract_document_symbols(
    file_path: &Path,
    display_path: &str,
    content: &str,
) -> Vec<SymbolEntry> {
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let p = patterns();
    let mut out = Vec::new();

    match ext.as_str() {
        "rs" => {
            for (i, line) in content.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
                    continue;
                }
                if let Some(c) = p.rust_fn.captures(line) {
                    let kind = if line.starts_with("    ") || line.starts_with('\t') {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    push_match(&mut out, &c, kind, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_struct.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Struct, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_enum.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Enum, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_trait.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Trait, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_impl.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Impl, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_type.captures(line) {
                    push_match(&mut out, &c, SymbolKind::TypeAlias, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_const.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Constant, i, line, file_path, display_path);
                } else if let Some(c) = p.rust_mod.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Module, i, line, file_path, display_path);
                }
            }
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            for (i, line) in content.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
                    continue;
                }
                if let Some(c) = p.ts_class.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Class, i, line, file_path, display_path);
                } else if let Some(c) = p.ts_iface.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Interface, i, line, file_path, display_path);
                } else if let Some(c) = p.ts_enum.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Enum, i, line, file_path, display_path);
                } else if let Some(c) = p.ts_type.captures(line) {
                    push_match(&mut out, &c, SymbolKind::TypeAlias, i, line, file_path, display_path);
                } else if let Some(c) = p.ts_fn.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Function, i, line, file_path, display_path);
                } else if let Some(c) = p.ts_arrow.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Function, i, line, file_path, display_path);
                } else if let Some(c) = p.ts_method.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Method, i, line, file_path, display_path);
                }
            }
        }
        "py" | "pyi" => {
            for (i, line) in content.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with('#') {
                    continue;
                }
                if let Some(c) = p.py_class.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Class, i, line, file_path, display_path);
                } else if let Some(c) = p.py_def.captures(line) {
                    let kind = if line.starts_with(' ') || line.starts_with('\t') {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    push_match(&mut out, &c, kind, i, line, file_path, display_path);
                }
            }
        }
        "go" => {
            for (i, line) in content.lines().enumerate() {
                if line.starts_with("//") {
                    continue;
                }
                if let Some(c) = p.go_method.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Method, i, line, file_path, display_path);
                } else if let Some(c) = p.go_func.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Function, i, line, file_path, display_path);
                } else if let Some(c) = p.go_type_struct.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Struct, i, line, file_path, display_path);
                } else if let Some(c) = p.go_type_iface.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Interface, i, line, file_path, display_path);
                } else if let Some(c) = p.go_type_alias.captures(line) {
                    push_match(&mut out, &c, SymbolKind::TypeAlias, i, line, file_path, display_path);
                }
            }
        }
        "php" => {
            for (i, line) in content.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//") || t.starts_with('#') || t.starts_with('*') {
                    continue;
                }
                if let Some(c) = p.php_class.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Class, i, line, file_path, display_path);
                } else if let Some(c) = p.php_fn.captures(line) {
                    let kind = if line.starts_with(' ') || line.starts_with('\t') {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    push_match(&mut out, &c, kind, i, line, file_path, display_path);
                }
            }
        }
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "cs" | "java" | "kt" | "swift" => {
            for (i, line) in content.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//")
                    || t.starts_with("/*")
                    || t.starts_with('*')
                    || t.starts_with('#')
                {
                    continue;
                }
                if let Some(c) = p.c_like_class.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Class, i, line, file_path, display_path);
                } else if let Some(c) = p.c_like_enum.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Enum, i, line, file_path, display_path);
                } else if let Some(c) = p.c_like_fn.captures(line) {
                    push_match(&mut out, &c, SymbolKind::Function, i, line, file_path, display_path);
                }
            }
        }
        _ => {}
    }

    out
}

/// Scans indexed workspace files (bounded by `max_symbols`) to build a fast workspace symbol list.
pub fn index_workspace_symbols(files: &[FileEntry], max_symbols: usize) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for entry in files {
        if out.len() >= max_symbols {
            break;
        }
        let ext = entry
            .full_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(
            ext.as_str(),
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "py"
                | "pyi"
                | "go"
                | "php"
                | "c"
                | "h"
                | "cpp"
                | "cc"
                | "cxx"
                | "hpp"
                | "cs"
                | "java"
                | "kt"
                | "swift"
        ) {
            continue;
        }
        let Ok(meta) = fs::metadata(&entry.full_path) else {
            continue;
        };
        if meta.len() > MAX_SYMBOL_FILE_BYTES {
            continue;
        }
        let Ok(content) = fs::read_to_string(&entry.full_path) else {
            continue;
        };
        let remaining = max_symbols.saturating_sub(out.len());
        let mut syms = extract_document_symbols(&entry.full_path, &entry.display_path, &content);
        if syms.len() > remaining {
            syms.truncate(remaining);
        }
        out.extend(syms);
    }
    out
}

/// Fuzzy-filters symbols against `query` using `nucleo-matcher`.
pub fn fuzzy_filter_symbols(
    symbols: &[SymbolEntry],
    query: &str,
    limit: usize,
) -> Vec<RankedSymbol> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return symbols
            .iter()
            .take(limit)
            .cloned()
            .map(|entry| RankedSymbol { entry, score: 0 })
            .collect();
    }

    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::new(
        trimmed,
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let mut buf = Vec::new();
    let mut ranked = Vec::new();

    for entry in symbols {
        let haystack = Utf32Str::new(&entry.name, &mut buf);
        if let Some(score) = pattern.score(haystack, &mut matcher) {
            ranked.push(RankedSymbol {
                entry: entry.clone(),
                score,
            });
        }
    }

    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.entry.name.len().cmp(&b.entry.name.len()))
            .then_with(|| a.entry.name.cmp(&b.entry.name))
    });
    ranked.truncate(limit);
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_ts_python_and_go_symbols() {
        let rs = r#"
pub struct UserStore {
    count: usize,
}
pub enum Role { Admin, Guest }
pub trait Authenticator {
    fn verify(&self) -> bool;
}
impl UserStore {
    pub async fn fetch_user(&self, id: u64) -> Option<String> { None }
}
pub const MAX_USERS: usize = 100;
"#;
        let rs_syms = extract_document_symbols(Path::new("src/store.rs"), "src/store.rs", rs);
        let names: Vec<_> = rs_syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert!(names.contains(&("UserStore", SymbolKind::Struct)));
        assert!(names.contains(&("Role", SymbolKind::Enum)));
        assert!(names.contains(&("Authenticator", SymbolKind::Trait)));
        assert!(names.contains(&("fetch_user", SymbolKind::Method)));
        assert!(names.contains(&("MAX_USERS", SymbolKind::Constant)));

        let ts = r#"
export interface ApiClient {}
export class HttpService {
    async sendRequest(url: string): Promise<void> {}
}
export const formatName = (name: string) => name.trim();
"#;
        let ts_syms = extract_document_symbols(Path::new("web/api.ts"), "web/api.ts", ts);
        assert!(ts_syms.iter().any(|s| s.name == "ApiClient" && s.kind == SymbolKind::Interface));
        assert!(ts_syms.iter().any(|s| s.name == "HttpService" && s.kind == SymbolKind::Class));
        assert!(ts_syms.iter().any(|s| s.name == "formatName" && s.kind == SymbolKind::Function));

        let py = "class Pipeline:\n    async def run_step(self):\n        pass\ndef helper():\n    pass\n";
        let py_syms = extract_document_symbols(Path::new("app.py"), "app.py", py);
        assert!(py_syms.iter().any(|s| s.name == "Pipeline" && s.kind == SymbolKind::Class));
        assert!(py_syms.iter().any(|s| s.name == "run_step" && s.kind == SymbolKind::Method));
        assert!(py_syms.iter().any(|s| s.name == "helper" && s.kind == SymbolKind::Function));

        let go = "type Server struct {}\nfunc (s *Server) Start() {}\nfunc main() {}\n";
        let go_syms = extract_document_symbols(Path::new("main.go"), "main.go", go);
        assert!(go_syms.iter().any(|s| s.name == "Server" && s.kind == SymbolKind::Struct));
        assert!(go_syms.iter().any(|s| s.name == "Start" && s.kind == SymbolKind::Method));
        assert!(go_syms.iter().any(|s| s.name == "main" && s.kind == SymbolKind::Function));

        let ranked = fuzzy_filter_symbols(&rs_syms, "fetchu", 5);
        assert_eq!(ranked[0].entry.name, "fetch_user");
    }
}
