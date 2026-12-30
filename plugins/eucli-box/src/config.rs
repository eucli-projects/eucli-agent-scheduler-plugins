use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;
use url::Url;

pub const DEFAULT_BOX_URL: &str = "http://127.0.0.1:8765";
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;
pub const MAX_REQUEST_TIMEOUT_SECS: u64 = 600;
pub const MAX_CONNECT_TIMEOUT_SECS: u64 = 10;

const KEY_BOX_URL: &str = "boxUrl";
const KEY_BOX_API_KEY: &str = "boxApiKey";
const KEY_DEFAULT_ROLE_ID: &str = "defaultRoleId";
const KEY_REQUEST_TIMEOUT_SECS: &str = "requestTimeoutSecs";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionPolicy {
    Manual,
    AutoApprove,
    AutoApproveReads,
    DenyAll,
}

impl PermissionPolicy {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim() {
            "manual" | "ask" => Ok(Self::Manual),
            "auto_approve" | "auto" | "allow_all" => Ok(Self::AutoApprove),
            "auto_approve_reads" => Ok(Self::AutoApproveReads),
            "deny_all" | "deny" | "auto_deny" => Ok(Self::DenyAll),
            other => Err(ConfigError::Invalid(format!(
                "invalid permission policy '{other}' (expected manual|auto_approve|auto_approve_reads|deny_all)"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub box_url: String,
    pub box_api_key: String,
    pub default_role_id: String,
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionConfig {
    pub base_url: Url,
    pub ws_events_url: Url,
    pub api_key: String,
    pub default_role_id: Option<String>,
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            box_url: DEFAULT_BOX_URL.into(),
            box_api_key: String::new(),
            default_role_id: String::new(),
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
        }
    }
}

impl PluginConfig {
    pub fn from_map(map: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        Self::default().merge_overlay(map)
    }

    pub fn merge_overlay(&self, overlay: &BTreeMap<String, Value>) -> Result<Self, ConfigError> {
        let mut next = self.clone();
        for (key, value) in overlay {
            match key.as_str() {
                KEY_BOX_URL => {
                    next.box_url = parse_string_field(KEY_BOX_URL, value)?;
                }
                KEY_BOX_API_KEY => {
                    next.box_api_key = parse_string_field(KEY_BOX_API_KEY, value)?;
                }
                KEY_DEFAULT_ROLE_ID => {
                    next.default_role_id = parse_string_field(KEY_DEFAULT_ROLE_ID, value)?;
                }
                KEY_REQUEST_TIMEOUT_SECS => {
                    next.request_timeout_secs = parse_timeout_field(value)?;
                }
                unknown => {
                    return Err(ConfigError::Invalid(format!(
                        "unknown plugin configuration key '{unknown}'"
                    )));
                }
            }
        }
        Ok(next)
    }

    pub fn resolve_connection(&self) -> Result<ConnectionConfig, ConfigError> {
        let raw_url = self.box_url.trim();
        if raw_url.is_empty() {
            return Err(ConfigError::Invalid(format!(
                "missing required plugin configuration 'boxUrl': set boxUrl to your running \
                 eucli-box HTTP gateway URL (for example {DEFAULT_BOX_URL})"
            )));
        }

        let mut base_url = Url::parse(raw_url).map_err(|err| {
            ConfigError::Invalid(format!("invalid plugin configuration 'boxUrl': {err}"))
        })?;
        match base_url.scheme() {
            "http" | "https" => {}
            other => {
                return Err(ConfigError::Invalid(format!(
                    "invalid plugin configuration 'boxUrl': scheme '{other}' is unsupported \
                     (expected http or https)"
                )));
            }
        }
        if base_url.host_str().is_none() {
            return Err(ConfigError::Invalid(
                "invalid plugin configuration 'boxUrl': URL must include a host".into(),
            ));
        }
        base_url.set_query(None);
        base_url.set_fragment(None);
        let normalized_path = base_url.path().trim_end_matches('/').to_string();
        base_url.set_path(&normalized_path);

        let api_key = self.box_api_key.trim();
        if api_key.is_empty() {
            return Err(ConfigError::Invalid(
                "missing required plugin configuration 'boxApiKey': set boxApiKey to your \
                 eucli-box gateway bearer key"
                    .into(),
            ));
        }

        let ws_events_url = build_ws_events_url(&base_url)?;
        let default_role_id = {
            let trimmed = self.default_role_id.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        let request_timeout = Duration::from_secs(self.request_timeout_secs);
        let connect_timeout =
            Duration::from_secs(self.request_timeout_secs.min(MAX_CONNECT_TIMEOUT_SECS));

        Ok(ConnectionConfig {
            base_url,
            ws_events_url,
            api_key: api_key.to_string(),
            default_role_id,
            request_timeout,
            connect_timeout,
        })
    }
}

fn parse_string_field(field: &str, value: &Value) -> Result<String, ConfigError> {
    match value {
        Value::String(s) => Ok(s.trim().to_string()),
        Value::Null => Ok(String::new()),
        other => Err(ConfigError::Invalid(format!(
            "plugin configuration '{field}' must be a string, got {other}"
        ))),
    }
}

fn parse_timeout_field(value: &Value) -> Result<u64, ConfigError> {
    let Some(secs) = value.as_u64() else {
        return Err(ConfigError::Invalid(format!(
            "plugin configuration '{KEY_REQUEST_TIMEOUT_SECS}' must be a positive integer in \
             1..={MAX_REQUEST_TIMEOUT_SECS}, got {value}"
        )));
    };
    if secs == 0 || secs > MAX_REQUEST_TIMEOUT_SECS {
        return Err(ConfigError::Invalid(format!(
            "plugin configuration '{KEY_REQUEST_TIMEOUT_SECS}' must be in \
             1..={MAX_REQUEST_TIMEOUT_SECS}, got {secs}"
        )));
    }
    Ok(secs)
}

fn build_ws_events_url(base_url: &Url) -> Result<Url, ConfigError> {
    let mut ws_url = base_url.clone();
    let ws_scheme = match base_url.scheme() {
        "http" => "ws",
        "https" => "wss",
        other => {
            return Err(ConfigError::Invalid(format!(
                "unsupported base URL scheme '{other}'"
            )));
        }
    };
    ws_url
        .set_scheme(ws_scheme)
        .map_err(|()| ConfigError::Invalid("failed to derive WebSocket URL scheme".into()))?;
    let prefix = base_url.path().trim_end_matches('/');
    ws_url.set_path(&format!("{prefix}/ws/events"));
    ws_url.set_query(None);
    ws_url.set_fragment(None);
    Ok(ws_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_config_and_empty_overlay_use_default_box_url() {
        assert_eq!(DEFAULT_BOX_URL, "http://127.0.0.1:8765");
        let default_cfg = PluginConfig::default();
        assert_eq!(default_cfg.box_url, DEFAULT_BOX_URL);
        assert_eq!(default_cfg.box_api_key, "");
        assert_eq!(default_cfg.default_role_id, "");
        assert_eq!(
            default_cfg.request_timeout_secs,
            DEFAULT_REQUEST_TIMEOUT_SECS
        );

        let from_empty = PluginConfig::from_map(&BTreeMap::new()).unwrap();
        assert_eq!(from_empty, default_cfg);

        let with_only_key = from_empty
            .merge_overlay(&BTreeMap::from([("boxApiKey".into(), json!("k-default"))]))
            .unwrap();
        let conn = with_only_key.resolve_connection().unwrap();
        assert_eq!(conn.base_url.as_str(), "http://127.0.0.1:8765/");
        assert_eq!(conn.ws_events_url.as_str(), "ws://127.0.0.1:8765/ws/events");
        assert_eq!(conn.api_key, "k-default");

        for empty_raw in ["", "   "] {
            let cleared = with_only_key
                .merge_overlay(&BTreeMap::from([("boxUrl".into(), json!(empty_raw))]))
                .unwrap();
            let err = cleared.resolve_connection().unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("boxUrl"), "got: {msg}");
            assert!(msg.contains(DEFAULT_BOX_URL), "got: {msg}");
        }
    }

    #[test]
    fn merge_overlay_rejects_unknown_keys_and_preserves_unspecified_fields() {
        let base = PluginConfig::from_map(&BTreeMap::from([
            ("boxUrl".into(), json!("http://127.0.0.1:8765")),
            ("boxApiKey".into(), json!("k1")),
            ("defaultRoleId".into(), json!("developer")),
            ("requestTimeoutSecs".into(), json!(25)),
        ]))
        .unwrap();

        let merged = base
            .merge_overlay(&BTreeMap::from([(
                "defaultRoleId".into(),
                json!("reviewer"),
            )]))
            .unwrap();
        assert_eq!(merged.box_url, "http://127.0.0.1:8765");
        assert_eq!(merged.box_api_key, "k1");
        assert_eq!(merged.default_role_id, "reviewer");
        assert_eq!(merged.request_timeout_secs, 25);

        let unknown = base.merge_overlay(&BTreeMap::from([("extra".into(), json!(1))]));
        assert!(unknown.is_err());

        assert_eq!(
            PermissionPolicy::parse("manual").unwrap(),
            PermissionPolicy::Manual
        );
        assert_eq!(
            PermissionPolicy::parse("auto_approve").unwrap(),
            PermissionPolicy::AutoApprove
        );
        assert_eq!(
            PermissionPolicy::parse("auto_approve_reads").unwrap(),
            PermissionPolicy::AutoApproveReads
        );
        assert_eq!(
            PermissionPolicy::parse("deny_all").unwrap(),
            PermissionPolicy::DenyAll
        );
        assert!(PermissionPolicy::parse("invalid").is_err());
    }
}
