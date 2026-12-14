//! Standalone pure-console binary `tylos-cli` for Tylos daemon & task orchestration.

use tracing_subscriber::EnvFilter;

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_env("TYLOS_LOG")
                .or_else(|_| EnvFilter::try_from_default_env())
                .unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    match tylos_cli::run_cli(&args) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("tylos-cli error: {err:#}");
            std::process::exit(1);
        }
    }
}
