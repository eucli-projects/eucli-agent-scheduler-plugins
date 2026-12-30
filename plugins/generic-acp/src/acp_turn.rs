use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use agent_client_protocol::Responder;
use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
    PermissionOption as AcpPermissionOption, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, ToolKind,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::acp_elicitation;
use crate::acp_map::{self, AcpConfigOption, OUTPUT_LIMIT, OptionDispatchKind};
use crate::acp_session::{StderrTail, describe_acp_error, format_process_error};
use crate::config::{PermissionPolicy, PluginConfig};
use crate::protocol::{
    PluginEnvelope, PluginMessage, WireEventBody, WireOptionDescriptor, WirePermissionOption,
};

pub(crate) type PromptFuture =
    Pin<Box<dyn Future<Output = Result<Value, agent_client_protocol::Error>> + Send>>;

pub(crate) struct PendingPermission {
    pub responder: Responder<RequestPermissionResponse>,
    pub wire_options: Vec<WirePermissionOption>,
    pub raw_options: Vec<AcpPermissionOption>,
    pub turn: Option<u64>,
}

pub(crate) struct PendingElicitation {
    pub responder: Responder<CreateElicitationResponse>,
    pub integer_fields: BTreeSet<String>,
    pub turn: Option<u64>,
}

pub(crate) struct ActiveTurn {
    pub request_id: String,
    pub turn: u64,
    pub terminal_buf: HashMap<String, (String, usize)>,
    pub future: PromptFuture,
}

pub(crate) struct TurnResponder<'a> {
    pub session_id: &'a str,
    pub permission_policy: PermissionPolicy,
    pub plugin_config: &'a PluginConfig,
    pub outbound: &'a mpsc::UnboundedSender<PluginEnvelope>,
    pub stderr: &'a StderrTail,
    pub display_prog: &'a str,
    pub active_turn_meta: &'a Arc<Mutex<Option<(String, u64)>>>,
}

