use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::config::PluginConfig;
use crate::protocol::{PLUGIN_PROTOCOL_VERSION, PluginCapabilities};

const SUPPORTED_OSES: &[&str] = &["windows", "linux", "macos"];
const SUPPORTED_ARCHES: &[&str] = &["x86_64", "aarch64"];
const MAX_STOP_TIMEOUT_MS: u64 = 60_000;

#[derive(Debug, Error)]
pub enum PackagingError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("manifest validation failed: {0}")]
    Manifest(String),
    #[error("ZIP archive error: {0}")]
    Zip(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageReport {
    pub plugin_id: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub binary_entry: String,
    pub zip_path: PathBuf,
    pub sha256: String,
    pub entries: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestDocument {
    protocol_version: u32,
    id: String,
    name: String,
    version: String,
    scheduler_compatibility: String,
    hosting: HostingDoc,
    binaries: Vec<BinaryDoc>,
    #[serde(default)]
    #[allow(dead_code)]
    capabilities: PluginCapabilities,
    upstream_compatibility: UpstreamCompatibilityDoc,
    #[serde(default)]
    config_schema: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamCompatibilityDoc {
    target: String,
    protocol: String,
    verified_version: String,
    tested_range: String,
    policy: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostingDoc {
    resident: bool,
    start: String,
    restart: String,
    stop_timeout_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BinaryDoc {
    os: String,
    arch: String,
    path: String,
}

fn validate_manifest_doc(
    manifest: &ManifestDocument,
    config_map: &BTreeMap<String, Value>,
    host_version: &str,
) -> Result<(), PackagingError> {
    if manifest.protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(PackagingError::Manifest(format!(
            "protocolVersion {} != {PLUGIN_PROTOCOL_VERSION}",
            manifest.protocol_version
        )));
    }
    validate_plugin_id(&manifest.id)?;
    if manifest.name.trim().is_empty() {
        return Err(PackagingError::Manifest("name must not be empty".into()));
    }
    Version::parse(&manifest.version)
        .map_err(|err| PackagingError::Manifest(format!("invalid version: {err}")))?;
    let req = VersionReq::parse(&manifest.scheduler_compatibility).map_err(|err| {
        PackagingError::Manifest(format!(
            "invalid schedulerCompatibility '{}': {err}",
            manifest.scheduler_compatibility
        ))
    })?;
    let host = Version::parse(host_version)
        .map_err(|err| PackagingError::Manifest(format!("invalid host version: {err}")))?;
    if !req.matches(&host) {
        return Err(PackagingError::Manifest(format!(
            "schedulerCompatibility '{}' does not match host '{host_version}'",
            manifest.scheduler_compatibility
        )));
    }
    if !matches!(manifest.hosting.start.as_str(), "boot" | "lazy") {
        return Err(PackagingError::Manifest(format!(
            "invalid hosting.start '{}'",
            manifest.hosting.start
        )));
    }
    if !manifest.hosting.resident && manifest.hosting.start != "lazy" {
        return Err(PackagingError::Manifest(
            "non-resident plugins must use hosting.start = 'lazy'".into(),
        ));
    }
    if !matches!(manifest.hosting.restart.as_str(), "on-failure" | "never") {
        return Err(PackagingError::Manifest(format!(
            "invalid hosting.restart '{}'",
            manifest.hosting.restart
        )));
    }
    if manifest.hosting.stop_timeout_ms == 0
        || manifest.hosting.stop_timeout_ms > MAX_STOP_TIMEOUT_MS
    {
        return Err(PackagingError::Manifest(format!(
            "stopTimeoutMs must be in 1..={MAX_STOP_TIMEOUT_MS}"
        )));
    }
    if manifest.binaries.is_empty() {
        return Err(PackagingError::Manifest(
            "binaries must declare at least one platform entry".into(),
        ));
    }

    let mut seen = HashSet::new();
    for bin in &manifest.binaries {
        if !SUPPORTED_OSES.contains(&bin.os.as_str())
            || !SUPPORTED_ARCHES.contains(&bin.arch.as_str())
        {
            return Err(PackagingError::Manifest(format!(
                "unsupported binary target {}/{}",
                bin.os, bin.arch
            )));
        }
        validate_relative_zip_path(&bin.path)?;
        if !seen.insert((bin.os.as_str(), bin.arch.as_str())) {
            return Err(PackagingError::Manifest(format!(
                "duplicate binary target {}/{}",
                bin.os, bin.arch
            )));
        }
    }

    validate_upstream_compatibility(&manifest.upstream_compatibility)?;
    if let Some(schema) = &manifest.config_schema {
        validate_config_against_schema(config_map, schema)?;
    }
    PluginConfig::from_map(config_map)
        .map_err(|err| PackagingError::Manifest(format!("invalid default config.json: {err}")))?;
    Ok(())
}

fn validate_upstream_compatibility(doc: &UpstreamCompatibilityDoc) -> Result<(), PackagingError> {
    if doc.target.trim().is_empty()
        || doc.protocol.trim().is_empty()
        || doc.verified_version.trim().is_empty()
        || doc.tested_range.trim().is_empty()
    {
        return Err(PackagingError::Manifest(
            "upstreamCompatibility fields target/protocol/verifiedVersion/testedRange must not be empty"
                .into(),
        ));
    }
    if doc.policy != "warn-on-untested" {
        return Err(PackagingError::Manifest(format!(
            "unsupported upstreamCompatibility.policy '{}' (expected 'warn-on-untested')",
            doc.policy
        )));
    }
    Ok(())
}

fn validate_plugin_id(id: &str) -> Result<(), PackagingError> {
    let bytes = id.as_bytes();
    if id.is_empty() || id.len() > 64 || id.contains("..") {
        return Err(PackagingError::Manifest(format!(
            "invalid plugin id '{id}'"
        )));
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(PackagingError::Manifest(format!(
            "plugin id '{id}' must start with [a-z0-9]"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(PackagingError::Manifest(format!(
            "plugin id '{id}' contains disallowed characters"
        )));
    }
    Ok(())
}

fn validate_relative_zip_path(rel: &str) -> Result<String, PackagingError> {
    if rel.trim().is_empty()
        || rel.contains('\0')
        || rel.starts_with(['/', '\\'])
        || rel.ends_with(['/', '\\'])
        || rel.contains('\\')
    {
        return Err(PackagingError::Manifest(format!(
            "invalid relative binary path '{rel}'"
        )));
    }
    if Path::new(rel).components().any(|c| {
        matches!(
            c,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    }) {
        return Err(PackagingError::Manifest(format!(
            "binary path '{rel}' escapes plugin root"
        )));
    }
    let normalized: Vec<&str> = rel.split('/').filter(|s| *s != ".").collect();
    if normalized.is_empty() || normalized.iter().any(|s| s.is_empty() || *s == "..") {
        return Err(PackagingError::Manifest(format!(
            "invalid segments in binary path '{rel}'"
        )));
    }
    Ok(normalized.join("/"))
}

fn validate_config_against_schema(
    config: &BTreeMap<String, Value>,
    schema: &Value,
) -> Result<(), PackagingError> {
    let obj = schema
        .as_object()
        .ok_or_else(|| PackagingError::Manifest("configSchema must be an object".into()))?;
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(PackagingError::Manifest(
            "configSchema top-level type must be 'object'".into(),
        ));
    }
    let props = obj
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            PackagingError::Manifest("configSchema.properties must be an object".into())
        })?;
    if obj.get("additionalProperties") == Some(&Value::Bool(false)) {
        for key in config.keys() {
            if !props.contains_key(key) {
                return Err(PackagingError::Manifest(format!(
                    "config.json contains disallowed property '{key}'"
                )));
            }
        }
    }
    for (field, prop_schema) in props {
        let Some(expected) = prop_schema.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(val) = config.get(field) else {
            continue;
        };
        let ok = match expected {
            "string" => val.is_string(),
            "number" => val.is_number(),
            "integer" => val.is_i64() || val.is_u64(),
            "boolean" => val.is_boolean(),
            "array" => val.is_array(),
            "object" => val.is_object(),
            "null" => val.is_null(),
            _ => false,
        };
        if !ok {
            return Err(PackagingError::Manifest(format!(
                "config.json field '{field}' does not match schema type '{expected}'"
            )));
        }
    }
    Ok(())
}

fn parse_manifest_and_config(
    manifest_raw: &str,
    config_raw: &str,
    manifest_path: &Path,
    config_path: &Path,
    host_version: &str,
) -> Result<(ManifestDocument, BTreeMap<String, Value>), PackagingError> {
    let manifest: ManifestDocument =
        serde_json::from_str(manifest_raw).map_err(|source| PackagingError::Json {
            path: manifest_path.to_path_buf(),
            source,
        })?;
    let config_val: Value =
        serde_json::from_str(config_raw).map_err(|source| PackagingError::Json {
            path: config_path.to_path_buf(),
            source,
        })?;
    let Value::Object(obj) = config_val else {
        return Err(PackagingError::Manifest(
            "config.json must contain a JSON object".into(),
        ));
    };
    let config_map: BTreeMap<String, Value> = obj.into_iter().collect();
    validate_manifest_doc(&manifest, &config_map, host_version)?;
    Ok((manifest, config_map))
}

pub fn validate_plugin_manifest_and_config(
    manifest_path: &Path,
    config_path: &Path,
    host_version: &str,
) -> Result<(), PackagingError> {
    let manifest_raw = fs::read_to_string(manifest_path).map_err(|source| PackagingError::Io {
        path: manifest_path.to_path_buf(),
        source,
    })?;
    let config_raw = fs::read_to_string(config_path).map_err(|source| PackagingError::Io {
        path: config_path.to_path_buf(),
        source,
    })?;
    parse_manifest_and_config(
        &manifest_raw,
        &config_raw,
        manifest_path,
        config_path,
        host_version,
    )?;
    Ok(())
}

pub fn package_release_zip(
    plugin_dir: &Path,
    binary_path: &Path,
    output_zip: &Path,
    target_os: &str,
    target_arch: &str,
) -> Result<PackageReport, PackagingError> {
    let manifest_path = plugin_dir.join("manifest.json");
    let config_path = plugin_dir.join("config.json");
    let manifest_raw = fs::read_to_string(&manifest_path).map_err(|source| PackagingError::Io {
        path: manifest_path.clone(),
        source,
    })?;
    let config_raw = fs::read_to_string(&config_path).map_err(|source| PackagingError::Io {
        path: config_path.clone(),
        source,
    })?;
    let (manifest, _) = parse_manifest_and_config(
        &manifest_raw,
        &config_raw,
        &manifest_path,
        &config_path,
        "0.2.0",
    )?;

    let bin_spec = manifest
        .binaries
        .iter()
        .find(|b| b.os == target_os && b.arch == target_arch)
        .ok_or_else(|| {
            PackagingError::Manifest(format!(
                "manifest.json has no binary target for {target_os}/{target_arch}"
            ))
        })?;
    let binary_entry = validate_relative_zip_path(&bin_spec.path)?;
    let binary_bytes = fs::read(binary_path).map_err(|source| PackagingError::Io {
        path: binary_path.to_path_buf(),
        source,
    })?;
    if binary_bytes.is_empty() {
        return Err(PackagingError::Manifest(format!(
            "binary file {} is empty",
            binary_path.display()
        )));
    }

    if let Some(parent) = output_zip.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| PackagingError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let tmp_zip = output_zip.with_extension("zip.tmp");
    {
        let file = File::create(&tmp_zip).map_err(|source| PackagingError::Io {
            path: tmp_zip.clone(),
            source,
        })?;
        let mut zip = ZipWriter::new(file);
        let text_opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644);
        let bin_opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o755);

        zip.start_file("manifest.json", text_opts)
            .map_err(|e| PackagingError::Zip(e.to_string()))?;
        zip.write_all(manifest_raw.as_bytes())
            .map_err(|source| PackagingError::Io {
                path: tmp_zip.clone(),
                source,
            })?;

        zip.start_file("config.json", text_opts)
            .map_err(|e| PackagingError::Zip(e.to_string()))?;
        zip.write_all(config_raw.as_bytes())
            .map_err(|source| PackagingError::Io {
                path: tmp_zip.clone(),
                source,
            })?;

        zip.start_file(&binary_entry, bin_opts)
            .map_err(|e| PackagingError::Zip(e.to_string()))?;
        zip.write_all(&binary_bytes)
            .map_err(|source| PackagingError::Io {
                path: tmp_zip.clone(),
                source,
            })?;

        zip.finish()
            .map_err(|e| PackagingError::Zip(e.to_string()))?;
    }

    if output_zip.exists() {
        fs::remove_file(output_zip).map_err(|source| PackagingError::Io {
            path: output_zip.to_path_buf(),
            source,
        })?;
    }
    fs::rename(&tmp_zip, output_zip).map_err(|source| PackagingError::Io {
        path: output_zip.to_path_buf(),
        source,
    })?;

    let sha256 = compute_sha256(output_zip)?;
    Ok(PackageReport {
        plugin_id: manifest.id,
        version: manifest.version,
        os: target_os.to_string(),
        arch: target_arch.to_string(),
        binary_entry: binary_entry.clone(),
        zip_path: output_zip.to_path_buf(),
        sha256,
        entries: vec!["manifest.json".into(), "config.json".into(), binary_entry],
    })
}

pub fn verify_release_zip(
    zip_path: &Path,
    expected_os: &str,
    expected_arch: &str,
    host_version: &str,
) -> Result<PackageReport, PackagingError> {
    let file = File::open(zip_path).map_err(|source| PackagingError::Io {
        path: zip_path.to_path_buf(),
        source,
    })?;
    let mut archive = ZipArchive::new(file).map_err(|e| PackagingError::Zip(e.to_string()))?;

    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| PackagingError::Zip(e.to_string()))?;
        entries.push(entry.name().to_string());
    }

    let manifest_raw = read_zip_text(&mut archive, "manifest.json")?;
    let config_raw = read_zip_text(&mut archive, "config.json")?;
    let (manifest, _) = parse_manifest_and_config(
        &manifest_raw,
        &config_raw,
        Path::new("manifest.json"),
        Path::new("config.json"),
        host_version,
    )?;

    let bin_spec = manifest
        .binaries
        .iter()
        .find(|b| b.os == expected_os && b.arch == expected_arch)
        .ok_or_else(|| {
            PackagingError::Manifest(format!(
                "manifest inside ZIP has no binary for {expected_os}/{expected_arch}"
            ))
        })?;
    let binary_entry = validate_relative_zip_path(&bin_spec.path)?;
    {
        let bin_file = archive
            .by_name(&binary_entry)
            .map_err(|_| PackagingError::Zip(format!("missing binary entry '{binary_entry}'")))?;
        if bin_file.size() == 0 {
            return Err(PackagingError::Zip(format!(
                "binary entry '{binary_entry}' is empty"
            )));
        }
    }

    let sha256 = compute_sha256(zip_path)?;
    Ok(PackageReport {
        plugin_id: manifest.id,
        version: manifest.version,
        os: expected_os.to_string(),
        arch: expected_arch.to_string(),
        binary_entry,
        zip_path: zip_path.to_path_buf(),
        sha256,
        entries,
    })
}

fn read_zip_text(archive: &mut ZipArchive<File>, name: &str) -> Result<String, PackagingError> {
    let mut file = archive
        .by_name(name)
        .map_err(|_| PackagingError::Zip(format!("missing required entry '{name}'")))?;
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|source| PackagingError::Io {
            path: PathBuf::from(name),
            source,
        })?;
    Ok(content)
}

