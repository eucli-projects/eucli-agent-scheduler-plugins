use std::collections::BTreeMap;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    SessionId, SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use agent_client_protocol::{
    Agent, ConnectionTo, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
};
use serde_json::{Value, json};

use crate::acp_map::{self, AcpConfigOption, OptionDispatchKind};
use crate::acp_session::describe_acp_error;
use crate::acp_turn::TurnResponder;
use crate::config::{PermissionPolicy, PluginConfig, RESERVED_COMMAND_OPTION};

#[derive(Debug, Clone)]
struct RawSetModelRequest {
    session_id: String,
    model_id: String,
}

#[derive(Debug, Clone)]
struct RawSetModelResponse;

impl JsonRpcMessage for RawSetModelRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/set_model"
    }

    fn method(&self) -> &str {
        "session/set_model"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, agent_client_protocol::Error> {
        UntypedMessage::new(
            "session/set_model",
            json!({
                "sessionId": self.session_id,
                "modelId": self.model_id,
            }),
        )
    }

    fn parse_message(_method: &str, params: &Value) -> Result<Self, agent_client_protocol::Error> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let model_id = params
            .get("modelId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(Self {
            session_id,
            model_id,
        })
    }
}

impl JsonRpcRequest for RawSetModelRequest {
    type Response = RawSetModelResponse;
}

impl JsonRpcResponse for RawSetModelResponse {
    fn into_json(self, _method: &str) -> Result<Value, agent_client_protocol::Error> {
        Ok(json!({}))
    }

    fn from_json(_method: &str, _value: Value) -> Result<Self, agent_client_protocol::Error> {
        Ok(Self)
    }
}

struct ResolvedOptionStep {
    requested_key: String,
    target: AcpConfigOption,
    mapped_value: String,
}

pub(crate) async fn apply_initial_options(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    plugin_config: &PluginConfig,
    requested: &BTreeMap<String, Value>,
    options: &mut Vec<AcpConfigOption>,
    responder: &TurnResponder<'_>,
) -> Result<BTreeMap<String, Value>, String> {
    let mut applied = BTreeMap::new();
    for (key, raw_val) in requested {
        if key == RESERVED_COMMAND_OPTION {
            continue;
        }
        let raw_str = value_to_option_str(key, raw_val)?;
        let aliased_id = plugin_config.map_option_alias(key);
        let Some(target) = acp_map::find_option(options, key, aliased_id).cloned() else {
            responder.emit_notice(
                None,
                "warn",
                format!("ACP agent offers no option matching '{key}' (alias '{aliased_id}')"),
            );
            continue;
        };
        let mapped = map_and_validate_value(plugin_config, key, &target, &raw_str)?;
        set_acp_option(cx, session_id, options, &target, &mapped).await?;
        applied.insert(key.clone(), applied_wire_value(&target, mapped));
    }
    Ok(applied)
}

pub(crate) async fn apply_session_update(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    plugin_config: &PluginConfig,
    requested: &BTreeMap<String, Value>,
    permission_policy: Option<&str>,
    options: &mut Vec<AcpConfigOption>,
    timeout_budget: Duration,
) -> Result<(Option<PermissionPolicy>, BTreeMap<String, Value>), (BTreeMap<String, Value>, String)>
{
    let parsed_policy = match permission_policy {
        Some(raw) => match PermissionPolicy::parse(raw) {
            Ok(policy) => Some(policy),
            Err(err) => return Err((BTreeMap::new(), err.to_string())),
        },
        None => None,
    };

    let planned = match plan_update_steps(plugin_config, requested, options) {
        Ok(steps) => steps,
        Err(err) => return Err((BTreeMap::new(), err)),
    };

    let mut applied = BTreeMap::new();
    for step in planned {
        let apply_fut = set_acp_option(cx, session_id, options, &step.target, &step.mapped_value);
        match tokio::time::timeout(timeout_budget, apply_fut).await {
            Ok(Ok(())) => {
                applied.insert(
                    step.requested_key,
                    applied_wire_value(&step.target, step.mapped_value),
                );
            }
            Ok(Err(err)) => return Err((applied, err)),
            Err(_) => {
                return Err((
                    applied,
                    format!(
                        "timed out updating ACP option '{}' after {}s",
                        step.target.id,
                        timeout_budget.as_secs()
                    ),
                ));
            }
        }
    }

    Ok((parsed_policy, applied))
}

