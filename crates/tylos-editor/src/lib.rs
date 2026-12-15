//! Core text buffer metadata, language detection, and safe file I/O for Tylos.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// Maximum text file size loaded into the interactive code editor (10 MB).
pub const MAX_EDITOR_FILE_BYTES: usize = 10 * 1024 * 1024;

/// Unique identifier for an open text buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BufferId(pub u64);

/// Zero-based line and UTF-8 column position inside a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CursorPos {
    pub line: usize,
    pub column: usize,
}

/// Detected line-ending convention of a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
}

impl LineEnding {
    /// Human-readable status-bar label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::Crlf => "CRLF",
        }
    }
}

/// Lightweight metadata describing an open document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentMeta {
    pub id: BufferId,
    pub title: String,
    pub path: Option<String>,
    pub language: Option<String>,
    pub is_dirty: bool,
    pub line_count: usize,
}

impl DocumentMeta {
    /// Creates metadata for an empty untitled document.
    pub fn untitled(id: BufferId) -> Self {
        Self {
            id,
            title: "untitled".to_string(),
            path: None,
            language: None,
            is_dirty: false,
            line_count: 1,
        }
    }
}

/// Result of reading a text file safely from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFile {
    pub content: String,
    pub language: &'static str,
    pub line_ending: LineEnding,
}

/// Maps a file path to a `gpui-component` / tree-sitter language identifier.
pub fn detect_language(path: &Path) -> &'static str {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if file_name == "cargo.lock" || file_name == "cargo.toml" {
        return "toml";
    }
    if file_name.ends_with(".code-workspace") || file_name.ends_with(".sublime-project") {
        return "json";
    }
    if file_name == "cmakelists.txt" {
        return "cmake";
    }
    if file_name == "makefile" || file_name == "gnumakefile" {
        return "make";
    }
    if file_name == "dockerfile" || file_name.starts_with("dockerfile.") {
        return "bash";
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match ext.as_str() {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "py" | "pyi" | "pyw" => "python",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "cs" => "csharp",
        "php" => "php",
        "rb" => "ruby",
        "swift" => "swift",
        "lua" => "lua",
        "zig" => "zig",
        "svelte" => "svelte",
        "astro" => "astro",
        "gql" | "graphql" => "graphql",
        "proto" => "proto",
        "cmake" => "cmake",
        "mk" => "make",
        "json" | "jsonc" => "json",
        "html" | "htm" | "vue" | "xml" | "svg" => "html",
        "css" | "scss" | "less" => "css",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "sql" => "sql",
        "md" | "markdown" => "markdown",
        "diff" | "patch" => "diff",
        "sh" | "bash" | "zsh" => "bash",
        "ps1" | "psm1" => "powershell",
        _ => "text",
    }
}

/// Returns the modification timestamp of `path` if available.
pub fn file_mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// Moves a file or folder to the OS Recycle Bin / Trash.
///
/// - Windows: `SHFileOperationW` (`FOF_ALLOWUNDO` → Recycle Bin).
/// - macOS: moves into `~/.Trash` with collision-safe unique naming.
/// - Linux / BSD: moves into XDG Trash (`$XDG_DATA_HOME/Trash` or `~/.local/share/Trash`)
///   with a valid `.trashinfo` descriptor.
pub fn move_to_trash(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        return windows_move_to_trash(path);
    }
    #[cfg(target_os = "macos")]
    {
        return macos_move_to_trash(path);
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        return xdg_move_to_trash(path);
    }
}

#[cfg(not(windows))]
fn unique_trash_destination(trash_files_dir: &Path, original_name: &str) -> std::path::PathBuf {
    let base = trash_files_dir.join(original_name);
    if !base.exists() {
        return base;
    }
    let stem = Path::new(original_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(original_name);
    let ext = Path::new(original_name)
        .extension()
        .and_then(|e| e.to_str());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for seq in 1..1000u32 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}_{stamp}_{seq}.{e}"),
            None => format!("{stem}_{stamp}_{seq}"),
        };
        let candidate = trash_files_dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    trash_files_dir.join(format!("{original_name}_{stamp}"))
}

#[cfg(target_os = "macos")]
fn macos_move_to_trash(path: &Path) -> Result<()> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .context("HOME environment variable is not set; cannot locate ~/.Trash")?;
    let trash_dir = home.join(".Trash");
    fs::create_dir_all(&trash_dir)
        .with_context(|| format!("failed to prepare Trash directory {}", trash_dir.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("trashed_item");
    let dest = unique_trash_destination(&trash_dir, name);
    fs::rename(path, &dest).with_context(|| {
        format!(
            "failed to move {} to macOS Trash ({}); refusing to permanently delete",
            path.display(),
            dest.display()
        )
    })?;
    Ok(())
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn xdg_move_to_trash(path: &Path) -> Result<()> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let trash_root = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .map(|h| h.join(".local").join("share"))
        })
        .context("cannot locate XDG Trash directory (HOME/XDG_DATA_HOME unset)")?
        .join("Trash");
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("trashed_item");
    let dest = unique_trash_destination(&files_dir, name);
    let dest_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name);

    let encoded_path: String = abs
        .to_string_lossy()
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let info_path = info_dir.join(format!("{dest_name}.trashinfo"));
    let info_body = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate=1970-01-01T00:00:00\n");
    fs::write(&info_path, info_body)
        .with_context(|| format!("failed to write {}", info_path.display()))?;
    if let Err(err) = fs::rename(path, &dest) {
        let _ = fs::remove_file(&info_path);
        bail!(
            "failed to move {} to XDG Trash ({}): {err}; refusing to permanently delete",
            path.display(),
            dest.display()
        );
    }
    Ok(())
}

