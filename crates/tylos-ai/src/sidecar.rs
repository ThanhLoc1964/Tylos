//! Managed local GGUF sidecar (`llama-server` Vulkan/CPU), model catalog, and resumable GGUF downloader.

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Metadata for a curated coding GGUF model suitable for local commit generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub filename: &'static str,
    pub size_mb: u64,
    pub min_vram_mb: u64,
    pub download_url: &'static str,
    pub sha256: Option<&'static str>,
}

/// Curated lightweight coding models for zero-setup GGUF execution.
pub const CURATED_MODELS: &[ModelSpec] = &[
    ModelSpec {
        id: "qwen2.5-coder:1.5b",
        display_name: "Qwen2.5-Coder 1.5B (Q4_K_M · Ultra Light)",
        filename: "Qwen2.5-Coder-1.5B-Instruct-Q4_K_M.gguf",
        size_mb: 986,
        min_vram_mb: 1500,
        download_url: "https://huggingface.co/Qwen/Qwen2.5-Coder-1.5B-Instruct-GGUF/resolve/main/qwen2.5-coder-1.5b-instruct-q4_k_m.gguf",
        sha256: None,
    },
    ModelSpec {
        id: "qwen2.5-coder:3b",
        display_name: "Qwen2.5-Coder 3B (Q4_K_M · Higher Accuracy)",
        filename: "Qwen2.5-Coder-3B-Instruct-Q4_K_M.gguf",
        size_mb: 1930,
        min_vram_mb: 3200,
        download_url: "https://huggingface.co/Qwen/Qwen2.5-Coder-3B-Instruct-GGUF/resolve/main/qwen2.5-coder-3b-instruct-q4_k_m.gguf",
        sha256: None,
    },
];

/// Recommends a dynamic `llama-server` context window (`-c`) based on detected VRAM / RAM.
pub fn recommended_context_size(vram_mb: Option<u64>, total_ram_mb: u64) -> u32 {
    if let Some(vram) = vram_mb {
        if vram >= 12288 {
            return 32768;
        }
        if vram >= 8192 {
            return 16384;
        }
        if vram >= 4096 {
            return 8192;
        }
    }
    if total_ram_mb >= 24576 {
        16384
    } else if total_ram_mb >= 12288 {
        8192
    } else {
        4096
    }
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path)
        .with_context(|| format!("failed to open {} for sha256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

/// Verifies that `path` matches the expected SHA-256 hex digest (case-insensitive).
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let actual = compute_file_sha256(path)?;
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        bail!(
            "SHA-256 checksum mismatch for {}: expected {expected}, got {actual}",
            path.display()
        );
    }
    Ok(())
}

/// Current local availability status of the managed sidecar and GGUF models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarStatus {
    pub binary_path: Option<PathBuf>,
    pub models_dir: PathBuf,
    pub downloaded_models: Vec<String>,
    pub running_port: Option<u16>,
}

/// Returns `%LOCALAPPDATA%\Tylos` (or platform equivalent) for storing runtime binaries & models.
pub fn tylos_local_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Tylos")
}

/// Returns `%LOCALAPPDATA%\Tylos\models`.
pub fn models_dir() -> PathBuf {
    tylos_local_data_dir().join("models")
}

/// Returns `%LOCALAPPDATA%\Tylos\runtime`.
pub fn runtime_dir() -> PathBuf {
    tylos_local_data_dir().join("runtime")
}

/// Searches standard locations for `llama-server.exe` (next to `tylos.exe` or `%LOCALAPPDATA%\Tylos\runtime`).
pub fn find_sidecar_binary() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };

    if let Ok(current_exe) = std::env::current_exe()
        && let Some(dir) = current_exe.parent()
    {
        let bundled_runtime = dir.join("runtime").join(exe_name);
        if bundled_runtime.is_file() {
            return Some(bundled_runtime);
        }
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }

    let local_runtime = tylos_local_data_dir().join("runtime").join(exe_name);
    if local_runtime.is_file() {
        return Some(local_runtime);
    }

    None
}

/// Resolves a model spec by id/filename or falls back to the 1.5B spec.
pub fn find_model_spec(model_id: &str) -> &'static ModelSpec {
    CURATED_MODELS
        .iter()
        .find(|m| m.id == model_id || m.filename == model_id)
        .unwrap_or(&CURATED_MODELS[0])
}

