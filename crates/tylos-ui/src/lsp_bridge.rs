//! Bridge between `gpui-component`'s LSP provider traits and `tylos-lsp`'s stdio `LspManager`,
//! plus editor line decorations for Git gutter, LSP diagnostics, breakpoints, and debug active line.

use anyhow::{Result, anyhow};
use futures_channel::oneshot;
use gpui_kit::base::input::{
    Diagnostic as EditorDiagnostic, DocumentColorProvider, DocumentRangeSemanticTokensProvider,
    InlayHintProvider,
};
use gpui_kit::component::input::{
    CodeActionProvider, CompletionProvider, DefinitionProvider,
    EditorState, GutterDecoration, HoverProvider, LineDecoration, LineDecorationProvider,
    OverviewRulerDecoration, OverviewRulerLane, Position, Rope, RopeExt as _,
    ShowDocumentHandler,
};
use gpui_kit::{App, Entity, Task, Window, rgb};
use lsp_types::{
    CodeAction, CodeActionKind, ColorInformation, CompletionContext, CompletionResponse,
    DiagnosticSeverity, Hover, InlayHint, InlineCompletionContext, InlineCompletionItem,
    InlineCompletionResponse, LocationLink, Range, SemanticToken, SemanticTokenType,
    SemanticTokens, SemanticTokensLegend,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::runtime::Runtime;
use tylos_ai::{FimRequest, LlmProviderConfig, complete_inline_fim};
use tylos_git::GutterLineKind;
use tylos_lsp::{LspManager, path_to_uri};
use tylos_workspace::TylosSettings;

pub type AiQuickFixCallback = Rc<dyn Fn(PathBuf, Range, String, &mut Window, &mut App)>;

/// Shared debug / breakpoint metadata observed by `TylosLineDecorationProvider`.
#[derive(Debug, Default)]
pub struct EditorLineMarkers {
    pub breakpoints: HashSet<u32>,       // 1-based line numbers
    pub active_debug_line: Option<u32>,  // 1-based line number
}

/// Renders breakpoint gutter icons and active debugger execution line highlight.
pub struct TylosLineDecorationProvider {
    pub markers: Arc<RwLock<EditorLineMarkers>>,
}

impl LineDecorationProvider for TylosLineDecorationProvider {
    fn line_decorations(&self, rows: std::ops::Range<usize>, _cx: &App) -> Vec<LineDecoration> {
        let Ok(guard) = self.markers.read() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for row in rows {
            let line_1 = (row + 1) as u32;
            let is_bp = guard.breakpoints.contains(&line_1);
            let is_dbg = guard.active_debug_line == Some(line_1);
            if !is_bp && !is_dbg {
                continue;
            }
            let mut dec = LineDecoration::new(row);
            if is_dbg {
                dec = dec.with_background(gpui_kit::hsla(0.14, 0.85, 0.45, 0.22));
            }
            if is_bp {
                dec = dec.with_gutter_icon("icons/circle.svg", rgb(0xF85149).into());
            }
            out.push(dec);
        }
        out
    }

    fn has_gutter_icons(&self) -> bool {
        true
    }
}

/// Converts Git gutter ranges into `gpui-base` `GutterDecoration`s.
pub fn build_git_gutter_decorations(
    rope: &Rope,
    changes: &[tylos_git::GutterLineRange],
) -> Vec<GutterDecoration> {
    let total_lines = rope.lines_len();
    let mut out = Vec::with_capacity(changes.len());
    for ch in changes {
        let color = match ch.kind {
            GutterLineKind::Added => rgb(0x3FB950).into(),
            GutterLineKind::Modified => rgb(0xD29922).into(),
            GutterLineKind::Deleted => rgb(0xF85149).into(),
        };
        let range = if ch.kind == GutterLineKind::Deleted {
            let row = (ch.start_line as usize).min(total_lines.saturating_sub(1));
            let off = rope.line_start_offset(row);
            off..off
        } else {
            let start_row = (ch.start_line as usize).min(total_lines.saturating_sub(1));
            let end_row = (ch.end_line.saturating_sub(1) as usize).min(total_lines.saturating_sub(1));
            let start_off = rope.line_start_offset(start_row);
            let end_off = rope.line_end_offset(end_row).max(start_off);
            start_off..end_off
        };
        out.push(GutterDecoration::new(range).with_color(color));
    }
    out
}

/// Converts LSP diagnostics into scrollbar overview ruler decorations (Right lane).
pub fn build_diag_overview_decorations(
    rope: &Rope,
    diagnostics: &[lsp_types::Diagnostic],
) -> Vec<OverviewRulerDecoration> {
    diagnostics
        .iter()
        .map(|d| {
            let start = rope.position_to_offset(&d.range.start);
            let end = rope.position_to_offset(&d.range.end).max(start);
            let color = match d.severity {
                Some(DiagnosticSeverity::ERROR) => rgb(0xF85149).into(),
                Some(DiagnosticSeverity::WARNING) => rgb(0xD29922).into(),
                _ => rgb(0x58A6FF).into(),
            };
            OverviewRulerDecoration::new(start..end)
                .with_lane(OverviewRulerLane::Right)
                .with_color(color)
        })
        .collect()
}

/// Sorts LSP `TextEdit`s in reverse document order (bottom-right to top-left) so applying
/// multiple edits sequentially never shifts offsets of remaining edits.
pub fn sort_lsp_edits_descending(edits: &[lsp_types::TextEdit]) -> Vec<lsp_types::TextEdit> {
    let mut sorted = edits.to_vec();
    sorted.sort_by(|a, b| {
        b.range
            .start
            .line
            .cmp(&a.range.start.line)
            .then_with(|| b.range.start.character.cmp(&a.range.start.character))
            .then_with(|| b.range.end.line.cmp(&a.range.end.line))
            .then_with(|| b.range.end.character.cmp(&a.range.end.character))
    });
    sorted
}

/// Applies LSP `TextEdit`s to an open `EditorState` safely in reverse document order,
/// preventing multi-edit offset corruption in `gpui-base`'s `apply_lsp_edits`.
pub fn apply_lsp_edits_safely(
    ed: &mut EditorState,
    edits: &[lsp_types::TextEdit],
    window: &mut Window,
    cx: &mut gpui_kit::Context<EditorState>,
) {
    if edits.is_empty() {
        return;
    }
    let sorted = sort_lsp_edits_descending(edits);
    ed.apply_lsp_edits(&sorted, window, cx);
}

/// Syncs `lsp_types::Diagnostic` list into `EditorState::diagnostics_mut()`.
pub fn apply_diagnostics_to_editor(
    editor: &mut EditorState,
    diagnostics: &[lsp_types::Diagnostic],
) {
    let converted: Vec<EditorDiagnostic> = diagnostics.iter().cloned().map(Into::into).collect();
    if let Some(diag_set) = editor.diagnostics_mut() {
        diag_set.clear();
        diag_set.extend(converted);
    }
}

/// Shared context passed to each LSP provider attached to an open file's `EditorState`.
#[derive(Clone)]
pub struct LspDocumentContext {
    pub file_path: PathBuf,
    pub workspace_root: PathBuf,
    pub language: &'static str,
    pub lsp_manager: Arc<LspManager>,
    pub tokio_rt: Arc<Runtime>,
    pub diagnostics_cache: Arc<RwLock<HashMap<PathBuf, Vec<lsp_types::Diagnostic>>>>,
    pub shared_settings: Arc<RwLock<TylosSettings>>,
    pub on_ai_quick_fix: Option<AiQuickFixCallback>,
}

/// Resolves a configured coding LLM API provider for inline FIM / inline edits.
///
/// Intentionally ignores the Local Commit AI fields (`settings.ollama_url` / `settings.ai_model`),
/// which are reserved solely for Git commit message generation.
pub fn resolve_inline_ai_provider(settings: &TylosSettings) -> Option<LlmProviderConfig> {
    let preferred_model = settings
        .inline_completion_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Prefer an explicitly configured coding provider matching `inline_completion_model`,
    // otherwise pick the first configured coding provider in `settings.agent_providers`,
    // then fall back to any API-key-backed account in `settings.agent_accounts` (never Local Commit AI).
    let chosen_profile = if let Some(target) = preferred_model {
        settings
            .agent_providers
            .iter()
            .find(|p| p.id == target || p.model == target)
            .or_else(|| {
                settings
                    .agent_providers
                    .iter()
                    .find(|p| !p.model.trim().is_empty())
            })
    } else {
        settings
            .agent_providers
            .iter()
            .find(|p| !p.model.trim().is_empty())
    };

    let mut cfg = if let Some(chosen) = chosen_profile {
        let mut c = LlmProviderConfig::from_profile(chosen);
        if let Some(model_override) = preferred_model
            && chosen.id != model_override
        {
            c.model = model_override.to_string();
        }
        c
    } else {
        // Fallback: bridge any configured API-key account in `settings.agent_accounts`
        // (e.g. Claude, Codex/OpenAI, Gemini/Antigravity) so Ctrl+I & Tab FIM work immediately.
        let mut bridged: Option<LlmProviderConfig> = None;
        for acc in &settings.agent_accounts {
            let Some(raw_key) = acc
                .api_key_secret
                .as_deref()
                .and_then(|s| tylos_workspace::unprotect_secret_string(s).ok())
                .filter(|k| !k.trim().is_empty())
            else {
                continue;
            };
            let (kind, base_url, default_model) = match acc.provider {
                tylos_workspace::AgentAccountProvider::Codex => (
                    tylos_ai::LlmProviderKind::OpenAi,
                    "https://api.openai.com/v1".to_string(),
                    "gpt-4.1-mini".to_string(),
                ),
                tylos_workspace::AgentAccountProvider::Claude => (
                    tylos_ai::LlmProviderKind::Anthropic,
                    "https://api.anthropic.com".to_string(),
                    "claude-sonnet-4-5".to_string(),
                ),
                tylos_workspace::AgentAccountProvider::Gemini
                | tylos_workspace::AgentAccountProvider::Antigravity => (
                    tylos_ai::LlmProviderKind::Gemini,
                    "https://generativelanguage.googleapis.com/v1beta".to_string(),
                    "gemini-2.5-flash".to_string(),
                ),
            };
            bridged = Some(LlmProviderConfig {
                kind,
                base_url,
                api_key: Some(raw_key),
                model: preferred_model
                    .map(String::from)
                    .unwrap_or(default_model),
                temperature: Some(0.0),
                max_tokens: Some(128),
                keep_alive_secs: 60,
            });
            break;
        }
        bridged?
    };

    cfg.temperature = Some(0.0);
    if cfg.max_tokens.is_none() {
        cfg.max_tokens = Some(128);
    }
    Some(cfg)
}

impl LspDocumentContext {
    fn spawn_tokio<T: Send + 'static>(
        &self,
        cx: &App,
        fut: impl std::future::Future<Output = Result<T>> + Send + 'static,
    ) -> Task<Result<T>> {
        let (tx, rx) = oneshot::channel();
        self.tokio_rt.spawn(async move {
            let res = fut.await;
            let _ = tx.send(res);
        });
        cx.background_executor().spawn(async move {
            rx.await
                .unwrap_or_else(|_| Err(anyhow!("LSP background task cancelled")))
        })
    }
}

