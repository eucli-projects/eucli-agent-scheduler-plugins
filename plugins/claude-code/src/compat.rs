pub const UPSTREAM_TARGET: &str = "claude-code-cli";
pub const UPSTREAM_PROTOCOL: &str = "claude-stream-json-control-v1";
pub const VERIFIED_UPSTREAM_VERSION: &str = "2.1.332";
pub const TESTED_UPSTREAM_RANGE: &str = ">=2.1.0, <2.2.0";
pub const UPSTREAM_COMPAT_POLICY: &str = "warn-on-untested";

const MIN_TESTED_MAJOR: u64 = 2;
const MIN_TESTED_MINOR: u64 = 1;
const MAX_EXCLUDED_MINOR: u64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamVersionStatus {
    InRange { detected: String },
    Untested { detected: String, warning: String },
    Missing,
    Unparseable { raw: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemver {
    major: u64,
    minor: u64,
    patch: u64,
    has_prerelease: bool,
}

/// Evaluate an upstream Claude Code CLI version string against [`TESTED_UPSTREAM_RANGE`].
///
/// This check is strictly advisory (soft-warning only) and never rejects or aborts a session.
pub fn check_upstream_version(raw: Option<&str>) -> UpstreamVersionStatus {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return UpstreamVersionStatus::Missing;
    };
    let Some(parsed) = parse_semver(trimmed) else {
        return UpstreamVersionStatus::Unparseable {
            raw: trimmed.to_string(),
        };
    };
    if is_in_tested_range(&parsed) {
        return UpstreamVersionStatus::InRange {
            detected: trimmed.to_string(),
        };
    }
    let warning = format!(
        "Detected {UPSTREAM_TARGET} version {trimmed}, which is outside the tested range \
         ({TESTED_UPSTREAM_RANGE}; verified on {VERIFIED_UPSTREAM_VERSION}). \
         Continuing normally under policy '{UPSTREAM_COMPAT_POLICY}'."
    );
    UpstreamVersionStatus::Untested {
        detected: trimmed.to_string(),
        warning,
    }
}

fn is_in_tested_range(ver: &ParsedSemver) -> bool {
    if ver.major != MIN_TESTED_MAJOR {
        return false;
    }
    if ver.minor < MIN_TESTED_MINOR || ver.minor >= MAX_EXCLUDED_MINOR {
        return false;
    }
    if ver.minor == MIN_TESTED_MINOR && ver.patch == 0 && ver.has_prerelease {
        return false;
    }
    true
}

fn parse_semver(raw: &str) -> Option<ParsedSemver> {
    let stripped = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let without_build = stripped.split('+').next()?;
    let (core, has_prerelease) = match without_build.split_once('-') {
        Some((c, pre)) => (c, !pre.is_empty()),
        None => (without_build, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedSemver {
        major,
        minor,
        patch,
        has_prerelease,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_range_versions_pass_silently() {
        for ver in [
            "2.1.0",
            "2.1.332",
            "v2.1.999",
            "2.1.5+build.42",
            "2.1.1-rc.1",
        ] {
            assert_eq!(
                check_upstream_version(Some(ver)),
                UpstreamVersionStatus::InRange {
                    detected: ver.to_string()
                },
                "expected {ver} to be in tested range"
            );
        }
    }

    #[test]
    fn newer_and_older_versions_emit_soft_warning_without_failing() {
        for ver in ["2.0.5", "1.9.0", "2.2.0", "3.0.0", "2.1.0-alpha.1"] {
            match check_upstream_version(Some(ver)) {
                UpstreamVersionStatus::Untested { detected, warning } => {
                    assert_eq!(detected, ver);
                    assert!(warning.contains(ver), "{warning}");
                    assert!(warning.contains(TESTED_UPSTREAM_RANGE), "{warning}");
                    assert!(warning.contains(VERIFIED_UPSTREAM_VERSION), "{warning}");
                }
                other => panic!("expected Untested for {ver}, got {other:?}"),
            }
        }
    }

    #[test]
    fn missing_and_unparseable_versions_never_fail() {
        assert_eq!(check_upstream_version(None), UpstreamVersionStatus::Missing);
        assert_eq!(
            check_upstream_version(Some("   ")),
            UpstreamVersionStatus::Missing
        );
        for bad in ["unknown", "2.1", "2.1.3.4", "abc.def.ghi"] {
            assert_eq!(
                check_upstream_version(Some(bad)),
                UpstreamVersionStatus::Unparseable {
                    raw: bad.to_string()
                }
            );
        }
    }
}
