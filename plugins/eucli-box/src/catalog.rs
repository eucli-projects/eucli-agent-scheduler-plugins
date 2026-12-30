use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::box_client::BoxClient;
use crate::box_types::{
    BoxCapabilities, BoxCapabilityOption, BoxModelCoordinate, BoxModelGroup, BoxProvider,
    BoxRoleSummary, BoxUpdateSessionSettingsRequest, BoxWorkspace,
};
use crate::protocol::{WireOptionChoice, WireOptionDescriptor};

pub const OPTION_ID_ROLE: &str = "role";
pub const OPTION_ID_MODEL: &str = "model";
pub const OPTION_ID_THOUGHT_LEVEL: &str = "thought_level";
pub const OPTION_ID_PERMISSION_MODE: &str = "permission_mode";
pub const MODEL_VALUE_DEFAULT: &str = "default";

const DEFAULT_THOUGHT_LEVEL: &str = "medium";
const DEFAULT_PERMISSION_MODE: &str = "standard";

const META_REASONING_EFFORT: &str = "reasoningEffort";
const META_PERMISSION_MODE: &str = "permissionMode";
const META_MODEL_KIND: &str = "modelOverride.kind";
const META_MODEL_PROVIDER_ID: &str = "modelOverride.providerId";
const META_MODEL_GROUP_ID: &str = "modelOverride.groupId";
const META_MODEL_ID: &str = "modelOverride.modelId";

const MODEL_KIND_PROVIDER: &str = "provider";
const MODEL_KIND_GROUP: &str = "model_group";

const CANONICAL_THOUGHT_LEVELS: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];

const CANONICAL_PERMISSION_MODES: &[(&str, &str)] = &[
    ("strict", "Strict"),
    ("standard", "Standard"),
    ("auto", "Auto"),
];

#[derive(Debug, Clone)]
pub struct BoxCatalogSnapshot {
    pub roles: Vec<BoxRoleSummary>,
    pub model_groups: Vec<BoxModelGroup>,
    pub providers: Vec<BoxProvider>,
    pub capabilities: BoxCapabilities,
    pub upstream_version: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedSessionOptions {
    pub role_id: String,
    pub explicit_role: bool,
    pub model_value: String,
    pub model_override: Option<BoxModelCoordinate>,
    pub explicit_model: bool,
    pub thought_level: Option<String>,
    pub permission_mode: Option<String>,
}

pub async fn fetch_catalog(client: &BoxClient) -> Result<BoxCatalogSnapshot, String> {
    let (roles, model_groups, provider_summaries, (capabilities, upstream_version)) =
        tokio::try_join!(
            client.list_roles(),
            client.load_model_groups(),
            client.list_providers(),
            client.load_capabilities_with_version(),
        )
        .map_err(|err| format!("failed to query eucli-box catalog: {err}"))?;

    let mut providers = Vec::with_capacity(provider_summaries.len());
    for summary in provider_summaries {
        match client.load_provider(&summary.id).await {
            Ok(provider) => providers.push(provider),
            Err(err) if err.is_not_found() => continue,
            Err(err) => {
                return Err(format!(
                    "failed to load eucli-box provider '{}': {err}",
                    summary.id
                ));
            }
        }
    }

    Ok(BoxCatalogSnapshot {
        roles,
        model_groups,
        providers,
        capabilities,
        upstream_version,
    })
}

pub async fn match_workspace_by_cwd(
    client: &BoxClient,
    cwd: &str,
) -> Result<Option<BoxWorkspace>, String> {
    let cleaned_cwd = normalize_comparable_path(cwd);
    if cleaned_cwd.as_os_str().is_empty() {
        return Ok(None);
    }

    let summaries = client
        .list_workspaces()
        .await
        .map_err(|err| format!("failed to list eucli-box workspaces: {err}"))?;

    let mut best: Option<(usize, BoxWorkspace)> = None;
    for summary in summaries {
        let workspace = match client.load_workspace(&summary.id).await {
            Ok(ws) => ws,
            Err(err) if err.is_not_found() => continue,
            Err(err) => {
                return Err(format!(
                    "failed to load eucli-box workspace '{}': {err}",
                    summary.id
                ));
            }
        };
        if let Some(score) = longest_directory_match(&workspace, &cleaned_cwd)
            && best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, workspace));
        }
    }
    Ok(best.map(|(_, ws)| ws))
}

