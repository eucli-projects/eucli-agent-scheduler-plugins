use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::config::PermissionPolicy;
use crate::pi_wire::{PiExtensionUiRequest, PiExtensionUiResponseBody, PiRpcCommand};
use crate::protocol::{
    PluginMessage, WireElicitationField, WireElicitationFieldOption, WireEventBody,
    WirePermissionOption,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUiDialog {
    pub pi_request_id: String,
    pub method: String,
}

#[derive(Debug, PartialEq)]
pub enum ExtensionUiAction {
    ImmediateReply(PiRpcCommand),
    ForwardPermission {
        host_request_id: String,
        pending: PendingUiDialog,
        host_message: PluginMessage,
    },
    ForwardElicitation {
        host_request_id: String,
        pending: PendingUiDialog,
        host_message: PluginMessage,
    },
    EmitNotice(WireEventBody),
    Ignore,
}

pub fn map_extension_ui_request(
    session_id: &str,
    host_request_id: String,
    policy: PermissionPolicy,
    req: &PiExtensionUiRequest,
) -> ExtensionUiAction {
    match req.method.as_str() {
        "confirm" => map_confirm_request(session_id, host_request_id, policy, req),
        "select" => map_select_request(session_id, host_request_id, req),
        "input" => map_input_request(session_id, host_request_id, req),
        "editor" => map_editor_request(session_id, host_request_id, req),
        "notify" => map_notify_request(req),
        _ => ExtensionUiAction::Ignore,
    }
}

pub fn build_confirm_reply(pi_request_id: String, allow: bool) -> PiRpcCommand {
    PiRpcCommand::ExtensionUiResponse {
        id: pi_request_id,
        body: PiExtensionUiResponseBody::Confirm { confirmed: allow },
    }
}

pub fn build_elicitation_reply(
    pi_request_id: String,
    status: &str,
    answers: &BTreeMap<String, Value>,
) -> PiRpcCommand {
    let accepted = matches!(status, "submitted" | "accepted" | "accept");
    let value = if accepted {
        extract_answer_string(answers)
    } else {
        None
    };
    let body = match value {
        Some(v) => PiExtensionUiResponseBody::Value { value: v },
        None => PiExtensionUiResponseBody::Cancelled { cancelled: true },
    };
    PiRpcCommand::ExtensionUiResponse {
        id: pi_request_id,
        body,
    }
}

fn map_confirm_request(
    session_id: &str,
    host_request_id: String,
    policy: PermissionPolicy,
    req: &PiExtensionUiRequest,
) -> ExtensionUiAction {
    match policy {
        PermissionPolicy::AutoApprove => {
            return ExtensionUiAction::ImmediateReply(build_confirm_reply(req.id.clone(), true));
        }
        PermissionPolicy::DenyAll => {
            return ExtensionUiAction::ImmediateReply(build_confirm_reply(req.id.clone(), false));
        }
        PermissionPolicy::Manual | PermissionPolicy::AutoApproveReads => {}
    }

    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Confirmation required")
        .to_string();
    let input = json!({
        "title": title,
        "message": req.message.as_deref().unwrap_or(""),
        "timeout": req.timeout,
    });
    let host_message = PluginMessage::PermissionRequest {
        request_id: host_request_id.clone(),
        session_id: session_id.to_string(),
        tool_call_id: Some(req.id.clone()),
        title,
        kind: Some("confirm".into()),
        input: Some(input),
        options: vec![
            WirePermissionOption {
                id: "allow_once".into(),
                name: "Confirm".into(),
                kind: "allow_once".into(),
            },
            WirePermissionOption {
                id: "deny".into(),
                name: "Decline".into(),
                kind: "reject_once".into(),
            },
        ],
    };
    ExtensionUiAction::ForwardPermission {
        host_request_id,
        pending: PendingUiDialog {
            pi_request_id: req.id.clone(),
            method: req.method.clone(),
        },
        host_message,
    }
}

fn map_select_request(
    session_id: &str,
    host_request_id: String,
    req: &PiExtensionUiRequest,
) -> ExtensionUiAction {
    let title = non_empty_or(req.title.as_deref(), "Select an option");
    let options: Vec<WireElicitationFieldOption> = req
        .options
        .iter()
        .map(|opt| WireElicitationFieldOption {
            value: opt.clone(),
            label: opt.clone(),
            description: None,
        })
        .collect();
    let host_message = PluginMessage::ElicitationRequest {
        request_id: host_request_id.clone(),
        session_id: session_id.to_string(),
        title: title.clone(),
        description: req.message.clone(),
        fields: vec![WireElicitationField {
            id: "value".into(),
            label: title,
            description: None,
            kind: "select".into(),
            required: true,
            default_value: req.options.first().cloned().map(Value::String),
            options,
        }],
    };
    ExtensionUiAction::ForwardElicitation {
        host_request_id,
        pending: PendingUiDialog {
            pi_request_id: req.id.clone(),
            method: req.method.clone(),
        },
        host_message,
    }
}

fn map_input_request(
    session_id: &str,
    host_request_id: String,
    req: &PiExtensionUiRequest,
) -> ExtensionUiAction {
    let title = non_empty_or(req.title.as_deref(), "Input required");
    let placeholder = req.placeholder.clone();
    let host_message = PluginMessage::ElicitationRequest {
        request_id: host_request_id.clone(),
        session_id: session_id.to_string(),
        title: title.clone(),
        description: placeholder.clone(),
        fields: vec![WireElicitationField {
            id: "value".into(),
            label: title,
            description: placeholder,
            kind: "text".into(),
            required: true,
            default_value: None,
            options: Vec::new(),
        }],
    };
    ExtensionUiAction::ForwardElicitation {
        host_request_id,
        pending: PendingUiDialog {
            pi_request_id: req.id.clone(),
            method: req.method.clone(),
        },
        host_message,
    }
}

fn map_editor_request(
    session_id: &str,
    host_request_id: String,
    req: &PiExtensionUiRequest,
) -> ExtensionUiAction {
    let title = non_empty_or(req.title.as_deref(), "Edit text");
    let host_message = PluginMessage::ElicitationRequest {
        request_id: host_request_id.clone(),
        session_id: session_id.to_string(),
        title: title.clone(),
        description: req.message.clone(),
        fields: vec![WireElicitationField {
            id: "value".into(),
            label: title,
            description: None,
            kind: "text".into(),
            required: true,
            default_value: req.prefill.clone().map(Value::String),
            options: Vec::new(),
        }],
    };
    ExtensionUiAction::ForwardElicitation {
        host_request_id,
        pending: PendingUiDialog {
            pi_request_id: req.id.clone(),
            method: req.method.clone(),
        },
        host_message,
    }
}

fn map_notify_request(req: &PiExtensionUiRequest) -> ExtensionUiAction {
    let Some(message) = req
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ExtensionUiAction::Ignore;
    };
    let level = match req.notify_type.as_deref() {
        Some("warning" | "warn") => "warn",
        Some("error") => "error",
        _ => "info",
    };
    ExtensionUiAction::EmitNotice(WireEventBody::Notice {
        level: level.into(),
        message: message.to_string(),
    })
}

