use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::acp::{
    ACP_CLOSE_TIMEOUT, AcpCallError, AcpChannels, IncomingAgentNotification, IncomingAgentRequest,
    JSONRPC_METHOD_NOT_FOUND,
};
use crate::acp_host::AcpHost;
use crate::config::{AntigravityConfig, PermissionPolicy};
use crate::mapper::{self, AcpConfigOption, OUTPUT_LIMIT};
use crate::protocol::{
    PluginEnvelope, PluginMessage, WireContentBlock, WireEventBody, WireOptionDescriptor,
    WirePermissionOption,
};
use crate::session::SessionCommand;
use crate::session::handshake::{
    SessionRuntimeSettings, apply_acp_option_value, option_value_to_string,
};

type PromptFuture = Pin<Box<dyn Future<Output = Result<Value, AcpCallError>> + Send>>;

struct ActiveTurn {
    request_id: String,
    turn: u64,
    terminal_buf: HashMap<String, (String, usize)>,
    future: PromptFuture,
}

struct PendingPermission {
    rpc_id: Value,
    options: Vec<WirePermissionOption>,
    turn: Option<u64>,
}

pub(super) struct SessionDriver {
    session_id: String,
    acp_session_id: String,
    policy: PermissionPolicy,
    plugin_config: AntigravityConfig,
    settings: SessionRuntimeSettings,
    options: Vec<AcpConfigOption>,
    host: Arc<AcpHost>,
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    notif_rx: mpsc::UnboundedReceiver<IncomingAgentNotification>,
    req_rx: mpsc::UnboundedReceiver<IncomingAgentRequest>,
    active_turn: Option<ActiveTurn>,
    pending_perms: BTreeMap<String, PendingPermission>,
    next_perm_seq: u64,
    close_waiter: Option<oneshot::Sender<()>>,
}

pub(super) struct SessionDriverInit {
    pub session_id: String,
    pub acp_session_id: String,
    pub policy: PermissionPolicy,
    pub plugin_config: AntigravityConfig,
    pub settings: SessionRuntimeSettings,
    pub options: Vec<AcpConfigOption>,
    pub host: Arc<AcpHost>,
    pub outbound: mpsc::UnboundedSender<PluginEnvelope>,
    pub cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    pub channels: AcpChannels,
}

impl SessionDriver {
    pub(super) fn new(init: SessionDriverInit) -> Self {
        Self {
            session_id: init.session_id,
            acp_session_id: init.acp_session_id,
            policy: init.policy,
            plugin_config: init.plugin_config,
            settings: init.settings,
            options: init.options,
            host: init.host,
            outbound: init.outbound,
            cmd_rx: init.cmd_rx,
            notif_rx: init.channels.notifications,
            req_rx: init.channels.requests,
            active_turn: None,
            pending_perms: BTreeMap::new(),
            next_perm_seq: 0,
            close_waiter: None,
        }
    }

    pub(super) fn take_close_waiter(&mut self) -> Option<oneshot::Sender<()>> {
        self.close_waiter.take()
    }

