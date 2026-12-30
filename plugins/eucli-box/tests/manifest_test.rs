use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use eucli_box_plugin::compat::{
    UPSTREAM_COMPAT_POLICY, UPSTREAM_PROTOCOL, UPSTREAM_TARGET, UPSTREAM_TESTED_RANGE,
    UPSTREAM_VERIFIED_VERSION,
};
use eucli_box_plugin::config::{DEFAULT_BOX_URL, DEFAULT_REQUEST_TIMEOUT_SECS, PluginConfig};
use eucli_box_plugin::protocol::{PLUGIN_ID, PLUGIN_PROTOCOL_VERSION, PluginCapabilities};
use semver::{Version, VersionReq};
use serde_json::{Value, json};

#[test]
fn manifest_json_satisfies_scheduler_contract_and_semver() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json");
    let raw = fs::read_to_string(&manifest_path).expect("manifest.json must exist");
    let doc: Value = serde_json::from_str(&raw).expect("manifest.json must be valid JSON");

    assert_manifest_identity_and_semver(&doc);
    assert_manifest_upstream_compatibility(&doc);
    assert_manifest_hosting_and_binaries(&doc);
    assert_manifest_capabilities_and_schema(&doc);
}

fn assert_manifest_upstream_compatibility(doc: &Value) {
    let upstream = &doc["upstreamCompatibility"];
    assert_eq!(upstream["target"], json!(UPSTREAM_TARGET));
    assert_eq!(upstream["protocol"], json!(UPSTREAM_PROTOCOL));
    assert_eq!(
        upstream["verifiedVersion"],
        json!(UPSTREAM_VERIFIED_VERSION)
    );
    assert_eq!(upstream["testedRange"], json!(UPSTREAM_TESTED_RANGE));
    assert_eq!(upstream["policy"], json!(UPSTREAM_COMPAT_POLICY));

    let verified = Version::parse(upstream["verifiedVersion"].as_str().unwrap())
        .expect("verifiedVersion must parse as semver");
    let range = VersionReq::parse(upstream["testedRange"].as_str().unwrap())
        .expect("testedRange must parse as semver req");
    assert!(range.matches(&verified));
    assert!(!range.matches(&Version::parse("1.0.0").unwrap()));
    assert!(!range.matches(&Version::parse("2.0.0").unwrap()));
}

fn assert_manifest_identity_and_semver(doc: &Value) {
    assert_eq!(doc["protocolVersion"], json!(PLUGIN_PROTOCOL_VERSION));
    assert_eq!(doc["id"], json!(PLUGIN_ID));
    assert_eq!(doc["version"], json!("0.1.2"));
    assert_eq!(doc["version"], json!(env!("CARGO_PKG_VERSION")));
    Version::parse(doc["version"].as_str().unwrap()).expect("version must be valid semver");

    let compat = doc["schedulerCompatibility"].as_str().unwrap();
    let req = VersionReq::parse(compat).expect("schedulerCompatibility must parse as semver req");
    assert!(req.matches(&Version::parse("0.2.0").unwrap()));
    assert!(req.matches(&Version::parse("0.9.5").unwrap()));
    assert!(!req.matches(&Version::parse("0.1.9").unwrap()));
    assert!(!req.matches(&Version::parse("1.0.0").unwrap()));
}

fn assert_manifest_hosting_and_binaries(doc: &Value) {
    assert_eq!(doc["hosting"]["resident"], json!(true));
    assert_eq!(doc["hosting"]["start"], json!("lazy"));
    assert_eq!(doc["hosting"]["restart"], json!("on-failure"));
    assert_eq!(doc["hosting"]["stopTimeoutMs"], json!(5000));

    let binaries = doc["binaries"]
        .as_array()
        .expect("binaries must be an array");
    let oses: Vec<&str> = binaries
        .iter()
        .map(|entry| entry["os"].as_str().unwrap())
        .collect();
    assert!(oses.contains(&"windows"));
    assert!(oses.contains(&"linux"));
    assert!(oses.contains(&"macos"));
    for bin in binaries {
        let path = bin["path"].as_str().unwrap();
        assert!(!path.starts_with('/') && !path.contains(".."));
    }
}

