//! `tylosd` daemon executable entrypoint.

use anyhow::Result;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;
use tylos_daemon::{DaemonConfig, start_daemon_server};
use tylos_ipc::IpcEndpoint;

fn parse_args(args: &[String]) -> Result<(DaemonConfig, bool)> {
    let mut cfg = DaemonConfig::default();
    let mut show_help = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                show_help = true;
                i += 1;
            }
            "--endpoint" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--endpoint requires a value"))?;
                cfg.endpoint = IpcEndpoint::from_override(val);
                i += 1;
            }
            "--config-dir" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--config-dir requires a path"))?;
                cfg.config_dir_override = Some(PathBuf::from(val));
                i += 1;
            }
            "--log-dir" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--log-dir requires a path"))?;
                cfg.log_dir_override = Some(PathBuf::from(val));
                i += 1;
            }
            other => {
                anyhow::bail!("unknown tylosd option: {other}");
            }
        }
    }
    Ok((cfg, show_help))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_env("TYLOS_LOG")
                .or_else(|_| EnvFilter::try_from_default_env())
                .unwrap_or_else(|_| EnvFilter::new("tylos_daemon=info,warn")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let (cfg, show_help) = parse_args(&args)?;
    if show_help {
        println!(
            "tylosd - Tylos headless multi-agent daemon\n\n\
             USAGE:\n  tylosd [--endpoint <pipe_or_socket>] [--config-dir <dir>] [--log-dir <dir>]\n"
        );
        return Ok(());
    }

    tracing::info!("starting tylosd on {}", cfg.endpoint.as_str());
    let daemon = start_daemon_server(cfg).await?;
    let mgr = daemon.manager().clone();

    let ctrl_c_mgr = mgr.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::info!("tylosd received Ctrl+C, shutting down");
            ctrl_c_mgr.shutdown_all().await;
        }
    });

    daemon.wait().await;
    Ok(())
}
