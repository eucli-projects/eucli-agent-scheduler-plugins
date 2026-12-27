use serde_json::Value;

pub const UPSTREAM_TARGET: &str = "antigravity-cli";
pub const UPSTREAM_PROTOCOL: &str = "agy-acp-v1";
pub const VERIFIED_UPSTREAM_VERSION: &str = "1.6.4";
pub const TESTED_UPSTREAM_RANGE: &str = ">=1.6.0, <1.7.0";
pub const TESTED_UPSTREAM_POLICY: &str = "warn-on-untested";

const MIN_TESTED_VERSION: (u64, u64, u64) = (1, 6, 0);
const MAX_EXCLUSIVE_VERSION: (u64, u64, u64) = (1, 7, 0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamCheckOutcome {
    Compatible {
        version: String,
    },
    Untested {
        version: String,
        warning: String,
    },
    Unparseable {
        raw: Option<String>,
        diagnostic: String,
    },
}

pub fn evaluate_initialize_version(init_result: &Value) -> UpstreamCheckOutcome {
    let raw = init_result
        .get("agentInfo")
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str);
    evaluate_upstream_version(raw)
}

pub fn evaluate_upstream_version(raw: Option<&str>) -> UpstreamCheckOutcome {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return UpstreamCheckOutcome::Unparseable {
            raw: raw.map(str::to_string),
            diagnostic: format!(
                "{UPSTREAM_TARGET} ({UPSTREAM_PROTOCOL}) did not report agentInfo.version; continuing under policy '{TESTED_UPSTREAM_POLICY}'"
            ),
        };
    };

    let Some((triple, has_prerelease)) = parse_semver(text) else {
        return UpstreamCheckOutcome::Unparseable {
            raw: Some(text.to_string()),
            diagnostic: format!(
                "{UPSTREAM_TARGET} ({UPSTREAM_PROTOCOL}) reported unparseable version '{text}'; expected semver within {TESTED_UPSTREAM_RANGE}, continuing normally"
            ),
        };
    };

    if is_within_tested_range(triple, has_prerelease) {
        UpstreamCheckOutcome::Compatible {
            version: text.to_string(),
        }
    } else {
        let warning = format!(
            "Untested {UPSTREAM_TARGET} version '{text}' detected (verified: {VERIFIED_UPSTREAM_VERSION}, tested range: {TESTED_UPSTREAM_RANGE}); continuing under policy '{TESTED_UPSTREAM_POLICY}'"
        );
        UpstreamCheckOutcome::Untested {
            version: text.to_string(),
            warning,
        }
    }
}

fn is_within_tested_range(version: (u64, u64, u64), has_prerelease: bool) -> bool {
    if version < MIN_TESTED_VERSION {
        return false;
    }
    if version == MIN_TESTED_VERSION && has_prerelease {
        return false;
    }
    version < MAX_EXCLUSIVE_VERSION
}

fn parse_semver(raw: &str) -> Option<((u64, u64, u64), bool)> {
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
    Some(((major, minor, patch), has_prerelease))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_versions_inside_tested_range_silently() {
        for ok in [
            "1.6.0",
            "1.6.4",
            "1.6.9",
            "v1.6.4",
            "1.6.4+build.42",
            "1.6.5-beta.1",
        ] {
            assert_eq!(
                evaluate_upstream_version(Some(ok)),
                UpstreamCheckOutcome::Compatible {
                    version: ok.to_string()
                }
            );
        }
    }

    #[test]
    fn warns_without_blocking_on_newer_and_older_versions() {
        for untested in [
            "1.7.0",
            "1.7.0-alpha.1",
            "2.0.0",
            "1.5.9",
            "1.6.0-rc.1",
            "0.9.0",
        ] {
            match evaluate_upstream_version(Some(untested)) {
                UpstreamCheckOutcome::Untested { version, warning } => {
                    assert_eq!(version, untested);
                    assert!(warning.contains(UPSTREAM_TARGET));
                    assert!(warning.contains(untested));
                    assert!(warning.contains(TESTED_UPSTREAM_RANGE));
                    assert!(warning.contains(VERIFIED_UPSTREAM_VERSION));
                }
                other => panic!("expected Untested for {untested}, got {other:?}"),
            }
        }
    }

    #[test]
    fn handles_missing_or_unparseable_versions_without_error() {
        for raw in [
            None,
            Some(""),
            Some("   "),
            Some("dev-build"),
            Some("1.6"),
            Some("1.6.4-"),
        ] {
            assert!(matches!(
                evaluate_upstream_version(raw),
                UpstreamCheckOutcome::Unparseable { .. }
            ));
        }

        let init = json!({ "agentInfo": { "name": "Antigravity ACP Server", "version": "2.0.0" } });
        assert!(matches!(
            evaluate_initialize_version(&init),
            UpstreamCheckOutcome::Untested { version, .. } if version == "2.0.0"
        ));

        let missing_info = json!({ "protocolVersion": 1 });
        assert!(matches!(
            evaluate_initialize_version(&missing_info),
            UpstreamCheckOutcome::Unparseable { .. }
        ));
    }
}
