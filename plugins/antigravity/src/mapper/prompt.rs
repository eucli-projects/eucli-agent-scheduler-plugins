use serde_json::{Map, Value, json};

use crate::mapper::{AcpPromptCapabilities, str_at};
use crate::protocol::{WireContentBlock, WirePermissionOption};

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPermissionRequest {
    pub tool_call_id: Option<String>,
    pub title: String,
    pub kind: Option<String>,
    pub input: Option<Value>,
    pub options: Vec<WirePermissionOption>,
}

pub fn build_prompt_params(
    acp_session_id: &str,
    blocks: &[WireContentBlock],
    caps: &AcpPromptCapabilities,
    system_prompt_append: Option<&str>,
    auto_review: Option<bool>,
) -> Result<Value, String> {
    if blocks.is_empty() {
        return Err("prompt must contain at least one content block".to_string());
    }
    let mut prompt = Vec::with_capacity(blocks.len());
    for block in blocks {
        map_single_block(block, caps, &mut prompt)?;
    }

    let mut params = Map::new();
    params.insert(
        "sessionId".to_string(),
        Value::String(acp_session_id.to_string()),
    );
    params.insert("prompt".to_string(), Value::Array(prompt));

    if let Some(meta) = build_antigravity_prompt_meta(system_prompt_append, auto_review) {
        params.insert("_meta".to_string(), meta);
    }
    Ok(Value::Object(params))
}

pub fn parse_permission_request(params: &Value) -> ParsedPermissionRequest {
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let tool_call_id = str_at(tool_call, "toolCallId").map(str::to_string);
    let title = str_at(tool_call, "title")
        .or_else(|| str_at(params, "title"))
        .unwrap_or("tool call")
        .to_string();
    let kind = str_at(tool_call, "kind").map(str::to_string);
    let input = tool_call.get("rawInput").filter(|v| !v.is_null()).cloned();
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = str_at(item, "optionId")
                .or_else(|| str_at(item, "id"))?
                .to_string();
            let name = str_at(item, "name").unwrap_or(&id).to_string();
            let kind = str_at(item, "kind").unwrap_or_default().to_string();
            Some(WirePermissionOption { id, name, kind })
        })
        .collect();

    ParsedPermissionRequest {
        tool_call_id,
        title,
        kind,
        input,
        options,
    }
}

