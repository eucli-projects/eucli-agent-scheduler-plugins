use serde_json::Value;

pub use crate::approval::{PendingApproval, PendingApprovalKind, build_approval_response};
use crate::approval::{handle_command_approval, handle_file_approval, handle_permissions_approval};
pub use crate::elicitation::{
    PendingElicitation, PendingElicitationKind, build_elicitation_response, map_mcp_schema_fields,
};
use crate::elicitation::{handle_mcp_elicitation, handle_tool_user_input};
use crate::protocol::PluginMessage;
use crate::rpc::RpcId;

#[derive(Debug, Clone, PartialEq)]
pub enum ServerRequestAction {
    ImmediateResponse {
        rpc_id: RpcId,
        result: Value,
    },
    ForwardPermission {
        host_request_id: String,
        pending: PendingApproval,
        host_message: PluginMessage,
    },
    ForwardElicitation {
        host_request_id: String,
        pending: PendingElicitation,
        host_message: PluginMessage,
    },
    UnsupportedMethod {
        rpc_id: RpcId,
        method: String,
    },
}

pub fn handle_server_request(
    session_id: &str,
    host_request_id: String,
    permission_policy: &str,
    rpc_id: RpcId,
    method: &str,
    params: &Value,
) -> ServerRequestAction {
    match method {
        "item/commandExecution/requestApproval" => handle_command_approval(
            session_id,
            host_request_id,
            permission_policy,
            rpc_id,
            params,
        ),
        "item/fileChange/requestApproval" => handle_file_approval(
            session_id,
            host_request_id,
            permission_policy,
            rpc_id,
            params,
        ),
        "item/permissions/requestApproval" => handle_permissions_approval(
            session_id,
            host_request_id,
            permission_policy,
            rpc_id,
            params,
        ),
        "item/tool/requestUserInput" => {
            handle_tool_user_input(session_id, host_request_id, rpc_id, params)
        }
        "mcpServer/elicitation/request" => {
            handle_mcp_elicitation(session_id, host_request_id, rpc_id, params)
        }
        other => ServerRequestAction::UnsupportedMethod {
            rpc_id,
            method: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_server_request_method_reports_unsupported() {
        let unsupported = handle_server_request(
            "s1",
            "u-1".into(),
            "manual",
            RpcId::Int(21),
            "account/chatgptAuthTokens/refresh",
            &json!({}),
        );
        assert_eq!(
            unsupported,
            ServerRequestAction::UnsupportedMethod {
                rpc_id: RpcId::Int(21),
                method: "account/chatgptAuthTokens/refresh".into(),
            }
        );
    }
}