/// Probes local sidecar runtime and downloaded GGUF files.
pub fn inspect_sidecar_status(running_port: Option<u16>) -> SidecarStatus {
    let mdir = models_dir();
    let mut downloaded_models = Vec::new();
    for spec in CURATED_MODELS {
        if mdir.join(spec.filename).is_file() {
            downloaded_models.push(spec.id.to_string());
        }
    }
    SidecarStatus {
        binary_path: find_sidecar_binary(),
        models_dir: mdir,
        downloaded_models,
        running_port,
    }
}

/// Downloads a curated GGUF model into `%LOCALAPPDATA%\Tylos\models\` with byte-level resume & progress.
pub async fn download_gguf_model<F>(spec: &ModelSpec, mut on_progress: F) -> Result<PathBuf>
where
    F: FnMut(u64, Option<u64>),
{
    let dir = models_dir();
    fs::create_dir_all(&dir)?;
    let dest_path = dir.join(spec.filename);
    if dest_path.is_file() {
        let len = fs::metadata(&dest_path)?.len();
        on_progress(len, Some(len));
        return Ok(dest_path);
    }

    let part_path = dir.join(format!("{}.part", spec.filename));
    let existing_bytes = if part_path.is_file() {
        fs::metadata(&part_path)?.len()
    } else {
        0
    };

    let client = Client::builder().build()?;
    let mut req = client.get(spec.download_url);
    if existing_bytes > 0 {
        req = req.header("Range", format!("bytes={existing_bytes}-"));
    }

    let resp = req.send().await?;
    if !resp.status().is_success() && resp.status().as_u16() != 206 {
        bail!("Model download failed with HTTP {}", resp.status());
    }

    let append = resp.status().as_u16() == 206 && existing_bytes > 0;
    let total_bytes = resp
        .content_length()
        .map(|len| if append { len + existing_bytes } else { len });

    let mut file = if append {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(&part_path)
            .await?
    } else {
        tokio::fs::File::create(&part_path).await?
    };

    let mut downloaded = if append { existing_bytes } else { 0 };
    on_progress(downloaded, total_bytes);

    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        on_progress(downloaded, total_bytes);
    }
    file.flush().await?;
    drop(file);

    if let Some(expected_sha) = spec.sha256 {
        let part_clone = part_path.clone();
        let expected_owned = expected_sha.to_string();
        let verify_res = tokio::task::spawn_blocking(move || {
            verify_file_sha256(&part_clone, &expected_owned)
        })
        .await?;
        if let Err(err) = verify_res {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }
    }

    fs::rename(&part_path, &dest_path)
        .with_context(|| format!("failed to finalize {}", dest_path.display()))?;
    Ok(dest_path)
}

#[derive(Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

/// Ensures `llama-server.exe` is available locally, automatically downloading and extracting
/// the latest Windows Vulkan+CPU `llama.cpp` runtime into `%LOCALAPPDATA%\Tylos\runtime\` if missing.
pub async fn ensure_sidecar_binary<F>(mut on_progress: F) -> Result<PathBuf>
where
    F: FnMut(String),
{
    if let Some(existing) = find_sidecar_binary() {
        return Ok(existing);
    }

    let rdir = runtime_dir();
    fs::create_dir_all(&rdir)?;

    on_progress("Locating standalone Vulkan/CPU AI runtime...".to_string());
    let client = Client::builder()
        .user_agent("tylos-ide/0.1")
        .timeout(Duration::from_secs(300))
        .build()?;

    let releases: Vec<GitHubRelease> = client
        .get("https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let asset = releases
        .iter()
        .flat_map(|r| r.assets.iter())
        .find(|a| {
            let n = a.name.to_ascii_lowercase();
            if cfg!(target_os = "windows") {
                n.contains("win") && n.contains("vulkan") && n.contains("x64") && n.ends_with(".zip")
            } else if cfg!(target_os = "macos") {
                let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
                n.contains("macos") && n.contains(arch) && n.ends_with(".zip")
            } else {
                n.contains("ubuntu") && n.contains("vulkan") && n.contains("x64") && n.ends_with(".zip")
            }
        })
        .or_else(|| {
            releases.iter().flat_map(|r| r.assets.iter()).find(|a| {
                let n = a.name.to_ascii_lowercase();
                if cfg!(target_os = "windows") {
                    n.contains("win") && n.contains("cpu") && n.contains("x64") && n.ends_with(".zip")
                } else if cfg!(target_os = "macos") {
                    n.contains("macos") && n.ends_with(".zip")
                } else {
                    n.contains("ubuntu") && n.contains("x64") && n.ends_with(".zip")
                }
            })
        })
        .ok_or_else(|| anyhow::anyhow!("Could not find matching llama.cpp runtime release asset"))?;

    let zip_part = rdir.join("llama-runtime.zip.part");
    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?;
    let total_bytes = resp.content_length();

    let mut file = tokio::fs::File::create(&zip_part).await?;
    let mut downloaded: u64 = 0;
    let mut last_pct: u64 = 999;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        if let Some(total) = total_bytes
            && total > 0
        {
            let pct = (downloaded * 100) / total;
            if pct != last_pct && (pct % 5 == 0 || pct == 100) {
                last_pct = pct;
                on_progress(format!("Downloading AI runtime (one-time)... {pct}%"));
            }
        }
    }
    file.flush().await?;
    drop(file);

    on_progress("Extracting AI runtime...".to_string());
    let zip_clone = zip_part.clone();
    let rdir_clone = rdir.clone();
    let extracted_exe = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let f = fs::File::open(&zip_clone)?;
        let mut archive = zip::ZipArchive::new(f)?;
        let target_exe_name = if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        };
        let mut exe_out = None;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            if entry.is_dir() {
                continue;
            }
            let Some(file_name) = Path::new(entry.name()).file_name().and_then(|s| s.to_str())
            else {
                continue;
            };
            let lower = file_name.to_ascii_lowercase();
            if lower == target_exe_name || lower.ends_with(".dll") {
                let dest = rdir_clone.join(file_name);
                let mut out_file = fs::File::create(&dest)?;
                std::io::copy(&mut entry, &mut out_file)?;
                if lower == target_exe_name {
                    exe_out = Some(dest);
                }
            }
        }
        let _ = fs::remove_file(&zip_clone);
        exe_out.ok_or_else(|| anyhow::anyhow!("llama-server.exe was not found inside archive"))
    })
    .await??;

    Ok(extracted_exe)
}

