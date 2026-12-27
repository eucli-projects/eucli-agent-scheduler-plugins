use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use eucli_plugin_antigravity::{migration, runtime};

#[derive(Debug, Parser)]
#[command(
    name = "eucli-plugin-antigravity",
    version,
    about = "Official native Antigravity (agy) ACP v1 plugin for eucli-agent-scheduler."
)]
struct Cli {
    /// Run idempotent data migration for the plugin data directory and exit.
    #[arg(long = "data-migration", value_name = "DATA_DIR")]
    data_migration: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Some(data_dir) = cli.data_migration {
        return migration::run_cli_migration(&data_dir);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    match runtime::run_stdio_loop().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("antigravity plugin fatal error: {err}");
            ExitCode::FAILURE
        }
    }
}
