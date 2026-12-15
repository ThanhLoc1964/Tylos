//! Async stdio JSON-RPC 2.0 Language Server client for Tylos.

use crate::protocol::{
    JsonRpcMessage, path_to_uri, read_framed_message, uri_to_path, write_framed_message,
};
use anyhow::{Context, Result, anyhow, bail};
use futures_channel::mpsc;
use lsp_types::{
    ClientCapabilities, CodeAction, CodeActionClientCapabilities, CodeActionContext,
    CodeActionOrCommand, CodeActionParams, ColorInformation, CompletionClientCapabilities,
    CompletionContext, CompletionItemCapability, CompletionParams, CompletionResponse,
    CompletionTriggerKind, Diagnostic, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    DocumentColorClientCapabilities, DocumentColorParams, DocumentFormattingParams, FileChangeType,
    FileEvent, FormattingOptions, GotoDefinitionParams, GotoDefinitionResponse, Hover,
    HoverClientCapabilities, HoverParams, InitializeParams, InitializeResult, InitializedParams,
    InlayHint, InlayHintClientCapabilities, InlayHintParams, Location, LocationLink, MarkupKind,
    PartialResultParams, Position, PublishDiagnosticsParams, Range, ReferenceContext,
    ReferenceParams, RenameClientCapabilities, RenameParams, SemanticTokenType,
    SemanticTokens, SemanticTokensClientCapabilities, SemanticTokensClientCapabilitiesRequests,
    SemanticTokensLegend, SemanticTokensRangeParams, SemanticTokensServerCapabilities,
    TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams,
    TextDocumentSyncClientCapabilities, TextEdit, TokenFormat, VersionedTextDocumentIdentifier,
    WorkDoneProgressParams, WorkspaceEdit, WorkspaceFolder,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc as tokio_mpsc, oneshot};
use tylos_terminal::{ProcessTreeGuard, resolve_command_for_spawn};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Emitted whenever an LSP server publishes diagnostics for a file.
#[derive(Debug, Clone)]
pub struct DiagnosticsUpdate {
    pub path: PathBuf,
    pub diagnostics: Vec<Diagnostic>,
}

/// Live stdio connection to a single Language Server process.
pub struct LspClient {
    pub server_id: String,
    pub root: PathBuf,
    next_id: AtomicI64,
    doc_version: AtomicU64,
    alive: Arc<AtomicBool>,
    outgoing_tx: tokio_mpsc::UnboundedSender<Value>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>>,
    child: Arc<Mutex<Option<Child>>>,
    process_job: Arc<Mutex<Option<ProcessTreeGuard>>>,
    supports_inlay_hints: AtomicBool,
    supports_document_color: AtomicBool,
    supports_semantic_tokens_range: AtomicBool,
    semantic_tokens_legend: std::sync::RwLock<Option<SemanticTokensLegend>>,
}