pub fn resolve_default_role_id(
    roles: &[BoxRoleSummary],
    workspace: Option<&BoxWorkspace>,
    config_default_role: Option<&str>,
) -> Result<String, String> {
    if roles.is_empty() {
        return Err("no roles are configured in eucli-box".into());
    }
    if let Some(configured) = config_default_role.map(str::trim).filter(|s| !s.is_empty()) {
        if roles.iter().any(|r| r.id == configured) {
            return Ok(configured.to_string());
        }
        return Err(format!(
            "configured defaultRoleId '{configured}' does not exist in eucli-box"
        ));
    }
    if let Some(ws) = workspace {
        for role_id in &ws.registered_role_ids {
            if roles.iter().any(|r| r.id == *role_id) {
                return Ok(role_id.clone());
            }
        }
    }
    Ok(roles[0].id.clone())
}

pub fn build_option_descriptors(
    snapshot: &BoxCatalogSnapshot,
    default_role_id: Option<&str>,
    current_role_id: Option<&str>,
    session_metadata: &BTreeMap<String, String>,
) -> Vec<WireOptionDescriptor> {
    let role_choices: Vec<WireOptionChoice> = snapshot
        .roles
        .iter()
        .map(|role| WireOptionChoice {
            value: role.id.clone(),
            label: if role.name.trim().is_empty() {
                role.id.clone()
            } else {
                role.name.clone()
            },
            description: None,
        })
        .collect();

    let role_default = default_role_id.map(|id| json!(id));
    let role_current = current_role_id.or(default_role_id).map(|id| json!(id));

    let model_choices = build_model_choices(snapshot);
    let current_model = current_model_value(session_metadata);

    let thought_choices = build_capability_choices(
        &snapshot.capabilities.reasoning_efforts,
        CANONICAL_THOUGHT_LEVELS,
    );
    let current_thought = session_metadata
        .get(META_REASONING_EFFORT)
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_THOUGHT_LEVEL);

    let permission_choices = build_capability_choices(
        &snapshot.capabilities.permission_modes,
        CANONICAL_PERMISSION_MODES,
    );
    let current_permission = session_metadata
        .get(META_PERMISSION_MODE)
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_PERMISSION_MODE);

    vec![
        WireOptionDescriptor {
            id: OPTION_ID_ROLE.into(),
            name: "Role".into(),
            description: Some("Active eucli-box role".into()),
            category: "mode".into(),
            option_type: "select".into(),
            choices: role_choices,
            default_value: role_default,
            current_value: role_current,
        },
        WireOptionDescriptor {
            id: OPTION_ID_MODEL.into(),
            name: "Model".into(),
            description: Some("Model or model group override".into()),
            category: "model".into(),
            option_type: "select".into(),
            choices: model_choices,
            default_value: Some(json!(MODEL_VALUE_DEFAULT)),
            current_value: Some(json!(current_model)),
        },
        WireOptionDescriptor {
            id: OPTION_ID_THOUGHT_LEVEL.into(),
            name: "Thought Level".into(),
            description: Some("Reasoning effort level".into()),
            category: "effort".into(),
            option_type: "select".into(),
            choices: thought_choices,
            default_value: Some(json!(DEFAULT_THOUGHT_LEVEL)),
            current_value: Some(json!(current_thought)),
        },
        WireOptionDescriptor {
            id: OPTION_ID_PERMISSION_MODE.into(),
            name: "Permission Mode".into(),
            description: Some("eucli-box session tool permission policy".into()),
            category: "other".into(),
            option_type: "select".into(),
            choices: permission_choices,
            default_value: Some(json!(DEFAULT_PERMISSION_MODE)),
            current_value: Some(json!(current_permission)),
        },
    ]
}

pub fn applied_options_from_session(
    role_id: &str,
    metadata: &BTreeMap<String, String>,
) -> BTreeMap<String, Value> {
    let thought = metadata
        .get(META_REASONING_EFFORT)
        .filter(|v| !v.trim().is_empty())
        .map(String::as_str)
        .unwrap_or(DEFAULT_THOUGHT_LEVEL);
    let permission = metadata
        .get(META_PERMISSION_MODE)
        .filter(|v| !v.trim().is_empty())
        .map(String::as_str)
        .unwrap_or(DEFAULT_PERMISSION_MODE);
    BTreeMap::from([
        (OPTION_ID_ROLE.into(), json!(role_id)),
        (OPTION_ID_MODEL.into(), json!(current_model_value(metadata))),
        (OPTION_ID_THOUGHT_LEVEL.into(), json!(thought)),
        (OPTION_ID_PERMISSION_MODE.into(), json!(permission)),
    ])
}

