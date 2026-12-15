//! Multi-server Language Server Protocol manager for Tylos.

pub mod client;
pub mod protocol;
pub mod registry;

pub use client::{DiagnosticsUpdate, LspClient};
pub use protocol::{path_to_uri, uri_to_path};
pub use registry::{
    LanguageServerSpec, build_server_registry, detect_installed_servers, resolve_executable,
    resolve_executable_in_workspace, resolve_server_for_language,
    resolve_server_for_language_in_workspace,
};

use anyhow::Result;
use futures_channel::mpsc;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tylos_workspace::LspServerConfig;

const LSP_FAILURE_BACKOFF: Duration = Duration::from_secs(30);

/// Coordinates stdio LSP server lifecycles per `(workspace_root, server_id)`.
pub struct LspManager {
    registry: Mutex<Vec<LanguageServerSpec>>,
    clients: Mutex<HashMap<(PathBuf, String), Arc<LspClient>>>,
    starting: Mutex<HashMap<(PathBuf, String), Arc<Mutex<()>>>>,
    failed_until: Mutex<HashMap<(PathBuf, String), Instant>>,
    diag_tx: mpsc::UnboundedSender<DiagnosticsUpdate>,
}

impl LspManager {
    /// Creates a new `LspManager` and returns the diagnostics receiver channel.
    pub fn new(
        user_overrides: &HashMap<String, LspServerConfig>,
        extra_specs: &[LanguageServerSpec],
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DiagnosticsUpdate>) {
        let (diag_tx, diag_rx) = mpsc::unbounded();
        let registry = build_server_registry(user_overrides, extra_specs);
        let mgr = Arc::new(Self {
            registry: Mutex::new(registry),
            clients: Mutex::new(HashMap::new()),
            starting: Mutex::new(HashMap::new()),
            failed_until: Mutex::new(HashMap::new()),
            diag_tx,
        });
        (mgr, diag_rx)
    }

    pub async fn reload_registry(
        &self,
        user_overrides: &HashMap<String, LspServerConfig>,
        extra_specs: &[LanguageServerSpec],
    ) {
        let new_reg = build_server_registry(user_overrides, extra_specs);
        *self.registry.lock().await = new_reg;
        self.failed_until.lock().await.clear();
    }

    pub async fn reset_failures(&self) {
        self.failed_until.lock().await.clear();
    }

    pub async fn installed_servers(&self) -> Vec<(String, String)> {
        let reg = self.registry.lock().await;
        detect_installed_servers(&reg)
    }