fn assert_manifest_capabilities_and_schema(doc: &Value) {
    let caps: PluginCapabilities =
        serde_json::from_value(doc["capabilities"].clone()).expect("capabilities must deserialize");
    assert_eq!(caps, PluginCapabilities::eucli_box_declared());
    assert!(caps.resume);
    assert!(caps.multimodal_image);
    assert!(!caps.steering);
    assert!(!caps.elicitation);
    assert!(caps.config_options);
    assert!(!caps.commands);
    assert!(!caps.plan);
    assert!(caps.usage);

    let props = doc["configSchema"]["properties"]
        .as_object()
        .expect("configSchema.properties must be an object");
    assert_eq!(DEFAULT_BOX_URL, "http://127.0.0.1:8765");
    assert_eq!(props["boxUrl"]["type"], json!("string"));
    assert_eq!(props["boxUrl"]["default"], json!(DEFAULT_BOX_URL));
    let box_url_desc = props["boxUrl"]["description"]
        .as_str()
        .expect("boxUrl description must be a string");
    assert!(
        box_url_desc.contains(DEFAULT_BOX_URL),
        "boxUrl description must reference default URL, got: {box_url_desc}"
    );
    assert!(
        !box_url_desc.contains("18080"),
        "boxUrl description must not reference stale port 18080, got: {box_url_desc}"
    );
    assert_eq!(props["boxApiKey"]["type"], json!("string"));
    assert_eq!(props["defaultRoleId"]["type"], json!("string"));
    assert_eq!(props["requestTimeoutSecs"]["type"], json!("integer"));
}

#[test]
fn default_config_json_uses_default_box_url_and_requires_api_key() {
    let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.json");
    let raw = fs::read_to_string(&config_path).expect("config.json must exist");
    let map: BTreeMap<String, Value> =
        serde_json::from_str(&raw).expect("config.json must be a JSON object");

    assert_eq!(map.get("boxUrl"), Some(&json!(DEFAULT_BOX_URL)));
    assert_eq!(map.get("boxApiKey"), Some(&json!("")));
    assert_eq!(map.get("defaultRoleId"), Some(&json!("")));
    assert_eq!(
        map.get("requestTimeoutSecs"),
        Some(&json!(DEFAULT_REQUEST_TIMEOUT_SECS))
    );

    let parsed = PluginConfig::from_map(&map).expect("default config should parse cleanly");
    assert_eq!(parsed.box_url, DEFAULT_BOX_URL);
    assert_eq!(parsed.request_timeout_secs, DEFAULT_REQUEST_TIMEOUT_SECS);
    let err = parsed
        .resolve_connection()
        .expect_err("default config without boxApiKey must fail fast on connection resolution");
    assert!(
        err.to_string().contains("boxApiKey"),
        "expected diagnostic mentioning boxApiKey, got: {err}"
    );

    let with_key = parsed
        .merge_overlay(&BTreeMap::from([("boxApiKey".into(), json!("k-ready"))]))
        .expect("overlaying only boxApiKey must succeed");
    let conn = with_key
        .resolve_connection()
        .expect("default boxUrl + boxApiKey must resolve cleanly");
    assert_eq!(conn.base_url.as_str(), "http://127.0.0.1:8765/");
    assert_eq!(conn.ws_events_url.as_str(), "ws://127.0.0.1:8765/ws/events");
}

#[test]
fn config_validation_rejects_empty_url_missing_api_key_invalid_url_and_bad_timeout() {
    let explicit_empty_url = BTreeMap::from([
        ("boxUrl".into(), json!("")),
        ("boxApiKey".into(), json!("secret")),
    ]);
    let cfg = PluginConfig::from_map(&explicit_empty_url).unwrap();
    let err = cfg.resolve_connection().unwrap_err();
    let err_msg = err.to_string();
    assert!(err_msg.contains("boxUrl"), "got: {err_msg}");
    assert!(
        err_msg.contains("http://127.0.0.1:8765"),
        "expected example URL in diagnostic, got: {err_msg}"
    );

    let missing_key = BTreeMap::from([
        ("boxUrl".into(), json!("http://127.0.0.1:8765")),
        ("boxApiKey".into(), json!("   ")),
    ]);
    let cfg = PluginConfig::from_map(&missing_key).unwrap();
    let err = cfg.resolve_connection().unwrap_err();
    assert!(err.to_string().contains("boxApiKey"), "got: {err}");

    let bad_scheme = BTreeMap::from([
        ("boxUrl".into(), json!("ftp://127.0.0.1:8765")),
        ("boxApiKey".into(), json!("secret")),
    ]);
    let cfg = PluginConfig::from_map(&bad_scheme).unwrap();
    let err = cfg.resolve_connection().unwrap_err();
    assert!(err.to_string().contains("http"), "got: {err}");

    let bad_timeout = BTreeMap::from([("requestTimeoutSecs".into(), json!(0))]);
    assert!(PluginConfig::from_map(&bad_timeout).is_err());

    let valid = BTreeMap::from([
        ("boxUrl".into(), json!("https://box.local:8443/base/")),
        ("boxApiKey".into(), json!("key-123")),
        ("defaultRoleId".into(), json!("dev")),
        ("requestTimeoutSecs".into(), json!(15)),
    ]);
    let conn = PluginConfig::from_map(&valid)
        .unwrap()
        .resolve_connection()
        .unwrap();
    assert_eq!(
        conn.ws_events_url.as_str(),
        "wss://box.local:8443/base/ws/events"
    );
    assert_eq!(conn.default_role_id.as_deref(), Some("dev"));
    assert_eq!(conn.request_timeout.as_secs(), 15);
    assert_eq!(conn.connect_timeout.as_secs(), 10);
}
