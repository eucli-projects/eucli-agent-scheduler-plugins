use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use eucli_plugin_generic_acp::packaging;

#[derive(Debug, Parser)]
#[command(
    name = "package-plugin",
    about = "Package generic-acp into a verified release ZIP archive."
)]
struct Args {
    /// Path to the plugin crate directory containing manifest.json and config.json.
    #[arg(long, default_value = ".")]
    plugin_dir: PathBuf,
    /// Path to the compiled eucli-plugin-generic-acp binary.
    #[arg(long)]
    binary: PathBuf,
    /// Output ZIP path.
    #[arg(long)]
    output: PathBuf,
    /// Target OS (defaults to current OS).
    #[arg(long, default_value = std::env::consts::OS)]
    os: String,
    /// Target architecture (defaults to current ARCH).
    #[arg(long, default_value = std::env::consts::ARCH)]
    arch: String,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match packaging::package_release_zip(
        &args.plugin_dir,
        &args.binary,
        &args.output,
        &args.os,
        &args.arch,
    ) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("package-plugin failed: {err}");
            ExitCode::FAILURE
        }
    }
}
