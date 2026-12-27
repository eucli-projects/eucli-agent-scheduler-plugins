use semver::{Version, VersionReq};
use serde_json::Value;

pub const UPSTREAM_TARGET: &str = "eucli-box";
pub const UPSTREAM_PROTOCOL: &str = "eucli-box-gateway-http-ws-v1";
pub const UPSTREAM_VERIFIED_VERSION: &str = "0.1.0";
pub const UPSTREAM_TESTED_RANGE: &str = ">=0.1.0, <1.0.0";
pub const UPSTREAM_COMPAT_POLICY: &str = "warn-on-untested";
pub const UPSTREAM_VERSION_HEADER: &str = "x-eucli-box-version";

/// Extracts an optional `version` string from either top-level JSON (`{"version": "..."}`)
/// or a `eucli-box` success envelope (`{"data": {"version": "..."}}`).
pub fn extract_version_from_json(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let candidate = parsed
        .get("version")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("data")?.get("version")?.as_str())?;
    let trimmed = candidate.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Evaluates a reported `eucli-box` upstream version against `UPSTREAM_TESTED_RANGE`.
///
/// Never blocks execution: returns `None` when inside the tested range (or blank), or a
/// human-readable soft warning when outside the tested range or unrecognized.
pub fn evaluate_upstream_version(raw_version: &str) -> Option<String> {
    let trimmed = raw_version.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);

    let req = VersionReq::parse(UPSTREAM_TESTED_RANGE).expect("tested range constant must parse");
    match Version::parse(normalized) {
        Ok(version) if req.matches(&version) => None,
        Ok(_) => Some(format!(
            "eucli-box daemon reported version '{trimmed}', outside this plugin's tested range '{UPSTREAM_TESTED_RANGE}' (verified against {UPSTREAM_VERIFIED_VERSION}); continuing in best-effort mode."
        )),
        Err(_) => Some(format!(
            "eucli-box daemon reported unrecognized version '{trimmed}' (tested range '{UPSTREAM_TESTED_RANGE}', verified against {UPSTREAM_VERIFIED_VERSION}); continuing in best-effort mode."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_range_versions_are_silent() {
        assert_eq!(evaluate_upstream_version("0.1.0"), None);
        assert_eq!(evaluate_upstream_version("v0.2.5"), None);
        assert_eq!(evaluate_upstream_version("0.9.9"), None);
        assert_eq!(evaluate_upstream_version("   "), None);
    }

    #[test]
    fn out_of_range_and_unrecognized_versions_emit_soft_warning() {
        let v1 = evaluate_upstream_version("1.0.0").expect("1.0.0 must warn");
        assert!(v1.contains("1.0.0"), "got: {v1}");
        assert!(v1.contains(UPSTREAM_TESTED_RANGE), "got: {v1}");
        assert!(v1.contains("best-effort"), "got: {v1}");

        let v2 = evaluate_upstream_version("v2.3.1").expect("v2.3.1 must warn");
        assert!(v2.contains("v2.3.1"), "got: {v2}");

        let older = evaluate_upstream_version("0.0.9").expect("0.0.9 must warn");
        assert!(older.contains("0.0.9"), "got: {older}");

        let weird = evaluate_upstream_version("nightly-2026").expect("non-semver must warn");
        assert!(weird.contains("nightly-2026"), "got: {weird}");
        assert!(weird.contains("best-effort"), "got: {weird}");
    }

    #[test]
    fn extracts_version_from_plain_and_enveloped_json() {
        assert_eq!(
            extract_version_from_json(r#"{"status":"ok","version":"1.2.0"}"#).as_deref(),
            Some("1.2.0")
        );
        assert_eq!(
            extract_version_from_json(r#"{"data":{"version":" 0.3.1 "}}"#).as_deref(),
            Some("0.3.1")
        );
        assert_eq!(extract_version_from_json(r#"{"status":"ok"}"#), None);
        assert_eq!(extract_version_from_json(r#"{"version":"   "}"#), None);
        assert_eq!(extract_version_from_json("not-json"), None);
    }
}
