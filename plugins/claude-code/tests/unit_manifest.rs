use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use eucli_plugin_claude_code::compat::{
    TESTED_UPSTREAM_RANGE, UPSTREAM_COMPAT_POLICY, UPSTREAM_PROTOCOL, UPSTREAM_TARGET,
    VERIFIED_UPSTREAM_VERSION,
};
use eucli_plugin_claude_code::config::PluginConfig;
use eucli_plugin_claude_code::protocol::{PLUGIN_PROTOCOL_VERSION, PluginCapabilities};
use serde_json::Value;

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn manifest_json_matches_central_protocol_v1_contract() {
    let raw = fs::read_to_string(crate_root().join("manifest.json")).expect("read manifest.json");
    let manifest: Value = serde_json::from_str(&raw).expect("parse manifest.json");

    assert_eq!(
        manifest["protocolVersion"].as_u64(),
        Some(u64::from(PLUGIN_PROTOCOL_VERSION))
    );
    assert_eq!(manifest["id"].as_str(), Some("claude-code"));
    assert_eq!(
        manifest["name"].as_str(),
        Some("Claude Code Native Stream-JSON Plugin")
    );
    assert_eq!(
        manifest["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        manifest["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        manifest["schedulerCompatibility"].as_str(),
        Some(">=0.2.0, <1.0.0")
    );

    let upstream = &manifest["upstreamCompatibility"];
    assert_eq!(upstream["target"].as_str(), Some(UPSTREAM_TARGET));
    assert_eq!(upstream["protocol"].as_str(), Some(UPSTREAM_PROTOCOL));
    assert_eq!(
        upstream["verifiedVersion"].as_str(),
        Some(VERIFIED_UPSTREAM_VERSION)
    );
    assert_eq!(
        upstream["testedRange"].as_str(),
        Some(TESTED_UPSTREAM_RANGE)
    );
    assert_eq!(upstream["policy"].as_str(), Some(UPSTREAM_COMPAT_POLICY));

    let hosting = &manifest["hosting"];
    assert_eq!(hosting["resident"].as_bool(), Some(true));
    assert_eq!(hosting["start"].as_str(), Some("lazy"));
    assert_eq!(hosting["restart"].as_str(), Some("on-failure"));
    assert_eq!(hosting["stopTimeoutMs"].as_u64(), Some(5000));

    let binaries = manifest["binaries"].as_array().expect("binaries array");
    assert_eq!(binaries.len(), 6);
    for (os, arch, expected_path) in [
        ("windows", "x86_64", "bin/eucli-plugin-claude-code.exe"),
        ("windows", "aarch64", "bin/eucli-plugin-claude-code.exe"),
        ("linux", "x86_64", "bin/eucli-plugin-claude-code"),
        ("linux", "aarch64", "bin/eucli-plugin-claude-code"),
        ("macos", "x86_64", "bin/eucli-plugin-claude-code"),
        ("macos", "aarch64", "bin/eucli-plugin-claude-code"),
    ] {
        assert!(
            binaries.iter().any(|b| {
                b["os"].as_str() == Some(os)
                    && b["arch"].as_str() == Some(arch)
                    && b["path"].as_str() == Some(expected_path)
            }),
            "missing binary spec for {os}/{arch}"
        );
    }

    let caps: PluginCapabilities =
        serde_json::from_value(manifest["capabilities"].clone()).expect("parse capabilities");
    assert_eq!(caps, PluginCapabilities::claude_code());

    let schema = &manifest["configSchema"];
    assert_eq!(schema["type"].as_str(), Some("object"));
    assert_eq!(schema["additionalProperties"].as_bool(), Some(false));
    let props = schema["properties"].as_object().expect("schema properties");
    for required_prop in [
        "command",
        "extraArgs",
        "defaultModel",
        "defaultEffort",
        "permissionMode",
        "addDirs",
        "allowedTools",
        "disallowedTools",
        "dangerouslySkipPermissions",
        "forwardSubagentText",
        "appendSystemPrompt",
        "env",
    ] {
        assert!(
            props.contains_key(required_prop),
            "missing schema property {required_prop}"
        );
    }
}

#[test]
fn config_json_validates_against_manifest_schema_and_parses_cleanly() {
    let manifest_raw =
        fs::read_to_string(crate_root().join("manifest.json")).expect("read manifest.json");
    let manifest: Value = serde_json::from_str(&manifest_raw).expect("parse manifest.json");
    let props = manifest["configSchema"]["properties"]
        .as_object()
        .expect("schema properties");

    let cfg_raw = fs::read_to_string(crate_root().join("config.json")).expect("read config.json");
    let cfg_val: Value = serde_json::from_str(&cfg_raw).expect("parse config.json");
    let cfg_obj = cfg_val.as_object().expect("config.json must be an object");

    for key in cfg_obj.keys() {
        assert!(
            props.contains_key(key),
            "config.json has undeclared property {key}"
        );
    }
    for key in props.keys() {
        assert!(
            cfg_obj.contains_key(key),
            "config.json missing default for {key}"
        );
    }

    let map: BTreeMap<String, Value> = cfg_obj
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let parsed = PluginConfig::from_map(&map).expect("parse default config.json");
    assert_eq!(parsed.command, "claude");
    assert_eq!(parsed.permission_mode, "default");
    assert!(!parsed.dangerously_skip_permissions);
    assert!(!parsed.forward_subagent_text);
    assert!(parsed.extra_args.is_empty());
    assert!(parsed.env.is_empty());
}