    pub(super) async fn drive(&mut self) {
        let mut notif_closed = false;
        let mut req_closed = false;

        loop {
            if self.active_turn.is_none() && notif_closed {
                self.cancel_all_pending_permissions();
                self.host.unregister_route(&self.acp_session_id);
                if !self.host.was_intentionally_stopped() {
                    self.emit_event(
                        None,
                        WireEventBody::Error {
                            code: Some("acp_process_exited".into()),
                            message: self
                                .host
                                .rpc
                                .format_error("Antigravity ACP subprocess exited unexpectedly"),
                        },
                        None,
                    );
                }
                return;
            }

            tokio::select! {
                biased;
                maybe_notif = self.notif_rx.recv(), if !notif_closed => {
                    match maybe_notif {
                        Some(notif) => self.on_notification(notif),
                        None => notif_closed = true,
                    }
                }
                maybe_req = self.req_rx.recv(), if !req_closed => {
                    match maybe_req {
                        Some(req) => self.on_agent_request(req),
                        None => req_closed = true,
                    }
                }
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        None | Some(SessionCommand::ForceDetach) => {
                            self.cancel_all_pending_permissions();
                            self.host.unregister_route(&self.acp_session_id);
                            return;
                        }
                        Some(SessionCommand::Close { done }) => {
                            self.handle_close(done).await;
                            return;
                        }
                        Some(SessionCommand::Update {
                            request_id,
                            options,
                            permission_policy,
                        }) => {
                            self.handle_update(request_id, options, permission_policy)
                                .await;
                        }
                        Some(cmd) => self.on_command(cmd),
                    }
                }
                done = async {
                    (&mut self.active_turn.as_mut().expect("guarded").future).await
                }, if self.active_turn.is_some() => {
                    self.complete_active_turn(done);
                }
            }
        }
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.outbound.send(PluginEnvelope::new(message));
    }

    fn emit_event(&self, turn: Option<u64>, body: WireEventBody, raw: Option<Value>) {
        self.send(PluginMessage::Event {
            session_id: self.session_id.clone(),
            turn,
            body,
            raw,
        });
    }

    fn on_command(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::Prompt {
                request_id,
                turn,
                blocks,
            } => self.start_prompt(request_id, turn, blocks),
            SessionCommand::Cancel => {
                if self.active_turn.is_some() {
                    let _ = self.host.rpc.notify(
                        "session/cancel",
                        json!({ "sessionId": self.acp_session_id }),
                    );
                    self.cancel_all_pending_permissions();
                }
            }
            SessionCommand::PermissionResponse {
                request_id,
                allow,
                option_id,
            } => self.answer_permission(request_id, allow, option_id),
            SessionCommand::Update { .. }
            | SessionCommand::Close { .. }
            | SessionCommand::ForceDetach => {}
        }
    }

    fn current_wire_options(&self) -> Vec<WireOptionDescriptor> {
        mapper::merge_wire_options(
            &self.options,
            &self.plugin_config,
            self.settings.sandbox_active,
            self.settings.auto_review_active,
        )
    }

    async fn handle_update(
        &mut self,
        request_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let parsed_policy = match permission_policy {
            Some(raw) => match PermissionPolicy::parse(&raw) {
                Ok(policy) => Some(policy),
                Err(err) => {
                    self.send_update_error(request_id, BTreeMap::new(), err.to_string());
                    return;
                }
            },
            None => None,
        };

        if let Err(err) = self.validate_update_options(&options) {
            self.send_update_error(request_id, BTreeMap::new(), err);
            return;
        }

        if let Some(policy) = parsed_policy {
            self.policy = policy;
        }

        let mut applied_options = BTreeMap::new();
        for (key, raw_val) in &options {
            if let Err(err) = self
                .apply_single_update_option(key, raw_val, &mut applied_options)
                .await
            {
                self.send_update_error(request_id, applied_options, err);
                return;
            }
        }

        self.send(PluginMessage::SessionUpdated {
            request_id,
            session_id: self.session_id.clone(),
            applied_options,
            options: self.current_wire_options(),
            error: None,
        });
    }

    fn validate_update_options(&self, options: &BTreeMap<String, Value>) -> Result<(), String> {
        for (key, raw_val) in options {
            match key.as_str() {
                "sandbox" => {
                    let flag = raw_val
                        .as_bool()
                        .ok_or_else(|| "session option 'sandbox' must be a boolean".to_string())?;
                    if flag != self.settings.sandbox_active {
                        return Err(
                            "option 'sandbox' can only be configured when starting a session"
                                .to_string(),
                        );
                    }
                }
                "auto_review" => {
                    if !raw_val.is_boolean() {
                        return Err("session option 'auto_review' must be a boolean".to_string());
                    }
                }
                "systemPromptAppend" => {
                    if !raw_val.is_string() && !raw_val.is_null() {
                        return Err(
                            "session option 'systemPromptAppend' must be a string".to_string()
                        );
                    }
                }
                _ => {
                    let _ = option_value_to_string(key, raw_val)?;
                    if mapper::find_acp_option(&self.options, key).is_none() {
                        return Err(format!(
                            "Antigravity session offers no option matching '{key}'"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    async fn apply_single_update_option(
        &mut self,
        key: &str,
        raw_val: &Value,
        applied: &mut BTreeMap<String, Value>,
    ) -> Result<(), String> {
        match key {
            "sandbox" => {
                applied.insert(key.to_string(), Value::Bool(self.settings.sandbox_active));
                Ok(())
            }
            "auto_review" => {
                let flag = raw_val
                    .as_bool()
                    .unwrap_or(self.settings.auto_review_active);
                self.settings.auto_review_active = flag;
                self.settings.auto_review_meta = Some(flag);
                applied.insert(key.to_string(), Value::Bool(flag));
                Ok(())
            }
            "systemPromptAppend" => {
                let next = raw_val
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                self.settings.system_prompt_append = next;
                applied.insert(key.to_string(), raw_val.clone());
                Ok(())
            }
            _ => {
                apply_acp_option_value(
                    &self.host.rpc,
                    &self.acp_session_id,
                    key,
                    raw_val,
                    &mut self.options,
                    true,
                )
                .await?;
                applied.insert(key.to_string(), raw_val.clone());
                Ok(())
            }
        }
    }

    fn send_update_error(
        &self,
        request_id: String,
        applied_options: BTreeMap<String, Value>,
        error: String,
    ) {
        self.send(PluginMessage::SessionUpdated {
            request_id,
            session_id: self.session_id.clone(),
            applied_options,
            options: self.current_wire_options(),
            error: Some(error),
        });
    }

    fn start_prompt(&mut self, request_id: String, turn: u64, blocks: Vec<WireContentBlock>) {
        if self.active_turn.is_some() {
            self.send(PluginMessage::TurnCompleted {
                request_id: Some(request_id),
                session_id: self.session_id.clone(),
                turn,
                stop_reason: "refusal".into(),
                usage: None,
                error: Some("another turn is already active on this session".into()),
            });
            return;
        }

        let params = match mapper::build_prompt_params(
            &self.acp_session_id,
            &blocks,
            &self.host.caps.prompt,
            self.settings.system_prompt_append.as_deref(),
            self.settings.auto_review_meta,
        ) {
            Ok(p) => p,
            Err(err) => {
                self.send(PluginMessage::TurnCompleted {
                    request_id: Some(request_id),
                    session_id: self.session_id.clone(),
                    turn,
                    stop_reason: "refusal".into(),
                    usage: None,
                    error: Some(err),
                });
                return;
            }
        };

        let rpc = self.host.rpc.clone();
        let future: PromptFuture =
            Box::pin(async move { rpc.request("session/prompt", params).await });
        self.active_turn = Some(ActiveTurn {
            request_id,
            turn,
            terminal_buf: HashMap::new(),
            future,
        });
    }

    fn on_notification(&mut self, notif: IncomingAgentNotification) {
        if notif.method != "session/update" {
            return;
        }
        let update = notif.params.get("update").cloned().unwrap_or(Value::Null);
        self.buffer_terminal_delta(&update);
        self.sync_local_options(&update);

        let turn_id = self.active_turn.as_ref().map(|t| t.turn);
        let bodies = mapper::map_session_update(&update);
        for mut body in bodies {
            self.attach_buffered_tool_output(&mut body);
            self.emit_event(turn_id, body, Some(notif.params.clone()));
        }
    }

    fn buffer_terminal_delta(&mut self, update: &Value) {
        let Some(turn) = self.active_turn.as_mut() else {
            return;
        };
        let Some((tool_id, _, chunk)) = mapper::extract_terminal_output_delta(update) else {
            return;
        };
        let (buf, dropped) = turn.terminal_buf.entry(tool_id).or_default();
        let mut room = OUTPUT_LIMIT.saturating_sub(buf.len()).min(chunk.len());
        while !chunk.is_char_boundary(room) {
            room -= 1;
        }
        buf.push_str(&chunk[..room]);
        *dropped += chunk.len() - room;
    }

    fn sync_local_options(&mut self, update: &Value) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("config_option_update") => {
                let parsed = mapper::parse_acp_options(update);
                if !parsed.is_empty() {
                    self.options = parsed;
                }
            }
            Some("current_mode_update") => {
                if let Some(mode_id) = update.get("currentModeId").and_then(Value::as_str)
                    && let Some(opt) = self
                        .options
                        .iter_mut()
                        .find(|o| o.id == "mode" || o.category.as_deref() == Some("mode"))
                {
                    opt.current = mode_id.to_string();
                }
            }
            _ => {}
        }
    }

    fn attach_buffered_tool_output(&mut self, body: &mut WireEventBody) {
        let Some(turn) = self.active_turn.as_mut() else {
            return;
        };
        if let WireEventBody::ToolCompleted {
            id,
            status,
            output,
            error,
        } = body
            && let Some((buf, dropped)) = turn.terminal_buf.remove(id.as_str())
            && !buf.trim().is_empty()
        {
            let capped = mapper::cap_output(&buf, dropped);
            if status == "failed" && error.is_none() {
                *error = Some(capped);
            } else if status != "failed" && output.is_none() {
                *output = Some(capped);
            }
        }
    }

    fn on_agent_request(&mut self, req: IncomingAgentRequest) {
        if req.method != "session/request_permission" {
            let _ = self.host.rpc.respond_error(
                req.id,
                JSONRPC_METHOD_NOT_FOUND,
                &format!("unsupported client method '{}'", req.method),
            );
            return;
        }

        let parsed = mapper::parse_permission_request(&req.params);
        let turn = self.active_turn.as_ref().map(|t| t.turn);

        match self.policy {
            PermissionPolicy::Manual => {
                self.next_perm_seq += 1;
                let perm_id = format!("{}-perm-{}", self.session_id, self.next_perm_seq);
                self.send(PluginMessage::PermissionRequest {
                    request_id: perm_id.clone(),
                    session_id: self.session_id.clone(),
                    tool_call_id: parsed.tool_call_id,
                    title: parsed.title,
                    kind: parsed.kind,
                    input: parsed.input,
                    options: parsed.options.clone(),
                });
                self.pending_perms.insert(
                    perm_id,
                    PendingPermission {
                        rpc_id: req.id,
                        options: parsed.options,
                        turn,
                    },
                );
            }
            PermissionPolicy::AutoApprove => {
                self.auto_answer_permission(req.id, &parsed, turn, true)
            }
            PermissionPolicy::DenyAll => self.auto_answer_permission(req.id, &parsed, turn, false),
            PermissionPolicy::AutoApproveReads => {
                let allow = mapper::is_read_only_tool_kind(parsed.kind.as_deref());
                self.auto_answer_permission(req.id, &parsed, turn, allow);
            }
        }
    }

    fn auto_answer_permission(
        &self,
        rpc_id: Value,
        parsed: &mapper::ParsedPermissionRequest,
        turn: Option<u64>,
        allow: bool,
    ) {
        let chosen = mapper::pick_permission_option(&parsed.options, allow);
        let outcome = mapper::build_permission_outcome(chosen.as_deref());
        let _ = self.host.rpc.respond_result(rpc_id, outcome);
        self.emit_event(
            turn,
            WireEventBody::Notice {
                level: "info".into(),
                message: format!(
                    "permission '{}' {} by policy {:?}",
                    parsed.title,
                    if allow { "approved" } else { "denied" },
                    self.policy
                ),
            },
            None,
        );
    }

    fn answer_permission(&mut self, request_id: String, allow: bool, option_id: Option<String>) {
        let Some(open) = self.pending_perms.remove(&request_id) else {
            self.send(PluginMessage::Error {
                request_id: Some(request_id.clone()),
                session_id: Some(self.session_id.clone()),
                code: "permission_not_found".into(),
                message: format!("permission request '{request_id}' not found"),
            });
            return;
        };

        let chosen = match option_id {
            Some(explicit) => {
                if !open.options.iter().any(|opt| opt.id == explicit) {
                    self.pending_perms.insert(request_id.clone(), open);
                    self.send(PluginMessage::Error {
                        request_id: Some(request_id.clone()),
                        session_id: Some(self.session_id.clone()),
                        code: "invalid_permission_option".into(),
                        message: format!(
                            "option '{explicit}' is not valid for permission '{request_id}'"
                        ),
                    });
                    return;
                }
                Some(explicit)
            }
            None => mapper::pick_permission_option(&open.options, allow),
        };

        let outcome = mapper::build_permission_outcome(chosen.as_deref());
        if let Err(err) = self.host.rpc.respond_result(open.rpc_id, outcome) {
            self.send(PluginMessage::Error {
                request_id: Some(request_id),
                session_id: Some(self.session_id.clone()),
                code: "acp_respond_failed".into(),
                message: err,
            });
        }
    }

    fn complete_active_turn(&mut self, done: Result<Value, AcpCallError>) {
        while let Ok(notif) = self.notif_rx.try_recv() {
            self.on_notification(notif);
        }
        let Some(finished) = self.active_turn.take() else {
            return;
        };
        self.cancel_turn_pending_permissions(finished.turn);

        match done {
            Ok(raw) => {
                let stop_reason = mapper::map_stop_reason(&raw);
                let usage = mapper::map_turn_usage(&raw);
                self.send(PluginMessage::TurnCompleted {
                    request_id: Some(finished.request_id),
                    session_id: self.session_id.clone(),
                    turn: finished.turn,
                    stop_reason,
                    usage,
                    error: None,
                });
            }
            Err(err) => {
                let detail = self.host.rpc.format_error(&err.to_string());
                self.send(PluginMessage::TurnCompleted {
                    request_id: Some(finished.request_id),
                    session_id: self.session_id.clone(),
                    turn: finished.turn,
                    stop_reason: "refusal".into(),
                    usage: None,
                    error: Some(detail),
                });
            }
        }
    }

    async fn handle_close(&mut self, done: oneshot::Sender<()>) {
        if self.active_turn.is_some() {
            let _ = self.host.rpc.notify(
                "session/cancel",
                json!({ "sessionId": self.acp_session_id }),
            );
        }
        self.cancel_all_pending_permissions();
        self.close_waiter = Some(done);
        if self.host.caps.session.close && self.host.is_alive() {
            let _ = self
                .host
                .rpc
                .request_bounded(
                    "session/close",
                    json!({ "sessionId": self.acp_session_id }),
                    ACP_CLOSE_TIMEOUT,
                )
                .await;
        }
        self.host.unregister_route(&self.acp_session_id);
    }

    fn cancel_all_pending_permissions(&mut self) {
        let cancelled = mapper::build_permission_outcome(None);
        for (_, open) in std::mem::take(&mut self.pending_perms) {
            let _ = self.host.rpc.respond_result(open.rpc_id, cancelled.clone());
        }
    }

    fn cancel_turn_pending_permissions(&mut self, turn: u64) {
        let ids: Vec<String> = self
            .pending_perms
            .iter()
            .filter(|(_, p)| p.turn == Some(turn))
            .map(|(k, _)| k.clone())
            .collect();
        let cancelled = mapper::build_permission_outcome(None);
        for id in ids {
            if let Some(open) = self.pending_perms.remove(&id) {
                let _ = self.host.rpc.respond_result(open.rpc_id, cancelled.clone());
            }
        }
    }
}
