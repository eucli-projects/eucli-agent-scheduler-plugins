use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use eucli_plugin_pi::migration::{format_migration_report, run_data_migration};
use eucli_plugin_pi::protocol::PLUGIN_VERSION;
use eucli_plugin_pi::runtime::run_stdio_runtime;

enum CliMode {
    Runtime,
    Version,
    Help,
    DataMigration(PathBuf),
}

fn parse_cli_args(args: impl Iterator<Item = String>) -> Result<CliMode, String> {
    let items: Vec<String> = args.collect();
    match items.as_slice() {
        [] => Ok(CliMode::Runtime),
        [flag] if flag == "--version" || flag == "-V" => Ok(CliMode::Version),
        [flag] if flag == "--help" || flag == "-h" => Ok(CliMode::Help),
        [flag, dir] if flag == "--data-migration" => Ok(CliMode::DataMigration(PathBuf::from(dir))),
        [single] if single.starts_with("--data-migration=") => {
            let dir = single.trim_start_matches("--data-migration=");
            Ok(CliMode::DataMigration(PathBuf::from(dir)))
        }
        other => Err(format!(
            "unsupported CLI arguments: {other:?} (expected no args, --version, --help, or --data-migration <dir>)"
        )),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let mode = match parse_cli_args(env::args().skip(1)) {
        Ok(mode) => mode,
        Err(msg) => {
            eprintln!("[pi] {msg}");
            return ExitCode::from(2);
        }
    };

    match mode {
        CliMode::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), PLUGIN_VERSION);
            ExitCode::SUCCESS
        }
        CliMode::Help => {
            println!(
                "eucli-plugin-pi: Official native Pi RPC JSONL plugin for eucli-agent-scheduler\n\
                 Usage:\n  eucli-plugin-pi\n  eucli-plugin-pi --version\n  eucli-plugin-pi --data-migration <dir>"
            );
            ExitCode::SUCCESS
        }
        CliMode::DataMigration(dir) => match run_data_migration(&dir) {
            Ok(report) => match format_migration_report(&report) {
                Ok(line) => {
                    println!("{line}");
                    if report.is_allowed() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(err) => {
                    eprintln!("[pi] failed to serialize migration report: {err}");
                    ExitCode::from(1)
                }
            },
            Err(err) => {
                eprintln!("[pi] migration failed: {err}");
                ExitCode::from(1)
            }
        },
        CliMode::Runtime => match run_stdio_runtime().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("[pi] runtime exited with error: {err}");
                ExitCode::from(1)
            }
        },
    }
}
