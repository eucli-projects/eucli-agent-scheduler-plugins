use serde_json::{Value, json};

use crate::interactive::ServerRequestAction;
use crate::protocol::{PluginMessage, WirePermissionOption};
use crate::rpc::RpcId;

#[derive(Debug, Clone, PartialEq)]
pub enum PendingApprovalKind {
    CommandExecution { human_only: bool },
    FileChange,
    Permissions { requested: Value },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingApproval {
    pub rpc_id: RpcId,
    pub kind: PendingApprovalKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalPolicy {
    AutoApprove,
    AutoDeny,
    Forward,
}

pub fn handle_command_approval(
    session_id: &str,
    host_request_id: String,
    permission_policy: &str,
    rpc_id: RpcId,
    params: &Value,
) -> ServerRequestAction {
    match classify_local_policy(permission_policy) {
        LocalPolicy::AutoApprove => {
            return ServerRequestAction::ImmediateResponse {
                rpc_id,
                result: json!({ "decision": "accept" }),
            };
        }
        LocalPolicy::AutoDeny => {
            return ServerRequestAction::ImmediateResponse {
                rpc_id,
                result: json!({ "decision": "decline" }),
            };
        }
        LocalPolicy::Forward => {}
    }

    let human_only = non_empty_str(params.get("kind")) == Some("humanCommand");
    let title = non_empty_str(params.get("command"))
        .or_else(|| non_empty_str(params.get("reason")))
        .unwrap_or("Approve command execution")
        .to_string();

    ServerRequestAction::ForwardPermission {
        host_request_id: host_request_id.clone(),
        pending: PendingApproval {
            rpc_id,
            kind: PendingApprovalKind::CommandExecution { human_only },
        },
        host_message: PluginMessage::PermissionRequest {
            request_id: host_request_id,
            session_id: session_id.to_string(),
            tool_call_id: non_empty_str(params.get("itemId")).map(str::to_string),
            title,
            kind: Some("execute".to_string()),
            input: Some(params.clone()),
            options: standard_decision_options(human_only),
        },
    }
}

pub fn handle_file_approval(
    session_id: &str,
    host_request_id: String,
    permission_policy: &str,
    rpc_id: RpcId,
    params: &Value,
) -> ServerRequestAction {
    match classify_local_policy(permission_policy) {
        LocalPolicy::AutoApprove => {
            return ServerRequestAction::ImmediateResponse {
                rpc_id,
                result: json!({ "decision": "accept" }),
            };
        }
        LocalPolicy::AutoDeny => {
            return ServerRequestAction::ImmediateResponse {
                rpc_id,
                result: json!({ "decision": "decline" }),
            };
        }
        LocalPolicy::Forward => {}
    }

    let title = non_empty_str(params.get("reason"))
        .unwrap_or("Approve file changes")
        .to_string();

    ServerRequestAction::ForwardPermission {
        host_request_id: host_request_id.clone(),
        pending: PendingApproval {
            rpc_id,
            kind: PendingApprovalKind::FileChange,
        },
        host_message: PluginMessage::PermissionRequest {
            request_id: host_request_id,
            session_id: session_id.to_string(),
            tool_call_id: non_empty_str(params.get("itemId")).map(str::to_string),
            title,
            kind: Some("edit".to_string()),
            input: Some(params.clone()),
            options: standard_decision_options(false),
        },
    }
}

pub fn handle_permissions_approval(
    session_id: &str,
    host_request_id: String,
    permission_policy: &str,
    rpc_id: RpcId,
    params: &Value,
) -> ServerRequestAction {
    let requested = params
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match classify_local_policy(permission_policy) {
        LocalPolicy::AutoApprove => {
            return ServerRequestAction::ImmediateResponse {
                rpc_id,
                result: json!({ "permissions": requested, "scope": "turn" }),
            };
        }
        LocalPolicy::AutoDeny => {
            return ServerRequestAction::ImmediateResponse {
                rpc_id,
                result: json!({ "permissions": {}, "scope": "turn" }),
            };
        }
        LocalPolicy::Forward => {}
    }

    let title = non_empty_str(params.get("reason"))
        .unwrap_or("Approve additional permissions")
        .to_string();
    let options = vec![
        perm_opt("grant_turn", "Allow for Turn", "allow_once"),
        perm_opt("grant_session", "Allow for Session", "allow_always"),
        perm_opt("deny", "Deny", "reject_once"),
    ];

    ServerRequestAction::ForwardPermission {
        host_request_id: host_request_id.clone(),
        pending: PendingApproval {
            rpc_id,
            kind: PendingApprovalKind::Permissions { requested },
        },
        host_message: PluginMessage::PermissionRequest {
            request_id: host_request_id,
            session_id: session_id.to_string(),
            tool_call_id: non_empty_str(params.get("itemId")).map(str::to_string),
            title,
            kind: Some("permissions".to_string()),
            input: Some(params.clone()),
            options,
        },
    }
}

pub fn build_approval_response(
    kind: &PendingApprovalKind,
    allow: bool,
    option_id: Option<&str>,
) -> Value {
    match kind {
        PendingApprovalKind::CommandExecution { human_only } => {
            let decision = resolve_decision_string(allow, option_id, *human_only);
            json!({ "decision": decision })
        }
        PendingApprovalKind::FileChange => {
            let decision = resolve_decision_string(allow, option_id, false);
            json!({ "decision": decision })
        }
        PendingApprovalKind::Permissions { requested } => {
            if !allow {
                return json!({ "permissions": {}, "scope": "turn" });
            }
            let scope = if option_id == Some("grant_session") {
                "session"
            } else {
                "turn"
            };
            json!({ "permissions": requested, "scope": scope })
        }
    }
}

fn classify_local_policy(policy: &str) -> LocalPolicy {
    match policy.trim().to_ascii_lowercase().as_str() {
        "auto_approve" | "auto" => LocalPolicy::AutoApprove,
        "auto_deny" | "deny_all" => LocalPolicy::AutoDeny,
        _ => LocalPolicy::Forward,
    }
}

fn standard_decision_options(human_only: bool) -> Vec<WirePermissionOption> {
    let mut opts = Vec::with_capacity(4);
    opts.push(perm_opt("accept", "Allow Once", "allow_once"));
    if !human_only {
        opts.push(perm_opt(
            "acceptForSession",
            "Allow for Session",
            "allow_always",
        ));
    }
    opts.push(perm_opt("decline", "Decline", "reject_once"));
    opts.push(perm_opt("cancel", "Cancel Turn", "reject_always"));
    opts
}

fn perm_opt(id: &str, name: &str, kind: &str) -> WirePermissionOption {
    WirePermissionOption {
        id: id.to_string(),
        name: name.to_string(),
        kind: kind.to_string(),
    }
}

fn resolve_decision_string(allow: bool, option_id: Option<&str>, human_only: bool) -> &'static str {
    match option_id {
        Some("accept") => "accept",
        Some("acceptForSession") if !human_only => "acceptForSession",
        Some("acceptForSession") => "accept",
        Some("decline") => "decline",
        Some("cancel") => "cancel",
        _ if allow => "accept",
        _ => "decline",
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::handle_server_request;
    use serde_json::json;

    #[test]
    fn maps_command_file_and_permissions_approvals_and_respects_policy() {
        let cmd_params = json!({
            "itemId": "cmd-1",
            "threadId": "thr-1",
            "turnId": "turn-1",
            "command": "rm -rf build",
            "cwd": "/repo",
            "reason": "Clean build artifacts",
            "startedAtMs": 1000
        });

        assert_eq!(
            handle_server_request(
                "s1",
                "p1".into(),
                "auto_approve",
                RpcId::Int(10),
                "item/commandExecution/requestApproval",
                &cmd_params,
            ),
            ServerRequestAction::ImmediateResponse {
                rpc_id: RpcId::Int(10),
                result: json!({"decision": "accept"}),
            }
        );

        assert_eq!(
            handle_server_request(
                "s1",
                "p2".into(),
                "deny_all",
                RpcId::Int(11),
                "item/fileChange/requestApproval",
                &json!({"itemId": "fc-1", "threadId": "thr-1", "turnId": "turn-1", "startedAtMs": 1000}),
            ),
            ServerRequestAction::ImmediateResponse {
                rpc_id: RpcId::Int(11),
                result: json!({"decision": "decline"}),
            }
        );

        match handle_server_request(
            "s1",
            "p3".into(),
            "manual",
            RpcId::Int(12),
            "item/commandExecution/requestApproval",
            &cmd_params,
        ) {
            ServerRequestAction::ForwardPermission {
                pending,
                host_message:
                    PluginMessage::PermissionRequest {
                        options,
                        tool_call_id,
                        kind,
                        ..
                    },
                ..
            } => {
                assert_eq!(tool_call_id.as_deref(), Some("cmd-1"));
                assert_eq!(kind.as_deref(), Some("execute"));
                let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
                assert_eq!(ids, vec!["accept", "acceptForSession", "decline", "cancel"]);
                assert_eq!(
                    build_approval_response(&pending.kind, true, Some("acceptForSession")),
                    json!({"decision": "acceptForSession"})
                );
                assert_eq!(
                    build_approval_response(&pending.kind, false, None),
                    json!({"decision": "decline"})
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let perm_params = json!({
            "itemId": "perm-1",
            "threadId": "thr-1",
            "turnId": "turn-1",
            "cwd": "/repo",
            "permissions": {"network": {"enabled": true}},
            "reason": "Need network access",
            "startedAtMs": 1000
        });
        match handle_server_request(
            "s1",
            "p4".into(),
            "manual",
            RpcId::Int(13),
            "item/permissions/requestApproval",
            &perm_params,
        ) {
            ServerRequestAction::ForwardPermission { pending, .. } => {
                assert_eq!(
                    build_approval_response(&pending.kind, true, Some("grant_session")),
                    json!({"permissions": {"network": {"enabled": true}}, "scope": "session"})
                );
                assert_eq!(
                    build_approval_response(&pending.kind, false, None),
                    json!({"permissions": {}, "scope": "turn"})
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn human_command_approval_restricts_session_grant() {
        let human = handle_server_request(
            "s1",
            "p-h".into(),
            "manual",
            RpcId::Int(20),
            "item/commandExecution/requestApproval",
            &json!({
                "itemId": "h-1",
                "kind": "humanCommand",
                "command": "deploy prod",
                "startedAtMs": 1000
            }),
        );
        match human {
            ServerRequestAction::ForwardPermission {
                pending,
                host_message: PluginMessage::PermissionRequest { options, .. },
                ..
            } => {
                assert!(options.iter().all(|o| o.id != "acceptForSession"));
                assert_eq!(
                    build_approval_response(&pending.kind, true, Some("acceptForSession")),
                    json!({"decision": "accept"})
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