impl TurnResponder<'_> {
    pub fn send(&self, message: PluginMessage) {
        let _ = self.outbound.send(PluginEnvelope::new(message));
    }

    pub fn emit_event(&self, turn: Option<u64>, body: WireEventBody, raw: Option<Value>) {
        self.send(PluginMessage::Event {
            session_id: self.session_id.to_string(),
            turn,
            body,
            raw,
        });
    }

    pub fn emit_notice(&self, turn: Option<u64>, level: &str, message: impl Into<String>) {
        self.emit_event(
            turn,
            WireEventBody::Notice {
                level: level.to_string(),
                message: message.into(),
            },
            None,
        );
    }

    pub fn on_notification(
        &self,
        notification: &Value,
        mut turn: Option<&mut ActiveTurn>,
        options: &mut Vec<AcpConfigOption>,
    ) {
        let turn_id = turn.as_ref().map(|t| t.turn);
        let update = notification.get("update").cloned().unwrap_or(Value::Null);

        if let (Some(current), Some((tool_id, _, chunk))) = (
            turn.as_deref_mut(),
            acp_map::extract_terminal_output_delta(&update),
        ) {
            let (text, dropped) = current.terminal_buf.entry(tool_id).or_default();
            let mut room = OUTPUT_LIMIT.saturating_sub(text.len()).min(chunk.len());
            while !chunk.is_char_boundary(room) {
                room -= 1;
            }
            text.push_str(&chunk[..room]);
            *dropped += chunk.len() - room;
        }

        let mut bodies = acp_map::map_session_update(&update);
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("current_mode_update")
            && let Some(mode_id) = update.get("currentModeId").and_then(Value::as_str)
        {
            apply_option_update_only(&update, options);
            let wire_opts: Vec<WireOptionDescriptor> =
                options.iter().map(AcpConfigOption::to_wire).collect();
            if wire_opts.is_empty() {
                bodies.push(WireEventBody::Notice {
                    level: "info".into(),
                    message: format!("mode updated to {mode_id}"),
                });
            } else {
                bodies.push(WireEventBody::OptionsUpdated { options: wire_opts });
            }
        } else if update.get("sessionUpdate").and_then(Value::as_str)
            == Some("config_option_update")
        {
            apply_option_update_only(&update, options);
        }

        for mut body in bodies {
            if let Some(current) = turn.as_deref_mut()
                && let WireEventBody::ToolCompleted {
                    id,
                    status,
                    output,
                    error,
                } = &mut body
                && let Some((buf, dropped)) = current.terminal_buf.remove(id.as_str())
                && !buf.trim().is_empty()
            {
                let capped = acp_map::cap_output(&buf, dropped);
                if status == "failed" && error.is_none() {
                    *error = Some(capped);
                } else if status != "failed" && output.is_none() {
                    *output = Some(capped);
                }
            }
            self.emit_event(turn_id, body, Some(notification.clone()));
        }
    }

    pub fn finish_turn(
        &self,
        finished: ActiveTurn,
        done: Result<Value, agent_client_protocol::Error>,
    ) {
        if let Ok(mut guard) = self.active_turn_meta.lock() {
            *guard = None;
        }
        match done {
            Ok(raw) => {
                let stop_reason = acp_map::map_stop_reason(&raw);
                let usage = acp_map::map_prompt_usage(&raw);
                self.send(PluginMessage::TurnCompleted {
                    request_id: Some(finished.request_id),
                    session_id: self.session_id.to_string(),
                    turn: finished.turn,
                    stop_reason,
                    usage,
                    error: None,
                });
            }
            Err(err) => {
                let detail =
                    format_process_error(self.display_prog, &describe_acp_error(&err), self.stderr);
                self.send(PluginMessage::TurnCompleted {
                    request_id: Some(finished.request_id),
                    session_id: self.session_id.to_string(),
                    turn: finished.turn,
                    stop_reason: "refusal".into(),
                    usage: None,
                    error: Some(detail),
                });
            }
        }
    }

    pub fn handle_permission(
        &self,
        request_id: String,
        turn: Option<u64>,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) -> Option<PendingPermission> {
        let wire_options = acp_map::map_permission_options(&request.options);
        let title = request
            .tool_call
            .fields
            .title
            .clone()
            .unwrap_or_else(|| "tool call".to_string());
        let tool_call_id = Some(request.tool_call.tool_call_id.to_string());
        let kind = request
            .tool_call
            .fields
            .kind
            .as_ref()
            .and_then(|k| serde_json::to_value(k).ok())
            .and_then(|v| v.as_str().map(str::to_string));
        let input = request.tool_call.fields.raw_input.clone();

        let is_read = matches!(
            request.tool_call.fields.kind,
            Some(ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch)
        );
        let auto_allow = match self.permission_policy {
            PermissionPolicy::Manual => {
                self.send(PluginMessage::PermissionRequest {
                    request_id,
                    session_id: self.session_id.to_string(),
                    tool_call_id,
                    title,
                    kind,
                    input,
                    options: wire_options.clone(),
                });
                return Some(PendingPermission {
                    responder,
                    wire_options,
                    raw_options: request.options,
                    turn,
                });
            }
            PermissionPolicy::AutoApprove => true,
            PermissionPolicy::AutoApproveReads => is_read,
            PermissionPolicy::AutoDeny => false,
        };

        let chosen = acp_map::pick_permission_option(
            &self.plugin_config.preferred_reject_ids,
            &request.options,
            auto_allow,
        );
        let outcome = match &chosen {
            Some(option_id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option_id.clone(),
            )),
            None => RequestPermissionOutcome::Cancelled,
        };
        let _ = responder.respond(RequestPermissionResponse::new(outcome));
        self.emit_notice(
            turn,
            "info",
            format!(
                "permission '{title}' {} by policy {:?}",
                if auto_allow { "approved" } else { "denied" },
                self.permission_policy
            ),
        );
        None
    }

    pub fn answer_permission(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        request_id: String,
        allow: bool,
        option_id: Option<String>,
    ) {
        let Some(open) = pending.remove(&request_id) else {
            self.send(PluginMessage::Error {
                request_id: Some(request_id.clone()),
                session_id: Some(self.session_id.to_string()),
                code: "permission_not_found".into(),
                message: format!("permission request '{request_id}' not found"),
            });
            return;
        };

        let chosen = if let Some(explicit) = option_id {
            if !open.wire_options.iter().any(|o| o.id == explicit) {
                let valid = open
                    .wire_options
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                pending.insert(request_id.clone(), open);
                self.send(PluginMessage::Error {
                    request_id: Some(request_id.clone()),
                    session_id: Some(self.session_id.to_string()),
                    code: "invalid_permission_option".into(),
                    message: format!(
                        "option '{explicit}' is not valid for permission '{request_id}'; valid: {valid}"
                    ),
                });
                return;
            }
            Some(explicit)
        } else {
            acp_map::pick_permission_option(
                &self.plugin_config.preferred_reject_ids,
                &open.raw_options,
                allow,
            )
        };

        let outcome = match chosen {
            Some(opt_id) => {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(opt_id))
            }
            None => RequestPermissionOutcome::Cancelled,
        };
        if let Err(err) = open
            .responder
            .respond(RequestPermissionResponse::new(outcome))
        {
            self.send(PluginMessage::Error {
                request_id: Some(request_id),
                session_id: Some(self.session_id.to_string()),
                code: "acp_respond_failed".into(),
                message: describe_acp_error(&err),
            });
        }
    }

    pub fn handle_elicitation(
        &self,
        request_id: String,
        turn: Option<u64>,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
    ) -> Option<PendingElicitation> {
        match acp_elicitation::map_elicitation_request(&request) {
            Ok(mapped) => {
                self.send(PluginMessage::ElicitationRequest {
                    request_id,
                    session_id: self.session_id.to_string(),
                    title: mapped.title,
                    description: mapped.description,
                    fields: mapped.fields,
                });
                Some(PendingElicitation {
                    responder,
                    integer_fields: mapped.integer_fields,
                    turn,
                })
            }
            Err(reason) => {
                let _ =
                    responder.respond(CreateElicitationResponse::new(ElicitationAction::Decline));
                self.emit_notice(turn, "warn", reason);
                None
            }
        }
    }

    pub fn answer_elicitation(
        &self,
        pending: &mut BTreeMap<String, PendingElicitation>,
        request_id: String,
        status: &str,
        answers: &BTreeMap<String, Value>,
    ) {
        let Some(open) = pending.remove(&request_id) else {
            self.send(PluginMessage::Error {
                request_id: Some(request_id.clone()),
                session_id: Some(self.session_id.to_string()),
                code: "elicitation_not_found".into(),
                message: format!("elicitation request '{request_id}' not found"),
            });
            return;
        };

        match acp_elicitation::build_elicitation_response(status, answers, &open.integer_fields) {
            Ok(resp) => {
                if let Err(err) = open.responder.respond(resp) {
                    self.send(PluginMessage::Error {
                        request_id: Some(request_id),
                        session_id: Some(self.session_id.to_string()),
                        code: "acp_respond_failed".into(),
                        message: describe_acp_error(&err),
                    });
                }
            }
            Err(reason) => {
                pending.insert(request_id.clone(), open);
                self.send(PluginMessage::Error {
                    request_id: Some(request_id),
                    session_id: Some(self.session_id.to_string()),
                    code: "invalid_elicitation_response".into(),
                    message: reason,
                });
            }
        }
    }
}

