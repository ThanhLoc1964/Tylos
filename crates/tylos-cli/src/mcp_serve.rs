//! Embedded Tylos IDE MCP Server (`tylos mcp-serve`) exposing workspace search, symbols,
//! Git status/diff, LSP definition/references, persistent memory, tasks, and live jobs over
//! JSON-RPC 2.0 stdio MCP so external ACP agents (Antigravity, Codex, Claude Code, Cursor)
//! can query Tylos IDE intelligence natively.

use anyhow::{Context, Result, bail};
use lsp_types::Position;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tylos_editor::{detect_language, load_text_file};
use tylos_git::{collect_diff_for_ai, inspect_repo};
use tylos_lsp::LspManager;
use tylos_search::{
    SearchOptions, extract_document_symbols, fuzzy_filter_files, fuzzy_filter_symbols,
    index_workspace_files, index_workspace_symbols, search_workspace,
};
use tylos_terminal::AgentJobRegistry;
use tylos_workspace::{
    TylosDatabase, WorkspaceRoot, append_memory_entry, dunce_canonicalize, load_settings,
    read_memories, search_memories,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Runs the stdio JSON-RPC 2.0 MCP server loop until stdin EOF.
pub async fn run_mcp_stdio_server(workspace_root: PathBuf) -> Result<()> {
    let canon_root = dunce_canonicalize(&workspace_root);
    let settings = load_settings();
    let (lsp_manager, _diag_rx) = LspManager::new(&settings.lsp_servers, &[]);

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {err}") }
                });
                writeln!(writer, "{err_resp}")?;
                writer.flush()?;
                continue;
            }
        };

        if let Some(resp) = handle_mcp_request(&canon_root, &lsp_manager, &msg).await {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }

    let _ = lsp_manager.shutdown_all().await;
    Ok(())
}

/// Processes a single JSON-RPC 2.0 MCP message and returns an optional response JSON object.
pub async fn handle_mcp_request(
    workspace_root: &Path,
    lsp_manager: &Arc<LspManager>,
    msg: &Value,
) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = msg.get("id").cloned();

    // JSON-RPC notifications (no `id`) expect no response.
    if id.is_none() || method == "notifications/initialized" {
        return None;
    }
    let id_val = id.unwrap_or(Value::Null);
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "tylos-ide-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": { "tools": mcp_tool_definitions() }
        })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match execute_mcp_tool(workspace_root, lsp_manager, name, args).await {
                Ok(text) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    }
                })),
                Err(err) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "content": [{ "type": "text", "text": format!("Error: {err:#}") }],
                        "isError": true
                    }
                })),
            }
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {other}")
            }
        })),
    }
}

