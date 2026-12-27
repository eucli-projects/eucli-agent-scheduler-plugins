use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Value;

use crate::box_types::BoxRunAttachment;
use crate::box_types::{
    BoxMessage, BoxMessagePart, BoxModelResponse, BoxPermissionDecision,
    BoxRunAssistantMessageUpdate, BoxRunEvent, BoxRunMessageDelta, BoxRunState,
    BoxToolOutputUpdatePayload, BoxToolRunPlan,
};
use crate::protocol::{
    PluginMessage, WireContentBlock, WireEventBody, WirePermissionOption, WireUsage,
};

pub const STEER_REJECTED_REASON: &str = "eucli-box native API does not support mid-turn steering";

#[derive(Debug, Clone, PartialEq)]
pub enum TurnTerminalOutcome {
    Completed {
        usage: Option<WireUsage>,
    },
    Cancelled {
        usage: Option<WireUsage>,
    },
    Failed {
        code: Option<String>,
        message: String,
        usage: Option<WireUsage>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct MappedRunEvent {
    pub messages: Vec<PluginMessage>,
    pub resolved_decisions: Vec<String>,
    pub terminal: Option<TurnTerminalOutcome>,
}

pub struct TurnEventTranslator {
    session_id: String,
    turn: u64,
    emitted_content: HashMap<String, String>,
    emitted_reasoning: HashMap<String, String>,
    seen_tools: HashSet<String>,
    completed_tools: HashSet<String>,
    last_tool_preview: HashMap<String, String>,
    asked_permissions: HashSet<String>,
    usage: WireUsage,
}

impl TurnEventTranslator {
    pub fn new(session_id: String, turn: u64) -> Self {
        Self {
            session_id,
            turn,
            emitted_content: HashMap::new(),
            emitted_reasoning: HashMap::new(),
            seen_tools: HashSet::new(),
            completed_tools: HashSet::new(),
            last_tool_preview: HashMap::new(),
            asked_permissions: HashSet::new(),
            usage: WireUsage::default(),
        }
    }

    pub fn translate(&mut self, event: &BoxRunEvent) -> MappedRunEvent {
        let mut out = MappedRunEvent::default();
        match event.event_type.as_str() {
            "assistant_message_delta" => {
                if let Ok(delta) =
                    serde_json::from_value::<BoxRunMessageDelta>(event.payload.clone())
                {
                    self.handle_message_delta(delta, &mut out);
                }
            }
            "assistant_message_update" => {
                if let Ok(update) =
                    serde_json::from_value::<BoxRunAssistantMessageUpdate>(event.payload.clone())
                {
                    self.handle_message_update(update, &mut out);
                }
            }
            "tool_requested" => {
                if let Ok(plan) = serde_json::from_value::<BoxToolRunPlan>(event.payload.clone()) {
                    self.handle_tool_requested(plan, &mut out);
                }
            }
            "tool_output_update" => {
                if let Ok(update) =
                    serde_json::from_value::<BoxToolOutputUpdatePayload>(event.payload.clone())
                {
                    self.handle_tool_output_update(update, &mut out);
                }
            }
            "tool_confirmation_required" => {
                if let Ok(plan) = serde_json::from_value::<BoxToolRunPlan>(event.payload.clone()) {
                    self.handle_confirmation_required(plan, &mut out);
                }
            }
            "tool_confirmation_applied" | "tool_confirmation_rejected" => {
                if let Ok(decision) =
                    serde_json::from_value::<BoxPermissionDecision>(event.payload.clone())
                    && !decision.id.trim().is_empty()
                {
                    out.resolved_decisions.push(decision.id);
                }
            }
            "model_output" => {
                if let Ok(resp) = serde_json::from_value::<BoxModelResponse>(event.payload.clone())
                {
                    self.handle_model_output(resp, &mut out);
                }
            }
            "run_retrying" => {
                if let Ok(state) = serde_json::from_value::<BoxRunState>(event.payload.clone())
                    && let Some(retry) = state.retry
                {
                    let detail = if retry.message.trim().is_empty() {
                        format!(
                            "eucli-box retrying model call ({}/{}, delay {}ms)",
                            retry.attempt, retry.max_attempts, retry.delay_ms
                        )
                    } else {
                        format!(
                            "eucli-box retrying model call ({}/{}): {}",
                            retry.attempt, retry.max_attempts, retry.message
                        )
                    };
                    out.messages.push(self.event_msg(WireEventBody::Notice {
                        level: "warn".into(),
                        message: detail,
                    }));
                }
            }
            "run_completed" => {
                out.terminal = Some(TurnTerminalOutcome::Completed {
                    usage: self.current_usage(),
                });
            }
            "run_cancelled" => {
                out.terminal = Some(TurnTerminalOutcome::Cancelled {
                    usage: self.current_usage(),
                });
            }
            "run_failed" => {
                let state = serde_json::from_value::<BoxRunState>(event.payload.clone())
                    .unwrap_or_default();
                let (code, message) = extract_run_failure(&state);
                out.messages.push(self.event_msg(WireEventBody::Error {
                    code: code.clone(),
                    message: message.clone(),
                }));
                out.terminal = Some(TurnTerminalOutcome::Failed {
                    code,
                    message,
                    usage: self.current_usage(),
                });
            }
            _ => {}
        }
        out
    }

    fn current_usage(&self) -> Option<WireUsage> {
        if self.usage.is_empty() {
            None
        } else {
            Some(self.usage.clone())
        }
    }

    fn event_msg(&self, body: WireEventBody) -> PluginMessage {
        PluginMessage::Event {
            session_id: self.session_id.clone(),
            turn: Some(self.turn),
            body,
            raw: None,
        }
    }

    fn handle_message_delta(&mut self, delta: BoxRunMessageDelta, out: &mut MappedRunEvent) {
        let msg_id = delta.message_id;
        if delta.reasoning_reset {
            self.emitted_reasoning.insert(msg_id.clone(), String::new());
        }
        if !delta.reasoning_delta.is_empty() {
            self.emitted_reasoning
                .entry(msg_id.clone())
                .or_default()
                .push_str(&delta.reasoning_delta);
            out.messages
                .push(self.event_msg(WireEventBody::ThoughtDelta {
                    text: delta.reasoning_delta,
                }));
        }
        if delta.content_reset {
            self.emitted_content.insert(msg_id.clone(), String::new());
        }
        if !delta.content_delta.is_empty() {
            self.emitted_content
                .entry(msg_id)
                .or_default()
                .push_str(&delta.content_delta);
            out.messages
                .push(self.event_msg(WireEventBody::MessageDelta {
                    text: delta.content_delta,
                }));
        }
        for part in delta.parts_delta {
            if part.part_type == "tool" {
                self.emit_tool_part(&part, out);
            }
        }
    }

    fn handle_message_update(
        &mut self,
        update: BoxRunAssistantMessageUpdate,
        out: &mut MappedRunEvent,
    ) {
        let msg = update.message;
        self.emit_missing_snapshot_text(&msg, out);
        for part in &msg.parts {
            if part.part_type != "tool" {
                continue;
            }
            self.emit_tool_part(part, out);
            if part.state == "needs_confirmation"
                && let Some(decision) = &part.decision
                && !decision.id.trim().is_empty()
            {
                let call_id = tool_call_id_for_part(part);
                let tool_name = if decision.tool_name.trim().is_empty() {
                    part.tool_name.as_str()
                } else {
                    decision.tool_name.as_str()
                };
                self.emit_permission_request(
                    &decision.id,
                    &call_id,
                    tool_name,
                    &decision.reason,
                    part.input.clone(),
                    out,
                );
            }
        }
        if let Some(ctx_tokens) = msg.context_tokens {
            let patch = WireUsage {
                context_used: Some(ctx_tokens),
                ..WireUsage::default()
            };
            self.usage.merge_from(&patch);
            out.messages
                .push(self.event_msg(WireEventBody::UsageUpdated {
                    usage: self.usage.clone(),
                }));
        }
    }

    fn emit_missing_snapshot_text(&mut self, msg: &BoxMessage, out: &mut MappedRunEvent) {
        let mut full_reasoning = String::new();
        for part in &msg.parts {
            if part.part_type == "reasoning" && !part.text.is_empty() {
                full_reasoning.push_str(&part.text);
            }
        }
        let already_reasoning = self
            .emitted_reasoning
            .get(&msg.id)
            .is_some_and(|s| !s.is_empty());
        if !full_reasoning.is_empty() && !already_reasoning {
            self.emitted_reasoning
                .insert(msg.id.clone(), full_reasoning.clone());
            out.messages
                .push(self.event_msg(WireEventBody::ThoughtDelta {
                    text: full_reasoning,
                }));
        }

        let already_content = self
            .emitted_content
            .get(&msg.id)
            .is_some_and(|s| !s.is_empty());
        if !msg.content.is_empty() && !already_content {
            self.emitted_content
                .insert(msg.id.clone(), msg.content.clone());
            out.messages
                .push(self.event_msg(WireEventBody::MessageDelta {
                    text: msg.content.clone(),
                }));
        }
    }

    fn handle_tool_requested(&mut self, plan: BoxToolRunPlan, out: &mut MappedRunEvent) {
        let call_id = tool_call_id_for_action(&plan.action.call_ref, &plan.action.id);
        if call_id.is_empty() || !self.seen_tools.insert(call_id.clone()) {
            return;
        }
        out.messages
            .push(self.event_msg(WireEventBody::ToolStarted {
                id: call_id,
                title: tool_title(&plan.action.tool_name),
                kind: Some(map_tool_kind(&plan.action.tool_name).into()),
                input: plan.action.arguments,
            }));
    }

    fn handle_tool_output_update(
        &mut self,
        update: BoxToolOutputUpdatePayload,
        out: &mut MappedRunEvent,
    ) {
        let call_id = update.call_id.trim().to_string();
        if call_id.is_empty() {
            return;
        }
        if self.seen_tools.insert(call_id.clone()) {
            out.messages
                .push(self.event_msg(WireEventBody::ToolStarted {
                    id: call_id.clone(),
                    title: tool_title(&update.tool_name),
                    kind: Some(map_tool_kind(&update.tool_name).into()),
                    input: None,
                }));
        }
        let delta = match self.last_tool_preview.get(&call_id) {
            Some(prev) if !prev.is_empty() && update.preview.starts_with(prev) => {
                update.preview[prev.len()..].to_string()
            }
            _ => update.preview.clone(),
        };
        self.last_tool_preview
            .insert(call_id.clone(), update.preview);
        if !delta.is_empty() {
            out.messages.push(self.event_msg(WireEventBody::ToolOutput {
                id: call_id,
                stream: Some("stdout".into()),
                delta,
            }));
        }
    }

    fn emit_tool_part(&mut self, part: &BoxMessagePart, out: &mut MappedRunEvent) {
        let call_id = tool_call_id_for_part(part);
        if call_id.is_empty() {
            return;
        }
        if self.seen_tools.insert(call_id.clone()) {
            out.messages
                .push(self.event_msg(WireEventBody::ToolStarted {
                    id: call_id.clone(),
                    title: tool_title(&part.tool_name),
                    kind: Some(map_tool_kind(&part.tool_name).into()),
                    input: part.input.clone(),
                }));
        }
        let Some(status) = terminal_tool_status(&part.state, part.result.as_ref()) else {
            return;
        };
        if !self.completed_tools.insert(call_id.clone()) {
            return;
        }
        let output = part
            .result
            .as_ref()
            .map(|r| r.content.clone())
            .filter(|s| !s.is_empty());
        let error = part
            .result
            .as_ref()
            .map(|r| r.error.clone())
            .filter(|s| !s.is_empty());
        out.messages
            .push(self.event_msg(WireEventBody::ToolCompleted {
                id: call_id,
                status: status.into(),
                output,
                error,
            }));
    }

    fn handle_confirmation_required(&mut self, plan: BoxToolRunPlan, out: &mut MappedRunEvent) {
        let decision_id = plan.decision.id.trim();
        if decision_id.is_empty() {
            return;
        }
        let call_id = tool_call_id_for_action(&plan.action.call_ref, &plan.action.id);
        let call_id = if call_id.is_empty() {
            decision_id.to_string()
        } else {
            call_id
        };
        self.emit_permission_request(
            decision_id,
            &call_id,
            &plan.action.tool_name,
            &plan.decision.reason,
            plan.action.arguments,
            out,
        );
    }

    fn emit_permission_request(
        &mut self,
        decision_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        reason: &str,
        input: Option<Value>,
        out: &mut MappedRunEvent,
    ) {
        if !self.asked_permissions.insert(decision_id.to_string()) {
            return;
        }
        out.messages.push(PluginMessage::PermissionRequest {
            request_id: decision_id.to_string(),
            session_id: self.session_id.clone(),
            tool_call_id: Some(tool_call_id.to_string()),
            title: permission_title(tool_name, reason),
            kind: Some(map_tool_kind(tool_name).into()),
            input,
            options: default_permission_options(),
        });
    }

    fn handle_model_output(&mut self, resp: BoxModelResponse, out: &mut MappedRunEvent) {
        let mut patch = WireUsage::default();
        if let Some(u) = resp.usage {
            patch.input_tokens = u.input_tokens;
            patch.output_tokens = u.output_tokens;
            patch.total_tokens = u.total_tokens;
        }
        patch.context_used = resp.context_total_tokens.or(resp.context_tokens);
        if patch.is_empty() {
            return;
        }
        self.usage.merge_from(&patch);
        out.messages
            .push(self.event_msg(WireEventBody::UsageUpdated {
                usage: self.usage.clone(),
            }));
    }
}

pub fn map_content_blocks(
    blocks: &[WireContentBlock],
) -> Result<(String, Vec<BoxRunAttachment>), String> {
    let mut text_parts = Vec::new();
    let mut attachments = Vec::new();

    for block in blocks {
        match block {
            WireContentBlock::Text { text } => {
                if !text.trim().is_empty() {
                    text_parts.push(text.clone());
                }
            }
            WireContentBlock::Image {
                mime_type,
                data_base64,
                filename,
            } => {
                let (mime, ext) = normalize_image_mime(mime_type).ok_or_else(|| {
                    format!(
                        "unsupported image MIME type '{mime_type}' \
                         (expected image/png, image/jpeg, image/webp, or image/gif)"
                    )
                })?;
                let compact: String = data_base64.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.is_empty() {
                    return Err("image block dataBase64 must not be empty".into());
                }
                BASE64_STANDARD
                    .decode(&compact)
                    .map_err(|err| format!("invalid base64 image payload: {err}"))?;
                let name = filename
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("image-{}.{ext}", attachments.len() + 1));
                attachments.push(BoxRunAttachment {
                    kind: "image".into(),
                    name,
                    mime: mime.into(),
                    data_url: format!("data:{mime};base64,{compact}"),
                });
            }
            WireContentBlock::Resource {
                uri,
                mime_type,
                text,
            } => {
                let uri_clean = uri.trim();
                let mime_clean = mime_type.as_deref().map(str::trim).unwrap_or("");
                if let Some(body) = text.as_deref().filter(|s| !s.trim().is_empty()) {
                    let header = match (uri_clean.is_empty(), mime_clean.is_empty()) {
                        (false, false) => format!("[Resource: {uri_clean} ({mime_clean})]"),
                        (false, true) => format!("[Resource: {uri_clean}]"),
                        (true, _) => "[Resource]".into(),
                    };
                    text_parts.push(format!("{header}\n{body}"));
                } else if !uri_clean.is_empty() {
                    text_parts.push(format!("[Resource: {uri_clean}]"));
                }
            }
        }
    }

    let message = text_parts.join("\n\n");
    if message.trim().is_empty() && attachments.is_empty() {
        return Err("prompt must contain non-empty text or at least one image attachment".into());
    }
    Ok((message, attachments))
}

pub fn default_permission_options() -> Vec<WirePermissionOption> {
    vec![
        WirePermissionOption {
            id: "allow_once".into(),
            name: "Allow once".into(),
            kind: "allow_once".into(),
        },
        WirePermissionOption {
            id: "allow_session".into(),
            name: "Allow for this session".into(),
            kind: "allow_always".into(),
        },
        WirePermissionOption {
            id: "reject_once".into(),
            name: "Reject".into(),
            kind: "reject_once".into(),
        },
    ]
}

pub fn map_tool_kind(tool_name: &str) -> &'static str {
    match tool_name.trim().to_ascii_lowercase().as_str() {
        "file_reader" | "image_reader" => "read",
        "file_editor" => "edit",
        "shell_command" => "execute",
        "web_search" | "everything" | "context7" => "search",
        "web_fetch" => "fetch",
        _ => "other",
    }
}

