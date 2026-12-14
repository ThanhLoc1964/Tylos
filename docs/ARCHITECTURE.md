# Tylos Architecture & Packaging Blueprint

> **Tylos** — Derived from Aristotle's *Telos* (τέλος), meaning ultimate purpose and perfection, stylized with a **"y"** for Typing and Type-safety.

## 1. Vision & Performance Budgets

Tylos is a 100% native Rust IDE built with **GPUI** (`gpui-kit`), engineered for native speed and low memory footprint while combining full IDE workflows with multi-repo source control and local AI commit generation:

1. **Multi-Repo Source Control in a Single Window**: Manage workspaces containing 5–15+ Git repositories (`.code-workspace`, `.sublime-project`, `.tylos-workspace`) in one unified UI with file/hunk staging, stash management, amend, blame, conflict resolution, and live editor Git gutter bars.
2. **Code Intelligence & Debugging**: Stdio JSON-RPC 2.0 Language Server Protocol (`tylos-lsp`) + Debug Adapter Protocol (`tylos-debug`) + workspace Task/Test Runner + declarative Extension packs (`extension.toml`).
3. **Local GPU/CPU AI Commit Generation**: Stream commit messages locally via Ollama or a managed `llama-server` (Vulkan + CPU fallback) with smart diff filtering and automatic VRAM/RAM release after idle timeout.

| Metric | Target Budget |
|---|---|
| Cold startup (window ready) | `< 150 ms` |
| Idle workspace RAM (10 repos, 5 tabs) | `40 – 80 MB` |
| Render frame budget | `< 8 ms` (120 FPS GPU accelerated) |
| AI commit latency | `< 1.5 s` (discrete GPU) / `< 5 s` (CPU) |
| Idle AI VRAM usage (> 30s) | `0 MB` (auto-unload) |

## 2. Modular Cargo Workspace (10 Crates)

- `crates/tylos-app`: Binary entry point (`tylos.exe`), logging initialization, CLI workspace arguments, startup theme/keybinding loading, and safe window-close guard.
- `crates/tylos-ui`: GPU-accelerated IDE shell (Activity Bar, Explorer with Recycle Bin trash, Parallel Search & Replace, Multi-Repo Git Panel, Run & Debug Panel, Extensions Panel, Split Editor with Breadcrumbs/Git Gutter/Blame, Diff Viewer, 4-tab Bottom Dock [Terminal / Problems / Output / Debug Console], Overlays, and Themes).
- `crates/tylos-editor`: Safe UTF-8 file I/O (LF/CRLF preservation, mtime tracking, Windows Recycle Bin `SHFileOperationW`), and language detection across 30+ Tree-sitter languages (backed by `gpui-kit`'s `EditorState` rope buffer and incremental Tree-sitter highlighter).
- `crates/tylos-workspace`: Unified workspace loader (`.code-workspace`, `.sublime-project`, `.tylos-workspace`), persistent TOML settings & JSON session state (including open tabs), and debounced recursive `WorkspaceWatcher`.
- `crates/tylos-git`: Concurrent multi-repo inspection, hunk-level diffing & staging, editor gutter line-change diffing, stash management, commit amend, line blame, conflict resolution, and async CLI sync.
- `crates/tylos-ai`: Hardware detector, Smart Diff Preprocessor, Ollama local client, and managed local GGUF inference sidecar.
- `crates/tylos-search`: `nucleo-matcher` fuzzy Quick Open (`Ctrl+P`) and parallel `ignore::WalkBuilder` Regex/Whole-Word/Glob Find & Replace (`Ctrl+Shift+F`).
- `crates/tylos-terminal`: ConPTY/PTY-backed integrated multi-tab terminal with VT100 parsing, mouse selection, and clickable `file:line` jump.
- `crates/tylos-lsp`: Async stdio JSON-RPC 2.0 LSP client and `LspManager` supporting completions, hover, go-to-definition, references, diagnostics, code actions, rename, and formatting across built-in and user/extension servers.
- `crates/tylos-debug`: Async stdio DAP debugger client (`codelldb`, `lldb-dap`, `debugpy`, `dlv`, `netcoredbg`), workspace Task/Test discovery (Cargo, npm, .NET, Go, Python, `.tylos/tasks.json`), and `extension.toml` pack loader.

## 3. Zero-Setup End-User Packaging Strategy

End users can double-click `Tylos.exe` (or run `Tylos-Setup.exe`) and start coding immediately without Electron, Chromium, or WebView2:

1. **Pure Native IDE Binary (`Tylos.exe`)**:
   - GPUI renders directly via Windows DirectX + DirectWrite.
   - Statically linked/bundled MSVC CRT so users do not need to manually install VC++ Redistributables.
2. **Managed AI Inference Sidecar (Vulkan + CPU Fallback)**:
   - Uses local Ollama when running, or auto-bootstraps a compact `llama-server` binary compiled with **Vulkan + CPU (AVX2)** backends and 1-click GGUF model download.
   - **Idle Unload (30s)**: Automatically releases VRAM/RAM after the last AI request.
3. **Distribution Artifacts**:
   - `Tylos-Setup.exe` (Inno Setup, per-user install in `%LOCALAPPDATA%\Programs\Tylos`).
   - `Tylos-Portable.zip` (extract anywhere and double-click `Tylos.exe`).
