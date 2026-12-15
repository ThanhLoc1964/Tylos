//! Local GPU/CPU commit generation, smart diff preprocessing, Ollama client, and GGUF sidecar.

pub mod agent_loop;
pub mod diff_prep;
pub mod engine;
pub mod fim;
pub mod hardware;
pub mod ollama;
pub mod prompt;
pub mod providers;
pub mod sandbox;
pub mod sidecar;

pub use agent_loop::{
    AgentCancellation, AgentLoopConfig, AgentLoopEvent, AgentLoopResult, ApprovalDecision,
    AutoApproveGate, BoxFuture, BuiltinWorkspaceTools, CompositeToolExecutor, DenyAllGate,
    DiagnosticsCache, PermissionGate, ToolExecutor, compact_conversation_history,
    compact_conversation_with_llm, estimate_messages_tokens, fetch_url_readable, run_agent_loop,
    strip_html_to_readable_text,
};
pub use diff_prep::{PreparedDiff, prepare_diff_for_prompt};
pub use engine::{AiCommitRequest, AiStreamEvent, generate_commit_streaming};
pub use fim::{
    FimRequest, clean_fim_output, complete_inline_fim, extract_fim_window, stream_inline_edit,
};
pub use hardware::{AiBackendKind, HardwareProfile, detect_hardware};
pub use ollama::{is_ollama_installed, probe_ollama, stream_ollama_commit, unload_ollama_model};
pub use prompt::{
    CommitLanguage, CommitStyle, build_commit_messages, clean_commit_output,
    derive_concise_task_title, strip_thinking_blocks,
};
pub use providers::{
    ChatMessage, ChatRole, ImageAttachment, LlmCompletion, LlmProviderConfig, LlmProviderKind,
    LlmStreamDelta, ToolCallRequest, ToolDefinition, default_reasoning_effort,
    estimate_cost_micros_usd, sanitize_gemini_schema, set_default_reasoning_effort,
    stream_llm_chat,
};
pub use sandbox::{
    ToolPolicyDecision, evaluate_tool_policy, is_protected_write_path, matches_command_pattern,
    sensitive_env_vars_to_strip,
};
pub use sidecar::{
    CURATED_MODELS, ManagedSidecar, ModelSpec, SidecarStatus, compute_file_sha256,
    download_gguf_model, ensure_sidecar_binary, find_model_spec, find_sidecar_binary,
    inspect_sidecar_status, models_dir, recommended_context_size, runtime_dir,
    tylos_local_data_dir, verify_file_sha256,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ollama::parse_ollama_ndjson_line;

    #[test]
    fn selects_3b_model_for_12gb_gpu() {
        let hw = HardwareProfile {
            cpu_brand: "Intel Core Ultra 9 285K".to_string(),
            cpu_threads: 24,
            total_ram_mb: 32256,
            gpu_name: Some("NVIDIA GeForce RTX 3060".to_string()),
            vram_mb: Some(12288),
            preferred_backend: AiBackendKind::EmbeddedVulkan,
        };
        assert_eq!(hw.recommended_model_tag(), "qwen2.5-coder:3b");
    }

    #[test]
    fn strips_lockfiles_and_truncates_large_diffs() {
        let raw = concat!(
            "diff --git a/package-lock.json b/package-lock.json\n",
            "--- a/package-lock.json\n+++ b/package-lock.json\n+huge lock noise\n",
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n+pub fn hello() {}\n"
        );
        let prepared = prepare_diff_for_prompt(raw, 4000);
        assert_eq!(prepared.skipped_files, vec!["package-lock.json"]);
        assert_eq!(prepared.included_files, vec!["src/lib.rs"]);
        assert!(!prepared.content.contains("huge lock noise"));
        assert!(prepared.content.contains("pub fn hello()"));

        let small = prepare_diff_for_prompt(raw, 90);
        assert!(small.truncated);
    }

    #[test]
    fn cleans_commit_output_and_builds_prompts() {
        let raw = "```text\n\"feat(git): add hunk staging support\"\n```";
        assert_eq!(
            clean_commit_output(raw),
            "feat(git): add hunk staging support"
        );

        let prepared = PreparedDiff {
            content: "+fn run() {}".to_string(),
            included_files: vec!["src/main.rs".to_string()],
            skipped_files: vec![],
            truncated: false,
        };
        let (sys, usr) =
            build_commit_messages(&prepared, CommitStyle::Conventional, CommitLanguage::Vietnamese);
        assert!(sys.contains("Vietnamese"));
        assert!(usr.contains("src/main.rs"));
    }

    #[test]
    fn parses_ollama_ndjson_chunks() {
        let line = r#"{"message":{"role":"assistant","content":"feat: "},"done":false}"#;
        let (tok, done) = parse_ollama_ndjson_line(line).unwrap().unwrap();
        assert_eq!(tok, "feat: ");
        assert!(!done);

        let end_line = r#"{"message":{"role":"assistant","content":""},"done":true}"#;
        let (tok2, done2) = parse_ollama_ndjson_line(end_line).unwrap().unwrap();
        assert_eq!(tok2, "");
        assert!(done2);
    }

    #[test]
    fn smoke_detects_real_hardware_and_streams_ollama_if_running() {
        let hw = detect_hardware();
        assert!(hw.cpu_threads > 0);
        assert!(hw.total_ram_mb > 0);
        println!(
            "Hardware detected: {} | {} | recommended={}",
            hw.cpu_brand,
            hw.compact_badge(),
            hw.recommended_model_tag()
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let Ok(models) = probe_ollama("http://127.0.0.1:11434").await else {
                println!("Ollama offline; skipping live streaming assertion.");
                return;
            };
            let Some(model) = models
                .iter()
                .find(|m| m.contains("qwen2.5-coder"))
                .or_else(|| models.first())
                .cloned()
            else {
                println!("Ollama has no models; skipping live streaming assertion.");
                return;
            };

            let req = AiCommitRequest {
                raw_diff: concat!(
                    "diff --git a/crates/tylos-git/src/lib.rs b/crates/tylos-git/src/lib.rs\n",
                    "--- a/crates/tylos-git/src/lib.rs\n",
                    "+++ b/crates/tylos-git/src/lib.rs\n",
                    "@@ -10,2 +10,5 @@\n",
                    "+pub fn stage_hunk(repo_root: &Path, patch: &str) -> Result<()> {\n",
                    "+    run_git_with_stdin(repo_root, &[\"apply\", \"--cached\"], patch)\n",
                    "+}\n"
                )
                .to_string(),
                untracked_files: Vec::new(),
                backend_mode: tylos_workspace::AiBackendSetting::Ollama,
                ollama_url: "http://127.0.0.1:11434".to_string(),
                model: model.clone(),
                keep_alive_secs: 30,
                style: CommitStyle::Conventional,
                language: CommitLanguage::English,
                hardware: hw,
            };
            let sidecar = ManagedSidecar::default();
            let mut token_count = 0usize;
            let msg = generate_commit_streaming(req, &sidecar, |ev| {
                if matches!(ev, AiStreamEvent::Token(_)) {
                    token_count += 1;
                }
            })
            .await
            .expect("live Ollama commit generation should succeed");
            assert!(!msg.trim().is_empty());
            assert!(token_count > 0);
            println!("Live Ollama ({model}, {token_count} chunks) => {msg}");
        });
    }

    #[tokio::test]
    async fn ollama_and_sidecar_commit_streaming_preserve_split_utf8_vietnamese() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Test Ollama NDJSON with multi-byte UTF-8 ('ệ' = E1 BB 87) split across TCP chunks.
        let ollama_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_port = ollama_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = ollama_listener.accept().await.unwrap();
            let mut tmp = [0u8; 4096];
            let _ = sock.read(&mut tmp).await;
            let body = "{\"message\":{\"content\":\"feat: tối ưu tiếng Việt\"},\"done\":true}\n";
            let raw = body.as_bytes();
            // Split right inside the UTF-8 sequence of 'ệ'
            let split_at = body.find('ệ').unwrap() + 1;
            let part1 = &raw[..split_at];
            let part2 = &raw[split_at..];
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(format!("{:X}\r\n", part1.len()).as_bytes()).await.unwrap();
            sock.write_all(part1).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
            sock.flush().await.unwrap();
            sock.write_all(format!("{:X}\r\n", part2.len()).as_bytes()).await.unwrap();
            sock.write_all(part2).await.unwrap();
            sock.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        });

        let got_ollama = ollama::stream_ollama_commit(
            &format!("http://127.0.0.1:{ollama_port}"),
            "mock",
            "sys",
            "usr",
            10,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(got_ollama, "feat: tối ưu tiếng Việt");

        // Test OpenAI-compatible SSE with split UTF-8 byte boundary.
        let sse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sse_port = sse_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = sse_listener.accept().await.unwrap();
            let mut tmp = [0u8; 4096];
            let _ = sock.read(&mut tmp).await;
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"fix: xử lý lỗi tiếng Việt\"}}]}\n\ndata: [DONE]\n\n";
            let raw = body.as_bytes();
            let split_at = body.find('ệ').unwrap() + 1;
            let part1 = &raw[..split_at];
            let part2 = &raw[split_at..];
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(format!("{:X}\r\n", part1.len()).as_bytes()).await.unwrap();
            sock.write_all(part1).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
            sock.flush().await.unwrap();
            sock.write_all(format!("{:X}\r\n", part2.len()).as_bytes()).await.unwrap();
            sock.write_all(part2).await.unwrap();
            sock.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        });

        let got_sse = sidecar::stream_openai_compatible_commit(
            &format!("http://127.0.0.1:{sse_port}"),
            "mock",
            "sys",
            "usr",
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(got_sse, "fix: xử lý lỗi tiếng Việt");
    }
}
