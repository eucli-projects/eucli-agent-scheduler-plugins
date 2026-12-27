use std::path::PathBuf;
use std::process::ExitCode;

use eucli_box_plugin::protocol::MigrationStatus;
use eucli_box_plugin::run_io_loop;
use eucli_box_plugin::runtime::run_data_migration;
use tokio::io::BufReader;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(exit) = handle_cli_args(&args) {
        return exit;
    }

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    match run_io_loop(stdin, stdout).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("eucli-box-plugin I/O error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn handle_cli_args(args: &[String]) -> Option<ExitCode> {
    if args.is_empty() {
        return None;
    }
    match args[0].as_str() {
        "--data-migration" => {
            let Some(dir) = args.get(1).filter(|s| !s.trim().is_empty()) else {
                eprintln!("--data-migration requires a target data directory path");
                return Some(ExitCode::from(2));
            };
            Some(exec_migration(PathBuf::from(dir)))
        }
        arg if arg.starts_with("--data-migration=") => {
            let dir = arg.trim_start_matches("--data-migration=");
            if dir.trim().is_empty() {
                eprintln!("--data-migration requires a non-empty target data directory path");
                return Some(ExitCode::from(2));
            }
            Some(exec_migration(PathBuf::from(dir)))
        }
        "--version" | "-V" => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Some(ExitCode::SUCCESS)
        }
        "--help" | "-h" => {
            println!(
                "eucli-box-plugin: Central Plugin Protocol v1 native bridge for eucli-box\n\
                 Usage:\n  eucli-box-plugin\n  eucli-box-plugin --data-migration <data_dir>"
            );
            Some(ExitCode::SUCCESS)
        }
        other => {
            eprintln!("unknown argument '{other}'");
            Some(ExitCode::from(2))
        }
    }
}

fn exec_migration(dir: PathBuf) -> ExitCode {
    let report = run_data_migration(&dir);
    match serde_json::to_string(&report) {
        Ok(line) => println!("{line}"),
        Err(err) => {
            eprintln!("failed to serialize migration report: {err}");
            return ExitCode::FAILURE;
        }
    }
    if report.status == MigrationStatus::Success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