pub fn pick_permission_option(options: &[WirePermissionOption], allow: bool) -> Option<String> {
    let kinds: &[&str] = if allow {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    kinds
        .iter()
        .find_map(|target| options.iter().find(|opt| opt.kind == *target))
        .map(|opt| opt.id.clone())
}

pub fn build_permission_outcome(option_id: Option<&str>) -> Value {
    match option_id {
        Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

pub fn is_read_only_tool_kind(kind: Option<&str>) -> bool {
    matches!(kind, Some("read" | "search" | "think" | "fetch"))
}

fn build_antigravity_prompt_meta(
    system_prompt_append: Option<&str>,
    auto_review: Option<bool>,
) -> Option<Value> {
    let mut agy = Map::new();
    if let Some(append) = system_prompt_append
        && !append.trim().is_empty()
    {
        agy.insert("systemPrompt".to_string(), json!({ "append": append }));
    }
    if let Some(flag) = auto_review {
        agy.insert("autoReview".to_string(), Value::Bool(flag));
    }
    if agy.is_empty() {
        None
    } else {
        Some(json!({ "antigravity": Value::Object(agy) }))
    }
}

fn map_single_block(
    block: &WireContentBlock,
    caps: &AcpPromptCapabilities,
    out: &mut Vec<Value>,
) -> Result<(), String> {
    match block {
        WireContentBlock::Text { text } => {
            out.push(json!({ "type": "text", "text": text }));
        }
        WireContentBlock::Image {
            mime_type,
            data_base64,
            filename,
        } => {
            if !caps.image {
                return Err(
                    "Antigravity ACP server did not advertise promptCapabilities.image".to_string(),
                );
            }
            if mime_type.trim().is_empty() || data_base64.trim().is_empty() {
                return Err(
                    "image content block requires non-empty mimeType and dataBase64".to_string(),
                );
            }
            let mut img = Map::new();
            img.insert("type".into(), json!("image"));
            img.insert("mimeType".into(), json!(mime_type));
            img.insert("data".into(), json!(data_base64));
            if let Some(name) = filename
                && !name.trim().is_empty()
            {
                img.insert("uri".into(), json!(name));
            }
            out.push(Value::Object(img));
        }
        WireContentBlock::Resource {
            uri,
            mime_type,
            text,
        } => map_resource_block(uri, mime_type.as_deref(), text.as_deref(), caps, out)?,
    }
    Ok(())
}

fn map_resource_block(
    uri: &str,
    mime_type: Option<&str>,
    text: Option<&str>,
    caps: &AcpPromptCapabilities,
    out: &mut Vec<Value>,
) -> Result<(), String> {
    if uri.trim().is_empty() {
        return Err("resource content block requires a non-empty uri".to_string());
    }
    if let Some(body) = text
        && caps.embedded_context
    {
        let mut inner = Map::new();
        inner.insert("uri".into(), json!(uri));
        if let Some(mime) = mime_type {
            inner.insert("mimeType".into(), json!(mime));
        }
        inner.insert("text".into(), json!(body));
        out.push(json!({ "type": "resource", "resource": Value::Object(inner) }));
        return Ok(());
    }

    let name = uri.rsplit('/').next().unwrap_or(uri);
    let mut link = Map::new();
    link.insert("type".into(), json!("resource_link"));
    link.insert("name".into(), json!(name));
    link.insert("uri".into(), json!(uri));
    if let Some(mime) = mime_type {
        link.insert("mimeType".into(), json!(mime));
    }
    out.push(Value::Object(link));
    if let Some(body) = text {
        out.push(json!({ "type": "text", "text": format!("[resource {uri}]\n{body}") }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_prompt_blocks_and_antigravity_meta() {
        let blocks = vec![
            WireContentBlock::Text {
                text: "inspect".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "AAAA".into(),
                filename: Some("shot.png".into()),
            },
            WireContentBlock::Resource {
                uri: "file:///a.rs".into(),
                mime_type: Some("text/plain".into()),
                text: Some("fn main() {}".into()),
            },
        ];

        let no_image = AcpPromptCapabilities {
            image: false,
            embedded_context: true,
        };
        assert!(build_prompt_params("s1", &blocks, &no_image, None, None).is_err());

        let params = build_prompt_params(
            "s1",
            &blocks,
            &AcpPromptCapabilities::default(),
            Some("be strict"),
            Some(true),
        )
        .unwrap();
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(params["prompt"].as_array().unwrap().len(), 3);
        assert_eq!(params["prompt"][1]["type"], "image");
        assert_eq!(params["prompt"][1]["data"], "AAAA");
        assert_eq!(params["prompt"][2]["type"], "resource");
        assert_eq!(
            params["_meta"]["antigravity"]["systemPrompt"]["append"],
            "be strict"
        );
        assert_eq!(params["_meta"]["antigravity"]["autoReview"], true);
    }

    #[test]
    fn maps_permissions_and_outcomes() {
        let perm = parse_permission_request(&json!({
            "toolCall": { "toolCallId": "tc1", "title": "Write", "kind": "edit" },
            "options": [
                { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
                { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
            ]
        }));
        assert_eq!(
            pick_permission_option(&perm.options, true).as_deref(),
            Some("allow_once")
        );
        assert_eq!(
            pick_permission_option(&perm.options, false).as_deref(),
            Some("reject_once")
        );
        assert_eq!(
            build_permission_outcome(Some("allow_once")),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow_once" } })
        );
        assert_eq!(
            build_permission_outcome(None),
            json!({ "outcome": { "outcome": "cancelled" } })
        );
    }
}