    pub async fn active_server_names(&self) -> Vec<String> {
        let mut guard = self.clients.lock().await;
        guard.retain(|_, c| c.is_alive());
        let mut names: Vec<String> = guard.keys().map(|(_, id)| id.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// Returns an existing or newly started `LspClient` for `(workspace_root, language)`.
    pub async fn client_for_file(
        &self,
        workspace_root: &Path,
        language: &str,
    ) -> Result<Option<Arc<LspClient>>> {
        let spec_opt = {
            let reg = self.registry.lock().await;
            resolve_server_for_language_in_workspace(&reg, language, Some(workspace_root))
        };
        let Some((spec, cmd, args)) = spec_opt else {
            return Ok(None);
        };

        let key = (workspace_root.to_path_buf(), spec.id.clone());

        // Fast path: return live client if present (evicting any crashed handle).
        {
            let mut clients = self.clients.lock().await;
            if let Some(existing) = clients.get(&key) {
                if existing.is_alive() {
                    return Ok(Some(Arc::clone(existing)));
                }
                clients.remove(&key);
            }
        }

        // Serialize concurrent spawns for the same `(workspace_root, server_id)`.
        let init_lock = {
            let mut starting = self.starting.lock().await;
            Arc::clone(
                starting
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _init_guard = init_lock.lock().await;

        // Re-check after acquiring per-key init lock.
        {
            let mut clients = self.clients.lock().await;
            if let Some(existing) = clients.get(&key) {
                if existing.is_alive() {
                    return Ok(Some(Arc::clone(existing)));
                }
                clients.remove(&key);
            }
        }

        // Apply retryable failure backoff instead of permanent blacklisting.
        {
            let mut failed = self.failed_until.lock().await;
            if let Some(&until) = failed.get(&key) {
                if Instant::now() < until {
                    return Ok(None);
                }
                failed.remove(&key);
            }
        }

        match LspClient::start(
            spec.id.clone(),
            cmd,
            args,
            workspace_root.to_path_buf(),
            self.diag_tx.clone(),
        )
        .await
        {
            Ok(client) => {
                self.clients.lock().await.insert(key, Arc::clone(&client));
                Ok(Some(client))
            }
            Err(err) => {
                self.failed_until
                    .lock()
                    .await
                    .insert(key, Instant::now() + LSP_FAILURE_BACKOFF);
                Err(err)
            }
        }
    }

    /// Returns an already running live client for `(workspace_root, language)` without spawning.
    pub async fn existing_client(
        &self,
        workspace_root: &Path,
        language: &str,
    ) -> Option<Arc<LspClient>> {
        let candidate_ids: Vec<String> = {
            let reg = self.registry.lock().await;
            let lang = language.to_ascii_lowercase();
            reg.iter()
                .filter(|s| s.languages.iter().any(|l| l.eq_ignore_ascii_case(&lang)))
                .map(|s| s.id.clone())
                .collect()
        };
        if candidate_ids.is_empty() {
            return None;
        }
        let mut guard = self.clients.lock().await;
        for spec_id in candidate_ids {
            let key = (workspace_root.to_path_buf(), spec_id);
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    return Some(Arc::clone(existing));
                }
                guard.remove(&key);
            }
        }
        None
    }

    /// Broadcasts `workspace/didChangeWatchedFiles` to all active LSP clients whose workspace
    /// root contains any of the modified/deleted `paths`.
    pub async fn notify_watched_files(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let snapshot: Vec<(PathBuf, Arc<LspClient>)> = self
            .clients
            .lock()
            .await
            .iter()
            .filter(|(_, c)| c.is_alive())
            .map(|((root, _), c)| (root.clone(), Arc::clone(c)))
            .collect();
        for (root, client) in snapshot {
            let matching: Vec<PathBuf> = paths
                .iter()
                .filter(|p| p.starts_with(&root))
                .cloned()
                .collect();
            if !matching.is_empty() {
                let _ = client.did_change_watched_files(&matching);
            }
        }
    }

    pub async fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = self
            .clients
            .lock()
            .await
            .drain()
            .map(|(_, c)| c)
            .collect();
        for client in clients {
            client.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_framed_message, write_framed_message};
    use serde_json::json;
    use tokio::io::BufReader;

    #[test]
    fn converts_path_and_uri_roundtrip() {
        let cwd = std::env::current_dir().unwrap();
        let file = cwd.join("Cargo.toml");
        let uri = path_to_uri(&file).unwrap();
        let back = uri_to_path(&uri).unwrap();
        assert_eq!(
            back.to_string_lossy().to_ascii_lowercase(),
            file.to_string_lossy().to_ascii_lowercase()
        );
    }

    #[test]
    fn registry_supports_user_overrides() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "python".to_string(),
            LspServerConfig {
                command: "my-py-lsp".to_string(),
                args: vec!["--stdio".to_string()],
                enabled: true,
            },
        );
        let reg = build_server_registry(&overrides, &[]);
        let py = reg.iter().find(|s| s.id == "python").unwrap();
        assert_eq!(py.command, "my-py-lsp");
    }

    #[test]
    fn frames_and_reads_json_rpc_messages() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (mut client_write, server_read) = tokio::io::duplex(4096);
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "textDocument/hover",
                "params": {"line": 3}
            });
            write_framed_message(&mut client_write, &msg).await.unwrap();
            drop(client_write);

            let mut reader = BufReader::new(server_read);
            let decoded = read_framed_message(&mut reader).await.unwrap().unwrap();
            assert_eq!(decoded.id, Some(json!(7)));
            assert_eq!(decoded.method.as_deref(), Some("textDocument/hover"));
            assert!(read_framed_message(&mut reader).await.unwrap().is_none());
        });
    }
}
