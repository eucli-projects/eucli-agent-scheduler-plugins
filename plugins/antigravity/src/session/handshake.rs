use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp::{ACP_HANDSHAKE_TIMEOUT, AcpChannels, AcpRpc};
use crate::acp_host::AcpHost;
use crate::mapper::{self, AcpConfigOption, OptionDispatchKind};
use crate::protocol::{PluginEnvelope, PluginMessage, SessionOpenMode, WireEventBody};
use crate::session::SessionLaunch;

pub(super) struct SessionRuntimeSettings {
    pub sandbox_active: bool,
    pub auto_review_active: bool,
    pub auto_review_meta: Option<bool>,
    pub system_prompt_append: Option<String>,
}

pub(super) fn extract_runtime_settings(
    launch: &SessionLaunch,
) -> Result<SessionRuntimeSettings, String> {
    let sandbox_active = match launch.options.get("sandbox") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("session option 'sandbox' must be a boolean".to_string()),
        None => launch.plugin_config.sandbox,
    };
    let (auto_review_active, auto_review_meta) = match launch.options.get("auto_review") {
        Some(Value::Bool(flag)) => (*flag, Some(*flag)),
        Some(_) => return Err("session option 'auto_review' must be a boolean".to_string()),
        None => (
            launch.plugin_config.auto_review,
            launch.plugin_config.auto_review.then_some(true),
        ),
    };
    let system_prompt_append = match launch.options.get("systemPromptAppend") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => return Err("session option 'systemPromptAppend' must be a string".to_string()),
        None => launch.plugin_config.system_prompt_append.clone(),
    };

    Ok(SessionRuntimeSettings {
        sandbox_active,
        auto_review_active,
        auto_review_meta,
        system_prompt_append,
    })
}

pub(super) fn validate_launch_preconditions(
    launch: &SessionLaunch,
) -> Result<SessionRuntimeSettings, String> {
    if launch.mode == SessionOpenMode::Resume {
        let valid_ext = launch
            .external_session_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !valid_ext {
            return Err(
                "session_open mode 'resume' requires a non-empty externalSessionId".to_string(),
            );
        }
    }
    extract_runtime_settings(launch)
}

pub(super) struct HandshakeResult {
    pub acp_session_id: String,
    pub options: Vec<AcpConfigOption>,
    pub applied_options: BTreeMap<String, Value>,
    pub compat_warning: Option<String>,
}

pub(super) async fn open_session_on_host(
    host: &Arc<AcpHost>,
    launch: &SessionLaunch,
    settings: &SessionRuntimeSettings,
    outbound: &mpsc::UnboundedSender<PluginEnvelope>,
) -> Result<(HandshakeResult, AcpChannels), String> {
    let (acp_session_id, open_res) = open_or_resume_session(&host.rpc, launch).await?;
    let channels = host.register_route(acp_session_id.clone());
    let mut acp_options = mapper::parse_acp_options(&open_res);
    let applied_options = match apply_initial_options(
        &host.rpc,
        &acp_session_id,
        launch,
        settings,
        &mut acp_options,
        outbound,
    )
    .await
    {
        Ok(applied) => applied,
        Err(err) => {
            host.unregister_route(&acp_session_id);
            return Err(err);
        }
    };

    Ok((
        HandshakeResult {
            acp_session_id,
            options: acp_options,
            applied_options,
            compat_warning: host.compat_warning.clone(),
        },
        channels,
    ))
}

async fn open_or_resume_session(
    rpc: &AcpRpc,
    launch: &SessionLaunch,
) -> Result<(String, Value), String> {
    let cwd = launch.cwd.display().to_string();
    match launch.mode {
        SessionOpenMode::New => {
            let res = rpc
                .request_bounded(
                    "session/new",
                    json!({ "cwd": cwd, "mcpServers": [] }),
                    ACP_HANDSHAKE_TIMEOUT,
                )
                .await
                .map_err(|err| err.to_string())?;
            let sid = res
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Antigravity session/new did not return a sessionId".to_string())?
                .to_string();
            Ok((sid, res))
        }
        SessionOpenMode::Resume => {
            let ext = launch
                .external_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "session_open mode 'resume' requires a non-empty externalSessionId".to_string()
                })?
                .to_string();
            let params = json!({ "sessionId": ext, "cwd": cwd, "mcpServers": [] });
            let res = match rpc
                .request_bounded("session/resume", params.clone(), ACP_HANDSHAKE_TIMEOUT)
                .await
            {
                Ok(val) => val,
                Err(err) if err.is_method_not_found() => rpc
                    .request_bounded("session/load", params, ACP_HANDSHAKE_TIMEOUT)
                    .await
                    .map_err(|load_err| load_err.to_string())?,
                Err(err) => return Err(err.to_string()),
            };
            let sid = res
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or(ext);
            Ok((sid, res))
        }
    }
}