pub fn resolve_requested_options(
    snapshot: &BoxCatalogSnapshot,
    workspace: Option<&BoxWorkspace>,
    config_default_role: Option<&str>,
    requested: &BTreeMap<String, Value>,
) -> Result<ResolvedSessionOptions, String> {
    let requested_role = extract_string_option(requested, &[OPTION_ID_ROLE, "mode"])?;
    let (role_id, explicit_role) = match requested_role {
        Some(role) => {
            if !snapshot.roles.iter().any(|r| r.id == role) {
                return Err(format!("eucli-box role '{role}' does not exist"));
            }
            (role, true)
        }
        None => (
            resolve_default_role_id(&snapshot.roles, workspace, config_default_role)?,
            false,
        ),
    };

    let (model_value, model_override, explicit_model) =
        match extract_string_option(requested, &[OPTION_ID_MODEL])? {
            Some(raw) => {
                let parsed = parse_model_choice_value(&raw, snapshot)?;
                (raw, parsed, true)
            }
            None => (MODEL_VALUE_DEFAULT.into(), None, false),
        };

    let thought_level = match extract_string_option(
        requested,
        &[OPTION_ID_THOUGHT_LEVEL, "effort"],
    )? {
        Some(raw) => {
            let valid = CANONICAL_THOUGHT_LEVELS
                .iter()
                .any(|(code, _)| *code == raw);
            if !valid {
                return Err(format!(
                    "invalid thought_level '{raw}' (expected one of: auto, low, medium, high, xhigh, max)"
                ));
            }
            Some(raw)
        }
        None => None,
    };

    let permission_mode = match extract_string_option(requested, &[OPTION_ID_PERMISSION_MODE])? {
        Some(raw) => {
            let valid = CANONICAL_PERMISSION_MODES
                .iter()
                .any(|(code, _)| *code == raw);
            if !valid {
                return Err(format!(
                    "invalid permission_mode '{raw}' (expected one of: strict, standard, auto)"
                ));
            }
            Some(raw)
        }
        None => None,
    };

    Ok(ResolvedSessionOptions {
        role_id,
        explicit_role,
        model_value,
        model_override,
        explicit_model,
        thought_level,
        permission_mode,
    })
}

#[derive(Debug, Clone)]
pub struct ResolvedSessionUpdate {
    pub patch: BoxUpdateSessionSettingsRequest,
    pub has_settings_patch: bool,
    pub applied_options: BTreeMap<String, Value>,
}

pub fn resolve_session_update_options(
    snapshot: &BoxCatalogSnapshot,
    current_role_id: &str,
    requested: &BTreeMap<String, Value>,
) -> Result<ResolvedSessionUpdate, String> {
    let mut patch = BoxUpdateSessionSettingsRequest {
        stream_enabled: Some(true),
        ..BoxUpdateSessionSettingsRequest::default()
    };
    let mut has_settings_patch = false;
    let mut applied_options = BTreeMap::new();
    let mut seen_thought: Option<String> = None;

    for (key, value) in requested {
        let raw = value
            .as_str()
            .ok_or_else(|| format!("session option '{key}' must be a string"))?
            .trim()
            .to_string();
        if raw.is_empty() {
            return Err(format!("session option '{key}' must not be empty"));
        }
        match key.as_str() {
            OPTION_ID_ROLE | "mode" => {
                if raw != current_role_id {
                    return Err("option 'role' cannot be changed mid-session in eucli-box".into());
                }
            }
            OPTION_ID_MODEL => {
                let parsed = parse_model_choice_value(&raw, snapshot)?;
                patch.model_override = Some(parsed.unwrap_or(BoxModelCoordinate {
                    kind: String::new(),
                    group_id: String::new(),
                    provider_id: String::new(),
                    provider_name: String::new(),
                    model_id: String::new(),
                }));
                has_settings_patch = true;
            }
            OPTION_ID_THOUGHT_LEVEL | "effort" => {
                let valid = CANONICAL_THOUGHT_LEVELS
                    .iter()
                    .any(|(code, _)| *code == raw);
                if !valid {
                    return Err(format!(
                        "invalid thought_level '{raw}' (expected one of: auto, low, medium, high, xhigh, max)"
                    ));
                }
                if let Some(prev) = &seen_thought
                    && prev != &raw
                {
                    return Err("conflicting values for 'thought_level' and 'effort'".into());
                }
                seen_thought = Some(raw.clone());
                patch.reasoning_effort = Some(raw.clone());
                has_settings_patch = true;
            }
            OPTION_ID_PERMISSION_MODE => {
                let valid = CANONICAL_PERMISSION_MODES
                    .iter()
                    .any(|(code, _)| *code == raw);
                if !valid {
                    return Err(format!(
                        "invalid permission_mode '{raw}' (expected one of: strict, standard, auto)"
                    ));
                }
                patch.permission_mode = Some(raw.clone());
                has_settings_patch = true;
            }
            other => {
                return Err(format!(
                    "unsupported session option '{other}' for eucli-box"
                ));
            }
        }
        applied_options.insert(key.clone(), Value::String(raw));
    }

    Ok(ResolvedSessionUpdate {
        patch,
        has_settings_patch,
        applied_options,
    })
}