#[derive(Debug)]
struct RunningServer {
    child: Child,
    port: u16,
    model_path: PathBuf,
    last_used: Instant,
}

/// Manages an on-demand local `llama-server` process with automatic idle shutdown.
#[derive(Debug, Clone, Default)]
pub struct ManagedSidecar {
    inner: Arc<Mutex<Option<RunningServer>>>,
}

impl ManagedSidecar {
    /// Returns the port if the sidecar process is alive.
    pub fn running_port(&self) -> Option<u16> {
        let mut guard = self.inner.lock().ok()?;
        let srv = guard.as_mut()?;
        match srv.child.try_wait() {
            Ok(None) => Some(srv.port),
            _ => {
                *guard = None;
                None
            }
        }
    }

    /// Shuts down the running sidecar immediately to release all VRAM/RAM.
    pub fn stop(&self) {
        if let Ok(mut guard) = self.inner.lock()
            && let Some(mut srv) = guard.take()
        {
            let _ = srv.child.kill();
            let _ = srv.child.wait();
        }
    }

    /// Ensures `llama-server` is running with `model_path`, automatically falling back to CPU (`-ngl 0`)
    /// if GPU offload fails to initialize.
    pub async fn ensure_started(
        &self,
        binary: &Path,
        model_path: &Path,
        use_gpu: bool,
        threads: usize,
    ) -> Result<u16> {
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(srv) = guard.as_mut() {
                if srv.child.try_wait()?.is_none() && srv.model_path == model_path {
                    srv.last_used = Instant::now();
                    return Ok(srv.port);
                }
                let _ = srv.child.kill();
                let _ = srv.child.wait();
                *guard = None;
            }
        }

        match self
            .spawn_and_wait(binary, model_path, use_gpu, threads)
            .await
        {
            Ok(port) => Ok(port),
            Err(_) if use_gpu => {
                self.stop();
                self.spawn_and_wait(binary, model_path, false, threads)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn spawn_and_wait(
        &self,
        binary: &Path,
        model_path: &Path,
        use_gpu: bool,
        threads: usize,
    ) -> Result<u16> {
        let port = pick_ephemeral_port().unwrap_or(11439);
        let ngl = if use_gpu { "99" } else { "0" };
        let thread_str = threads.clamp(1, 16).to_string();
        let port_str = port.to_string();
        let hw = crate::hardware::detect_hardware();
        let ctx_size = recommended_context_size(hw.vram_mb, hw.total_ram_mb).to_string();

        let mut cmd = Command::new(binary);
        cmd.args([
            "-m",
            &model_path.to_string_lossy(),
            "--host",
            "127.0.0.1",
            "--port",
            &port_str,
            "-ngl",
            ngl,
            "-t",
            &thread_str,
            "-c",
            &ctx_size,
            "--jinja",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to launch {}", binary.display()))?;

        {
            let mut guard = self.inner.lock().unwrap();
            *guard = Some(RunningServer {
                child,
                port,
                model_path: model_path.to_path_buf(),
                last_used: Instant::now(),
            });
        }

        wait_for_health(port).await?;
        Ok(port)
    }

    /// Touches the idle timer and spawns a background idle-unload watcher (`idle_secs`).
    pub fn schedule_idle_unload(&self, idle_secs: u64) {
        if let Ok(mut guard) = self.inner.lock()
            && let Some(srv) = guard.as_mut()
        {
            srv.last_used = Instant::now();
        }
        let cloned = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(idle_secs.max(5))).await;
            let should_stop = {
                let guard = cloned.inner.lock().ok();
                guard
                    .as_ref()
                    .and_then(|g| g.as_ref())
                    .is_some_and(|srv| srv.last_used.elapsed() >= Duration::from_secs(idle_secs))
            };
            if should_stop {
                cloned.stop();
            }
        });
    }
}

impl Drop for ManagedSidecar {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.stop();
        }
    }
}

