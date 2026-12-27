use std::path::Path;

use crate::protocol::{MigrationReport, MigrationState, MigrationStatus, ProtocolError};

/// Execute `--data-migration <dir>` for the stateless `claude-code` plugin.
///
/// The plugin stores no local persistent state requiring schema transformation,
/// so it verifies the argument is non-empty and reports `data-unchanged`.
pub fn run_data_migration(data_dir: &Path) -> Result<MigrationReport, ProtocolError> {
    if data_dir.as_os_str().is_empty() {
        return Ok(MigrationReport {
            status: MigrationStatus::Error,
            migration_state: None,
            error: Some("data directory argument must not be empty".into()),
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

    #[test]
    fn migration_reports_unchanged_as_exact_single_line_json() {
        let report = run_data_migration(Path::new("/tmp/plugin-data")).unwrap();
        assert!(report.is_allowed());
        let line = format_migration_report(&report).unwrap();
        assert_eq!(
            line,
            r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
        );
    }

    #[test]
    fn empty_data_dir_reports_error() {
        let report = run_data_migration(Path::new("")).unwrap();
        assert!(!report.is_allowed());
        assert_eq!(report.status, MigrationStatus::Error);
        assert!(report.error.is_some());
    }
}