pub struct TylosCompletionProvider(pub LspDocumentContext);

impl CompletionProvider for TylosCompletionProvider {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let pos: Position = text.offset_to_position(offset);
        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;
        let doc_text = text.to_string();
        let trigger_char = trigger.trigger_character;

        self.0.spawn_tokio(cx, async move {
            let Some(client) = mgr.client_for_file(&root, lang).await? else {
                return Ok(CompletionResponse::Array(Vec::new()));
            };
            let _ = client.did_change(&file, &doc_text);
            client.completion(&file, pos, trigger_char).await
        })
    }

    fn inline_completion(
        &self,
        rope: &Rope,
        offset: usize,
        _trigger: InlineCompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<InlineCompletionResponse>> {
        let settings = match self.0.shared_settings.read() {
            Ok(g) => g.clone(),
            Err(_) => return Task::ready(Ok(InlineCompletionResponse::Array(Vec::new()))),
        };
        if !settings.inline_completion_enabled {
            return Task::ready(Ok(InlineCompletionResponse::Array(Vec::new())));
        }
        let Some(provider) = resolve_inline_ai_provider(&settings) else {
            return Task::ready(Ok(InlineCompletionResponse::Array(Vec::new())));
        };
        let doc = rope.to_string();
        let file = self.0.file_path.to_string_lossy().to_string();
        let lang = self.0.language.to_string();
        let req = FimRequest::from_document(file, lang, &doc, offset, provider);

        self.0.spawn_tokio(cx, async move {
            match complete_inline_fim(&req).await {
                Ok(Some(text)) if !text.is_empty() => {
                    Ok(InlineCompletionResponse::Array(vec![InlineCompletionItem {
                        insert_text: text,
                        filter_text: None,
                        range: None,
                        command: None,
                        insert_text_format: None,
                    }]))
                }
                _ => Ok(InlineCompletionResponse::Array(Vec::new())),
            }
        })
    }

    fn inline_completion_debounce(&self) -> Duration {
        Duration::from_millis(350)
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        matches!(new_text, "." | ":" | ">" | "/" | "@")
            || new_text
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    }
}

