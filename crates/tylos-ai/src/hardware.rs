//! Host CPU, RAM, and discrete GPU detection for local inference scheduling.

use serde::{Deserialize, Serialize};
use std::process::Command;
use sysinfo::System;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Supported local and custom inference backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiBackendKind {
    Ollama,
    EmbeddedVulkan,
    EmbeddedCuda,
    EmbeddedMetal,
    EmbeddedRocm,
    EmbeddedCpu,
    OpenAiCompatible,
}

impl AiBackendKind {
    /// Short display label for status badges.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::EmbeddedVulkan => "Vulkan GPU",
            Self::EmbeddedCuda => "CUDA GPU",
            Self::EmbeddedMetal => "Metal GPU",
            Self::EmbeddedRocm => "ROCm GPU",
            Self::EmbeddedCpu => "CPU",
            Self::OpenAiCompatible => "Local API",
        }
    }
}

/// Detected host hardware capabilities used to select GPU/CPU runtime defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub cpu_brand: String,
    pub cpu_threads: usize,
    pub total_ram_mb: u64,
    pub gpu_name: Option<String>,
    pub vram_mb: Option<u64>,
    pub preferred_backend: AiBackendKind,
}

impl HardwareProfile {
    /// Recommends a default GGUF/Ollama model tag based on detected VRAM/RAM.
    pub fn recommended_model_tag(&self) -> &'static str {
        match self.vram_mb {
            Some(vram) if vram >= 6144 => "qwen2.5-coder:3b",
            _ => "qwen2.5-coder:1.5b",
        }
    }

    /// Compact hardware badge summary shown in the IDE status bar and AI panel.
    pub fn compact_badge(&self) -> String {
        if let (Some(gpu), Some(vram)) = (&self.gpu_name, self.vram_mb) {
            let short_gpu = gpu
                .replace("NVIDIA GeForce ", "")
                .replace("AMD Radeon ", "");
            format!("{short_gpu} ({:.1} GB)", vram as f64 / 1024.0)
        } else {
            format!("CPU ({} threads)", self.cpu_threads)
        }
    }
}

/// Probes CPU threads, system memory, and NVIDIA discrete GPU via `nvidia-smi`.
pub fn detect_hardware() -> HardwareProfile {
    let mut sys = System::new_all();
    sys.refresh_cpu_all();
    sys.refresh_memory();

    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let cpu_brand = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "x86_64 CPU".to_string());
    let total_ram_mb = sys.total_memory() / (1024 * 1024);

    let (gpu_name, vram_mb, preferred_backend) = detect_gpu_and_backend(total_ram_mb);

    HardwareProfile {
        cpu_brand,
        cpu_threads,
        total_ram_mb,
        gpu_name,
        vram_mb,
        preferred_backend,
    }
}

fn detect_gpu_and_backend(total_ram_mb: u64) -> (Option<String>, Option<u64>, AiBackendKind) {
    if let Some((name, vram)) = query_nvidia_gpu() {
        return (name, vram, AiBackendKind::EmbeddedVulkan);
    }
    if let Some((name, vram)) = query_rocm_gpu() {
        return (name, vram, AiBackendKind::EmbeddedRocm);
    }
    #[cfg(target_os = "macos")]
    {
        if cfg!(target_arch = "aarch64") {
            let unified_vram = (total_ram_mb * 3) / 4;
            return (
                Some("Apple Silicon GPU".to_string()),
                Some(unified_vram),
                AiBackendKind::EmbeddedMetal,
            );
        }
    }
    #[cfg(windows)]
    {
        if let Some((name, vram)) = query_windows_wmi_gpu() {
            return (name, vram, AiBackendKind::EmbeddedVulkan);
        }
    }
    let _ = total_ram_mb;
    (None, None, AiBackendKind::EmbeddedCpu)
}

fn query_rocm_gpu() -> Option<(Option<String>, Option<u64>)> {
    let mut cmd = Command::new("rocm-smi");
    cmd.args(["--showproductname", "--showmeminfo", "vram"]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut gpu_name: Option<String> = None;
    let mut vram_mb: Option<u64> = None;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if gpu_name.is_none() && lower.contains("card series")
            && let Some((_, val)) = line.split_once(':')
        {
            let v = val.trim();
            if !v.is_empty() {
                gpu_name = Some(v.to_string());
            }
        }
        if vram_mb.is_none() && lower.contains("vram total memory")
            && let Some((_, val)) = line.split_once(':')
            && let Ok(bytes) = val.trim().parse::<u64>()
        {
            vram_mb = Some(bytes / (1024 * 1024));
        }
    }
    if gpu_name.is_some() || vram_mb.is_some() {
        Some((gpu_name.or_else(|| Some("AMD Radeon GPU".to_string())), vram_mb))
    } else {
        None
    }
}

#[cfg(windows)]
fn query_windows_wmi_gpu() -> Option<(Option<String>, Option<u64>)> {
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Get-CimInstance Win32_VideoController | Where-Object { $_.Name -match 'AMD|Radeon|Intel.*Arc|NVIDIA' } | Select-Object -First 1 Name,AdapterRAM | ForEach-Object { \"$($_.Name)|$($_.AdapterRAM)\" }",
    ]);
    cmd.creation_flags(CREATE_NO_WINDOW);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find(|l| l.contains('|'))?
        .trim()
        .to_string();
    let (name, ram_str) = line.split_once('|')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let vram_mb = ram_str.trim().parse::<u64>().ok().map(|b| b / (1024 * 1024));
    Some((Some(name.to_string()), vram_mb))
}

fn query_nvidia_gpu() -> Option<(Option<String>, Option<u64>)> {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=name,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .trim()
        .to_string();
    let (name, mem) = line.split_once(',')?;
    let vram = mem.trim().parse::<u64>().ok();
    Some((Some(name.trim().to_string()), vram))
}
