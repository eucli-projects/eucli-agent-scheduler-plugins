use std::fs;
use std::path::Path;

use thiserror::Error;

use crate::protocol::{MigrationReport, MigrationState, MigrationStatus};

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("data directory path must not be empty")]
    EmptyDataDir,
    #[error("failed to prepare plugin data directory {}: {source}", path.display())]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to serialize migration report: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
}

pub fn run_migration(data_dir: &Path) -> Result<MigrationReport, MigrationError> {
    if data_dir.as_os_str().is_empty() || data_dir.to_str().is_some_and(|raw| raw.trim().is_empty())
    {
        return Err(MigrationError::EmptyDataDir);
    }
    fs::create_dir_all(data_dir).map_err(|source| MigrationError::Io {
        path: data_dir.to_path_buf(),
        source,
    })?;
    Ok(MigrationReport {
        status: MigrationStatus::Success,
        migration_state: Some(MigrationState::DataUnchanged),
        error: None,
    })
}

pub fn format_migration_json(report: &MigrationReport) -> Result<String, MigrationError> {
    serde_json::to_string(report).map_err(|source| MigrationError::Serialize { source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MigrationState, MigrationStatus};
    use tempfile::tempdir;

    #[test]
    fn migration_returns_exact_unchanged_report_and_creates_dir() {
        let root = tempdir().expect("tempdir");
        let target = root.path().join("plugin-data");
        let report = run_migration(&target).expect("migration succeeds");
        assert_eq!(report.status, MigrationStatus::Success);
        assert_eq!(report.migration_state, Some(MigrationState::DataUnchanged));
        assert_eq!(report.error, None);
        assert!(target.is_dir());

        let json = format_migration_json(&report).expect("serialize");
        assert_eq!(
            json,
            r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
        );
    }

    #[test]
    fn migration_rejects_empty_path() {
        assert!(matches!(
            run_migration(Path::new("")),
            Err(MigrationError::EmptyDataDir)
        ));
    }
}
