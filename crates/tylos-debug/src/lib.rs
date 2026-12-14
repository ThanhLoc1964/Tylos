//! Debug Adapter Protocol (DAP), workspace Task/Test discovery, and Extensions for Tylos.

pub mod dap;
pub mod extensions;
pub mod tasks;

pub use dap::{
    DapAdapterSpec, DapClient, DapEvent, DapScope, DapStackFrame, DapVariable,
    builtin_dap_adapters, detect_installed_adapters,
};
pub use extensions::{
    CustomThemeDef, ExtensionLspServer, ExtensionManifest, ExtensionTaskDef, LoadedExtension,
    create_sample_extension, global_extensions_dir, load_all_extensions,
};
pub use tasks::{TaskGroup, TaskSpec, discover_workspace_tasks};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tylos_workspace::WorkspaceRoot;

    #[test]
    fn discovers_cargo_npm_and_custom_tasks() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_tasks_{nanos}"));
        fs::create_dir_all(dir.join(".tylos")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"dev":"vite","build":"vite build","test":"vitest"}}"#,
        )
        .unwrap();
        fs::write(
            dir.join(".tylos/tasks.json"),
            r#"{"tasks":[{"name":"Deploy","command":"echo","args":["ok"],"group":"run"}]}"#,
        )
        .unwrap();

        let roots = vec![WorkspaceRoot {
            name: "demo".to_string(),
            path: dir.clone(),
            is_git_repo: false,
        }];
        let tasks = discover_workspace_tasks(&roots, &[]);
        assert!(tasks.iter().any(|t| t.command == "cargo" && t.group == TaskGroup::Test));
        assert!(tasks.iter().any(|t| t.name.contains("npm run dev")));
        assert!(tasks.iter().any(|t| t.name.contains("Deploy")));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_extension_manifest_toml() {
        let raw = r##"
id = "rust-extra"
name = "Rust Extra"
version = "1.0.0"
description = "Extra theme and task"
author = "Tester"

[[themes]]
name = "Dracula"
bg_canvas = "#282A36"
accent = "#BD93F9"

[[lsp_servers]]
id = "taplo"
languages = ["toml"]
command = "taplo"
args = ["lsp", "stdio"]

[[tasks]]
name = "Format Check"
command = "cargo"
args = ["fmt", "--check"]
group = "test"
"##;
        let parsed: ExtensionManifest = toml::from_str(raw).unwrap();
        assert_eq!(parsed.id, "rust-extra");
        assert_eq!(parsed.themes.len(), 1);
        assert_eq!(parsed.lsp_servers.len(), 1);
        assert_eq!(parsed.tasks.len(), 1);
    }

    #[test]
    fn frames_dap_json_message() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut buf = Vec::new();
            dap::write_dap_frame(&mut buf, &serde_json::json!({"seq": 1, "type": "request"}))
                .await
                .unwrap();
            let text = String::from_utf8(buf).unwrap();
            assert!(text.starts_with("Content-Length: "));
            assert!(text.contains("\"type\":\"request\""));
        });
    }
}