fn extract_answer_string(answers: &BTreeMap<String, Value>) -> Option<String> {
    let candidate = answers.get("value").or_else(|| answers.values().next())?;
    match candidate {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn non_empty_or(opt: Option<&str>, fallback: &str) -> String {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_confirm_under_all_policies_and_elicitations() {
        let confirm = PiExtensionUiRequest {
            id: "u1".into(),
            method: "confirm".into(),
            title: Some("Proceed?".into()),
            message: Some("Writes disk".into()),
            options: Vec::new(),
            placeholder: None,
            prefill: None,
            notify_type: None,
            timeout: Some(5000),
        };
        assert_eq!(
            map_extension_ui_request("s1", "p1".into(), PermissionPolicy::AutoApprove, &confirm),
            ExtensionUiAction::ImmediateReply(build_confirm_reply("u1".into(), true))
        );
        assert_eq!(
            map_extension_ui_request("s1", "p1".into(), PermissionPolicy::DenyAll, &confirm),
            ExtensionUiAction::ImmediateReply(build_confirm_reply("u1".into(), false))
        );
        assert!(matches!(
            map_extension_ui_request("s1", "p1".into(), PermissionPolicy::Manual, &confirm),
            ExtensionUiAction::ForwardPermission { .. }
        ));

        let reply_ok = build_elicitation_reply(
            "u2".into(),
            "submitted",
            &BTreeMap::from([("value".into(), json!("prod"))]),
        );
        assert_eq!(
            reply_ok,
            PiRpcCommand::ExtensionUiResponse {
                id: "u2".into(),
                body: PiExtensionUiResponseBody::Value {
                    value: "prod".into()
                }
            }
        );

        let reply_cancel = build_elicitation_reply("u2".into(), "cancelled", &BTreeMap::new());
        assert_eq!(
            reply_cancel,
            PiRpcCommand::ExtensionUiResponse {
                id: "u2".into(),
                body: PiExtensionUiResponseBody::Cancelled { cancelled: true }
            }
        );
    }
}