fn compute_sha256(path: &Path) -> Result<String, PackagingError> {
    let mut file = File::open(path).map_err(|source| PackagingError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf).map_err(|source| PackagingError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn crate_manifest_and_config_are_valid_for_scheduler_0_2_0() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        validate_plugin_manifest_and_config(
            &dir.join("manifest.json"),
            &dir.join("config.json"),
            "0.2.0",
        )
        .unwrap();

        let raw = fs::read_to_string(dir.join("manifest.json")).unwrap();
        let doc: Value = serde_json::from_str(&raw).unwrap();
        let compat = &doc["upstreamCompatibility"];
        assert_eq!(compat["target"], crate::compat::UPSTREAM_TARGET);
        assert_eq!(compat["protocol"], crate::compat::UPSTREAM_PROTOCOL);
        assert_eq!(
            compat["verifiedVersion"],
            crate::compat::UPSTREAM_VERIFIED_VERSION
        );
        assert_eq!(compat["testedRange"], crate::compat::UPSTREAM_TESTED_RANGE);
        assert_eq!(compat["policy"], crate::compat::UPSTREAM_COMPAT_POLICY);
    }

    #[test]
    fn packages_and_verifies_release_zip() {
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = tempdir().unwrap();
        let fake_bin = tmp.path().join("eucli-plugin-generic-acp.exe");
        std::fs::write(&fake_bin, b"binary-payload").unwrap();
        let out_zip = tmp.path().join("generic-acp-test.zip");

        let report =
            package_release_zip(crate_dir, &fake_bin, &out_zip, "windows", "x86_64").unwrap();
        assert_eq!(report.plugin_id, "generic-acp");
        assert_eq!(report.version, "0.1.1");
        assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(report.binary_entry, "bin/eucli-plugin-generic-acp.exe");
        assert_eq!(report.sha256.len(), 64);

        let verified = verify_release_zip(&out_zip, "windows", "x86_64", "0.2.0").unwrap();
        assert_eq!(verified.sha256, report.sha256);
        assert!(verified.entries.contains(&"manifest.json".to_string()));
        assert!(verified.entries.contains(&"config.json".to_string()));
        assert!(
            verified
                .entries
                .contains(&"bin/eucli-plugin-generic-acp.exe".to_string())
        );
    }
}