impl LspClient {
    /// Returns whether the underlying stdio LSP process connection is still active.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Spawns the language server process and completes the `initialize` / `initialized` handshake.
    pub async fn start(
        server_id: String,
        command: String,
        args: Vec<String>,
        root: PathBuf,
        diag_tx: mpsc::UnboundedSender<DiagnosticsUpdate>,
    ) -> Result<Arc<Self>> {
        let (spawn_prog, spawn_args) = match resolve_command_for_spawn(&command, &args) {
            Some(resolved) => (resolved.program, resolved.args),
            None => (command.clone(), args.clone()),
        };

        let mut cmd = Command::new(&spawn_prog);
        cmd.args(&spawn_args)
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn LSP server '{command}'"))?;
        let process_job = Arc::new(Mutex::new(
            child.id().and_then(ProcessTreeGuard::for_pid),
        ));
        let stdin = child.stdin.take().context("missing LSP stdin")?;
        let stdout = child.stdout.take().context("missing LSP stdout")?;
        if let Some(stderr) = child.stderr.take() {
            let label = server_id.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(lsp = %label, stderr = %trimmed, "LSP server stderr");
                    }
                }
            });
        }

        let alive = Arc::new(AtomicBool::new(true));
        let (outgoing_tx, mut outgoing_rx) = tokio_mpsc::unbounded_channel::<Value>();
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let alive_writer = Arc::clone(&alive);
        tokio::spawn(async move {
            let mut writer = stdin;
            while let Some(msg) = outgoing_rx.recv().await {
                if write_framed_message(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
            alive_writer.store(false, Ordering::SeqCst);
        });

        let pending_reader = Arc::clone(&pending);
        let out_for_replies = outgoing_tx.clone();
        let server_label = server_id.clone();
        let alive_reader = Arc::clone(&alive);

        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_framed_message(&mut reader).await {
                    Ok(Some(msg)) => {
                        handle_incoming_message(
                            msg,
                            &pending_reader,
                            &out_for_replies,
                            &diag_tx,
                            &server_label,
                        )
                        .await;
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::debug!("[tylos-lsp:{server_label}] reader ended: {err}");
                        break;
                    }
                }
            }
            alive_reader.store(false, Ordering::SeqCst);
            let mut guard = pending_reader.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(anyhow!("LSP server '{server_label}' disconnected")));
            }
        });

        let client = Arc::new(Self {
            server_id,
            root: root.clone(),
            next_id: AtomicI64::new(1),
            doc_version: AtomicU64::new(1),
            alive,
            outgoing_tx,
            pending,
            child: Arc::new(Mutex::new(Some(child))),
            process_job,
            supports_inlay_hints: AtomicBool::new(false),
            supports_document_color: AtomicBool::new(false),
            supports_semantic_tokens_range: AtomicBool::new(false),
            semantic_tokens_legend: std::sync::RwLock::new(None),
        });

        if let Err(err) = client.initialize(&root).await {
            client.shutdown().await;
            return Err(err);
        }
        Ok(client)
    }

    async fn initialize(&self, root: &Path) -> Result<()> {
        let root_uri = path_to_uri(root)?;
        let folder_name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();

        #[allow(deprecated)]
        let params = InitializeParams {
            process_id: Some(std::process::id()),
            root_uri: Some(root_uri.clone()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: folder_name,
            }]),
            capabilities: ClientCapabilities {
                text_document: Some(lsp_types::TextDocumentClientCapabilities {
                    synchronization: Some(TextDocumentSyncClientCapabilities {
                        did_save: Some(true),
                        ..Default::default()
                    }),
                    completion: Some(CompletionClientCapabilities {
                        completion_item: Some(CompletionItemCapability {
                            snippet_support: Some(false),
                            documentation_format: Some(vec![
                                MarkupKind::Markdown,
                                MarkupKind::PlainText,
                            ]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    hover: Some(HoverClientCapabilities {
                        content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                        ..Default::default()
                    }),
                    code_action: Some(CodeActionClientCapabilities {
                        ..Default::default()
                    }),
                    rename: Some(RenameClientCapabilities {
                        prepare_support: Some(false),
                        ..Default::default()
                    }),
                    inlay_hint: Some(InlayHintClientCapabilities {
                        dynamic_registration: Some(false),
                        resolve_support: None,
                    }),
                    color_provider: Some(DocumentColorClientCapabilities {
                        dynamic_registration: Some(false),
                    }),
                    semantic_tokens: Some(SemanticTokensClientCapabilities {
                        dynamic_registration: Some(false),
                        requests: SemanticTokensClientCapabilitiesRequests {
                            range: Some(true),
                            full: None,
                        },
                        token_types: vec![
                            SemanticTokenType::NAMESPACE,
                            SemanticTokenType::TYPE,
                            SemanticTokenType::CLASS,
                            SemanticTokenType::ENUM,
                            SemanticTokenType::INTERFACE,
                            SemanticTokenType::STRUCT,
                            SemanticTokenType::TYPE_PARAMETER,
                            SemanticTokenType::PARAMETER,
                            SemanticTokenType::VARIABLE,
                            SemanticTokenType::PROPERTY,
                            SemanticTokenType::ENUM_MEMBER,
                            SemanticTokenType::FUNCTION,
                            SemanticTokenType::METHOD,
                            SemanticTokenType::MACRO,
                            SemanticTokenType::KEYWORD,
                            SemanticTokenType::MODIFIER,
                            SemanticTokenType::COMMENT,
                            SemanticTokenType::STRING,
                            SemanticTokenType::NUMBER,
                            SemanticTokenType::REGEXP,
                            SemanticTokenType::OPERATOR,
                        ],
                        token_modifiers: Vec::new(),
                        formats: vec![TokenFormat::RELATIVE],
                        overlapping_token_support: Some(false),
                        multiline_token_support: Some(false),
                        server_cancel_support: Some(false),
                        augments_syntax_tokens: Some(true),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        let init_val = self
            .request_timeout(
                "initialize",
                serde_json::to_value(params)?,
                Duration::from_secs(12),
            )
            .await?;
        if let Ok(init_res) = serde_json::from_value::<InitializeResult>(init_val) {
            let caps = init_res.capabilities;
            let has_inlay = caps.inlay_hint_provider.is_some();
            self.supports_inlay_hints.store(has_inlay, Ordering::SeqCst);
            let has_color = caps.color_provider.is_some();
            self.supports_document_color.store(has_color, Ordering::SeqCst);
            if let Some(sem) = caps.semantic_tokens_provider {
                let (legend, range_supported) = match sem {
                    SemanticTokensServerCapabilities::SemanticTokensOptions(opts) => {
                        (opts.legend, opts.range.is_some())
                    }
                    SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(opts) => (
                        opts.semantic_tokens_options.legend,
                        opts.semantic_tokens_options.range.is_some(),
                    ),
                };
                if range_supported {
                    self.supports_semantic_tokens_range
                        .store(true, Ordering::SeqCst);
                }
                if let Ok(mut guard) = self.semantic_tokens_legend.write() {
                    *guard = Some(legend);
                }
            }
        }
        self.notify("initialized", serde_json::to_value(InitializedParams {})?)?;
        Ok(())
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.outgoing_tx
            .send(payload)
            .map_err(|_| anyhow!("LSP writer channel closed"))?;
        Ok(())
    }

    pub async fn request_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().await;
            guard.insert(id, tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if self.outgoing_tx.send(payload).is_err() {
            let mut guard = self.pending.lock().await;
            guard.remove(&id);
            bail!("LSP server '{}' writer closed", self.server_id);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("LSP request '{method}' dropped"),
            Err(_) => {
                let mut guard = self.pending.lock().await;
                guard.remove(&id);
                bail!("LSP request '{method}' timed out")
            }
        }
    }

    pub fn did_open(&self, path: &Path, language_id: &str, text: &str) -> Result<()> {
        let uri = path_to_uri(path)?;
        let version = self.doc_version.fetch_add(1, Ordering::Relaxed) as i32;
        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri,
                language_id: language_id.to_string(),
                version,
                text: text.to_string(),
            },
        };
        self.notify("textDocument/didOpen", serde_json::to_value(params)?)
    }

    pub fn did_change(&self, path: &Path, text: &str) -> Result<()> {
        let uri = path_to_uri(path)?;
        let version = self.doc_version.fetch_add(1, Ordering::Relaxed) as i32;
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri, version },
            content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_string(),
            }],
        };
        self.notify("textDocument/didChange", serde_json::to_value(params)?)
    }

    pub fn did_save(&self, path: &Path, text: &str) -> Result<()> {
        let uri = path_to_uri(path)?;
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
            text: Some(text.to_string()),
        };
        self.notify("textDocument/didSave", serde_json::to_value(params)?)
    }

    pub fn did_close(&self, path: &Path) -> Result<()> {
        let uri = path_to_uri(path)?;
        let params = DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
        };
        self.notify("textDocument/didClose", serde_json::to_value(params)?)
    }

    /// Sends `workspace/didChangeWatchedFiles` so running language servers observe external
    /// file edits, creations, and deletions made by AI agents or CLI tools on disk.
    pub fn did_change_watched_files(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let changes: Vec<FileEvent> = paths
            .iter()
            .filter_map(|p| {
                let uri = path_to_uri(p).ok()?;
                let typ = if p.exists() {
                    FileChangeType::CHANGED
                } else {
                    FileChangeType::DELETED
                };
                Some(FileEvent { uri, typ })
            })
            .collect();
        if changes.is_empty() {
            return Ok(());
        }
        let params = DidChangeWatchedFilesParams { changes };
        self.notify(
            "workspace/didChangeWatchedFiles",
            serde_json::to_value(params)?,
        )
    }

    pub async fn completion(
        &self,
        path: &Path,
        position: Position,
        trigger_character: Option<String>,
    ) -> Result<CompletionResponse> {
        let uri = path_to_uri(path)?;
        let trigger_kind = if trigger_character.is_some() {
            CompletionTriggerKind::TRIGGER_CHARACTER
        } else {
            CompletionTriggerKind::INVOKED
        };
        let params = CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            context: Some(CompletionContext {
                trigger_kind,
                trigger_character,
            }),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/completion",
                serde_json::to_value(params)?,
                Duration::from_secs(5),
            )
            .await?;
        if val.is_null() {
            return Ok(CompletionResponse::Array(Vec::new()));
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn hover(&self, path: &Path, position: Position) -> Result<Option<Hover>> {
        let uri = path_to_uri(path)?;
        let params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/hover",
                serde_json::to_value(params)?,
                Duration::from_secs(5),
            )
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn definition(&self, path: &Path, position: Position) -> Result<Vec<LocationLink>> {
        let uri = path_to_uri(path)?;
        let params = GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/definition",
                serde_json::to_value(params)?,
                Duration::from_secs(5),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        let resp: GotoDefinitionResponse = serde_json::from_value(val)?;
        Ok(match resp {
            GotoDefinitionResponse::Scalar(loc) => vec![LocationLink {
                origin_selection_range: None,
                target_uri: loc.uri,
                target_range: loc.range,
                target_selection_range: loc.range,
            }],
            GotoDefinitionResponse::Array(locs) => locs
                .into_iter()
                .map(|loc| LocationLink {
                    origin_selection_range: None,
                    target_uri: loc.uri,
                    target_range: loc.range,
                    target_selection_range: loc.range,
                })
                .collect(),
            GotoDefinitionResponse::Link(links) => links,
        })
    }

    pub async fn references(&self, path: &Path, position: Position) -> Result<Vec<Location>> {
        let uri = path_to_uri(path)?;
        let params = ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            context: ReferenceContext {
                include_declaration: true,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/references",
                serde_json::to_value(params)?,
                Duration::from_secs(8),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn code_actions(
        &self,
        path: &Path,
        range: Range,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<Vec<CodeAction>> {
        let uri = path_to_uri(path)?;
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range,
            context: CodeActionContext {
                diagnostics,
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/codeAction",
                serde_json::to_value(params)?,
                Duration::from_secs(5),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        let items: Vec<CodeActionOrCommand> = serde_json::from_value(val)?;
        Ok(items
            .into_iter()
            .filter_map(|it| match it {
                CodeActionOrCommand::CodeAction(ca) => Some(ca),
                CodeActionOrCommand::Command(_) => None,
            })
            .collect())
    }

    pub async fn rename(
        &self,
        path: &Path,
        position: Position,
        new_name: String,
    ) -> Result<Option<WorkspaceEdit>> {
        let uri = path_to_uri(path)?;
        let params = RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            new_name,
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/rename",
                serde_json::to_value(params)?,
                Duration::from_secs(6),
            )
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn format_document(
        &self,
        path: &Path,
        tab_size: u32,
        insert_spaces: bool,
    ) -> Result<Vec<TextEdit>> {
        let uri = path_to_uri(path)?;
        let params = DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            options: FormattingOptions {
                tab_size,
                insert_spaces,
                ..Default::default()
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/formatting",
                serde_json::to_value(params)?,
                Duration::from_secs(5),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_value(val)?)
    }

    pub fn semantic_tokens_legend(&self) -> Option<SemanticTokensLegend> {
        self.semantic_tokens_legend
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    pub async fn inlay_hints(&self, path: &Path, range: Range) -> Result<Vec<InlayHint>> {
        if !self.supports_inlay_hints.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let uri = path_to_uri(path)?;
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier { uri },
            range,
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/inlayHint",
                serde_json::to_value(params)?,
                Duration::from_secs(4),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn semantic_tokens_range(
        &self,
        path: &Path,
        range: Range,
    ) -> Result<Option<(SemanticTokens, SemanticTokensLegend)>> {
        if !self.supports_semantic_tokens_range.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let Some(legend) = self.semantic_tokens_legend() else {
            return Ok(None);
        };
        let uri = path_to_uri(path)?;
        let params = SemanticTokensRangeParams {
            text_document: TextDocumentIdentifier { uri },
            range,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/semanticTokens/range",
                serde_json::to_value(params)?,
                Duration::from_secs(4),
            )
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        let tokens: SemanticTokens = serde_json::from_value(val)?;
        Ok(Some((tokens, legend)))
    }

    pub async fn document_colors(&self, path: &Path) -> Result<Vec<ColorInformation>> {
        if !self.supports_document_color.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let uri = path_to_uri(path)?;
        let params = DocumentColorParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        };
        let val = self
            .request_timeout(
                "textDocument/documentColor",
                serde_json::to_value(params)?,
                Duration::from_secs(4),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self
            .request_timeout("shutdown", Value::Null, Duration::from_secs(2))
            .await;
        let _ = self.notify("exit", Value::Null);
        if let Some(guard) = self.process_job.lock().await.take() {
            guard.terminate();
            drop(guard);
        }
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
    }
}

async fn handle_incoming_message(
    msg: JsonRpcMessage,
    pending: &Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>>,
    outgoing_tx: &tokio_mpsc::UnboundedSender<Value>,
    diag_tx: &mpsc::UnboundedSender<DiagnosticsUpdate>,
    server_id: &str,
) {
    // Response to an outgoing client request
    if msg.method.is_none()
        && let Some(id_val) = msg.id.as_ref()
        && let Some(id) = id_val.as_i64()
    {
        if let Some(tx) = pending.lock().await.remove(&id) {
            if let Some(err) = msg.error {
                let _ = tx.send(Err(anyhow!("LSP error {}: {}", err.code, err.message)));
            } else {
                let _ = tx.send(Ok(msg.result.unwrap_or(Value::Null)));
            }
        }
        return;
    }

    // Server-initiated request: reply with spec-compliant null array for `workspace/configuration`
    // so strict servers (`pyright`, `vscode-*-language-server`) never stall or fail.
    if let (Some(id), Some(method)) = (msg.id.clone(), msg.method.as_deref()) {
        let result = match method {
            "workspace/configuration" => {
                let count = msg
                    .params
                    .as_ref()
                    .and_then(|p| p.get("items"))
                    .and_then(Value::as_array)
                    .map(|arr| arr.len())
                    .unwrap_or(0);
                Value::Array(vec![Value::Null; count])
            }
            _ => Value::Null,
        };
        let _ = outgoing_tx.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
        return;
    }

    // Server notification
    if msg.method.as_deref() == Some("textDocument/publishDiagnostics")
        && let Some(params_val) = msg.params
        && let Ok(parsed) = serde_json::from_value::<PublishDiagnosticsParams>(params_val)
        && let Some(path) = uri_to_path(&parsed.uri)
    {
        let _ = diag_tx.unbounded_send(DiagnosticsUpdate {
            path,
            diagnostics: parsed.diagnostics,
        });
    } else if let Some(method) = msg.method.as_deref() {
        tracing::trace!("[tylos-lsp:{server_id}] notification: {method}");
    }
}