fn plan_update_steps(
    plugin_config: &PluginConfig,
    requested: &BTreeMap<String, Value>,
    options: &[AcpConfigOption],
) -> Result<Vec<ResolvedOptionStep>, String> {
    let mut steps = Vec::with_capacity(requested.len());
    for (key, raw_val) in requested {
        if key == RESERVED_COMMAND_OPTION {
            return Err("option 'command' can only be configured when starting a session".into());
        }
        let raw_str = value_to_option_str(key, raw_val)?;
        let aliased_id = plugin_config.map_option_alias(key);
        let Some(target) = acp_map::find_option(options, key, aliased_id).cloned() else {
            return Err(format!(
                "ACP agent offers no option matching '{key}' (alias '{aliased_id}')"
            ));
        };
        let mapped_value = map_and_validate_value(plugin_config, key, &target, &raw_str)?;
        steps.push(ResolvedOptionStep {
            requested_key: key.clone(),
            target,
            mapped_value,
        });
    }
    Ok(steps)
}

fn map_and_validate_value(
    plugin_config: &PluginConfig,
    key: &str,
    target: &AcpConfigOption,
    raw_str: &str,
) -> Result<String, String> {
    let mapped = plugin_config
        .map_value_alias(key, &target.id, raw_str)
        .to_string();
    if !target.allows(&mapped) {
        let allowed = if target.is_boolean() {
            "true, false".to_string()
        } else {
            target
                .choices
                .iter()
                .map(|(v, _, _)| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(format!(
            "value '{mapped}' is not allowed for ACP option '{}'; allowed: {allowed}",
            target.id
        ));
    }
    Ok(mapped)
}

fn applied_wire_value(target: &AcpConfigOption, mapped: String) -> Value {
    if target.is_boolean() {
        Value::Bool(mapped == "true")
    } else {
        Value::String(mapped)
    }
}

async fn set_acp_option(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    options: &mut Vec<AcpConfigOption>,
    target: &AcpConfigOption,
    value: &str,
) -> Result<(), String> {
    match target.dispatch {
        OptionDispatchKind::LegacyMode => {
            cx.send_request(SetSessionModeRequest::new(
                session_id.clone(),
                value.to_string(),
            ))
            .block_task()
            .await
            .map_err(|e| describe_acp_error(&e))?;
            update_local_current(options, &target.id, value);
            Ok(())
        }
        OptionDispatchKind::LegacyModel => {
            cx.send_request(RawSetModelRequest {
                session_id: session_id.0.to_string(),
                model_id: value.to_string(),
            })
            .block_task()
            .await
            .map_err(|e| describe_acp_error(&e))?;
            update_local_current(options, &target.id, value);
            Ok(())
        }
        OptionDispatchKind::ConfigOption => {
            let req = if target.is_boolean() {
                SetSessionConfigOptionRequest::new(
                    session_id.clone(),
                    target.id.clone(),
                    value == "true",
                )
            } else {
                SetSessionConfigOptionRequest::new(session_id.clone(), target.id.clone(), value)
            };
            let resp = cx
                .send_request(req)
                .block_task()
                .await
                .map_err(|e| describe_acp_error(&e))?;
            let resp_json = serde_json::to_value(&resp).unwrap_or(Value::Null);
            let legacy: Vec<AcpConfigOption> = options
                .iter()
                .filter(|o| o.dispatch != OptionDispatchKind::ConfigOption)
                .cloned()
                .collect();
            let parsed = acp_map::parse_config_options(&json!({
                "configOptions": resp_json.get("configOptions").cloned().unwrap_or(Value::Null)
            }));
            if !parsed.is_empty() {
                *options = parsed;
                for item in legacy {
                    let duplicate = options.iter().any(|o| {
                        o.id == item.id || (o.category.is_some() && o.category == item.category)
                    });
                    if !duplicate {
                        options.push(item);
                    }
                }
            } else {
                update_local_current(options, &target.id, value);
            }
            Ok(())
        }
    }
}

fn update_local_current(options: &mut [AcpConfigOption], id: &str, value: &str) {
    if let Some(opt) = options.iter_mut().find(|o| o.id == id) {
        opt.current = value.to_string();
    }
}

fn value_to_option_str(key: &str, value: &Value) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(format!(
            "option '{key}' expects a string, boolean, or number value; got {other}"
        )),
    }
}