pub fn parse_model_choice_value(
    value: &str,
    snapshot: &BoxCatalogSnapshot,
) -> Result<Option<BoxModelCoordinate>, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == MODEL_VALUE_DEFAULT {
        return Ok(None);
    }
    if let Some(rest) = trimmed.strip_prefix("group/") {
        let Some((group_id, model_id)) = rest.split_once('/') else {
            return Err(format!(
                "invalid model override '{trimmed}': expected group/<groupId>/<modelId>"
            ));
        };
        let exists = snapshot
            .model_groups
            .iter()
            .any(|g| g.id == group_id && g.models.iter().any(|m| m.id == model_id));
        if !exists {
            return Err(format!(
                "model group choice '{trimmed}' was not found in eucli-box"
            ));
        }
        return Ok(Some(BoxModelCoordinate {
            kind: MODEL_KIND_GROUP.into(),
            group_id: group_id.into(),
            provider_id: String::new(),
            provider_name: String::new(),
            model_id: model_id.into(),
        }));
    }
    if let Some(rest) = trimmed.strip_prefix("provider/") {
        let Some((provider_id, model_id)) = rest.split_once('/') else {
            return Err(format!(
                "invalid model override '{trimmed}': expected provider/<providerId>/<modelId>"
            ));
        };
        let provider = snapshot
            .providers
            .iter()
            .find(|p| p.id == provider_id && p.registered_models.iter().any(|m| m.id == model_id))
            .ok_or_else(|| {
                format!("provider model choice '{trimmed}' was not found in eucli-box")
            })?;
        return Ok(Some(BoxModelCoordinate {
            kind: MODEL_KIND_PROVIDER.into(),
            group_id: String::new(),
            provider_id: provider.id.clone(),
            provider_name: provider.name.clone(),
            model_id: model_id.into(),
        }));
    }
    Err(format!(
        "invalid model choice '{trimmed}': expected 'default', 'group/<groupId>/<modelId>', \
         or 'provider/<providerId>/<modelId>'"
    ))
}

pub fn model_override_from_metadata(
    metadata: &BTreeMap<String, String>,
) -> Option<BoxModelCoordinate> {
    let model_id = metadata.get(META_MODEL_ID)?.trim();
    if model_id.is_empty() {
        return None;
    }
    let kind = metadata
        .get(META_MODEL_KIND)
        .map(String::as_str)
        .unwrap_or("")
        .trim();
    let group_id = metadata
        .get(META_MODEL_GROUP_ID)
        .map(String::as_str)
        .unwrap_or("")
        .trim();
    let provider_id = metadata
        .get(META_MODEL_PROVIDER_ID)
        .map(String::as_str)
        .unwrap_or("")
        .trim();

    if kind == MODEL_KIND_GROUP || !group_id.is_empty() {
        if group_id.is_empty() {
            return None;
        }
        return Some(BoxModelCoordinate {
            kind: MODEL_KIND_GROUP.into(),
            group_id: group_id.into(),
            provider_id: String::new(),
            provider_name: String::new(),
            model_id: model_id.into(),
        });
    }
    if provider_id.is_empty() {
        return None;
    }
    Some(BoxModelCoordinate {
        kind: MODEL_KIND_PROVIDER.into(),
        group_id: String::new(),
        provider_id: provider_id.into(),
        provider_name: String::new(),
        model_id: model_id.into(),
    })
}

