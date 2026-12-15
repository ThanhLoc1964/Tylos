//! Full-text SQLite WAL + FTS5 search index across all discovered external AI chat sessions
//! (Antigravity, Codex, Cursor, Claude Code, OpenCode, Gemini CLI) so both the user and live
//! coding agents can instantly search past conversations by exact content.

use crate::history::{
    ExternalChatSessionSummary, ExternalChatTranscript, load_external_transcript,
};
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tylos_workspace::tylos_config_dir;

/// Single full-text search hit across indexed agent conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub source: String,
    pub title: String,
    pub workspace: String,
    pub snippet: String,
    pub updated_at_unix: u64,
}

/// Summary statistics for the local FTS5 session search database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionSearchStats {
    pub indexed_sessions: usize,
    pub indexed_rows: usize,
}

/// Dedicated WAL-mode SQLite FTS5 index stored at `%APPDATA%\Tylos\session_search.db`.
pub struct SessionSearchIndex {
    conn: Connection,
}

impl SessionSearchIndex {
    pub fn default_db_path() -> PathBuf {
        tylos_config_dir().join("session_search.db")
    }

    pub fn open_default() -> Result<Self> {
        let path = Self::default_db_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open session search DB '{}'", path.display()))?;
        let _ = conn.busy_timeout(Duration::from_millis(250));
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS session_fts_meta (
                 session_id TEXT PRIMARY KEY,
                 updated_at INTEGER NOT NULL,
                 msg_count  INTEGER NOT NULL
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS session_fts USING fts5(
                 session_id UNINDEXED,
                 source     UNINDEXED,
                 title,
                 workspace  UNINDEXED,
                 role       UNINDEXED,
                 content,
                 updated_at UNINDEXED,
                 tokenize = 'unicode61'
             );",
        )?;
        Ok(Self { conn })
    }

    /// Returns counts of indexed sessions and indexed message/artifact chunks.
    pub fn stats(&self) -> SessionSearchStats {
        let indexed_sessions: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM session_fts_meta", [], |r| r.get(0))
            .unwrap_or(0);
        let indexed_rows: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM session_fts", [], |r| r.get(0))
            .unwrap_or(0);
        SessionSearchStats {
            indexed_sessions: indexed_sessions.max(0) as usize,
            indexed_rows: indexed_rows.max(0) as usize,
        }
    }

