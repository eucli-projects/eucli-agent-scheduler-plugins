use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

use crate::interactive::ServerRequestAction;
use crate::protocol::{PluginMessage, WireElicitationField, WireElicitationFieldOption};
use crate::rpc::RpcId;

#[derive(Debug, Clone, PartialEq)]
pub enum PendingElicitationKind {
    ToolUserInput { question_ids: Vec<String> },
    McpElicitation { is_url_mode: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingElicitation {
    pub rpc_id: RpcId,
    pub kind: PendingElicitationKind,
}

pub fn handle_tool_user_input(
    session_id: &str,
    host_request_id: String,
    rpc_id: RpcId,
    params: &Value,
) -> ServerRequestAction {
    let questions = params
        .get("questions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut question_ids = Vec::with_capacity(questions.len());
    let mut fields = Vec::with_capacity(questions.len());

    for q in questions {
        let Some(qid) = non_empty_str(q.get("id")).map(str::to_string) else {
            continue;
        };
        let header = non_empty_str(q.get("header")).unwrap_or("");
        let question = non_empty_str(q.get("question")).unwrap_or("");
        let (label, description) = if !header.is_empty() {
            (header.to_string(), non_empty_owned(question))
        } else {
            (question.to_string(), None)
        };
        let options: Vec<WireElicitationFieldOption> = q
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|opt| {
                let lbl = non_empty_str(opt.get("label"))?.to_string();
                let desc = non_empty_str(opt.get("description")).map(str::to_string);
                Some(WireElicitationFieldOption {
                    value: lbl.clone(),
                    label: lbl,
                    description: desc,
                })
            })
            .collect();
        let kind = if options.is_empty() { "text" } else { "select" };
        question_ids.push(qid.clone());
        fields.push(WireElicitationField {
            id: qid,
            label,
            description,
            kind: kind.to_string(),
            required: true,
            default_value: None,
            options,
        });
    }

    ServerRequestAction::ForwardElicitation {
        host_request_id: host_request_id.clone(),
        pending: PendingElicitation {
            rpc_id,
            kind: PendingElicitationKind::ToolUserInput { question_ids },
        },
        host_message: PluginMessage::ElicitationRequest {
            request_id: host_request_id,
            session_id: session_id.to_string(),
            title: "User Input Requested".to_string(),
            description: None,
            fields,
        },
    }
}

pub fn handle_mcp_elicitation(
    session_id: &str,
    host_request_id: String,
    rpc_id: RpcId,
    params: &Value,
) -> ServerRequestAction {
    let server = non_empty_str(params.get("serverName")).unwrap_or("mcp");
    let mode = non_empty_str(params.get("mode")).unwrap_or("form");
    let message = non_empty_str(params.get("message")).unwrap_or("Input requested");
    let is_url_mode = mode == "url";

    let description = if is_url_mode {
        match non_empty_str(params.get("url")) {
            Some(url) => Some(format!("{message}\nURL: {url}")),
            None => Some(message.to_string()),
        }
    } else {
        Some(message.to_string())
    };
    let fields = if is_url_mode {
        Vec::new()
    } else {
        params
            .get("requestedSchema")
            .map(map_mcp_schema_fields)
            .unwrap_or_default()
    };

    ServerRequestAction::ForwardElicitation {
        host_request_id: host_request_id.clone(),
        pending: PendingElicitation {
            rpc_id,
            kind: PendingElicitationKind::McpElicitation { is_url_mode },
        },
        host_message: PluginMessage::ElicitationRequest {
            request_id: host_request_id,
            session_id: session_id.to_string(),
            title: format!("MCP Server '{server}' Request"),
            description,
            fields,
        },
    }
}

pub fn build_elicitation_response(
    kind: &PendingElicitationKind,
    status: &str,
    answers: &BTreeMap<String, Value>,
) -> Value {
    match kind {
        PendingElicitationKind::ToolUserInput { .. } => {
            if !status.eq_ignore_ascii_case("submitted") {
                return json!({ "answers": {} });
            }
            let mut out = Map::new();
            for (qid, val) in answers {
                out.insert(qid.clone(), json!({ "answers": value_to_string_list(val) }));
            }
            json!({ "answers": out })
        }
        PendingElicitationKind::McpElicitation { is_url_mode } => {
            match status.to_ascii_lowercase().as_str() {
                "submitted" => {
                    let content = if *is_url_mode && answers.is_empty() {
                        Value::Null
                    } else {
                        json!(answers)
                    };
                    json!({ "action": "accept", "content": content })
                }
                "declined" => json!({ "action": "decline", "content": null }),
                _ => json!({ "action": "cancel", "content": null }),
            }
        }
    }
}

pub fn map_mcp_schema_fields(requested_schema: &Value) -> Vec<WireElicitationField> {
    let Some(props) = requested_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let required_set: HashSet<&str> = requested_schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    props
        .iter()
        .map(|(id, schema)| map_single_schema_field(id, schema, required_set.contains(id.as_str())))
        .collect()
}

fn map_single_schema_field(id: &str, schema: &Value, required: bool) -> WireElicitationField {
    let label = non_empty_str(schema.get("title")).unwrap_or(id).to_string();
    let description = non_empty_str(schema.get("description")).map(str::to_string);
    let default_value = schema.get("default").filter(|v| !v.is_null()).cloned();
    let field_type = non_empty_str(schema.get("type")).unwrap_or("string");

    let (kind, options) = match field_type {
        "boolean" => ("boolean".to_string(), Vec::new()),
        "number" | "integer" => ("number".to_string(), Vec::new()),
        "array" => ("multi_select".to_string(), extract_array_options(schema)),
        _ => {
            let opts = extract_string_enum_options(schema);
            if opts.is_empty() {
                ("text".to_string(), opts)
            } else {
                ("select".to_string(), opts)
            }
        }
    };

    WireElicitationField {
        id: id.to_string(),
        label,
        description,
        kind,
        required,
        default_value,
        options,
    }
}

fn extract_string_enum_options(schema: &Value) -> Vec<WireElicitationFieldOption> {
    if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array) {
        return one_of
            .iter()
            .filter_map(|entry| {
                let value = non_empty_str(entry.get("const"))?.to_string();
                let label = non_empty_str(entry.get("title"))
                    .unwrap_or(&value)
                    .to_string();
                Some(WireElicitationFieldOption {
                    value,
                    label,
                    description: None,
                })
            })
            .collect();
    }
    let Some(enums) = schema.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };
    let names = schema.get("enumNames").and_then(Value::as_array);
    enums
        .iter()
        .enumerate()
        .filter_map(|(idx, val)| {
            let value = val.as_str()?.to_string();
            let label = names
                .and_then(|arr| arr.get(idx))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&value)
                .to_string();
            Some(WireElicitationFieldOption {
                value,
                label,
                description: None,
            })
        })
        .collect()
}

