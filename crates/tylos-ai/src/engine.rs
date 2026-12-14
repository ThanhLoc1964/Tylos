//! Unified AI commit generation pipeline routing between Ollama and Managed Local Sidecar.

use crate::diff_prep::prepare_diff_for_prompt;
use crate::hardware::HardwareProfile;
use crate::ollama::{
    is_ollama_installed, probe_ollama, stream_ollama_commit, try_start_local_ollama,
};
use crate::prompt::{CommitLanguage, CommitStyle, build_commit_messages, clean_commit_output};
use crate::sidecar::{
    ManagedSidecar, download_gguf_model, ensure_sidecar_binary, find_model_spec, models_dir,
    stream_openai_compatible_commit,
};
use anyhow::{Result, bail};
use tylos_workspace::AiBackendSetting;

/// Input request for generating a Git commit message locally.
#[derive(Debug, Clone)]
pub struct AiCommitRequest {
    pub raw_diff: String,
    pub untracked_files: Vec<String>,
    pub backend_mode: AiBackendSetting,
    pub ollama_url: String,
    pub model: String,
    pub keep_alive_secs: u64,
    pub style: CommitStyle,
    pub language: CommitLanguage,
    pub hardware: HardwareProfile,
}

/// Incremental streaming event emitted during local AI commit generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiStreamEvent {
    Status(String),
    Token(String),
    Done(String),
    Error(String),
}

/// Generates a commit message using the best available local GPU/CPU backend and streams tokens.
pub async fn generate_commit_streaming<F>(
    req: AiCommitRequest,
    sidecar: &ManagedSidecar,
    mut on_event: F,
) -> Result<String>
where
    F: FnMut(AiStreamEvent),
{
    let mut combined_diff = req.raw_diff.clone();
    if combined_diff.trim().is_empty() && !req.untracked_files.is_empty() {
        combined_diff = format!("New untracked files:\n{}", req.untracked_files.join("\n"));
    }
    if combined_diff.trim().is_empty() {
        bail!("No staged or working-tree changes found to summarize.");
    }

    let prepared = prepare_diff_for_prompt(&combined_diff, 10_000);
    let (system_prompt, user_prompt) =
        build_commit_messages(&prepared, req.style, req.language);

    let raw_result = match req.backend_mode {
        AiBackendSetting::Ollama => {
            if probe_ollama(&req.ollama_url).await.is_err() {
                on_event(AiStreamEvent::Status("Starting local Ollama...".to_string()));
                try_start_local_ollama(&req.ollama_url).await?;
            }
            on_event(AiStreamEvent::Status(format!(
                "Streaming via Ollama ({}) · {}",
                req.model,
                req.hardware.compact_badge()
            )));
            stream_ollama_commit(
                &req.ollama_url,
                &req.model,
                &system_prompt,
                &user_prompt,
                req.keep_alive_secs,
                |tok| on_event(AiStreamEvent::Token(tok.to_string())),
            )
            .await?
        }
        AiBackendSetting::OpenAiCompatible => {
            on_event(AiStreamEvent::Status(format!(
                "Streaming via Local API ({})",
                req.model
            )));
            stream_openai_compatible_commit(
                &req.ollama_url,
                &req.model,
                &system_prompt,
                &user_prompt,
                |tok| on_event(AiStreamEvent::Token(tok.to_string())),
            )
            .await?
        }
        AiBackendSetting::ManagedSidecar => {
            run_managed_sidecar(
                &req,
                sidecar,
                &system_prompt,
                &user_prompt,
                &mut on_event,
            )
            .await?
        }
        AiBackendSetting::Auto => {
            let tags_res = match probe_ollama(&req.ollama_url).await {
                Ok(tags) => Ok(tags),
                Err(_) if is_ollama_installed() => {
                    on_event(AiStreamEvent::Status("Starting local Ollama...".to_string()));
                    try_start_local_ollama(&req.ollama_url).await
                }
                Err(err) => Err(err),
            };

            // Prefer local Ollama when installed, otherwise auto-bootstrap standalone Vulkan/CPU GGUF sidecar.
            if let Ok(tags) = tags_res {
                let chosen_model = if tags.iter().any(|t| t == &req.model) {
                    req.model.clone()
                } else if let Some(first) = tags.first() {
                    first.clone()
                } else {
                    req.model.clone()
                };
                on_event(AiStreamEvent::Status(format!(
                    "Ollama · {} · {}",
                    req.hardware.compact_badge(),
                    chosen_model
                )));
                stream_ollama_commit(
                    &req.ollama_url,
                    &chosen_model,
                    &system_prompt,
                    &user_prompt,
                    req.keep_alive_secs,
                    |tok| on_event(AiStreamEvent::Token(tok.to_string())),
                )
                .await?
            } else {
                run_managed_sidecar(
                    &req,
                    sidecar,
                    &system_prompt,
                    &user_prompt,
                    &mut on_event,
                )
                .await?
            }
        }
    };

    let cleaned = clean_commit_output(&raw_result);
    on_event(AiStreamEvent::Done(cleaned.clone()));
    Ok(cleaned)
}

async fn run_managed_sidecar<F>(
    req: &AiCommitRequest,
    sidecar: &ManagedSidecar,
    system_prompt: &str,
    user_prompt: &str,
    on_event: &mut F,
) -> Result<String>
where
    F: FnMut(AiStreamEvent),
{
    let binary = ensure_sidecar_binary(|msg| on_event(AiStreamEvent::Status(msg))).await?;

    let spec = find_model_spec(&req.model);
    let model_path = models_dir().join(spec.filename);
    if !model_path.is_file() {
        on_event(AiStreamEvent::Status(format!(
            "Downloading AI model (one-time, {} MB)...",
            spec.size_mb
        )));
        let mut last_pct: u64 = 999;
        download_gguf_model(spec, |dl, total| {
            if let Some(t) = total
                && t > 0
            {
                let pct = (dl * 100) / t;
                if pct != last_pct && (pct % 5 == 0 || pct == 100) {
                    last_pct = pct;
                    on_event(AiStreamEvent::Status(format!(
                        "Downloading {} (one-time)... {pct}%",
                        spec.id
                    )));
                }
            }
        })
        .await?;
    }

    let use_gpu = req.hardware.gpu_name.is_some();
    on_event(AiStreamEvent::Status(format!(
        "Starting {} runtime ({})...",
        if use_gpu { "Vulkan GPU" } else { "CPU" },
        spec.id
    )));
    let port = sidecar
        .ensure_started(&binary, &model_path, use_gpu, req.hardware.cpu_threads)
        .await?;
    let base_url = format!("http://127.0.0.1:{port}");
    on_event(AiStreamEvent::Status(format!(
        "Generating via {} ({})...",
        if use_gpu { "GPU" } else { "CPU" },
        spec.id
    )));
    let full = stream_openai_compatible_commit(
        &base_url,
        spec.id,
        system_prompt,
        user_prompt,
        |tok| on_event(AiStreamEvent::Token(tok.to_string())),
    )
    .await?;
    sidecar.schedule_idle_unload(req.keep_alive_secs);
    Ok(full)
}
