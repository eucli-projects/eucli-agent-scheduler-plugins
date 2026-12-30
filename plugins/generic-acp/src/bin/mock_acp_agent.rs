//! Deterministic offline ACP v1 mock agent binary for generic-acp integration tests.
//!
//! Speaks standard ACP v1 JSON-RPC 2.0 over stdio via `agent_client_protocol::Agent::v1()`.
//! All diagnostics go strictly to stderr so stdout remains clean JSON-RPC.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, BooleanPropertySchema, CancelNotification, CloseSessionRequest,
    CloseSessionResponse, ContentBlock, ContentChunk, CreateElicitationRequest, ElicitationAction,
    ElicitationFormMode, ElicitationSchema, ElicitationSessionScope, EnumOption, Implementation,
    InitializeRequest, InitializeResponse, IntegerPropertySchema, LoadSessionRequest,
    LoadSessionResponse, MultiSelectPropertySchema, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus,
    PromptCapabilities, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities, SessionCloseCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption, SessionId,
    SessionNotification, SessionResumeCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse,
    StringPropertySchema, TextContent, ToolCall, ToolCallContent, ToolCallLocation, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::{
    Agent, Builder, Client, ConnectionTo, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse,
    Responder, Stdio, UntypedMessage,
};
use clap::{Parser, ValueEnum};
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ResumeMode {
    None,
    Resume,
    Load,
    Both,
}

#[derive(Debug, Parser)]
struct MockArgs {
    #[arg(long, value_enum, default_value_t = ResumeMode::Both)]
    resume_mode: ResumeMode,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    supports_image: bool,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    supports_embedded_context: bool,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    supports_close: bool,
    #[arg(long)]
    protocol_version: Option<u16>,
    #[arg(long)]
    agent_version: Option<String>,
}

#[derive(Debug, Clone)]
struct RawPromptRequest(PromptRequest);

#[derive(Debug, Clone)]
struct RawPromptResponse(Value);

impl JsonRpcMessage for RawPromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, agent_client_protocol::Error> {
        UntypedMessage::new("session/prompt", &self.0)
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, agent_client_protocol::Error> {
        PromptRequest::parse_message(method, params).map(Self)
    }
}

impl JsonRpcRequest for RawPromptRequest {
    type Response = RawPromptResponse;
}

impl JsonRpcResponse for RawPromptResponse {
    fn into_json(self, _method: &str) -> Result<Value, agent_client_protocol::Error> {
        Ok(self.0)
    }

    fn from_json(_method: &str, value: Value) -> Result<Self, agent_client_protocol::Error> {
        Ok(Self(value))
    }
}

#[derive(Clone, Default)]
struct MockState {
    cancels: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    options: Arc<Mutex<Vec<SessionConfigOption>>>,
    selected_values: Arc<Mutex<HashMap<String, String>>>,
    session_open_method: Arc<Mutex<HashMap<String, String>>>,
}