fn current_model_value(metadata: &BTreeMap<String, String>) -> String {
    match model_override_from_metadata(metadata) {
        Some(coord) if coord.kind == MODEL_KIND_GROUP => {
            format!("group/{}/{}", coord.group_id, coord.model_id)
        }
        Some(coord) => format!("provider/{}/{}", coord.provider_id, coord.model_id),
        None => MODEL_VALUE_DEFAULT.into(),
    }
}

fn build_model_choices(snapshot: &BoxCatalogSnapshot) -> Vec<WireOptionChoice> {
    let mut choices = vec![WireOptionChoice {
        value: MODEL_VALUE_DEFAULT.into(),
        label: "Role Default".into(),
        description: Some("Use the role's configured default model".into()),
    }];
    for group in &snapshot.model_groups {
        for model in &group.models {
            let label = if group.name.trim().is_empty() {
                model.id.clone()
            } else {
                format!("{} / {}", group.name.trim(), model.id)
            };
            choices.push(WireOptionChoice {
                value: format!("group/{}/{}", group.id, model.id),
                label,
                description: Some(format!("Model group '{}'", group.id)),
            });
        }
    }
    for provider in &snapshot.providers {
        for reg in &provider.registered_models {
            let label = if provider.name.trim().is_empty() {
                reg.id.clone()
            } else {
                format!("{} / {}", provider.name.trim(), reg.id)
            };
            choices.push(WireOptionChoice {
                value: format!("provider/{}/{}", provider.id, reg.id),
                label,
                description: Some(format!("Provider '{}'", provider.id)),
            });
        }
    }
    choices
}

fn build_capability_choices(
    server_options: &[BoxCapabilityOption],
    fallback: &[(&str, &str)],
) -> Vec<WireOptionChoice> {
    if !server_options.is_empty() {
        return server_options
            .iter()
            .map(|opt| WireOptionChoice {
                value: opt.value.clone(),
                label: if opt.label.trim().is_empty() {
                    opt.value.clone()
                } else {
                    opt.label.clone()
                },
                description: if opt.description.trim().is_empty() {
                    None
                } else {
                    Some(opt.description.clone())
                },
            })
            .collect();
    }
    fallback
        .iter()
        .map(|(value, label)| WireOptionChoice {
            value: (*value).into(),
            label: (*label).into(),
            description: None,
        })
        .collect()
}

fn extract_string_option(
    requested: &BTreeMap<String, Value>,
    keys: &[&str],
) -> Result<Option<String>, String> {
    for key in keys {
        let Some(val) = requested.get(*key) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let s = val
            .as_str()
            .ok_or_else(|| format!("session option '{key}' must be a string"))?;
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_string()));
        }
    }
    Ok(None)
}

fn longest_directory_match(workspace: &BoxWorkspace, target_cwd: &Path) -> Option<usize> {
    let mut best: Option<usize> = None;
    for dir in &workspace.directories {
        let root = normalize_comparable_path(&dir.path);
        if root.as_os_str().is_empty() {
            continue;
        }
        if path_within_root(&root, target_cwd) {
            let score = root.as_os_str().len();
            if best.is_none_or(|b| score > b) {
                best = Some(score);
            }
        }
    }
    best
}

fn normalize_comparable_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }
    let path = Path::new(trimmed);
    if let Ok(canon) = fs::canonicalize(path) {
        return strip_windows_verbatim_prefix(canon);
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
        {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn path_within_root(root: &Path, target: &Path) -> bool {
    let root_parts = normalized_components(root);
    let target_parts = normalized_components(target);
    if root_parts.is_empty() || target_parts.len() < root_parts.len() {
        return false;
    }
    target_parts
        .iter()
        .zip(root_parts.iter())
        .all(|(t, r)| t == r)
}

fn normalized_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| {
            let part = c.as_os_str().to_string_lossy().to_string();
            if cfg!(windows) {
                part.to_ascii_lowercase()
            } else {
                part
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_within_root_respects_directory_boundaries() {
        assert!(path_within_root(
            Path::new("/work/repo"),
            Path::new("/work/repo")
        ));
        assert!(path_within_root(
            Path::new("/work/repo"),
            Path::new("/work/repo/sub")
        ));
        assert!(!path_within_root(
            Path::new("/work/repo"),
            Path::new("/work/repo-other")
        ));
    }
}