pub fn extract_run_failure(state: &BoxRunState) -> (Option<String>, String) {
    if let Some(err) = &state.error {
        let code = if err.code.trim().is_empty() {
            None
        } else {
            Some(err.code.trim().to_string())
        };
        let msg = err.display_message();
        if !msg.is_empty() {
            return (code, msg);
        }
    }
    if !state.reason.trim().is_empty() {
        return (None, state.reason.trim().to_string());
    }
    (None, "eucli-box run failed".into())
}

fn normalize_image_mime(raw: &str) -> Option<(&'static str, &'static str)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some(("image/png", "png")),
        "image/jpeg" => Some(("image/jpeg", "jpg")),
        "image/webp" => Some(("image/webp", "webp")),
        "image/gif" => Some(("image/gif", "gif")),
        _ => None,
    }
}

fn tool_call_id_for_action(call_ref: &str, action_id: &str) -> String {
    let trimmed = call_ref.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        action_id.trim().to_string()
    }
}

fn tool_call_id_for_part(part: &BoxMessagePart) -> String {
    let trimmed = part.call_id.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        part.id.trim().to_string()
    }
}

fn tool_title(tool_name: &str) -> String {
    let trimmed = tool_name.trim();
    if trimmed.is_empty() {
        "tool".into()
    } else {
        trimmed.to_string()
    }
}