impl MockState {
    fn new() -> Self {
        let mut selected = HashMap::new();
        selected.insert("model_id".into(), "mock-model-1".into());
        selected.insert("reasoning_effort".into(), "medium".into());
        selected.insert("approval_mode".into(), "workspace-write".into());
        Self {
            cancels: Arc::new(Mutex::new(HashMap::new())),
            options: Arc::new(Mutex::new(Self::default_options())),
            selected_values: Arc::new(Mutex::new(selected)),
            session_open_method: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn current_options(&self) -> Vec<SessionConfigOption> {
        let selected = self
            .selected_values
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        let model = selected
            .get("model_id")
            .cloned()
            .unwrap_or_else(|| "mock-model-1".into());
        let effort = selected
            .get("reasoning_effort")
            .cloned()
            .unwrap_or_else(|| "medium".into());
        let mode = selected
            .get("approval_mode")
            .cloned()
            .unwrap_or_else(|| "workspace-write".into());
        vec![
            SessionConfigOption::select(
                "model_id",
                "Model",
                model,
                vec![
                    SessionConfigSelectOption::new("mock-model-1", "Mock Model 1"),
                    SessionConfigSelectOption::new("mock-model-2", "Mock Model 2"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "reasoning_effort",
                "Reasoning Effort",
                effort,
                vec![
                    SessionConfigSelectOption::new("low", "Low"),
                    SessionConfigSelectOption::new("medium", "Medium"),
                    SessionConfigSelectOption::new("max", "Max"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
            SessionConfigOption::select(
                "approval_mode",
                "Mode",
                mode,
                vec![
                    SessionConfigSelectOption::new("read-only", "Read Only"),
                    SessionConfigSelectOption::new("workspace-write", "Workspace Write"),
                    SessionConfigSelectOption::new("full-access", "Full Access"),
                ],
            )
            .category(SessionConfigOptionCategory::Mode),
        ]
    }

    fn default_options() -> Vec<SessionConfigOption> {
        vec![
            SessionConfigOption::select(
                "model_id",
                "Model",
                "mock-model-1",
                vec![
                    SessionConfigSelectOption::new("mock-model-1", "Mock Model 1"),
                    SessionConfigSelectOption::new("mock-model-2", "Mock Model 2"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "reasoning_effort",
                "Reasoning Effort",
                "medium",
                vec![
                    SessionConfigSelectOption::new("low", "Low"),
                    SessionConfigSelectOption::new("medium", "Medium"),
                    SessionConfigSelectOption::new("max", "Max"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
            SessionConfigOption::select(
                "approval_mode",
                "Mode",
                "workspace-write",
                vec![
                    SessionConfigSelectOption::new("read-only", "Read Only"),
                    SessionConfigSelectOption::new("workspace-write", "Workspace Write"),
                    SessionConfigSelectOption::new("full-access", "Full Access"),
                ],
            )
            .category(SessionConfigOptionCategory::Mode),
        ]
    }

    fn reset_cancel(&self, session_id: &str) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        if let Ok(mut map) = self.cancels.lock() {
            map.insert(session_id.to_string(), notify.clone());
        }
        notify
    }

    fn trigger_cancel(&self, session_id: &str) {
        if let Ok(map) = self.cancels.lock()
            && let Some(notify) = map.get(session_id)
        {
            notify.notify_waiters();
        }
    }
}

fn summarize_blocks(blocks: &[ContentBlock]) -> (String, String) {
    let mut text_parts = Vec::new();
    let mut summary = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => {
                text_parts.push(t.text.as_str());
                summary.push(format!("text:{}", t.text));
            }
            ContentBlock::Image(img) => {
                summary.push(format!("image:{}:{}", img.mime_type, img.data.len()));
            }
            ContentBlock::Resource(res) => match &res.resource {
                agent_client_protocol::v1::schema::EmbeddedResourceResource::TextResourceContents(
                    t,
                ) => {
                    summary.push(format!("resource:{}:{}", t.uri, t.text));
                }
                agent_client_protocol::v1::schema::EmbeddedResourceResource::BlobResourceContents(
                    b,
                ) => {
                    summary.push(format!("resource_blob:{}:{}", b.uri, b.blob.len()));
                }
                _ => summary.push("resource:other".into()),
            },
            ContentBlock::ResourceLink(link) => {
                summary.push(format!("resource_link:{}", link.uri));
            }
            _ => summary.push("other".into()),
        }
    }
    (text_parts.join("\n"), summary.join("|"))
}

fn text_chunk(text: impl Into<String>) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        text.into(),
    ))))
}

fn thought_chunk(text: impl Into<String>) -> SessionUpdate {
    SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        text.into(),
    ))))
}

fn send_update(cx: &ConnectionTo<Client>, session_id: &SessionId, update: SessionUpdate) {
    if let Err(err) = cx.send_notification(SessionNotification::new(session_id.clone(), update)) {
        eprintln!("mock-acp-agent: failed to send session/update: {err}");
    }
}