pub fn mcp_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "tylos_search_text",
            "description": "Search text or regex across the Tylos workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "include_glob": { "type": "string" },
                    "max_results": { "type": "integer" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "tylos_find_files",
            "description": "Fuzzy-search workspace file paths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "tylos_workspace_symbols",
            "description": "Fuzzy-search functions, structs, traits, and classes across the workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "tylos_symbol_outline",
            "description": "Extract document outline symbols for a workspace file.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        }),
        json!({
            "name": "tylos_git_status",
            "description": "Inspect active workspace Git branch, staged, and unstaged changes.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "tylos_git_diff",
            "description": "Return uncommitted working-tree / staged unified diff.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "tylos_lsp_definition",
            "description": "Query LSP go-to-definition at a 0-based line and column.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "line": { "type": "integer" },
                    "column": { "type": "integer" }
                },
                "required": ["path", "line", "column"]
            }
        }),
        json!({
            "name": "tylos_lsp_references",
            "description": "Query LSP symbol references at a 0-based line and column.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "line": { "type": "integer" },
                    "column": { "type": "integer" }
                },
                "required": ["path", "line", "column"]
            }
        }),
        json!({
            "name": "tylos_list_memories",
            "description": "List persistent project (.tylos/MEMORY.md) and global (~/.tylos/MEMORY.md) memories.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "tylos_search_memory",
            "description": "Search persistent project and global memories.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string" } }
            }
        }),
        json!({
            "name": "tylos_save_memory",
            "description": "Append a reusable fact or convention to project (.tylos/MEMORY.md) or global (~/.tylos/MEMORY.md) memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string" },
                    "scope": { "type": "string" }
                },
                "required": ["content"]
            }
        }),
        json!({
            "name": "tylos_list_tasks",
            "description": "List recent Tylos agent tasks persisted in SQLite.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "tylos_list_jobs",
            "description": "List tracked agent terminal jobs and detected localhost URLs.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ]
}

fn ws_root_struct(root: &Path) -> WorkspaceRoot {
    WorkspaceRoot {
        name: root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string(),
        path: root.to_path_buf(),
        is_git_repo: root.join(".git").exists(),
    }
}

fn resolve_confined(root: &Path, raw: &str) -> Result<PathBuf> {
    let p = Path::new(raw.trim());
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let canon = dunce_canonicalize(&candidate);
    if !canon.starts_with(root) {
        bail!("path '{}' escapes workspace '{}'", raw, root.display());
    }
    Ok(canon)
}

async fn execute_mcp_tool(
    root: &Path,
    lsp_manager: &Arc<LspManager>,
    name: &str,
    args: Value,
) -> Result<String> {
    match name {
        "tylos_search_text" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .context("missing 'query'")?
                .to_string();
            let include_glob = args
                .get("include_glob")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let max_results = args
                .get("max_results")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 200) as usize;
            let ws = ws_root_struct(root);
            let hits = tokio::task::spawn_blocking(move || {
                let opts = SearchOptions {
                    query,
                    include_glob,
                    max_results,
                    ..Default::default()
                };
                search_workspace(&[ws], &opts)
            })
            .await??;
            if hits.is_empty() {
                return Ok("No matches found.".to_string());
            }
            let lines: Vec<String> = hits
                .into_iter()
                .map(|m| {
                    format!(
                        "{}:{} | {}",
                        m.relative_path.display(),
                        m.line_number,
                        m.line_text.trim()
                    )
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "tylos_find_files" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_string();
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(40).clamp(1, 200) as usize;
            let ws = ws_root_struct(root);
            let list = tokio::task::spawn_blocking(move || {
                let files = index_workspace_files(&[ws], false, 4000);
                fuzzy_filter_files(&files, &query, limit)
            })
            .await?;
            if list.is_empty() {
                return Ok("No files matched.".to_string());
            }
            Ok(list
                .into_iter()
                .map(|f| f.entry.display_path)
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_workspace_symbols" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_string();
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(40).clamp(1, 200) as usize;
            let ws = ws_root_struct(root);
            let list = tokio::task::spawn_blocking(move || {
                let files = index_workspace_files(&[ws], false, 2000);
                let syms = index_workspace_symbols(&files, 4000);
                fuzzy_filter_symbols(&syms, &query, limit)
            })
            .await?;
            if list.is_empty() {
                return Ok("No matching workspace symbols.".to_string());
            }
            Ok(list
                .into_iter()
                .map(|s| {
                    format!(
                        "[{}] {} ({}:{})",
                        s.entry.kind.label(),
                        s.entry.name,
                        s.entry.display_path,
                        s.entry.line
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_symbol_outline" => {
            let p = args.get("path").and_then(Value::as_str).context("missing 'path'")?;
            let resolved = resolve_confined(root, p)?;
            let rel = resolved
                .strip_prefix(root)
                .unwrap_or(&resolved)
                .to_string_lossy()
                .replace('\\', "/");
            let loaded = load_text_file(&resolved)?;
            let syms = extract_document_symbols(&resolved, &rel, &loaded.content);
            if syms.is_empty() {
                return Ok(format!("No symbols found in '{rel}'."));
            }
            Ok(syms
                .into_iter()
                .map(|s| format!("L{:<4} [{}] {} — {}", s.line, s.kind.label(), s.name, s.detail))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_git_status" => {
            let r = root.to_path_buf();
            let st = tokio::task::spawn_blocking(move || inspect_repo(&r)).await??;
            let mut out = format!(
                "Branch: {} (ahead {}, behind {})\nStaged ({}):\n",
                st.summary.branch,
                st.summary.ahead,
                st.summary.behind,
                st.staged.len()
            );
            for f in &st.staged {
                out.push_str(&format!("  [{:?}] {}\n", f.status, f.path));
            }
            out.push_str(&format!("Unstaged ({}):\n", st.unstaged.len()));
            for f in &st.unstaged {
                out.push_str(&format!("  [{:?}] {}\n", f.status, f.path));
            }
            Ok(out)
        }
        "tylos_git_diff" => {
            let r = root.to_path_buf();
            let diff = tokio::task::spawn_blocking(move || collect_diff_for_ai(&r)).await??;
            if diff.raw_diff.trim().is_empty() {
                Ok("Working tree clean (no uncommitted diff).".to_string())
            } else {
                Ok(diff.raw_diff.chars().take(32_000).collect())
            }
        }
        "tylos_lsp_definition" => {
            let p = args.get("path").and_then(Value::as_str).context("missing 'path'")?;
            let line = args.get("line").and_then(Value::as_u64).context("missing 'line'")? as u32;
            let col = args.get("column").and_then(Value::as_u64).context("missing 'column'")? as u32;
            let resolved = resolve_confined(root, p)?;
            let lang = detect_language(&resolved);
            let client = lsp_manager
                .client_for_file(root, lang)
                .await?
                .ok_or_else(|| anyhow::anyhow!("No LSP server installed for '{lang}'"))?;
            let loaded = load_text_file(&resolved)?;
            let _ = client.did_open(&resolved, lang, &loaded.content);
            let links = client
                .definition(&resolved, Position { line, character: col })
                .await?;
            if links.is_empty() {
                return Ok("No definition found.".to_string());
            }
            Ok(links
                .into_iter()
                .map(|l| {
                    let path_s = tylos_lsp::uri_to_path(&l.target_uri)
                        .map(|pp| pp.display().to_string())
                        .unwrap_or_else(|| l.target_uri.as_str().to_string());
                    format!(
                        "{path_s}:{}:{}",
                        l.target_selection_range.start.line + 1,
                        l.target_selection_range.start.character + 1
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_lsp_references" => {
            let p = args.get("path").and_then(Value::as_str).context("missing 'path'")?;
            let line = args.get("line").and_then(Value::as_u64).context("missing 'line'")? as u32;
            let col = args.get("column").and_then(Value::as_u64).context("missing 'column'")? as u32;
            let resolved = resolve_confined(root, p)?;
            let lang = detect_language(&resolved);
            let client = lsp_manager
                .client_for_file(root, lang)
                .await?
                .ok_or_else(|| anyhow::anyhow!("No LSP server installed for '{lang}'"))?;
            let loaded = load_text_file(&resolved)?;
            let _ = client.did_open(&resolved, lang, &loaded.content);
            let locs = client
                .references(&resolved, Position { line, character: col })
                .await?;
            if locs.is_empty() {
                return Ok("No references found.".to_string());
            }
            Ok(locs
                .into_iter()
                .map(|l| {
                    let path_s = tylos_lsp::uri_to_path(&l.uri)
                        .map(|pp| pp.display().to_string())
                        .unwrap_or_else(|| l.uri.as_str().to_string());
                    format!("{path_s}:{}:{}", l.range.start.line + 1, l.range.start.character + 1)
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_list_memories" => {
            let mems = read_memories(root);
            if mems.is_empty() {
                return Ok("No persistent memory entries found.".to_string());
            }
            Ok(mems
                .into_iter()
                .map(|(sc, p, txt)| format!("## {sc} ({})\n{}", p.display(), txt.trim()))
                .collect::<Vec<_>>()
                .join("\n\n"))
        }
        "tylos_search_memory" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("");
            let hits = search_memories(root, q);
            if hits.is_empty() {
                return Ok("No matching memory entries.".to_string());
            }
            Ok(hits
                .into_iter()
                .map(|(sc, l)| format!("[{sc}] {l}"))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_save_memory" => {
            let content = args.get("content").and_then(Value::as_str).context("missing 'content'")?;
            let scope = args.get("scope").and_then(Value::as_str).unwrap_or("project");
            let p = append_memory_entry(root, scope, content)?;
            Ok(format!("Saved {scope} memory to '{}'.", p.display()))
        }
        "tylos_list_tasks" => {
            let db = TylosDatabase::open_default()?;
            let stores = db.load_all_stores()?;
            let mut tasks: Vec<_> = stores.into_values().flat_map(|s| s.tasks).collect();
            tasks.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
            if tasks.is_empty() {
                return Ok("No persisted agent tasks.".to_string());
            }
            Ok(tasks
                .into_iter()
                .take(30)
                .map(|t| format!("- {} [{:?}] {} ({})", t.id, t.status, t.title, t.agent_profile_id))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "tylos_list_jobs" => {
            let jobs = AgentJobRegistry::global().list_jobs();
            if !jobs.is_empty() {
                return Ok(jobs
                    .into_iter()
                    .map(|j| format!("- {} [{}] `{}`", j.job_id, j.status.label(), j.command))
                    .collect::<Vec<_>>()
                    .join("\n"));
            }
            // Fall back to querying live tasks from the running `tylosd` daemon over IPC
            // so external MCP clients still see active background agent runs.
            let client = tylos_ipc::IpcClient::new(tylos_ipc::IpcEndpoint::default_endpoint());
            if let Ok(Ok(tylos_ipc::DaemonResponse::TaskList { tasks })) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.request(tylos_ipc::DaemonRequest::ListTasks { project_root: None }),
            )
            .await
            {
                let live: Vec<String> = tasks
                    .into_iter()
                    .filter(|t| {
                        matches!(
                            t.status,
                            tylos_workspace::PersistedTaskStatus::Running
                                | tylos_workspace::PersistedTaskStatus::WaitingForInput
                                | tylos_workspace::PersistedTaskStatus::Idle
                        )
                    })
                    .take(25)
                    .map(|t| {
                        let branch = match &t.workspace_kind {
                            tylos_workspace::TaskWorkspaceKind::Worktree { branch, .. } => branch.as_str(),
                            tylos_workspace::TaskWorkspaceKind::CurrentTree => "local",
                        };
                        format!(
                            "- {} [{:?}] {} (profile: {}, branch: {})",
                            t.id,
                            t.status,
                            t.title,
                            t.agent_profile_id,
                            branch
                        )
                    })
                    .collect();
                if !live.is_empty() {
                    return Ok(format!("Live daemon tasks:\n{}", live.join("\n")));
                }
            }
            Ok("No active agent terminal jobs or running daemon tasks.".to_string())
        }
        other => bail!("unknown Tylos MCP tool '{other}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn mcp_server_handles_initialize_list_and_memory_roundtrip() {
        let tmp = std::env::temp_dir().join(format!(
            "tylos_mcp_serve_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let canon = dunce_canonicalize(&tmp);
        let (mgr, _) = LspManager::new(&HashMap::new(), &[]);

        let init = handle_mcp_request(
            &canon,
            &mgr,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "tylos-ide-mcp");

        let list = handle_mcp_request(
            &canon,
            &mgr,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        )
        .await
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "tylos_save_memory"));
        assert!(tools.iter().any(|t| t["name"] == "tylos_lsp_definition"));

        let save = handle_mcp_request(
            &canon,
            &mgr,
            &json!({
                "jsonrpc":"2.0",
                "id":3,
                "method":"tools/call",
                "params":{
                    "name":"tylos_save_memory",
                    "arguments":{"content":"Use cargo nextest for fast runs","scope":"project"}
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(save["result"]["isError"], false);

        let search = handle_mcp_request(
            &canon,
            &mgr,
            &json!({
                "jsonrpc":"2.0",
                "id":4,
                "method":"tools/call",
                "params":{
                    "name":"tylos_search_memory",
                    "arguments":{"query":"nextest"}
                }
            }),
        )
        .await
        .unwrap();
        assert!(
            search["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cargo nextest")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
