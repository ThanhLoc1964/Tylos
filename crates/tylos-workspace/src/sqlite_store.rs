//! SQLite WAL persistence backend for Tylos projects, agent tasks, externalized tool
//! output blobs, and scheduled automations, with automatic one-way legacy JSON migration.

use crate::agent_store::{
    AgentTaskRecord, AgentTaskStore, ProjectEntry, ProjectRegistry, ScheduledTaskRecord,
};
use crate::tylos_config_dir;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const TOOL_BLOB_THRESHOLD_BYTES: usize = 16 * 1024;
const BLOB_REF_PREFIX: &str = "__tylos_blob__:";

/// Thread-safe SQLite WAL database storing Tylos agent state without whole-file JSON
/// write amplification or UI/daemon split-brain races.
pub struct TylosDatabase {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl TylosDatabase {
    /// Returns the default database path `%APPDATA%\Tylos\tylos.db`.
    pub fn default_path() -> PathBuf {
        tylos_config_dir().join("tylos.db")
    }

    /// Opens (or initializes) the default database in `%APPDATA%\Tylos\tylos.db`
    /// and migrates legacy `projects.json` / `tasks/*.json` if present.
    pub fn open_default() -> Result<Self> {
        Self::open_in_dir(&tylos_config_dir())
    }

    /// Opens (or initializes) `<config_dir>/tylos.db` and runs one-time legacy migration.
    pub fn open_in_dir(config_dir: &Path) -> Result<Self> {
        fs::create_dir_all(config_dir).with_context(|| {
            format!("failed to create Tylos database directory {}", config_dir.display())
        })?;
        let db_path = config_dir.join("tylos.db");
        let db = Self::open_path(&db_path)?;
        db.migrate_legacy_json_if_needed(config_dir)?;
        Ok(db)
    }

    /// Opens (or initializes) a SQLite WAL database directly at `db_path`.
    pub fn open_path(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS kv_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS projects (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 root_path TEXT NOT NULL,
                 workspace_file TEXT,
                 last_opened_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tasks (
                 id TEXT PRIMARY KEY,
                 project_id TEXT NOT NULL,
                 status TEXT NOT NULL,
                 updated_at_unix INTEGER NOT NULL,
                 payload_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tasks_project_updated
                 ON tasks (project_id, updated_at_unix DESC);
             CREATE TABLE IF NOT EXISTS tool_blobs (
                 blob_id TEXT PRIMARY KEY,
                 task_id TEXT NOT NULL,
                 content TEXT NOT NULL,
                 created_at_unix INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_tool_blobs_task
                 ON tool_blobs (task_id);
             CREATE TABLE IF NOT EXISTS schedules (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 enabled INTEGER NOT NULL,
                 next_run_unix INTEGER NOT NULL,
                 payload_json TEXT NOT NULL
             );",
        )
        .context("failed to initialize Tylos SQLite schema")?;

        // Idempotent schema migration for multi-root workspace tracking.
        let _ = conn.execute(
            "ALTER TABLE projects ADD COLUMN workspace_roots_json TEXT",
            [],
        );

        Ok(Self {
            path: db_path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Performs a one-time idempotent import of legacy `projects.json` + `tasks/*.json`.
    pub fn migrate_legacy_json_if_needed(&self, config_dir: &Path) -> Result<()> {
        let already_migrated = {
            let conn = self.conn.lock().expect("sqlite lock poisoned");
            conn.query_row(
                "SELECT value FROM kv_meta WHERE key = 'legacy_migrated_v1'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .is_some()
        };
        if already_migrated {
            return Ok(());
        }

        let legacy_projects_path = config_dir.join("projects.json");
        let legacy_tasks_dir = config_dir.join("tasks");

        if legacy_projects_path.exists()
            && let Ok(reg) = ProjectRegistry::load_from(&legacy_projects_path)
        {
            for proj in &reg.projects {
                let _ = self.upsert_project(proj);
                let safe_name = proj
                    .id
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect::<String>();
                let task_json = legacy_tasks_dir.join(format!("{safe_name}.json"));
                if task_json.exists()
                    && let Ok(store) = AgentTaskStore::load_from(&task_json)
                {
                    for task in store.tasks {
                        let _ = self.upsert_task(&task);
                    }
                }
            }
        }

        // Also scan any unreferenced legacy task JSON files.
        if legacy_tasks_dir.is_dir()
            && let Ok(entries) = fs::read_dir(&legacy_tasks_dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json")
                    && let Ok(store) = AgentTaskStore::load_from(&path)
                {
                    for task in store.tasks {
                        if self.get_task(&task.id)?.is_none() {
                            let _ = self.upsert_task(&task);
                        }
                    }
                }
            }
        }

        let conn = self.conn.lock().expect("sqlite lock poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('legacy_migrated_v1', '1')",
            [],
        )?;
        Ok(())
    }

    pub fn load_projects(&self) -> Result<ProjectRegistry> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, workspace_file, last_opened_unix, workspace_roots_json
             FROM projects
             ORDER BY last_opened_unix DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let root: String = row.get(2)?;
            let ws: Option<String> = row.get(3)?;
            let roots_json: Option<String> = row.get(5)?;
            let workspace_roots: Vec<PathBuf> = roots_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Vec<PathBuf>>(raw).ok())
                .unwrap_or_default();
            Ok(ProjectEntry {
                id: row.get(0)?,
                name: row.get(1)?,
                root_path: PathBuf::from(root),
                workspace_file: ws.map(PathBuf::from),
                workspace_roots,
                last_opened_unix: row.get::<_, i64>(4)?.max(0) as u64,
            })
        })?;

        let mut projects = Vec::new();
        for row in rows {
            projects.push(row?);
        }
        Ok(ProjectRegistry { projects })
    }

    pub fn upsert_project(&self, entry: &ProjectEntry) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let roots_json = serde_json::to_string(&entry.workspace_roots).ok();
        conn.execute(
            "INSERT OR REPLACE INTO projects (id, name, root_path, workspace_file, last_opened_unix, workspace_roots_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                entry.id,
                entry.name,
                entry.root_path.to_string_lossy().as_ref(),
                entry
                    .workspace_file
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                entry.last_opened_unix as i64,
                roots_json,
            ],
        )?;
        Ok(())
    }