pub(crate) fn cancel_all_pending(
    perms: &mut BTreeMap<String, PendingPermission>,
    elics: &mut BTreeMap<String, PendingElicitation>,
) {
    for (_, open) in std::mem::take(perms) {
        let _ = open.responder.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }
    for (_, open) in std::mem::take(elics) {
        let _ = open
            .responder
            .respond(CreateElicitationResponse::new(ElicitationAction::Cancel));
    }
}

pub(crate) fn cancel_turn_pending(
    perms: &mut BTreeMap<String, PendingPermission>,
    elics: &mut BTreeMap<String, PendingElicitation>,
    turn: u64,
) {
    let p_ids: Vec<String> = perms
        .iter()
        .filter(|(_, p)| p.turn == Some(turn))
        .map(|(k, _)| k.clone())
        .collect();
    for id in p_ids {
        if let Some(open) = perms.remove(&id) {
            let _ = open.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }
    }
    let e_ids: Vec<String> = elics
        .iter()
        .filter(|(_, e)| e.turn == Some(turn))
        .map(|(k, _)| k.clone())
        .collect();
    for id in e_ids {
        if let Some(open) = elics.remove(&id) {
            let _ = open
                .responder
                .respond(CreateElicitationResponse::new(ElicitationAction::Cancel));
        }
    }
}

pub(crate) fn apply_option_update_only(update: &Value, options: &mut Vec<AcpConfigOption>) {
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("config_option_update") => {
            let legacy: Vec<AcpConfigOption> = options
                .iter()
                .filter(|o| o.dispatch != OptionDispatchKind::ConfigOption)
                .cloned()
                .collect();
            let parsed = acp_map::parse_config_options(update);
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
            }
        }
        Some("current_mode_update") => {
            if let Some(mode_id) = update.get("currentModeId").and_then(Value::as_str)
                && let Some(opt) = options
                    .iter_mut()
                    .find(|o| o.id == "mode" || o.category.as_deref() == Some("mode"))
            {
                opt.current = mode_id.to_string();
            }
        }
        _ => {}
    }
}
