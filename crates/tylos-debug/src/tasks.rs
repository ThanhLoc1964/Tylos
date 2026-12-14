//! Workspace Task & Test discovery across Cargo, npm, .NET, Go, Python, and `.tylos/tasks.json`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use tylos_workspace::WorkspaceRoot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskGroup {
    Build,
    Test,
    Run,
    Custom,
}

impl TaskGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Build => "Build",
            Self::Test => "Test",
            Self::Run => "Run",
            Self::Custom => "Task",
        }
    }
}

/// An executable build, test, or script task discovered in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub group: TaskGroup,
    pub source: String,
}

impl TaskSpec {
    pub fn display_command(&self) -> String {
        if self.args.is_empty() {
            self.command.clone()
        } else {
            format!("{} {}", self.command, self.args.join(" "))
        }
    }
}

#[derive(Debug, Deserialize)]
struct CustomTasksFile {
    #[serde(default)]
    tasks: Vec<CustomTaskDef>,
}

#[derive(Debug, Deserialize)]
struct CustomTaskDef {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    group: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PackageJson {
    #[serde(default)]
    scripts: BTreeMap<String, String>,
}

/// Discovers runnable build, test, and custom tasks across all workspace roots.
pub fn discover_workspace_tasks(roots: &[WorkspaceRoot], ext_tasks: &[TaskSpec]) -> Vec<TaskSpec> {
    let mut tasks = Vec::new();

    for root in roots {
        if !root.path.is_dir() {
            continue;
        }
        discover_root_tasks(&root.name, &root.path, &mut tasks);
        // Also scan 1-level child directories (common when an umbrella folder is opened).
        if let Ok(entries) = fs::read_dir(&root.path) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p.join(".git").exists() {
                    let sub_name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&root.name)
                        .to_string();
                    discover_root_tasks(&sub_name, &p, &mut tasks);
                }
            }
        }
    }

    for ext in ext_tasks {
        let mut t = ext.clone();
        if !t.cwd.is_dir()
            && let Some(first) = roots.first()
        {
            t.cwd = first.path.clone();
        }
        tasks.push(t);
    }

    tasks
}

fn discover_root_tasks(root_name: &str, dir: &Path, out: &mut Vec<TaskSpec>) {
    // 1. Rust (Cargo.toml)
    if dir.join("Cargo.toml").is_file() {
        let presets = [
            ("cargo check", vec!["check"], TaskGroup::Build),
            ("cargo build", vec!["build"], TaskGroup::Build),
            ("cargo test", vec!["test"], TaskGroup::Test),
            ("cargo clippy", vec!["clippy"], TaskGroup::Build),
        ];
        for (label, args, group) in presets {
            out.push(TaskSpec {
                id: format!("cargo:{root_name}:{label}"),
                name: format!("{root_name}: {label}"),
                command: "cargo".to_string(),
                args: args.into_iter().map(ToString::to_string).collect(),
                cwd: dir.to_path_buf(),
                group,
                source: "Cargo.toml".to_string(),
            });
        }
    }

    // 2. Node / JS / TS (package.json)
    let pkg_path = dir.join("package.json");
    if pkg_path.is_file()
        && let Ok(raw) = fs::read_to_string(&pkg_path)
        && let Ok(pkg) = serde_json::from_str::<PackageJson>(&raw)
    {
        for script_name in pkg.scripts.keys() {
            let group = if script_name.contains("test") {
                TaskGroup::Test
            } else if script_name.contains("build") {
                TaskGroup::Build
            } else {
                TaskGroup::Run
            };
            out.push(TaskSpec {
                id: format!("npm:{root_name}:{script_name}"),
                name: format!("{root_name}: npm run {script_name}"),
                command: "npm".to_string(),
                args: vec!["run".to_string(), script_name.clone()],
                cwd: dir.to_path_buf(),
                group,
                source: "package.json".to_string(),
            });
        }
    }

    // 3. .NET (*.sln / *.csproj)
    if has_file_with_ext(dir, &["sln", "csproj"]) {
        for (label, args, group) in [
            ("dotnet build", vec!["build"], TaskGroup::Build),
            ("dotnet test", vec!["test"], TaskGroup::Test),
        ] {
            out.push(TaskSpec {
                id: format!("dotnet:{root_name}:{label}"),
                name: format!("{root_name}: {label}"),
                command: "dotnet".to_string(),
                args: args.into_iter().map(ToString::to_string).collect(),
                cwd: dir.to_path_buf(),
                group,
                source: ".NET".to_string(),
            });
        }
    }

    // 4. Go (go.mod)
    if dir.join("go.mod").is_file() {
        for (label, args, group) in [
            ("go build ./...", vec!["build", "./..."], TaskGroup::Build),
            ("go test ./...", vec!["test", "./..."], TaskGroup::Test),
        ] {
            out.push(TaskSpec {
                id: format!("go:{root_name}:{label}"),
                name: format!("{root_name}: {label}"),
                command: "go".to_string(),
                args: args.into_iter().map(ToString::to_string).collect(),
                cwd: dir.to_path_buf(),
                group,
                source: "go.mod".to_string(),
            });
        }
    }

    // 5. Python (pyproject.toml / pytest.ini)
    if dir.join("pyproject.toml").is_file() || dir.join("pytest.ini").is_file() {
        out.push(TaskSpec {
            id: format!("py:{root_name}:pytest"),
            name: format!("{root_name}: pytest"),
            command: "pytest".to_string(),
            args: vec![],
            cwd: dir.to_path_buf(),
            group: TaskGroup::Test,
            source: "Python".to_string(),
        });
    }

    // 6. Custom .tylos/tasks.json
    let custom_path = dir.join(".tylos").join("tasks.json");
    if custom_path.is_file()
        && let Ok(raw) = fs::read_to_string(&custom_path)
        && let Ok(parsed) = serde_json::from_str::<CustomTasksFile>(&raw)
    {
        for (idx, t) in parsed.tasks.into_iter().enumerate() {
            let group = match t.group.as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("build") => TaskGroup::Build,
                Some("test") => TaskGroup::Test,
                Some("run") => TaskGroup::Run,
                _ => TaskGroup::Custom,
            };
            out.push(TaskSpec {
                id: format!("custom:{root_name}:{idx}:{}", t.name),
                name: format!("{root_name}: {}", t.name),
                command: t.command,
                args: t.args,
                cwd: dir.to_path_buf(),
                group,
                source: ".tylos/tasks.json".to_string(),
            });
        }
    }
}

fn has_file_with_ext(dir: &Path, exts: &[&str]) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file()
            && let Some(ext) = p.extension().and_then(|e| e.to_str())
            && exts.iter().any(|wanted| ext.eq_ignore_ascii_case(wanted))
        {
            return true;
        }
    }
    false
}