async fn run_prompt(
    request: PromptRequest,
    responder: Responder<RawPromptResponse>,
    cx: ConnectionTo<Client>,
    state: MockState,
    cancel_notify: Arc<Notify>,
) {
    let session_id = request.session_id.clone();
    let (text, summary) = summarize_blocks(&request.prompt);

    if text.contains("[crash]") {
        eprintln!("mock-acp-agent: simulated fatal stderr message");
        std::process::exit(42);
    }

    if text.contains("[state]") {
        let open_method = state
            .session_open_method
            .lock()
            .ok()
            .and_then(|m| m.get(session_id.0.as_ref()).cloned())
            .unwrap_or_else(|| "unknown".into());
        let selected = state
            .selected_values
            .lock()
            .map(|m| {
                let mut pairs: Vec<String> = m.iter().map(|(k, v)| format!("{k}={v}")).collect();
                pairs.sort();
                pairs.join(",")
            })
            .unwrap_or_default();
        let env_marker = std::env::var("MOCK_AGENT_ENV").unwrap_or_default();
        send_update(
            &cx,
            &session_id,
            text_chunk(format!(
                "open={open_method};opts={selected};env={env_marker}"
            )),
        );
        let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "end_turn" })));
        return;
    }

    if text.contains("[plan-tools]") {
        let plan = Plan::new(vec![
            PlanEntry::new(
                "Inspect files",
                PlanEntryPriority::High,
                PlanEntryStatus::Completed,
            ),
            PlanEntry::new(
                "Report result",
                PlanEntryPriority::Medium,
                PlanEntryStatus::InProgress,
            ),
        ]);
        send_update(&cx, &session_id, SessionUpdate::Plan(plan));
        send_update(&cx, &session_id, thought_chunk("Thinking through steps..."));

        let tool_started = ToolCall::new("tool-1", "Run check")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Pending)
            .locations(vec![ToolCallLocation::new("Cargo.toml")])
            .raw_input(json!({ "cmd": "cargo check" }));
        send_update(&cx, &session_id, SessionUpdate::ToolCall(tool_started));

        if let Ok(delta_update) = serde_json::from_value::<SessionUpdate>(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tool-1",
            "status": "in_progress",
            "_meta": {
                "terminal_output_delta": {
                    "stream": "stdout",
                    "data": "compiling...\n"
                }
            }
        })) {
            send_update(&cx, &session_id, delta_update);
        }

        let tool_done = ToolCallUpdate::new(
            "tool-1",
            ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![ToolCallContent::from(ContentBlock::Text(
                    TextContent::new("check succeeded"),
                ))]),
        );
        send_update(&cx, &session_id, SessionUpdate::ToolCallUpdate(tool_done));

        if let Ok(cmds) = serde_json::from_value::<SessionUpdate>(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{"name": "help", "description": "Show help"}]
        })) {
            send_update(&cx, &session_id, cmds);
        }

        if let Ok(usage_update) = serde_json::from_value::<SessionUpdate>(json!({
            "sessionUpdate": "usage_update",
            "used": 120,
            "size": 8192,
            "cost": { "amount": 0.015, "currency": "USD" }
        })) {
            send_update(&cx, &session_id, usage_update);
        }

        send_update(&cx, &session_id, text_chunk("All checks passed."));
        let _ = responder.respond(RawPromptResponse(json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 12,
                "outputTokens": 24,
                "cachedReadTokens": 4,
                "totalTokens": 36
            }
        })));
        return;
    }

    if text.contains("[permission-read]") || text.contains("[permission]") {
        let is_read = text.contains("[permission-read]");
        let tool_id = if is_read {
            "perm-read-1"
        } else {
            "perm-edit-1"
        };
        let tool_kind = if is_read {
            ToolKind::Read
        } else {
            ToolKind::Edit
        };
        let title = if is_read {
            "Read README.md"
        } else {
            "Edit config.toml"
        };

        send_update(
            &cx,
            &session_id,
            SessionUpdate::ToolCall(
                ToolCall::new(tool_id, title)
                    .kind(tool_kind)
                    .status(ToolCallStatus::Pending)
                    .raw_input(json!({ "path": title })),
            ),
        );

        let perm_req = RequestPermissionRequest::new(
            session_id.clone(),
            ToolCallUpdate::new(
                tool_id,
                ToolCallUpdateFields::new()
                    .title(title)
                    .kind(tool_kind)
                    .raw_input(json!({ "path": title })),
            ),
            vec![
                PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new(
                    "reject_once",
                    "Reject once",
                    PermissionOptionKind::RejectOnce,
                ),
                PermissionOption::new(
                    "reject_custom",
                    "Reject custom",
                    PermissionOptionKind::RejectOnce,
                ),
            ],
        );

        let outcome_str = match cx.send_request(perm_req).block_task().await {
            Ok(resp) => match resp.outcome {
                RequestPermissionOutcome::Selected(sel) => format!("selected:{}", sel.option_id.0),
                RequestPermissionOutcome::Cancelled => "cancelled".into(),
                _ => "other".into(),
            },
            Err(err) => format!("error:{err}"),
        };

        let status = if outcome_str.starts_with("selected:allow") {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        };
        send_update(
            &cx,
            &session_id,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                tool_id,
                ToolCallUpdateFields::new()
                    .status(status)
                    .raw_output(json!(outcome_str)),
            )),
        );
        send_update(
            &cx,
            &session_id,
            text_chunk(format!("permission={outcome_str}")),
        );
        let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "end_turn" })));
        return;
    }

    if text.contains("[elicitation]") {
        let schema = ElicitationSchema::new()
            .title("Deploy Confirmation")
            .description("Provide deployment inputs")
            .property(
                "env",
                StringPropertySchema::new()
                    .title("Environment")
                    .one_of(vec![
                        EnumOption::new("staging", "Staging"),
                        EnumOption::new("prod", "Production"),
                    ]),
                true,
            )
            .property(
                "replicas",
                IntegerPropertySchema::new().title("Replicas"),
                true,
            )
            .property(
                "dry_run",
                BooleanPropertySchema::new()
                    .title("Dry Run")
                    .default_value(true),
                false,
            )
            .property(
                "regions",
                MultiSelectPropertySchema::new(vec!["us-east".into(), "eu-west".into()])
                    .title("Regions"),
                false,
            );
        let req = CreateElicitationRequest::new(
            ElicitationFormMode::new(ElicitationSessionScope::new(session_id.clone()), schema),
            "Fill deploy parameters",
        );

        let result_text = match cx.send_request(req).block_task().await {
            Ok(resp) => match resp.action {
                ElicitationAction::Accept(acc) => {
                    let payload = serde_json::to_string(&acc.content).unwrap_or_default();
                    format!("elicitation=accept:{payload}")
                }
                ElicitationAction::Cancel => "elicitation=cancel".into(),
                ElicitationAction::Decline => "elicitation=decline".into(),
                _ => "elicitation=other".into(),
            },
            Err(err) => format!("elicitation=error:{err}"),
        };
        send_update(&cx, &session_id, text_chunk(result_text));
        let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "end_turn" })));
        return;
    }

    if text.contains("[slow]") {
        for idx in 0..80 {
            tokio::select! {
                _ = cancel_notify.notified() => {
                    let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "cancelled" })));
                    return;
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    send_update(&cx, &session_id, text_chunk(format!("tick-{idx} ")));
                }
            }
        }
        let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "end_turn" })));
        return;
    }

    send_update(&cx, &session_id, text_chunk(format!("echo:{summary}")));
    let _ = responder.respond(RawPromptResponse(json!({
        "stopReason": "end_turn",
        "usage": {
            "inputTokens": 5,
            "outputTokens": 7,
            "totalTokens": 12
        }
    })));
}