#[cfg(windows)]
fn windows_move_to_trash(path: &Path) -> Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct SHFILEOPSTRUCTW {
        hwnd: *mut core::ffi::c_void,
        wFunc: u32,
        pFrom: *const u16,
        pTo: *const u16,
        fFlags: u16,
        fAnyOperationsAborted: i32,
        hNameMappings: *mut core::ffi::c_void,
        lpszProgressTitle: *const u16,
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHFileOperationW(lpFileOp: *mut SHFILEOPSTRUCTW) -> i32;
    }

    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;

    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let abs_str = abs.to_string_lossy();
    let clean = abs_str.strip_prefix(r"\\?\").unwrap_or(&abs_str);

    // Double-null terminated UTF-16 path string required by SHFileOperationW.
    let mut from_wide: Vec<u16> = OsStr::new(clean).encode_wide().collect();
    from_wide.push(0);
    from_wide.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: core::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from_wide.as_ptr(),
        pTo: core::ptr::null(),
        fFlags: FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT,
        fAnyOperationsAborted: 0,
        hNameMappings: core::ptr::null_mut(),
        lpszProgressTitle: core::ptr::null(),
    };

    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 || op.fAnyOperationsAborted != 0 {
        bail!(
            "failed to move {} to Recycle Bin (SHFileOperationW={code})",
            path.display()
        );
    }
    Ok(())
}

/// Loads a UTF-8 text file safely, rejecting binary files and files larger than 10 MB.
pub fn load_text_file(path: &Path) -> Result<LoadedFile> {
    let meta = fs::metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?;
    if meta.len() as usize > MAX_EDITOR_FILE_BYTES {
        bail!(
            "file {} exceeds {} MB editor limit",
            path.display(),
            MAX_EDITOR_FILE_BYTES / (1024 * 1024)
        );
    }

    let bytes = fs::read(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0) {
        bail!("file {} appears to be binary", path.display());
    }

    let text = String::from_utf8(bytes)
        .with_context(|| format!("file {} is not valid UTF-8", path.display()))?;

    let line_ending = if text.contains("\r\n") {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };
    let normalized = text.replace("\r\n", "\n");

    Ok(LoadedFile {
        content: normalized,
        language: detect_language(path),
        line_ending,
    })
}

/// Writes `text` to `path` while preserving the document's `LineEnding` format.
pub fn save_text_file(path: &Path, text: &str, line_ending: LineEnding) -> Result<()> {
    let normalized = text.replace("\r\n", "\n");
    let output = match line_ending {
        LineEnding::Lf => normalized,
        LineEnding::Crlf => normalized.replace('\n', "\r\n"),
    };
    fs::write(path, output.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn untitled_document_defaults() {
        let doc = DocumentMeta::untitled(BufferId(1));
        assert_eq!(doc.title, "untitled");
        assert!(!doc.is_dirty);
        assert_eq!(doc.line_count, 1);
    }

    #[test]
    fn detects_expected_languages() {
        assert_eq!(detect_language(Path::new("src/main.rs")), "rust");
        assert_eq!(detect_language(Path::new("app/page.tsx")), "tsx");
        assert_eq!(detect_language(Path::new("Program.cs")), "csharp");
        assert_eq!(detect_language(Path::new("index.php")), "php");
        assert_eq!(detect_language(Path::new("main.py")), "python");
        assert_eq!(detect_language(Path::new("server.go")), "go");
        assert_eq!(detect_language(Path::new("engine.cpp")), "cpp");
        assert_eq!(detect_language(Path::new("App.java")), "java");
        assert_eq!(detect_language(Path::new("CMakeLists.txt")), "cmake");
        assert_eq!(detect_language(Path::new("Makefile")), "make");
        assert_eq!(detect_language(Path::new("Dockerfile")), "bash");
        assert_eq!(detect_language(Path::new("portal.code-workspace")), "json");
        assert_eq!(detect_language(Path::new("unknown.xyz")), "text");
    }

    #[test]
    fn reads_file_mtime_safely() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("tylos_mtime_{nanos}.txt"));
        assert!(file_mtime(&path).is_none());
        fs::write(&path, "hello").unwrap();
        assert!(file_mtime(&path).is_some());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn rejects_binary_and_preserves_crlf_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_ed_{nanos}"));
        fs::create_dir_all(&dir).unwrap();

        let bin_path = dir.join("blob.bin");
        fs::write(&bin_path, b"abc\0def").unwrap();
        assert!(load_text_file(&bin_path).is_err());

        let crlf_path = dir.join("sample.ts");
        fs::write(&crlf_path, "const a = 1;\r\nconst b = 2;\r\n").unwrap();
        let loaded = load_text_file(&crlf_path).unwrap();
        assert_eq!(loaded.language, "typescript");
        assert_eq!(loaded.line_ending, LineEnding::Crlf);
        assert_eq!(loaded.content, "const a = 1;\nconst b = 2;\n");

        save_text_file(&crlf_path, "const x = 9;\nconst y = 10;\n", LineEnding::Crlf).unwrap();
        let raw = fs::read_to_string(&crlf_path).unwrap();
        assert_eq!(raw, "const x = 9;\r\nconst y = 10;\r\n");

        let _ = fs::remove_dir_all(dir);
    }
}
