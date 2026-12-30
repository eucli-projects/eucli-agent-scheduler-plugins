use std::fs;
use std::path::{Path, PathBuf};

use crate::protocol::{MigrationReport, MigrationState, MigrationStatus, ProtocolError};

pub const MANAGED_SESSIONS_SUBDIR: &str = "sessions";

/// Return the default directory where managed Pi JSONL session files live under a plugin data dir.
pub fn managed_sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(MANAGED_SESSIONS_SUBDIR)
}

/// Execute idempotent `--data-migration <dir>` for the `pi` plugin.
///
/// Managed Pi sessions are stored as self-contained native Pi JSONL files under
/// `<data_dir>/sessions/` which Pi itself migrates on load (v1 -> v2 -> v3).
/// This routine validates the data directory, ensures it is not a regular file,
/// and reports `data-unchanged`.
pub fn run_data_migration(data_dir: &Path) -> Result<MigrationReport, ProtocolError> {
    if data_dir.as_os_str().is_empty() {
        return Ok(MigrationReport {
            status: MigrationStatus::Error,
            migration_state: None,
            error: Some("data directory argument must not be empty".into()),
        });
    }
    if data_dir.exists() && !data_dir.is_dir() {
        return Ok(MigrationReport {
            status: MigrationStatus::Error,
            migration_state: None,
            error: Some(format!(
                "data directory path exists and is not a directory: {}",
                data_dir.display()
            )),
        });
    }
    if let Err(err) = fs::create_dir_all(data_dir) {
        return Ok(MigrationReport {
            status: MigrationStatus::Error,
            migration_state: None,
            error: Some(format!("failed to prepare data directory: {err}")),
        });
    }
    Ok(MigrationReport {
        status: MigrationStatus::Success,
        migration_state: Some(MigrationState::DataUnchanged),
        error: None,
    })
}

pub fn format_migration_report(report: &MigrationReport) -> Result<String, ProtocolError> {
    let encoded =
        serde_json::to_string(report).map_err(|source| ProtocolError::Serialize { source })?;
    if encoded.contains('\n') || encoded.contains('\r') {
        return Err(ProtocolError::EmbeddedNewline);
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn migration_reports_unchanged_as_exact_single_line_json() {
        let dir = TempDir::new().expect("tempdir");
        let report = run_data_migration(dir.path()).expect("run migration");
        assert!(report.is_allowed());
        let line = format_migration_report(&report).expect("format migration");
        assert_eq!(
            line,
            r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
        );
    }

    #[test]
    fn empty_or_file_data_dir_reports_error() {
        let empty = run_data_migration(Path::new("")).expect("empty report");
        assert!(!empty.is_allowed());
        assert_eq!(empty.status, MigrationStatus::Error);

        let dir = TempDir::new().expect("tempdir");
        let file_path = dir.path().join("not-a-dir");
        fs::write(&file_path, "x").expect("write file");
        let file_report = run_data_migration(&file_path).expect("file report");
        assert!(!file_report.is_allowed());
        assert_eq!(file_report.status, MigrationStatus::Error);
    }
}