struct OptionApplyContext<'a> {
    rpc: &'a AcpRpc,
    acp_session_id: &'a str,
    session_id: &'a str,
    outbound: &'a mpsc::UnboundedSender<PluginEnvelope>,
}

async fn apply_initial_options(
    rpc: &AcpRpc,
    acp_session_id: &str,
    launch: &SessionLaunch,
    settings: &SessionRuntimeSettings,
    acp_options: &mut Vec<AcpConfigOption>,
    outbound: &mpsc::UnboundedSender<PluginEnvelope>,
) -> Result<BTreeMap<String, Value>, String> {
    let mut applied = BTreeMap::new();
    if launch.options.contains_key("sandbox") || settings.sandbox_active {
        applied.insert("sandbox".into(), Value::Bool(settings.sandbox_active));
    }
    if launch.options.contains_key("auto_review") || settings.auto_review_active {
        applied.insert(
            "auto_review".into(),
            Value::Bool(settings.auto_review_active),
        );
    }

    let mut requested = launch.options.clone();
    if !requested.contains_key("model")
        && let Some(default_model) = &launch.plugin_config.default_model
    {
        requested.insert("model".into(), Value::String(default_model.clone()));
    }

    let ctx = OptionApplyContext {
        rpc,
        acp_session_id,
        session_id: &launch.session_id,
        outbound,
    };
    for (key, raw_val) in &requested {
        if matches!(
            key.as_str(),
            "sandbox" | "auto_review" | "systemPromptAppend"
        ) {
            continue;
        }
        apply_single_acp_option(&ctx, key, raw_val, acp_options, &mut applied).await?;
    }
    Ok(applied)
}

pub(super) async fn apply_acp_option_value(
    rpc: &AcpRpc,
    acp_session_id: &str,
    key: &str,
    raw_val: &Value,
    acp_options: &mut Vec<AcpConfigOption>,
    strict_unknown: bool,
) -> Result<bool, String> {
    let val_str = option_value_to_string(key, raw_val)?;
    let Some(target) = mapper::find_acp_option(acp_options, key).cloned() else {
        if strict_unknown {
            return Err(format!(
                "Antigravity session offers no option matching '{key}'"
            ));
        }
        return Ok(false);
    };

    match target.dispatch {
        OptionDispatchKind::ConfigOption => {
            let res = rpc
                .request_bounded(
                    "session/set_config_option",
                    json!({
                        "sessionId": acp_session_id,
                        "configId": target.id,
                        "value": val_str
                    }),
                    ACP_HANDSHAKE_TIMEOUT,
                )
                .await
                .map_err(|err| err.to_string())?;
            let refreshed = mapper::parse_acp_options(&res);
            if !refreshed.is_empty() {
                *acp_options = refreshed;
            } else if let Some(opt) = acp_options.iter_mut().find(|o| o.id == target.id) {
                opt.current = val_str;
            }
        }
        OptionDispatchKind::LegacyMode => {
            rpc.request_bounded(
                "session/set_mode",
                json!({ "sessionId": acp_session_id, "modeId": val_str }),
                ACP_HANDSHAKE_TIMEOUT,
            )
            .await
            .map_err(|err| err.to_string())?;
            if let Some(opt) = acp_options.iter_mut().find(|o| o.id == target.id) {
                opt.current = val_str;
            }
        }
        OptionDispatchKind::LegacyModel => {
            rpc.request_bounded(
                "session/set_model",
                json!({ "sessionId": acp_session_id, "modelId": val_str }),
                ACP_HANDSHAKE_TIMEOUT,
            )
            .await
            .map_err(|err| err.to_string())?;
            if let Some(opt) = acp_options.iter_mut().find(|o| o.id == target.id) {
                opt.current = val_str;
            }
        }
    }

    Ok(true)
}

async fn apply_single_acp_option(
    ctx: &OptionApplyContext<'_>,
    key: &str,
    raw_val: &Value,
    acp_options: &mut Vec<AcpConfigOption>,
    applied: &mut BTreeMap<String, Value>,
) -> Result<(), String> {
    if apply_acp_option_value(
        ctx.rpc,
        ctx.acp_session_id,
        key,
        raw_val,
        acp_options,
        false,
    )
    .await?
    {
        applied.insert(key.to_string(), raw_val.clone());
    } else {
        let _ = ctx.outbound.send(PluginEnvelope::new(PluginMessage::Event {
            session_id: ctx.session_id.to_string(),
            turn: None,
            body: WireEventBody::Notice {
                level: "warn".into(),
                message: format!("Antigravity session offers no option matching '{key}'"),
            },
            raw: None,
        }));
    }
    Ok(())
}

pub(super) fn option_value_to_string(key: &str, val: &Value) -> Result<String, String> {
    match val {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(format!(
            "session option '{key}' must be a string, boolean, or number"
        )),
    }
}
