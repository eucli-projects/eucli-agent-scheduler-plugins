use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use crate::protocol::{MigrationReport, MigrationState, MigrationStatus};

pub fn migrate_data_directory(data_dir: &Path) -> Result<MigrationReport, String> {
    if data_dir.as_os_str().is_empty() {
        return Err("data directory path must not be empty".to_string());
    }
    if data_dir.exists() {
        if !data_dir.is_dir() {
            return Err(format!(
                "data directory path {} exists and is not a directory",
                data_dir.display()
            ));
        }
    } else {
        fs::create_dir_all(data_dir).map_err(|err| {
            format!(
                "failed to create plugin data directory {}: {err}",
                data_dir.display()
            )
        })?;
    }

    Ok(MigrationReport {
        status: MigrationStatus::Success,
        migration_state: Some(MigrationState::DataUnchanged),
        error: None,
    })
}

pub fn run_cli_migration(data_dir: &Path) -> ExitCode {
    let (report, code) = match migrate_data_directory(data_dir) {
        Ok(report) => (report, ExitCode::SUCCESS),
        Err(message) => (
            MigrationReport {
                status: MigrationStatus::Error,
                migration_state: None,
                error: Some(message),
            },
            ExitCode::FAILURE,
        ),
    };

    let Ok(line) = serde_json::to_string(&report) else {
        eprintln!("failed to serialize migration report");
        return ExitCode::FAILURE;
    };
    let mut stdout = std::io::stdout().lock();
    if writeln!(stdout, "{line}").is_err() || stdout.flush().is_err() {
        return ExitCode::FAILURE;
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MigrationState, MigrationStatus};
    use tempfile::tempdir;

    #[test]
    fn migration_creates_missing_dir_and_is_idempotent() {
        let root = tempdir().unwrap();
        let target = root.path().join("nested").join("runtime");
        assert!(!target.exists());

        let first = migrate_data_directory(&target).unwrap();
        assert_eq!(first.status, MigrationStatus::Success);
        assert_eq!(first.migration_state, Some(MigrationState::DataUnchanged));
        assert_eq!(first.error, None);
        assert!(target.is_dir());

        let json = serde_json::to_string(&first).unwrap();
        assert_eq!(
            json,
            r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
        );

        let second = migrate_data_directory(&target).unwrap();
        assert_eq!(second, first);
    }

    #[test]
    fn migration_fails_fast_when_target_is_a_file() {
        let root = tempdir().unwrap();
        let file = root.path().join("not-a-dir");
        std::fs::write(&file, b"occupied").unwrap();

        let err = migrate_data_directory(&file).unwrap_err();
        assert!(err.contains("not a directory") || err.contains("directory"));
    }
}