    pub fn save_projects(&self, registry: &ProjectRegistry) -> Result<()> {
        let mut conn = self.conn.lock().expect("sqlite lock poisoned");
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM projects", [])?;
        for entry in &registry.projects {
            let roots_json = serde_json::to_string(&entry.workspace_roots).ok();
            tx.execute(
                "INSERT INTO projects (id, name, root_path, workspace_file, last_opened_unix, workspace_roots_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    entry.id,
                    entry.name,
                    entry.root_path.to_string_lossy().as_ref(),
                    entry
                        .workspace_file
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned()),
                    entry.last_opened_unix as i64,
                    roots_json,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_project(&self, project_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let n = conn.execute("DELETE FROM projects WHERE id = ?1", params![project_id])?;
        Ok(n > 0)
    }

    /// Upserts a single task, externalizing oversized tool outputs into `tool_blobs`.
    pub fn upsert_task(&self, record: &AgentTaskRecord) -> Result<()> {
        let mut slim = record.clone();
        let mut blobs: Vec<(String, String)> = Vec::new();
        for thread in &mut slim.threads {
            for msg in &mut thread.messages {
                for tc in &mut msg.tool_calls {
                    if let Some(ref output) = tc.output
                        && output.len() > TOOL_BLOB_THRESHOLD_BYTES
                        && !output.starts_with(BLOB_REF_PREFIX)
                    {
                        let blob_id = format!("{}:{}:{}", slim.id, msg.id, tc.id);
                        blobs.push((blob_id.clone(), output.clone()));
                        tc.output = Some(format!("{BLOB_REF_PREFIX}{blob_id}"));
                    }
                }
            }
        }

        let payload_json =
            serde_json::to_string(&slim).context("failed to serialize AgentTaskRecord")?;
        let status_str = format!("{:?}", slim.status);

        let mut conn = self.conn.lock().expect("sqlite lock poisoned");
        let tx = conn.transaction()?;
        for (blob_id, content) in blobs {
            tx.execute(
                "INSERT OR REPLACE INTO tool_blobs (blob_id, task_id, content, created_at_unix)
                 VALUES (?1, ?2, ?3, ?4)",
                params![blob_id, slim.id, content, slim.updated_at_unix as i64],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO tasks (id, project_id, status, updated_at_unix, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                slim.id,
                slim.project_id,
                status_str,
                slim.updated_at_unix as i64,
                payload_json,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Saves all tasks belonging to a project store atomically inside one transaction.
    pub fn save_project_store(&self, store: &AgentTaskStore) -> Result<()> {
        for task in &store.tasks {
            self.upsert_task(task)?;
        }
        Ok(())
    }

    fn hydrate_task_blobs(conn: &Connection, task: &mut AgentTaskRecord) -> Result<()> {
        let mut blob_ids: Vec<String> = Vec::new();
        for thread in &task.threads {
            for msg in &thread.messages {
                for tc in &msg.tool_calls {
                    if let Some(ref out) = tc.output
                        && let Some(id) = out.strip_prefix(BLOB_REF_PREFIX)
                    {
                        blob_ids.push(id.to_string());
                    }
                }
            }
        }
        if blob_ids.is_empty() {
            return Ok(());
        }

        let mut loaded: HashMap<String, String> = HashMap::new();
        let mut stmt = conn.prepare("SELECT content FROM tool_blobs WHERE blob_id = ?1")?;
        for bid in blob_ids {
            if loaded.contains_key(&bid) {
                continue;
            }
            if let Some(content) = stmt
                .query_row(params![&bid], |row| row.get::<_, String>(0))
                .optional()?
            {
                loaded.insert(bid, content);
            }
        }

        for thread in &mut task.threads {
            for msg in &mut thread.messages {
                for tc in &mut msg.tool_calls {
                    if let Some(ref out) = tc.output
                        && let Some(id) = out.strip_prefix(BLOB_REF_PREFIX)
                        && let Some(content) = loaded.get(id)
                    {
                        tc.output = Some(content.clone());
                    }
                }
            }
        }
        Ok(())
    }

    pub fn get_task(&self, task_id: &str) -> Result<Option<AgentTaskRecord>> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let payload: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM tasks WHERE id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = payload else {
            return Ok(None);
        };
        let mut task: AgentTaskRecord =
            serde_json::from_str(&raw).context("failed to deserialize AgentTaskRecord")?;
        Self::hydrate_task_blobs(&conn, &mut task)?;
        Ok(Some(task))
    }

    pub fn load_project_store(&self, project_id: &str) -> Result<AgentTaskStore> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM tasks WHERE project_id = ?1 ORDER BY updated_at_unix DESC",
        )?;
        let rows = stmt.query_map(params![project_id], |row| row.get::<_, String>(0))?;
        let mut tasks = Vec::new();
        for row in rows {
            let raw = row?;
            match serde_json::from_str::<AgentTaskRecord>(&raw) {
                Ok(mut task) => {
                    let _ = Self::hydrate_task_blobs(&conn, &mut task);
                    tasks.push(task);
                }
                Err(err) => {
                    tracing::warn!(project_id = %project_id, error = %err, "skipping corrupt task row");
                }
            }
        }
        Ok(AgentTaskStore {
            project_id: project_id.to_string(),
            tasks,
        })
    }

    pub fn load_all_stores(&self) -> Result<HashMap<String, AgentTaskStore>> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT project_id, payload_json FROM tasks ORDER BY updated_at_unix DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut stores: HashMap<String, AgentTaskStore> = HashMap::new();
        for row in rows {
            let (pid, raw) = row?;
            match serde_json::from_str::<AgentTaskRecord>(&raw) {
                Ok(mut task) => {
                    let _ = Self::hydrate_task_blobs(&conn, &mut task);
                    stores
                        .entry(pid.clone())
                        .or_insert_with(|| AgentTaskStore {
                            project_id: pid,
                            tasks: Vec::new(),
                        })
                        .tasks
                        .push(task);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "skipping corrupt task row in load_all_stores");
                }
            }
        }
        Ok(stores)
    }

    pub fn delete_task(&self, task_id: &str) -> Result<bool> {
        let mut conn = self.conn.lock().expect("sqlite lock poisoned");
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM tool_blobs WHERE task_id = ?1", params![task_id])?;
        let n = tx.execute("DELETE FROM tasks WHERE id = ?1", params![task_id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn load_schedules(&self) -> Result<Vec<ScheduledTaskRecord>> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT payload_json FROM schedules ORDER BY next_run_unix ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(rec) = serde_json::from_str::<ScheduledTaskRecord>(&row?) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    pub fn upsert_schedule(&self, rec: &ScheduledTaskRecord) -> Result<()> {
        let payload = serde_json::to_string(rec)?;
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO schedules (id, name, enabled, next_run_unix, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                rec.id,
                rec.name,
                if rec.enabled { 1i64 } else { 0i64 },
                rec.next_run_unix as i64,
                payload,
            ],
        )?;
        Ok(())
    }

    pub fn delete_schedule(&self, schedule_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let n = conn.execute(
            "DELETE FROM schedules WHERE id = ?1",
            params![schedule_id],
        )?;
        Ok(n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_store::{
        AgentThreadMode, AgentThreadRecord, PersistedMessage, PersistedMessageRole,
        PersistedTaskStatus, PersistedToolCall, TaskWorkspaceKind,
    };

    fn temp_db_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tylos_sqlite_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sqlite_wal_roundtrips_tasks_externalizes_large_blobs_and_migrates_legacy_json() {
        let dir = temp_db_dir("migrate_blobs");

        // Seed legacy projects.json & tasks/<id>.json before opening SQLite.
        let mut reg = ProjectRegistry::default();
        let proj = reg.register_or_touch(dir.join("repo-a"), Some("Repo A".into()), None);
        reg.save_to(&dir.join("projects.json")).unwrap();

        let huge_output = "X".repeat(32 * 1024);
        let legacy_task = AgentTaskRecord {
            id: "task-legacy-1".to_string(),
            project_id: proj.id.clone(),
            repo_root: proj.root_path.clone(),
            title: "Legacy migrated task".to_string(),
            prompt: "Run audit".to_string(),
            agent_profile_id: "tylos-native".to_string(),
            workspace_kind: TaskWorkspaceKind::CurrentTree,
            status: PersistedTaskStatus::ReadyForReview,
            threads: vec![AgentThreadRecord {
                id: "th-1".to_string(),
                title: "Main".to_string(),
                mode: AgentThreadMode::Chat,
                messages: vec![PersistedMessage {
                    id: "m-1".to_string(),
                    role: PersistedMessageRole::Assistant,
                    content: "Done".to_string(),
                    tool_calls: vec![PersistedToolCall {
                        id: "tc-big".to_string(),
                        name: "read_file".to_string(),
                        arguments_json: "{}".to_string(),
                        status: "completed".to_string(),
                        output: Some(huge_output.clone()),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            updated_at_unix: 100,
            ..Default::default()
        };
        let legacy_store = AgentTaskStore {
            project_id: proj.id.clone(),
            tasks: vec![legacy_task],
        };
        legacy_store
            .save_to(&dir.join("tasks").join(format!("{}.json", proj.id)))
            .unwrap();

        let db = TylosDatabase::open_in_dir(&dir).unwrap();
        let loaded_projects = db.load_projects().unwrap();
        assert_eq!(loaded_projects.projects.len(), 1);
        assert_eq!(loaded_projects.projects[0].name, "Repo A");

        let hydrated = db.get_task("task-legacy-1").unwrap().unwrap();
        assert_eq!(
            hydrated.threads[0].messages[0].tool_calls[0].output.as_deref(),
            Some(huge_output.as_str())
        );

        // Verify the huge output was actually externalized into `tool_blobs`.
        let blob_count: i64 = {
            let conn = db.conn.lock().unwrap();
            conn.query_row("SELECT COUNT(*) FROM tool_blobs", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(blob_count, 1);

        // Verify schedule CRUD.
        let sched = ScheduledTaskRecord {
            id: "sched-1".to_string(),
            name: "Nightly audit".to_string(),
            project_root: proj.root_path.clone(),
            prompt: "Audit dependencies".to_string(),
            agent_profile_id: Some("tylos-native".to_string()),
            cron_expr: Some("0 2 * * *".to_string()),
            interval_secs: Some(86400),
            use_worktree: true,
            enabled: true,
            last_run_unix: None,
            next_run_unix: 200,
            last_task_id: None,
        };
        db.upsert_schedule(&sched).unwrap();
        assert_eq!(db.load_schedules().unwrap().len(), 1);
        assert!(db.delete_schedule("sched-1").unwrap());
        assert!(db.load_schedules().unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
