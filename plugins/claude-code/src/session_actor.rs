use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::claude_wire::{
    AnthropicUserMessage, CanUseToolRequest, ClaudeResultMessage, ClaudeStdinMessage,
    ClaudeStdoutMessage, ElicitationControlRequest, InboundControlRequest, OutboundControlRequest,
    OutboundControlResponseBody, decode_claude_stdout, encode_claude_stdin,
};
use crate::compat::{UpstreamVersionStatus, check_upstream_version};
use crate::control_mapper::{
    build_elicitation_response, build_permission_response, default_permission_options,
    map_elicitation_fields, permission_title,
};
use crate::mapper::{
    TurnStreamState, map_assistant_message, map_content_blocks, map_result_message,
    map_stream_event, map_system_event, map_user_tool_results,
};
use crate::process::ClaudeProcess;
use crate::protocol::{PluginEnvelope, PluginMessage, WireContentBlock, WireEventBody};

pub type OutboxTx = mpsc::UnboundedSender<PluginEnvelope>;

pub enum SessionCommand {
    Prompt {
        request_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    },
    Steer {
        request_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    },
    Cancel,
    PermissionResponse {
        request_id: String,
        allow: bool,
        option_id: Option<String>,
        reason: Option<String>,
    },
    ElicitationResponse {
        request_id: String,
        status: String,
        answers: BTreeMap<String, Value>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

struct ActiveTurn {
    request_id: String,
    turn: u64,
    stream: TurnStreamState,
}

struct PendingPermission {
    claude_request_id: String,
    tool_use_id: String,
    original_input: Map<String, Value>,
}

struct PendingElicitation {
    claude_request_id: String,
}

pub struct SessionActor {
    session_id: String,
    permission_policy: String,
    init_reported_version: Option<String>,
    compat_checked: bool,
    proc: ClaudeProcess,
    outbox: OutboxTx,
    active_turn: Option<ActiveTurn>,
    pending_permissions: HashMap<String, PendingPermission>,
    pending_elicitations: HashMap<String, PendingElicitation>,
}

impl SessionActor {
    pub fn new(
        session_id: String,
        permission_policy: String,
        init_reported_version: Option<String>,
        proc: ClaudeProcess,
        outbox: OutboxTx,
    ) -> Self {
        Self {
            session_id,
            permission_policy,
            init_reported_version,
            compat_checked: false,
            proc,
            outbox,
            active_turn: None,
            pending_permissions: HashMap::new(),
            pending_elicitations: HashMap::new(),
        }
    }

    pub async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>) {
        if let Some(version) = self.init_reported_version.take() {
            self.check_upstream_compat(Some(&version), false);
        }
        let mut close_reply = None;
        loop {
            tokio::select! {
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(SessionCommand::Close { reply }) => {
                            close_reply = Some(reply);
                            break;
                        }
                        Some(cmd) => self.handle_command(cmd).await,
                        None => break,
                    }
                }
                line_res = self.proc.stdout_lines.next_line() => {
                    if !self.handle_claude_stdout_result(line_res).await {
                        break;
                    }
                }
            }
        }
        self.proc.shutdown().await;
        if let Some(reply) = close_reply {
            let _ = reply.send(());
        }
    }

    async fn handle_command(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::Prompt {
                request_id,
                turn,
                blocks,
            } => self.start_prompt(request_id, turn, blocks).await,
            SessionCommand::Steer {
                request_id,
                turn,
                blocks,
            } => self.handle_steer(request_id, turn, blocks).await,
            SessionCommand::Cancel => self.send_interrupt().await,
            SessionCommand::PermissionResponse {
                request_id,
                allow,
                option_id,
                reason,
            } => {
                self.reply_permission(&request_id, allow, option_id.as_deref(), reason.as_deref())
                    .await;
            }
            SessionCommand::ElicitationResponse {
                request_id,
                status,
                answers,
            } => self.reply_elicitation(&request_id, &status, &answers).await,
            SessionCommand::Close { .. } => {}
        }
    }

    async fn start_prompt(&mut self, request_id: String, turn: u64, blocks: Vec<WireContentBlock>) {
        if self.active_turn.is_some() {
            self.emit(PluginMessage::TurnCompleted {
                request_id: Some(request_id),
                session_id: self.session_id.clone(),
                turn,
                stop_reason: "error".into(),
                usage: None,
                error: Some("another turn is already active on this session".into()),
            });
            return;
        }
        let msg = ClaudeStdinMessage::User {
            message: AnthropicUserMessage {
                role: "user",
                content: map_content_blocks(&blocks),
            },
            parent_tool_use_id: None,
            priority: None,
        };
        if let Err(err) = self.write_claude(&msg).await {
            self.emit(PluginMessage::TurnCompleted {
                request_id: Some(request_id),
                session_id: self.session_id.clone(),
                turn,
                stop_reason: "error".into(),
                usage: None,
                error: Some(err),
            });
            return;
        }
        self.active_turn = Some(ActiveTurn {
            request_id,
            turn,
            stream: TurnStreamState::default(),
        });
    }

    async fn handle_steer(&mut self, request_id: String, turn: u64, blocks: Vec<WireContentBlock>) {
        if self.active_turn.is_none() {
            self.emit(PluginMessage::SteerAck {
                request_id,
                session_id: self.session_id.clone(),
                turn,
                outcome: "rejected".into(),
                reason: Some("no active turn to steer".into()),
            });
            return;
        }
        let msg = ClaudeStdinMessage::User {
            message: AnthropicUserMessage {
                role: "user",
                content: map_content_blocks(&blocks),
            },
            parent_tool_use_id: None,
            priority: Some("now".into()),
        };
        let (outcome, reason) = match self.write_claude(&msg).await {
            Ok(()) => ("injected".into(), None),
            Err(err) => ("rejected".into(), Some(err)),
        };
        self.emit(PluginMessage::SteerAck {
            request_id,
            session_id: self.session_id.clone(),
            turn,
            outcome,
            reason,
        });
    }

    async fn send_interrupt(&mut self) {
        let req = ClaudeStdinMessage::ControlRequest {
            request_id: format!("int-{}", Uuid::new_v4()),
            request: OutboundControlRequest::Interrupt,
        };
        if let Err(err) = self.write_claude(&req).await {
            eprintln!(
                "[claude-code][session={}] failed to send interrupt: {err}",
                self.session_id
            );
        }
    }

    async fn handle_claude_stdout_result(
        &mut self,
        line_res: Result<Option<String>, std::io::Error>,
    ) -> bool {
        match line_res {
            Ok(Some(line)) => {
                if !line.trim().is_empty() {
                    self.handle_claude_line(&line).await;
                }
                true
            }
            Ok(None) => {
                self.fail_active_turn_on_eof().await;
                false
            }
            Err(err) => {
                self.fail_active_turn_with_message(format!("failed reading claude stdout: {err}"));
                false
            }
        }
    }

    async fn handle_claude_line(&mut self, line: &str) {
        let msg = match decode_claude_stdout(line) {
            Ok(m) => m,
            Err(err) => {
                eprintln!(
                    "[claude-code][session={}] ignoring unparseable stdout line: {err}",
                    self.session_id
                );
                return;
            }
        };
        match msg {
            ClaudeStdoutMessage::System(sys) => {
                if sys.subtype == "init" {
                    self.check_upstream_compat(sys.claude_code_version.as_deref(), true);
                }
                self.emit_events(map_system_event(&sys));
            }
            ClaudeStdoutMessage::StreamEvent { event, .. } => {
                if let Some(active) = self.active_turn.as_mut() {
                    let events = map_stream_event(&mut active.stream, &event);
                    self.emit_events(events);
                }
            }
            ClaudeStdoutMessage::Assistant { message, error, .. } => {
                if let Some(active) = self.active_turn.as_mut() {
                    let events =
                        map_assistant_message(&mut active.stream, &message, error.as_deref());
                    self.emit_events(events);
                }
            }
            ClaudeStdoutMessage::User {
                message,
                tool_use_result,
                ..
            } => self.emit_events(map_user_tool_results(&message, tool_use_result.as_ref())),
            ClaudeStdoutMessage::Result(res) => self.complete_turn(res),
            ClaudeStdoutMessage::ControlRequest {
                request_id,
                request,
            } => {
                self.handle_inbound_control_request(request_id, request)
                    .await
            }
            ClaudeStdoutMessage::ControlCancelRequest { request_id } => {
                self.pending_permissions
                    .retain(|_, p| p.claude_request_id != request_id);
                self.pending_elicitations
                    .retain(|_, e| e.claude_request_id != request_id);
            }
            ClaudeStdoutMessage::ControlResponse { .. }
            | ClaudeStdoutMessage::KeepAlive
            | ClaudeStdoutMessage::Other => {}
        }
    }

    fn complete_turn(&mut self, res: ClaudeResultMessage) {
        let (events, mapped) = map_result_message(&res);
        self.emit_events(events);
        if let Some(active) = self.active_turn.take() {
            self.emit(PluginMessage::TurnCompleted {
                request_id: Some(active.request_id),
                session_id: self.session_id.clone(),
                turn: active.turn,
                stop_reason: mapped.stop_reason,
                usage: mapped.usage,
                error: mapped.error,
            });
        }
    }

    async fn handle_inbound_control_request(
        &mut self,
        claude_request_id: String,
        request: InboundControlRequest,
    ) {
        match request {
            InboundControlRequest::CanUseTool(req) => {
                self.handle_can_use_tool(claude_request_id, req).await;
            }
            InboundControlRequest::Elicitation(req) => {
                self.handle_elicitation_request(claude_request_id, req);
            }
            InboundControlRequest::Unsupported => {
                let err_resp = ClaudeStdinMessage::ControlResponse {
                    response: OutboundControlResponseBody::Error {
                        request_id: claude_request_id,
                        error: "unsupported inbound control request subtype".into(),
                    },
                };
                let _ = self.write_claude(&err_resp).await;
            }
        }
    }

    async fn handle_can_use_tool(&mut self, claude_request_id: String, req: CanUseToolRequest) {
        if self.permission_policy == "auto_approve" {
            let resp = build_permission_response(
                true,
                Some("allow_once"),
                None,
                &req.input,
                &req.tool_use_id,
            );
            self.send_control_success(claude_request_id, resp).await;
            return;
        }
        if self.permission_policy == "deny_all" {
            let resp = build_permission_response(
                false,
                Some("deny"),
                Some("Denied by session policy"),
                &req.input,
                &req.tool_use_id,
            );
            self.send_control_success(claude_request_id, resp).await;
            return;
        }

        let host_req_id = format!("perm-{}", Uuid::new_v4());
        self.pending_permissions.insert(
            host_req_id.clone(),
            PendingPermission {
                claude_request_id,
                tool_use_id: req.tool_use_id.clone(),
                original_input: req.input.clone(),
            },
        );
        self.emit(PluginMessage::PermissionRequest {
            request_id: host_req_id,
            session_id: self.session_id.clone(),
            tool_call_id: Some(req.tool_use_id.clone()),
            title: permission_title(&req),
            kind: Some(req.tool_name),
            input: Some(Value::Object(req.input)),
            options: default_permission_options(),
        });
    }

    fn handle_elicitation_request(
        &mut self,
        claude_request_id: String,
        req: ElicitationControlRequest,
    ) {
        let host_req_id = format!("elicit-{}", Uuid::new_v4());
        let title = if req.mcp_server_name.trim().is_empty() {
            "Input Required".into()
        } else {
            req.mcp_server_name.clone()
        };
        let description = if !req.message.trim().is_empty() {
            Some(req.message.clone())
        } else {
            req.url.clone()
        };
        let fields = map_elicitation_fields(&req);
        self.pending_elicitations.insert(
            host_req_id.clone(),
            PendingElicitation { claude_request_id },
        );
        self.emit(PluginMessage::ElicitationRequest {
            request_id: host_req_id,
            session_id: self.session_id.clone(),
            title,
            description,
            fields,
        });
    }

    async fn reply_permission(
        &mut self,
        request_id: &str,
        allow: bool,
        option_id: Option<&str>,
        reason: Option<&str>,
    ) {
        let Some(pending) = self.pending_permissions.remove(request_id) else {
            return;
        };
        let payload = build_permission_response(
            allow,
            option_id,
            reason,
            &pending.original_input,
            &pending.tool_use_id,
        );
        self.send_control_success(pending.claude_request_id, payload)
            .await;
    }

    async fn reply_elicitation(
        &mut self,
        request_id: &str,
        status: &str,
        answers: &BTreeMap<String, Value>,
    ) {
        let Some(pending) = self.pending_elicitations.remove(request_id) else {
            return;
        };
        let payload = build_elicitation_response(status, answers);
        self.send_control_success(pending.claude_request_id, payload)
            .await;
    }

    async fn send_control_success<T: serde::Serialize>(&mut self, request_id: String, payload: T) {
        let value = match serde_json::to_value(payload) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[claude-code] failed to serialize control response payload: {err}");
                return;
            }
        };
        let msg = ClaudeStdinMessage::ControlResponse {
            response: OutboundControlResponseBody::Success {
                request_id,
                response: value,
            },
        };
        if let Err(err) = self.write_claude(&msg).await {
            eprintln!(
                "[claude-code][session={}] failed writing control_response: {err}",
                self.session_id
            );
        }
    }

    async fn write_claude(&mut self, msg: &ClaudeStdinMessage) -> Result<(), String> {
        let line = encode_claude_stdin(msg).map_err(|e| e.to_string())?;
        self.proc
            .write_line(&line)
            .await
            .map_err(|e| format!("failed writing to claude stdin: {e}"))
    }

    async fn fail_active_turn_on_eof(&mut self) {
        let stderr = self.proc.recent_stderr().await;
        let detail = if stderr.trim().is_empty() {
            "claude process exited unexpectedly before completing turn".into()
        } else {
            format!("claude process exited unexpectedly: {}", stderr.trim())
        };
        self.fail_active_turn_with_message(detail);
    }

    fn fail_active_turn_with_message(&mut self, message: String) {
        if let Some(active) = self.active_turn.take() {
            self.emit(PluginMessage::TurnCompleted {
                request_id: Some(active.request_id),
                session_id: self.session_id.clone(),
                turn: active.turn,
                stop_reason: "error".into(),
                usage: None,
                error: Some(message),
            });
        }
    }

    fn check_upstream_compat(&mut self, detected: Option<&str>, log_if_missing: bool) {
        if self.compat_checked {
            return;
        }
        match check_upstream_version(detected) {
            UpstreamVersionStatus::InRange { .. } => {
                self.compat_checked = true;
            }
            UpstreamVersionStatus::Untested { warning, .. } => {
                self.compat_checked = true;
                eprintln!("[claude-code][session={}] WARN: {warning}", self.session_id);
                self.emit_events(vec![WireEventBody::Notice {
                    level: "warn".into(),
                    message: warning,
                }]);
            }
            UpstreamVersionStatus::Unparseable { raw } => {
                self.compat_checked = true;
                eprintln!(
                    "[claude-code][session={}] WARN: unparseable upstream claude_code_version '{raw}'; continuing normally",
                    self.session_id
                );
            }
            UpstreamVersionStatus::Missing => {
                if log_if_missing {
                    self.compat_checked = true;
                    eprintln!(
                        "[claude-code][session={}] INFO: upstream claude_code_version not reported; continuing normally",
                        self.session_id
                    );
                }
            }
        }
    }

    fn emit_events(&self, bodies: Vec<WireEventBody>) {
        let turn = self.active_turn.as_ref().map(|t| t.turn);
        for body in bodies {
            self.emit(PluginMessage::Event {
                session_id: self.session_id.clone(),
                turn,
                body,
                raw: None,
            });
        }
    }

    fn emit(&self, message: PluginMessage) {
        let _ = self.outbox.send(PluginEnvelope::new(message));
    }
}
