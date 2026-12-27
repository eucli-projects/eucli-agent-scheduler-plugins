use semver::{Version, VersionReq};
use serde_json::Value;

pub const UPSTREAM_TARGET: &str = "codex-cli";
pub const UPSTREAM_PROTOCOL: &str = "codex-app-server-v2";
pub const VERIFIED_UPSTREAM_VERSION: &str = "0.172.0";
pub const TESTED_UPSTREAM_RANGE: &str = ">=0.172.0, <0.173.0";
pub const UPSTREAM_POLICY: &str = "warn-on-untested";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamCompatCheck {
    Compatible {
        detected: String,
    },
    Untested {
        detected: String,
        warning: String,
    },
    Unparseable {
        raw_user_agent: Option<String>,
        diagnostic: String,
    },
}

pub fn check_initialize_response(init_response: &Value) -> UpstreamCompatCheck {
    let raw_ua = init_response
        .get("userAgent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    check_user_agent(raw_ua)
}

pub fn check_user_agent(user_agent: Option<&str>) -> UpstreamCompatCheck {
    let Some(raw) = user_agent.map(str::trim).filter(|s| !s.is_empty()) else {
        return UpstreamCompatCheck::Unparseable {
            raw_user_agent: None,
            diagnostic: format!(
                "unable to verify {UPSTREAM_TARGET} version: initialize response omitted userAgent"
            ),
        };
    };

    let Some(version) = extract_semver_from_user_agent(raw) else {
        return UpstreamCompatCheck::Unparseable {
            raw_user_agent: Some(raw.to_string()),
            diagnostic: format!(
                "unable to parse {UPSTREAM_TARGET} semver from userAgent '{raw}'; continuing normally"
            ),
        };
    };

    let detected = version.to_string();
    let req = VersionReq::parse(TESTED_UPSTREAM_RANGE).expect("valid TESTED_UPSTREAM_RANGE");
    if req.matches(&version) {
        return UpstreamCompatCheck::Compatible { detected };
    }

    let warning = format!(
        "Detected {UPSTREAM_TARGET} version {detected} is outside the tested compatibility range \
         ({TESTED_UPSTREAM_RANGE}; verified against {VERIFIED_UPSTREAM_VERSION} over {UPSTREAM_PROTOCOL}). \
         Continuing without blocking; please check for protocol changes if unexpected behavior occurs."
    );
    UpstreamCompatCheck::Untested { detected, warning }
}

pub fn extract_semver_from_user_agent(user_agent: &str) -> Option<Version> {
    // Real codex app-server format: "<client>/<X.Y.Z> (<OS>; <arch>) ..."
    for token in user_agent.split_whitespace() {
        if let Some((_, after_slash)) = token.split_once('/')
            && let Some(ver) = parse_leading_semver_core(after_slash)
        {
            return Some(ver);
        }
    }
    for token in user_agent
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ';' | ',' | '[' | ']' | '/'))
    {
        if let Some(ver) = parse_leading_semver_core(token) {
            return Some(ver);
        }
    }
    None
}

fn parse_leading_semver_core(raw: &str) -> Option<Version> {
    let trimmed = raw
        .trim_start_matches(['v', 'V'])
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '+');
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch_raw = parts.next()?;
    let patch_digits: String = patch_raw.chars().take_while(char::is_ascii_digit).collect();
    if patch_digits.is_empty() || parts.next().is_some() {
        return None;
    }
    let patch = patch_digits.parse::<u64>().ok()?;
    Some(Version::new(major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_real_codex_user_agent_and_accepts_tested_range_silently() {
        assert_eq!(
            extract_semver_from_user_agent(
                "eucli-plugin-codex/0.172.0 (Windows 10.0.26200; x86_64) terminal"
            ),
            Some(Version::new(0, 172, 0))
        );
        assert_eq!(
            extract_semver_from_user_agent("codex-cli/0.172.4-beta.1 (Linux; aarch64)"),
            Some(Version::new(0, 172, 4))
        );
        assert_eq!(
            extract_semver_from_user_agent("codex v0.172.1"),
            Some(Version::new(0, 172, 1))
        );

        let ok = check_initialize_response(&json!({
            "userAgent": "eucli-plugin-codex/0.172.0 (Windows 10.0.26200; x86_64)"
        }));
        assert_eq!(
            ok,
            UpstreamCompatCheck::Compatible {
                detected: "0.172.0".into(),
            }
        );

        let ok_patch = check_user_agent(Some("eucli-plugin-codex/0.172.9 (macOS; aarch64)"));
        assert_eq!(
            ok_patch,
            UpstreamCompatCheck::Compatible {
                detected: "0.172.9".into(),
            }
        );
    }

    #[test]
    fn emits_soft_warning_for_newer_and_older_versions() {
        for (ua, expected_ver) in [
            ("eucli-plugin-codex/0.173.0 (Windows; x86_64)", "0.173.0"),
            ("eucli-plugin-codex/1.0.0 (Linux; x86_64)", "1.0.0"),
            ("eucli-plugin-codex/0.171.9 (macOS; aarch64)", "0.171.9"),
        ] {
            match check_user_agent(Some(ua)) {
                UpstreamCompatCheck::Untested { detected, warning } => {
                    assert_eq!(detected, expected_ver);
                    assert!(warning.contains(expected_ver));
                    assert!(warning.contains(TESTED_UPSTREAM_RANGE));
                    assert!(warning.contains(VERIFIED_UPSTREAM_VERSION));
                }
                other => panic!("expected Untested for {ua}, got {other:?}"),
            }
        }
    }

    #[test]
    fn missing_or_unparseable_user_agent_never_fails() {
        assert!(matches!(
            check_user_agent(None),
            UpstreamCompatCheck::Unparseable {
                raw_user_agent: None,
                ..
            }
        ));
        assert!(matches!(
            check_user_agent(Some("   ")),
            UpstreamCompatCheck::Unparseable {
                raw_user_agent: None,
                ..
            }
        ));
        assert!(matches!(
            check_user_agent(Some("custom-agent-no-version")),
            UpstreamCompatCheck::Unparseable {
                raw_user_agent: Some(raw),
                ..
            } if raw == "custom-agent-no-version"
        ));
    }
}