fn terminal_tool_status(
    state: &str,
    result: Option<&crate::box_types::BoxToolPartResult>,
) -> Option<&'static str> {
    match state.trim().to_ascii_lowercase().as_str() {
        "completed" => Some("completed"),
        "denied" | "rejected" => Some("denied"),
        "cancelled" => Some("cancelled"),
        "error" | "failed" => Some("failed"),
        _ => result.map(|r| match r.status.trim().to_ascii_lowercase().as_str() {
            "success" => "completed",
            "denied" => "denied",
            "cancelled" => "cancelled",
            _ => "failed",
        }),
    }
}

fn permission_title(tool_name: &str, reason: &str) -> String {
    let tool = tool_name.trim();
    let why = reason.trim();
    match (tool.is_empty(), why.is_empty()) {
        (false, false) => format!("{tool}: {why}"),
        (false, true) => tool.to_string(),
        (true, false) => why.to_string(),
        (true, true) => "Tool permission required".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_content_blocks_validates_mime_base64_and_formats_resources() {
        let err = map_content_blocks(&[]).unwrap_err();
        assert!(err.contains("non-empty"));

        let bad_mime = map_content_blocks(&[WireContentBlock::Image {
            mime_type: "image/svg+xml".into(),
            data_base64: "AQID".into(),
            filename: None,
        }]);
        assert!(bad_mime.is_err());

        let bad_b64 = map_content_blocks(&[WireContentBlock::Image {
            mime_type: "image/png".into(),
            data_base64: "not-valid-base64!!!".into(),
            filename: None,
        }]);
        assert!(bad_b64.is_err());

        let (text, atts) = map_content_blocks(&[
            WireContentBlock::Text {
                text: "Check".into(),
            },
            WireContentBlock::Resource {
                uri: "file:///a.rs".into(),
                mime_type: Some("text/plain".into()),
                text: Some("fn main() {}".into()),
            },
            WireContentBlock::Image {
                mime_type: "IMAGE/WEBP".into(),
                data_base64: "AQID".into(),
                filename: None,
            },
        ])
        .unwrap();
        assert!(text.contains("Check"));
        assert!(text.contains("[Resource: file:///a.rs (text/plain)]\nfn main() {}"));
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].name, "image-1.webp");
        assert_eq!(atts[0].data_url, "data:image/webp;base64,AQID");
    }

    #[test]
    fn translator_deduplicates_permissions_and_emits_snapshot_fallback() {
        let mut tr = TurnEventTranslator::new("s1".into(), 1);
        let perm_ev = BoxRunEvent {
            id: "e1".into(),
            run_id: "r1".into(),
            workspace_id: String::new(),
            event_type: "tool_confirmation_required".into(),
            payload: serde_json::json!({
                "action": {"id": "a1", "callRef": "c1", "toolName": "shell_command", "arguments": {"cmd": "ls"}},
                "decision": {"id": "d1", "reason": "needs approval"},
                "planStatus": "needs_confirmation"
            }),
        };
        let first = tr.translate(&perm_ev);
        assert_eq!(first.messages.len(), 1);
        assert!(matches!(
            first.messages[0],
            PluginMessage::PermissionRequest { .. }
        ));

        // Duplicate confirmation via assistant_message_update must be deduplicated,
        // while missing non-streaming content snapshot is emitted once.
        let upd_ev = BoxRunEvent {
            id: "e2".into(),
            run_id: "r1".into(),
            workspace_id: String::new(),
            event_type: "assistant_message_update".into(),
            payload: serde_json::json!({
                "runId": "r1",
                "sessionId": "box-1",
                "message": {
                    "id": "m1",
                    "type": "assistant",
                    "content": "Final non-streamed text",
                    "parts": [
                        {"id": "p-r", "type": "reasoning", "text": "Silent thought"},
                        {
                            "id": "c1",
                            "type": "tool",
                            "callId": "c1",
                            "toolName": "shell_command",
                            "state": "needs_confirmation",
                            "decision": {"id": "d1", "toolName": "shell_command", "reason": "needs approval"}
                        }
                    ]
                }
            }),
        };
        let second = tr.translate(&upd_ev);
        assert!(
            !second
                .messages
                .iter()
                .any(|m| matches!(m, PluginMessage::PermissionRequest { .. }))
        );
        assert!(second.messages.iter().any(|m| matches!(
            m,
            PluginMessage::Event {
                body: WireEventBody::ThoughtDelta { text },
                ..
            } if text == "Silent thought"
        )));
        assert!(second.messages.iter().any(|m| matches!(
            m,
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } if text == "Final non-streamed text"
        )));
    }
}