fn extract_array_options(schema: &Value) -> Vec<WireElicitationFieldOption> {
    let Some(items) = schema.get("items") else {
        return Vec::new();
    };
    if let Some(any_of) = items.get("anyOf").and_then(Value::as_array) {
        return any_of
            .iter()
            .filter_map(|entry| {
                let value = non_empty_str(entry.get("const"))?.to_string();
                let label = non_empty_str(entry.get("title"))
                    .unwrap_or(&value)
                    .to_string();
                Some(WireElicitationFieldOption {
                    value,
                    label,
                    description: None,
                })
            })
            .collect();
    }
    extract_string_enum_options(items)
}

fn value_to_string_list(val: &Value) -> Vec<String> {
    match val {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            })
            .collect(),
        Value::Null => Vec::new(),
        other => vec![other.to_string()],
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn non_empty_owned(raw: &str) -> Option<String> {
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::handle_server_request;
    use serde_json::json;

    #[test]
    fn maps_tool_user_input_and_mcp_elicitation_requests_and_responses() {
        let input_params = json!({
            "itemId": "ui-1",
            "threadId": "thr-1",
            "turnId": "turn-1",
            "isBlocking": true,
            "questions": [{
                "id": "env",
                "header": "Target Environment",
                "question": "Which environment should be updated?",
                "options": [
                    {"label": "Staging", "description": "Pre-production"},
                    {"label": "Production", "description": "Live traffic"}
                ]
            }]
        });
        match handle_server_request(
            "s1",
            "e1".into(),
            "manual",
            RpcId::Int(14),
            "item/tool/requestUserInput",
            &input_params,
        ) {
            ServerRequestAction::ForwardElicitation {
                pending,
                host_message: PluginMessage::ElicitationRequest { fields, .. },
                ..
            } => {
                assert_eq!(fields.len(), 1);
                assert_eq!(fields[0].id, "env");
                assert_eq!(fields[0].kind, "select");
                assert_eq!(fields[0].options.len(), 2);

                let resp = build_elicitation_response(
                    &pending.kind,
                    "submitted",
                    &BTreeMap::from([("env".into(), json!("Staging"))]),
                );
                assert_eq!(resp, json!({"answers": {"env": {"answers": ["Staging"]}}}));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let mcp_params = json!({
            "serverName": "github",
            "threadId": "thr-1",
            "turnId": "turn-1",
            "mode": "form",
            "message": "Provide repository details",
            "requestedSchema": {
                "type": "object",
                "required": ["repo"],
                "properties": {
                    "repo": {"type": "string", "title": "Repository"},
                    "draft": {"type": "boolean", "title": "Draft PR", "default": true}
                }
            }
        });
        match handle_server_request(
            "s1",
            "e2".into(),
            "manual",
            RpcId::Int(15),
            "mcpServer/elicitation/request",
            &mcp_params,
        ) {
            ServerRequestAction::ForwardElicitation {
                pending,
                host_message: PluginMessage::ElicitationRequest { fields, .. },
                ..
            } => {
                assert_eq!(fields.len(), 2);
                let resp = build_elicitation_response(
                    &pending.kind,
                    "submitted",
                    &BTreeMap::from([
                        ("repo".into(), json!("org/app")),
                        ("draft".into(), json!(true)),
                    ]),
                );
                assert_eq!(
                    resp,
                    json!({"action": "accept", "content": {"repo": "org/app", "draft": true}})
                );
                assert_eq!(
                    build_elicitation_response(&pending.kind, "cancelled", &BTreeMap::new()),
                    json!({"action": "cancel", "content": null})
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
