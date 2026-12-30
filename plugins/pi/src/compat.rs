pub const UPSTREAM_TARGET: &str = "pi-cli";
pub const UPSTREAM_PROTOCOL: &str = "pi-rpc-jsonl-v1";
pub const VERIFIED_UPSTREAM_VERSION: &str = "1.12.0";
pub const TESTED_UPSTREAM_RANGE: &str = ">=1.12.0, <1.13.0";
pub const UPSTREAM_COMPAT_POLICY: &str = "warn-on-untested";

const MIN_TESTED_VERSION: (u64, u64, u64) = (1, 12, 0);
const MAX_EXCLUSIVE_VERSION: (u64, u64, u64) = (1, 13, 0);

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

/// Evaluate an upstream Pi CLI version string against [`TESTED_UPSTREAM_RANGE`].
///
/// Strictly advisory under `warn-on-untested`: never blocks or fails a session.
pub fn check_upstream_version(raw: Option<&str>) -> UpstreamVersionStatus {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return UpstreamVersionStatus::Missing;
    };
    let Some(parsed) = extract_semver(trimmed) else {
        return UpstreamVersionStatus::Unparseable {
            raw: trimmed.to_string(),
        };
    };
    let detected = format!("{}.{}.{}", parsed.major, parsed.minor, parsed.patch);
    if is_in_tested_range(&parsed) {
        return UpstreamVersionStatus::InRange { detected };
    }
    let warning = format!(
        "Detected {UPSTREAM_TARGET} version {trimmed}, which is outside the tested range \
         ({TESTED_UPSTREAM_RANGE}; verified on {VERIFIED_UPSTREAM_VERSION} over {UPSTREAM_PROTOCOL}). \
         Continuing normally under policy '{UPSTREAM_COMPAT_POLICY}'."
    );
    UpstreamVersionStatus::Untested { detected, warning }
}

fn is_in_tested_range(ver: &ParsedSemver) -> bool {
    let tuple = (ver.major, ver.minor, ver.patch);
    if tuple < MIN_TESTED_VERSION {
        return false;
    }
    if tuple == MIN_TESTED_VERSION && ver.has_prerelease {
        return false;
    }
    tuple < MAX_EXCLUSIVE_VERSION
}

fn extract_semver(raw: &str) -> Option<ParsedSemver> {
    if let Some(exact) = parse_semver_token(raw) {
        return Some(exact);
    }
    for token in raw.split_whitespace() {
        if let Some(parsed) = parse_semver_token(token) {
            return Some(parsed);
        }
    }
    None
}

fn parse_semver_token(raw: &str) -> Option<ParsedSemver> {
    let stripped = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    let without_build = stripped.split('+').next()?;
    let (core, has_prerelease) = match without_build.split_once('-') {
        Some((head, pre)) if !pre.is_empty() => (head, true),
        Some(_) => return None,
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
            "1.12.0",
            "1.12.5",
            "v1.12.1",
            "pi 1.12.0",
            "1.12.3+build.9",
            "1.12.1-rc.1",
        ] {
            assert!(
                matches!(
                    check_upstream_version(Some(ver)),
                    UpstreamVersionStatus::InRange { .. }
                ),
                "expected {ver} to be in tested range"
            );
        }
    }

    #[test]
    fn outside_range_versions_emit_soft_warning() {
        for ver in ["1.11.9", "1.13.0", "2.0.0", "1.12.0-alpha.1", "0.9.0"] {
            match check_upstream_version(Some(ver)) {
                UpstreamVersionStatus::Untested { warning, .. } => {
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
        for bad in ["unknown", "1.12", "1.12.0.1", "1.12.0-"] {
            assert_eq!(
                check_upstream_version(Some(bad)),
                UpstreamVersionStatus::Unparseable {
                    raw: bad.to_string()
                }
            );
        }
    }
}