    /// Upserts all messages & artifacts of one loaded transcript into the FTS5 index.
    pub fn index_transcript(&mut self, transcript: &ExternalChatTranscript) -> Result<()> {
        let sid = &transcript.summary.id;
        let updated = transcript.summary.updated_at_unix as i64;
        let source = transcript.summary.source.label();
        let title = &transcript.summary.title;
        let workspace = transcript
            .summary
            .workspace_paths
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM session_fts WHERE session_id = ?1", [sid])?;

        {
            let mut ins = tx.prepare(
                "INSERT INTO session_fts (session_id, source, title, workspace, role, content, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;

            // Always index the title + preview row so even lightweight sessions are searchable.
            let header_body = if transcript.summary.preview.trim().is_empty() {
                title.clone()
            } else {
                format!("{title}\n{}", transcript.summary.preview)
            };
            ins.execute(params![sid, source, title, &workspace, "summary", header_body, updated])?;

            for msg in &transcript.messages {
                let text = msg.content.trim();
                if text.is_empty() {
                    continue;
                }
                let bounded: String = text.chars().take(16_000).collect();
                let role = match msg.role {
                    tylos_workspace::PersistedMessageRole::User => "user",
                    tylos_workspace::PersistedMessageRole::Assistant => "assistant",
                    tylos_workspace::PersistedMessageRole::System => "system",
                    tylos_workspace::PersistedMessageRole::Tool => "tool",
                };
                ins.execute(params![sid, source, title, &workspace, role, bounded, updated])?;
            }

            for art in &transcript.artifacts {
                let text = art.content.trim();
                if text.is_empty() {
                    continue;
                }
                let bounded: String = text.chars().take(24_000).collect();
                ins.execute(params![
                    sid,
                    source,
                    title,
                    &workspace,
                    format!("artifact:{}", art.name),
                    bounded,
                    updated
                ])?;
            }
        }

        tx.execute(
            "INSERT INTO session_fts_meta (session_id, updated_at, msg_count) VALUES (?1, ?2, ?3) \
             ON CONFLICT(session_id) DO UPDATE SET updated_at = excluded.updated_at, msg_count = excluded.msg_count",
            params![sid, updated, transcript.messages.len() as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Incrementally indexes up to `max_new` unindexed or updated external sessions.
    /// Returns `(newly_indexed_count, total_indexed_sessions)`.
    pub fn index_summaries_incremental(
        &mut self,
        summaries: &[ExternalChatSessionSummary],
        max_new: usize,
    ) -> Result<(usize, usize)> {
        let mut known: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT session_id, updated_at FROM session_fts_meta")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows.flatten() {
                known.insert(row.0, row.1);
            }
        }

        let mut indexed_now = 0usize;
        for sum in summaries {
            if indexed_now >= max_new {
                break;
            }
            let cur_ts = sum.updated_at_unix as i64;
            if known.get(&sum.id).is_some_and(|&prev_ts| prev_ts >= cur_ts) {
                continue;
            }
            if let Ok(transcript) = load_external_transcript(sum)
                && self.index_transcript(&transcript).is_ok()
            {
                indexed_now += 1;
            }
        }

        let total = self.stats().indexed_sessions;
        Ok((indexed_now, total))
    }

    /// Executes an FTS5 full-text search across all indexed conversation turns & artifacts.
    /// Deduplicates by `session_id` keeping the strongest matching snippet per session.
    pub fn search(
        &self,
        raw_query: &str,
        workspace_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>> {
        let fts_query = build_safe_fts5_query(raw_query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        let fetch_cap = (limit.clamp(1, 100) * 4) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT session_id, source, title, workspace, \
                    snippet(session_fts, 5, '[', ']', '…', 20) AS snip, \
                    updated_at \
             FROM session_fts \
             WHERE session_fts MATCH ?1 \
             ORDER BY bm25(session_fts) ASC, updated_at DESC \
             LIMIT ?2",
        )?;

        let ws_norm = workspace_filter
            .map(|w| w.trim().replace('\\', "/").to_ascii_lowercase())
            .filter(|w| !w.is_empty());

        let rows = stmt.query_map(params![fts_query, fetch_cap], |row| {
            Ok(SessionSearchHit {
                session_id: row.get(0)?,
                source: row.get(1)?,
                title: row.get(2)?,
                workspace: row.get(3)?,
                snippet: row.get(4)?,
                updated_at_unix: row.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
            })
        })?;

        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for hit in rows.flatten() {
            if let Some(ref wf) = ws_norm {
                let hws = hit.workspace.replace('\\', "/").to_ascii_lowercase();
                if !hws.contains(wf) && !wf.contains(&hws) {
                    continue;
                }
            }
            if seen.insert(hit.session_id.clone()) {
                results.push(hit);
                if results.len() >= limit {
                    break;
                }
            }
        }
        Ok(results)
    }
}

/// Formats full-text search hits into a concise prompt-ready report for agent tool calls
/// (`search_past_sessions`).
pub fn search_past_sessions_for_agent(query: &str, limit: usize) -> String {
    let Ok(index) = SessionSearchIndex::open_default() else {
        return "Session search index is unavailable.".to_string();
    };
    let stats = index.stats();
    match index.search(query, None, limit.clamp(1, 20)) {
        Ok(hits) if hits.is_empty() => format!(
            "No past sessions matched '{query}' ({} sessions indexed). Open History (Ctrl+Alt+H) to index more conversations.",
            stats.indexed_sessions
        ),
        Ok(hits) => {
            let mut out = format!(
                "Found {} matching past session(s) for '{query}' (out of {} indexed):\n",
                hits.len(),
                stats.indexed_sessions
            );
            for (i, h) in hits.iter().enumerate() {
                let ws_part = if h.workspace.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", h.workspace)
                };
                out.push_str(&format!(
                    "\n{}. [{}] {}{} (id: `{}`)\n   Match: {}\n",
                    i + 1,
                    h.source,
                    h.title,
                    ws_part,
                    h.session_id,
                    h.snippet.replace('\n', " ")
                ));
            }
            out
        }
        Err(err) => format!("Session search failed: {err}"),
    }
}

/// Converts arbitrary user input into a safe FTS5 prefix-match query string.
pub fn build_safe_fts5_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .take(12)
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect();
    tokens.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{
        ExternalChatArtifact, ExternalHistorySource, ExternalSessionLocator,
    };
    use tylos_workspace::{PersistedMessage, PersistedMessageRole, TaskArtifactKind};

    #[test]
    fn fts5_indexes_and_searches_messages_and_artifacts_safely() {
        let db_path = std::env::temp_dir().join(format!(
            "tylos_fts5_test_{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);

        let mut idx = SessionSearchIndex::open(&db_path).unwrap();
        let transcript = ExternalChatTranscript {
            summary: ExternalChatSessionSummary {
                id: "antigravity:conv-1".into(),
                native_session_id: "conv-1".into(),
                source: ExternalHistorySource::Antigravity,
                title: "Fix OAuth Timeout".into(),
                preview: "Investigate login refresh bug".into(),
                workspace_paths: vec![PathBuf::from("D:/Work/Portal")],
                git_branch: None,
                model: None,
                updated_at_unix: 1_750_000_000,
                message_count_hint: 2,
                artifact_paths: Vec::new(),
                locator: ExternalSessionLocator::MarkdownFile {
                    path: PathBuf::from("dummy.md"),
                },
            },
            messages: vec![
                PersistedMessage {
                    id: "u1".into(),
                    role: PersistedMessageRole::User,
                    content: "Why does the JWT refresh token expire too early?".into(),
                    ..Default::default()
                },
                PersistedMessage {
                    id: "a1".into(),
                    role: PersistedMessageRole::Assistant,
                    content: "Increased clock skew leeway to 60 seconds in auth_middleware.rs.".into(),
                    ..Default::default()
                },
            ],
            artifacts: vec![ExternalChatArtifact {
                name: "implementation_plan.md".into(),
                title: "Auth Plan".into(),
                kind: TaskArtifactKind::Plan,
                content: "Migrate phoi_van_bang_nam table with InnoDB.".into(),
                path: None,
                summary: None,
                request_feedback: false,
                updated_at_unix: 1_750_000_000,
            }],
            plan_steps: Vec::new(),
        };

        idx.index_transcript(&transcript).unwrap();
        assert_eq!(idx.stats().indexed_sessions, 1);

        let hits = idx.search("auth_middleware leeway", None, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "antigravity:conv-1");
        assert!(hits[0].snippet.contains("leeway"));

        // Special punctuation must not crash FTS5 syntax
        let art_hits = idx.search("phoi_van_bang_nam: (InnoDB)!", None, 10).unwrap();
        assert_eq!(art_hits.len(), 1);

        let _ = std::fs::remove_file(&db_path);
    }
}