pub struct TylosHoverProvider(pub LspDocumentContext);

impl HoverProvider for TylosHoverProvider {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Option<Hover>>> {
        let pos: Position = text.offset_to_position(offset);
        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;

        self.0.spawn_tokio(cx, async move {
            let Some(client) = mgr.existing_client(&root, lang).await else {
                return Ok(None);
            };
            client.hover(&file, pos).await
        })
    }
}

pub struct TylosDefinitionProvider(pub LspDocumentContext);

impl DefinitionProvider for TylosDefinitionProvider {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<LocationLink>>> {
        let pos: Position = text.offset_to_position(offset);
        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;

        self.0.spawn_tokio(cx, async move {
            let Some(client) = mgr.client_for_file(&root, lang).await? else {
                return Ok(Vec::new());
            };
            client.definition(&file, pos).await
        })
    }
}

pub struct TylosCodeActionProvider(pub LspDocumentContext);

impl CodeActionProvider for TylosCodeActionProvider {
    fn id(&self) -> gpui_kit::SharedString {
        "tylos-lsp".into()
    }

    fn code_actions(
        &self,
        state: Entity<EditorState>,
        range: std::ops::Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let (start_pos, end_pos) = {
            let ed = state.read(cx);
            let rope = ed.text();
            (
                rope.offset_to_position(range.start),
                rope.offset_to_position(range.end),
            )
        };
        let lsp_range = Range::new(start_pos, end_pos);
        let diags = self
            .0
            .diagnostics_cache
            .read()
            .ok()
            .and_then(|map| map.get(&self.0.file_path).cloned())
            .unwrap_or_default();

        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;
        let has_ai_cb = self.0.on_ai_quick_fix.is_some();

        let overlapping: Vec<lsp_types::Diagnostic> = diags
            .iter()
            .filter(|d| {
                d.range.start.line <= lsp_range.end.line && d.range.end.line >= lsp_range.start.line
            })
            .cloned()
            .collect();

        self.0.spawn_tokio(cx, async move {
            let mut actions = match mgr.existing_client(&root, lang).await {
                Some(client) => client.code_actions(&file, lsp_range, diags).await.unwrap_or_default(),
                None => Vec::new(),
            };
            if has_ai_cb && let Some(first) = overlapping.first() {
                let title = format!(
                    "Fix with Tylos AI: {}",
                    first.message.lines().next().unwrap_or("diagnostic").chars().take(60).collect::<String>()
                );
                actions.insert(
                    0,
                    CodeAction {
                        title,
                        kind: Some(CodeActionKind::QUICKFIX),
                        diagnostics: Some(overlapping),
                        is_preferred: Some(false),
                        ..Default::default()
                    },
                );
            }
            Ok(actions)
        })
    }