#[tokio::main]
async fn main() -> agent_client_protocol::Result<()> {
    let args = MockArgs::parse();
    let state = MockState::new();

    let new_state = state.clone();
    let load_state = state.clone();
    let resume_state = state.clone();
    let set_opt_state = state.clone();
    let prompt_state = state.clone();
    let cancel_state = state.clone();

    Builder::new(Agent)
        .name("mock-acp-agent")
        .on_receive_request(
            async move |initialize: InitializeRequest, responder, _cx| {
                let mut session_caps = SessionCapabilities::new();
                if matches!(args.resume_mode, ResumeMode::Resume | ResumeMode::Both) {
                    session_caps = session_caps.resume(SessionResumeCapabilities::new());
                }
                if args.supports_close {
                    session_caps = session_caps.close(SessionCloseCapabilities::new());
                }
                let caps = AgentCapabilities::new()
                    .load_session(matches!(
                        args.resume_mode,
                        ResumeMode::Load | ResumeMode::Both
                    ))
                    .prompt_capabilities(
                        PromptCapabilities::new()
                            .image(args.supports_image)
                            .embedded_context(args.supports_embedded_context),
                    )
                    .session_capabilities(session_caps);

                let negotiated_version = args
                    .protocol_version
                    .map(ProtocolVersion::from)
                    .unwrap_or(initialize.protocol_version);
                let agent_version = args.agent_version.as_deref().unwrap_or("0.1.0");
                responder.respond(
                    InitializeResponse::new(negotiated_version)
                        .agent_info(Implementation::new("mock-acp-agent", agent_version))
                        .agent_capabilities(caps),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_req: NewSessionRequest, responder, _cx| {
                let sid = "mock-session-1".to_string();
                if let Ok(mut methods) = new_state.session_open_method.lock() {
                    methods.insert(sid.clone(), "session/new".into());
                }
                let options = new_state
                    .options
                    .lock()
                    .map(|o| o.clone())
                    .unwrap_or_default();
                responder.respond(NewSessionResponse::new(sid).config_options(options))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: LoadSessionRequest, responder, cx| {
                let sid = req.session_id.clone();
                if let Ok(mut methods) = load_state.session_open_method.lock() {
                    methods.insert(sid.0.to_string(), "session/load".into());
                }
                // Simulate historical transcript replay during session/load.
                send_update(&cx, &sid, text_chunk("REPLAYED_HISTORY_NOISE"));
                let options = load_state
                    .options
                    .lock()
                    .map(|o| o.clone())
                    .unwrap_or_default();
                responder.respond(LoadSessionResponse::new().config_options(options))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: ResumeSessionRequest, responder, _cx| {
                let sid = req.session_id.0.to_string();
                if let Ok(mut methods) = resume_state.session_open_method.lock() {
                    methods.insert(sid, "session/resume".into());
                }
                let options = resume_state
                    .options
                    .lock()
                    .map(|o| o.clone())
                    .unwrap_or_default();
                responder.respond(ResumeSessionResponse::new().config_options(options))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, _cx| {
                let val_str = serde_json::to_value(&req.value)
                    .ok()
                    .and_then(|v| match v {
                        Value::String(s) => Some(s),
                        Value::Bool(b) => Some(b.to_string()),
                        Value::Object(map) => map.get("value").map(|inner| match inner {
                            Value::String(s) => s.clone(),
                            Value::Bool(b) => b.to_string(),
                            other => other.to_string(),
                        }),
                        other => Some(other.to_string()),
                    })
                    .unwrap_or_default();
                if let Ok(mut selected) = set_opt_state.selected_values.lock() {
                    selected.insert(req.config_id.0.to_string(), val_str);
                }
                let updated = set_opt_state.current_options();
                if let Ok(mut opts) = set_opt_state.options.lock() {
                    *opts = updated.clone();
                }
                responder.respond(SetSessionConfigOptionResponse::new(updated))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionModeRequest, responder, _cx| {
                if let Ok(mut selected) = state.selected_values.lock() {
                    selected.insert("mode".into(), req.mode_id.0.to_string());
                }
                responder.respond(SetSessionModeResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_req: CloseSessionRequest, responder, _cx| {
                responder.respond(CloseSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: RawPromptRequest, responder, cx| {
                let request = request.0;
                let cancel_notify = prompt_state.reset_cancel(&request.session_id.0);
                tokio::spawn(run_prompt(
                    request,
                    responder,
                    cx,
                    prompt_state.clone(),
                    cancel_notify,
                ));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |cancel: CancelNotification, _cx| {
                cancel_state.trigger_cancel(&cancel.session_id.0);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}
