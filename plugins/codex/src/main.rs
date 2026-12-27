use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use eucli_plugin_codex::migration::{format_migration_json, run_migration};
use eucli_plugin_codex::protocol::{MigrationReport, MigrationStatus};
use eucli_plugin_codex::runtime::run_host_loop;
use tokio::io::BufReader;

enum CliAction {
    RunStdio,
    DataMigration(PathBuf),
}

fn parse_args() -> Result<CliAction, String> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        return Ok(CliAction::RunStdio);
    }
    if args.len() == 2 && args[0] == "--data-migration" {
        return Ok(CliAction::DataMigration(PathBuf::from(&args[1])));
    }
    Err(format!(
        "unsupported arguments (expected no args or `--data-migration <dir>`): {:?}",
        args
    ))
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .try_init();
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();

    let action = match parse_args() {
        Ok(action) => action,
        Err(err) => {
            let _ = writeln!(io::stderr(), "{err}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::DataMigration(dir) => match run_migration(&dir) {
            Ok(report) => match format_migration_json(&report) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    let _ = writeln!(io::stderr(), "{err}");
                    ExitCode::FAILURE
                }
            },
            Err(err) => {
                let fail = MigrationReport {
                    status: MigrationStatus::Error,
                    migration_state: None,
                    error: Some(err.to_string()),
                };
                if let Ok(json) = format_migration_json(&fail) {
                    println!("{json}");
                }
                let _ = writeln!(io::stderr(), "{err}");
                ExitCode::FAILURE
            }
        },
        CliAction::RunStdio => {
            let reader = BufReader::new(tokio::io::stdin());
            let writer = tokio::io::stdout();
            if let Err(err) = run_host_loop(reader, writer).await {
                let _ = writeln!(io::stderr(), "eucli-plugin-codex runtime error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
    }
}