async fn wait_for_health(port: u16) -> Result<()> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()?;
    let url = format!("http://127.0.0.1:{port}/health");
    for _ in 0..40 {
        if let Ok(resp) = client.get(&url).send().await
            && resp.status().is_success()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("managed llama-server did not become ready on port {port}");
}

fn pick_ephemeral_port() -> Option<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
    Some(listener.local_addr().ok()?.port())
}

#[derive(Serialize)]
struct OpenAiChatRequest<'a> {
    model: &'a str,
    messages: Vec<OpenAiMsg<'a>>,
    stream: bool,
    temperature: f32,
    max_tokens: u32,
}

#[derive(Serialize)]
struct OpenAiMsg<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct OpenAiStreamChunk {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    #[serde(default)]
    delta: OpenAiDelta,
}

#[derive(Deserialize, Default)]
struct OpenAiDelta {
    #[serde(default)]
    content: Option<String>,
}

/// Streams a commit message from any OpenAI-compatible `/v1/chat/completions` SSE endpoint.
pub async fn stream_openai_compatible_commit<F>(
    base_url: &str,
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    mut on_token: F,
) -> Result<String>
where
    F: FnMut(&str),
{
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(120))
        .build()?;
    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));
    let req = OpenAiChatRequest {
        model,
        messages: vec![
            OpenAiMsg {
                role: "system",
                content: system_prompt,
            },
            OpenAiMsg {
                role: "user",
                content: user_prompt,
            },
        ],
        stream: true,
        temperature: 0.2,
        max_tokens: 256,
    };

    let resp = client.post(&url).json(&req).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("OpenAI-compatible endpoint failed ({status}): {body}");
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut full = String::new();

    while let Some(chunk_res) = stream.next().await {
        let bytes = chunk_res?;
        raw_buf.extend_from_slice(&bytes);
        while let Some(raw_line) = crate::providers::take_next_line(&mut raw_buf) {
            let line = raw_line.trim();
            let Some(payload) = line.strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload == "[DONE]" {
                return Ok(full);
            }
            if let Ok(parsed) = serde_json::from_str::<OpenAiStreamChunk>(payload)
                && let Some(choice) = parsed.choices.first()
                && let Some(tok) = &choice.delta.content
                && !tok.is_empty()
            {
                full.push_str(tok);
                on_token(tok);
            }
        }
    }

    if let Some(raw_line) = crate::providers::drain_remaining_line(&mut raw_buf) {
        let line = raw_line.trim();
        if let Some(payload) = line.strip_prefix("data:") {
            let payload = payload.trim();
            if payload != "[DONE]"
                && let Ok(parsed) = serde_json::from_str::<OpenAiStreamChunk>(payload)
                && let Some(choice) = parsed.choices.first()
                && let Some(tok) = &choice.delta.content
                && !tok.is_empty()
            {
                full.push_str(tok);
                on_token(tok);
            }
        }
    }

    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn computes_and_verifies_sha256_and_dynamic_context_sizing() {
        assert_eq!(recommended_context_size(Some(12288), 32768), 32768);
        assert_eq!(recommended_context_size(Some(8192), 16384), 16384);
        assert_eq!(recommended_context_size(Some(4096), 8192), 8192);
        assert_eq!(recommended_context_size(None, 8192), 4096);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("tylos_sha256_{nanos}.bin"));
        fs::write(&tmp, b"tylos-gguf-payload").unwrap();
        let digest = compute_file_sha256(&tmp).unwrap();
        assert_eq!(digest.len(), 64);
        verify_file_sha256(&tmp, &digest.to_ascii_uppercase()).unwrap();
        assert!(verify_file_sha256(&tmp, "0000").is_err());
        let _ = fs::remove_file(tmp);
    }
}