    fn perform_code_action(
        &self,
        state: Entity<EditorState>,
        action: CodeAction,
        _push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        if action.title.starts_with("Fix with Tylos AI:")
            && let Some(ref cb) = self.0.on_ai_quick_fix
        {
            let range = action
                .diagnostics
                .as_ref()
                .and_then(|d| d.first())
                .map(|d| d.range)
                .unwrap_or_default();
            let msg = action
                .diagnostics
                .as_ref()
                .map(|list| {
                    list.iter()
                        .map(|d| d.message.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_else(|| action.title.clone());
            cb(self.0.file_path.clone(), range, msg, window, cx);
            return Task::ready(Ok(()));
        }
        if let Some(edit) = action.edit {
            let file_uri = path_to_uri(&self.0.file_path).ok();
            let mut per_uri: HashMap<lsp_types::Uri, Vec<lsp_types::TextEdit>> = HashMap::new();
            if let Some(changes) = edit.changes {
                for (uri, edits) in changes {
                    per_uri.entry(uri).or_default().extend(edits);
                }
            }
            if let Some(doc_changes) = edit.document_changes {
                match doc_changes {
                    lsp_types::DocumentChanges::Edits(edits_list) => {
                        for tde in edits_list {
                            let converted: Vec<lsp_types::TextEdit> = tde
                                .edits
                                .into_iter()
                                .map(|e| match e {
                                    lsp_types::OneOf::Left(te) => te,
                                    lsp_types::OneOf::Right(ate) => ate.text_edit,
                                })
                                .collect();
                            per_uri
                                .entry(tde.text_document.uri)
                                .or_default()
                                .extend(converted);
                        }
                    }
                    lsp_types::DocumentChanges::Operations(ops) => {
                        for op in ops {
                            if let lsp_types::DocumentChangeOperation::Edit(tde) = op {
                                let converted: Vec<lsp_types::TextEdit> = tde
                                    .edits
                                    .into_iter()
                                    .map(|e| match e {
                                        lsp_types::OneOf::Left(te) => te,
                                        lsp_types::OneOf::Right(ate) => ate.text_edit,
                                    })
                                    .collect();
                                per_uri
                                    .entry(tde.text_document.uri)
                                    .or_default()
                                    .extend(converted);
                            }
                        }
                    }
                }
            }
            for (uri, edits) in per_uri {
                if file_uri.as_ref() == Some(&uri) {
                    state.update(cx, |ed, cx| {
                        apply_lsp_edits_safely(ed, &edits, window, cx);
                    });
                } else if let Some(target_path) = tylos_lsp::uri_to_path(&uri)
                    && let Ok(loaded) = tylos_editor::load_text_file(&target_path)
                {
                    let rope = Rope::from(loaded.content.as_str());
                    let mut content = loaded.content;
                    for te in sort_lsp_edits_descending(&edits) {
                        let start = rope.position_to_offset(&te.range.start).min(content.len());
                        let end = rope.position_to_offset(&te.range.end).min(content.len()).max(start);
                        content.replace_range(start..end, &te.new_text);
                    }
                    let _ = tylos_editor::save_text_file(&target_path, &content, loaded.line_ending);
                }
            }
        }
        Task::ready(Ok(()))
    }
}

pub struct TylosInlayHintProvider(pub LspDocumentContext);

impl InlayHintProvider for TylosInlayHintProvider {
    fn inlay_hints(
        &self,
        text: &Rope,
        range: std::ops::Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<InlayHint>>> {
        let lsp_range = Range {
            start: text.offset_to_position(range.start),
            end: text.offset_to_position(range.end),
        };
        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;
        self.0.spawn_tokio(cx, async move {
            let Some(client) = mgr.existing_client(&root, lang).await else {
                return Ok(Vec::new());
            };
            Ok(client.inlay_hints(&file, lsp_range).await.unwrap_or_default())
        })
    }
}

/// Canonical token type names mapped cleanly onto GPUI's `HighlightTheme` vocabulary.
const CANONICAL_SEMANTIC_TOKENS: &[&str] = &[
    "namespace",
    "type",
    "class",
    "enum",
    "interface",
    "struct",
    "typeParameter",
    "parameter",
    "variable",
    "property",
    "enumMember",
    "function",
    "method",
    "macro",
    "keyword",
    "modifier",
    "comment",
    "string",
    "number",
    "regexp",
    "operator",
    "constant",
];

fn canonical_semantic_token_index(server_type_name: &str) -> Option<u32> {
    let lower = server_type_name.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "namespace" | "module" => "namespace",
        "type" | "typealias" | "builtin" => "type",
        "class" => "class",
        "enum" => "enum",
        "interface" | "trait" => "interface",
        "struct" => "struct",
        "typeparameter" => "typeParameter",
        "parameter" => "parameter",
        "variable" | "selfkeyword" => "variable",
        "property" | "field" => "property",
        "enummember" => "enumMember",
        "function" => "function",
        "method" => "method",
        "macro" | "decorator" | "attribute" => "macro",
        "keyword" => "keyword",
        "modifier" => "modifier",
        "comment" => "comment",
        "string" => "string",
        "number" => "number",
        "regexp" => "regexp",
        "operator" => "operator",
        "const" | "constant" => "constant",
        _ => server_type_name,
    };
    CANONICAL_SEMANTIC_TOKENS
        .iter()
        .position(|&name| name.eq_ignore_ascii_case(mapped))
        .map(|i| i as u32)
}

pub struct TylosSemanticTokensProvider(pub LspDocumentContext);

impl DocumentRangeSemanticTokensProvider for TylosSemanticTokensProvider {
    fn legend(&self) -> SemanticTokensLegend {
        SemanticTokensLegend {
            token_types: CANONICAL_SEMANTIC_TOKENS
                .iter()
                .map(|s| SemanticTokenType::new(s))
                .collect(),
            token_modifiers: Vec::new(),
        }
    }

    fn semantic_tokens(
        &self,
        text: &Rope,
        range: std::ops::Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<SemanticTokens>> {
        let lsp_range = Range {
            start: text.offset_to_position(range.start),
            end: text.offset_to_position(range.end),
        };
        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;
        self.0.spawn_tokio(cx, async move {
            let Some(client) = mgr.existing_client(&root, lang).await else {
                return Ok(SemanticTokens::default());
            };
            let Ok(Some((tokens, server_legend))) =
                client.semantic_tokens_range(&file, lsp_range).await
            else {
                return Ok(SemanticTokens::default());
            };
            // Remap server token_type indices to our canonical legend while preserving delta encoding.
            let mut remapped = Vec::with_capacity(tokens.data.len());
            let mut carry_line = 0u32;
            let mut carry_start = 0u32;
            for tok in tokens.data {
                let server_name = server_legend
                    .token_types
                    .get(tok.token_type as usize)
                    .map(|t| t.as_str())
                    .unwrap_or("");
                if let Some(canon_idx) = canonical_semantic_token_index(server_name) {
                    let delta_line = tok.delta_line + carry_line;
                    let delta_start = if tok.delta_line == 0 {
                        tok.delta_start + carry_start
                    } else {
                        tok.delta_start
                    };
                    remapped.push(SemanticToken {
                        delta_line,
                        delta_start,
                        length: tok.length,
                        token_type: canon_idx,
                        token_modifiers_bitset: 0,
                    });
                    carry_line = 0;
                    carry_start = 0;
                } else {
                    if tok.delta_line > 0 {
                        carry_line += tok.delta_line;
                        carry_start = tok.delta_start;
                    } else {
                        carry_start += tok.delta_start;
                    }
                }
            }
            Ok(SemanticTokens {
                result_id: tokens.result_id,
                data: remapped,
            })
        })
    }
}

pub struct TylosDocumentColorProvider(pub LspDocumentContext);

impl DocumentColorProvider for TylosDocumentColorProvider {
    fn document_colors(
        &self,
        _text: &Rope,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<ColorInformation>>> {
        let mgr = Arc::clone(&self.0.lsp_manager);
        let root = self.0.workspace_root.clone();
        let file = self.0.file_path.clone();
        let lang = self.0.language;
        self.0.spawn_tokio(cx, async move {
            let Some(client) = mgr.existing_client(&root, lang).await else {
                return Ok(Vec::new());
            };
            Ok(client.document_colors(&file).await.unwrap_or_default())
        })
    }
}

/// Installs LSP providers and cross-file `ShowDocumentHandler` onto an `EditorState`.
pub fn attach_lsp_providers(
    editor: &mut EditorState,
    ctx: LspDocumentContext,
    show_doc: ShowDocumentHandler,
) {
    let lsp = editor.lsp_mut();
    lsp.completion_provider = Some(Rc::new(TylosCompletionProvider(ctx.clone())));
    lsp.hover_provider = Some(Rc::new(TylosHoverProvider(ctx.clone())));
    lsp.definition_provider = Some(Rc::new(TylosDefinitionProvider(ctx.clone())));
    lsp.inlay_hint_provider = Some(Rc::new(TylosInlayHintProvider(ctx.clone())));
    lsp.semantic_tokens_provider = Some(Rc::new(TylosSemanticTokensProvider(ctx.clone())));
    lsp.document_color_provider = Some(Rc::new(TylosDocumentColorProvider(ctx.clone())));
    lsp.code_action_providers = vec![Rc::new(TylosCodeActionProvider(ctx))];
    lsp.show_document = Some(show_doc);
}

/// Resolves the best workspace root containing `file_path`.
pub fn resolve_workspace_root_for_file(
    file_path: &Path,
    roots: &[tylos_workspace::WorkspaceRoot],
) -> PathBuf {
    for r in roots {
        if file_path.starts_with(&r.path) {
            return r.path.clone();
        }
    }
    file_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tylos_workspace::{AiProviderKindSetting, AiProviderProfileConfig};

    #[test]
    fn inline_ai_provider_ignores_local_commit_ai_defaults() {
        let defaults = TylosSettings::default();
        assert!(!defaults.inline_completion_enabled);
        assert!(resolve_inline_ai_provider(&defaults).is_none());

        let mut with_coding_api = defaults;
        with_coding_api.agent_providers.push(AiProviderProfileConfig {
            id: "coding-api".to_string(),
            name: "Coding API".to_string(),
            kind: AiProviderKindSetting::OpenAi,
            base_url: "https://api.openai.com".to_string(),
            api_key_env: None,
            api_key: Some("sk-test".to_string()),
            model: "gpt-4.1-mini".to_string(),
            temperature: Some(0.2),
            max_tokens: None,
            keep_alive_secs: 0,
        });
        let resolved = resolve_inline_ai_provider(&with_coding_api).unwrap();
        assert_eq!(resolved.model, "gpt-4.1-mini");
    }

    #[test]
    fn maps_server_semantic_token_names_to_canonical_legend() {
        assert!(canonical_semantic_token_index("function").is_some());
        assert!(canonical_semantic_token_index("trait").is_some());
        assert!(canonical_semantic_token_index("field").is_some());
        assert!(canonical_semantic_token_index("decorator").is_some());
        assert!(canonical_semantic_token_index("nonexistent_custom_xyz").is_none());
    }
}
