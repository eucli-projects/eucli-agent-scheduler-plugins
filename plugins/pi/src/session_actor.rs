use std::collections::{BTreeMap, HashMap, VecDeque};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::config::{
    EffectiveSessionOptions, PermissionPolicy, PluginConfig, SteerDelivery, validate_steering_mode,
    validate_thinking_level,
};
use crate::extension_ui::{
    ExtensionUiAction, PendingUiDialog, build_confirm_reply, build_elicitation_reply,
    map_extension_ui_request,
};
use crate::mapper::{
    TurnStreamState, map_content_blocks, map_pi_turn_event, resolve_turn_completion,
};
use crate::options::{build_option_descriptors, resolve_model_target};
use crate::pi_wire::{
    PiCommandInfo, PiExtensionUiRequest, PiInboundRecord, PiModelInfo, PiRpcCommand, PiRpcResponse,
    PiSessionState, decode_pi_record, encode_pi_command,
};
use crate::process::PiProcess;
use crate::protocol::{
    PluginEnvelope, PluginMessage, WireContentBlock, WireEventBody, WireOptionDescriptor,
};

pub type OutboxTx = mpsc::UnboundedSender<PluginEnvelope>;

pub struct ActorExitNotice {
    pub session_id: String,
    pub generation: u64,
    pub reason: String,
}

pub enum SessionCommand {
    Update {
        request_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    },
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

pub struct PiSessionInitData {
    pub state: PiSessionState,
    pub models: Vec<PiModelInfo>,
    pub thinking_levels: Vec<String>,
    pub commands: Vec<PiCommandInfo>,
}

pub struct SessionActorInit {
    pub session_id: String,
    pub generation: u64,
    pub permission_policy: PermissionPolicy,
    pub plugin_config: PluginConfig,
    pub effective: EffectiveSessionOptions,
    pub init_data: PiSessionInitData,
    pub proc: PiProcess,
    pub outbox: OutboxTx,
    pub exit_tx: mpsc::UnboundedSender<ActorExitNotice>,
}

struct ActiveTurn {
    request_id: String,
    turn: u64,
    prompt_rpc_id: String,
    stream: TurnStreamState,
}

struct PendingSteer {
    request_id: String,
    turn: u64,
}

enum UpdateStepKind {
    SetModel {
        provider: String,
        model_id: String,
        qualified: String,
    },
    RefreshThinkingLevels,
    SetThinkingLevel(String),
    SetSteeringMode(String),
}

struct PendingUpdateStep {
    rpc_id: String,
    kind: UpdateStepKind,
}

struct ActiveSessionUpdate {
    request_id: String,
    pending_policy: Option<PermissionPolicy>,
    pending_steer_delivery: Option<SteerDelivery>,
    steps: VecDeque<PendingUpdateStep>,
    in_flight: Option<PendingUpdateStep>,
    applied_options: BTreeMap<String, Value>,
}

struct PlannedSessionUpdate {
    steps: VecDeque<PendingUpdateStep>,
    pending_steer_delivery: Option<SteerDelivery>,
    applied_options: BTreeMap<String, Value>,
}

pub struct SessionActor {
    session_id: String,
    generation: u64,
    permission_policy: PermissionPolicy,
    plugin_config: PluginConfig,
    effective: EffectiveSessionOptions,
    state: PiSessionState,
    models: Vec<PiModelInfo>,
    thinking_levels: Vec<String>,
    proc: PiProcess,
    outbox: OutboxTx,
    exit_tx: mpsc::UnboundedSender<ActorExitNotice>,
    active_turn: Option<ActiveTurn>,
    pending_steers: HashMap<String, PendingSteer>,
    active_update: Option<ActiveSessionUpdate>,
    update_queue: VecDeque<ActiveSessionUpdate>,
    pending_permissions: HashMap<String, PendingUiDialog>,
    pending_elicitations: HashMap<String, PendingUiDialog>,
}

impl SessionActor {
    pub fn new(init: SessionActorInit) -> Self {
        Self {
            session_id: init.session_id,
            generation: init.generation,
            permission_policy: init.permission_policy,
            plugin_config: init.plugin_config,
            effective: init.effective,
            state: init.init_data.state,
            models: init.init_data.models,
            thinking_levels: init.init_data.thinking_levels,
            proc: init.proc,
            outbox: init.outbox,
            exit_tx: init.exit_tx,
            active_turn: None,
            pending_steers: HashMap::new(),
            active_update: None,
            update_queue: VecDeque::new(),
            pending_permissions: HashMap::new(),
            pending_elicitations: HashMap::new(),
        }
    }

    pub async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>) {
        let mut close_reply = None;
        let mut unexpected_exit_reason: Option<String> = None;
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
                frame_res = self.proc.stdout_frames.next_frame() => {
                    if let Some(reason) = self.handle_pi_stdout_result(frame_res).await {
                        unexpected_exit_reason = Some(reason);
                        break;
                    }
                }
            }
        }
        self.fail_pending_updates("session closed before update completed");
        self.reject_pending_steers("session closed before steer completed");
        self.proc.shutdown().await;
        if let Some(reason) = unexpected_exit_reason {
            let _ = self.exit_tx.send(ActorExitNotice {
                session_id: self.session_id,
                generation: self.generation,
                reason,
            });
        }
        if let Some(reply) = close_reply {
            let _ = reply.send(());
        }
    }

    async fn handle_command(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::Update {
                request_id,
                options,
                permission_policy,
            } => {
                self.handle_session_update(request_id, options, permission_policy)
                    .await;
            }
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
            SessionCommand::Cancel => self.handle_cancel().await,
            SessionCommand::PermissionResponse { request_id, allow } => {
                self.reply_permission(&request_id, allow).await;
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
        let (message, images) = map_content_blocks(&blocks);
        let rpc_id = next_rpc_id("prompt");
        let cmd = PiRpcCommand::Prompt {
            id: rpc_id.clone(),
            message,
            images,
            streaming_behavior: None,
        };
        if let Err(err) = self.write_pi(&cmd).await {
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
            prompt_rpc_id: rpc_id,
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
        let (message, images) = map_content_blocks(&blocks);
        let rpc_id = next_rpc_id("steer");
        let cmd = match self.effective.steer_delivery {
            SteerDelivery::Steer => PiRpcCommand::Steer {
                id: rpc_id.clone(),
                message,
                images,
            },
            SteerDelivery::FollowUp => PiRpcCommand::FollowUp {
                id: rpc_id.clone(),
                message,
                images,
            },
        };
        if let Err(err) = self.write_pi(&cmd).await {
            self.emit(PluginMessage::SteerAck {
                request_id,
                session_id: self.session_id.clone(),
                turn,
                outcome: "rejected".into(),
                reason: Some(err),
            });
            return;
        }
        self.pending_steers
            .insert(rpc_id, PendingSteer { request_id, turn });
    }

    async fn handle_cancel(&mut self) {
        if let Some(active) = self.active_turn.as_mut() {
            active.stream.cancel_requested = true;
        }
        let cmd = PiRpcCommand::Abort {
            id: next_rpc_id("abort"),
        };
        if let Err(err) = self.write_pi(&cmd).await {
            eprintln!(
                "[pi][session={}] failed sending abort command: {err}",
                self.session_id
            );
        }
    }

    async fn handle_pi_stdout_result(
        &mut self,
        frame_res: Result<Option<String>, std::io::Error>,
    ) -> Option<String> {
        match frame_res {
            Ok(Some(line)) => {
                if !line.trim().is_empty() {
                    self.handle_pi_line(&line).await;
                }
                None
            }
            Ok(None) => Some(self.fail_on_child_eof().await),
            Err(err) => {
                let msg = format!("failed reading pi stdout: {err}");
                self.fail_all_with_message(msg.clone());
                Some(msg)
            }
        }
    }

    async fn handle_pi_line(&mut self, line: &str) {
        let record = match decode_pi_record(line) {
            Ok(r) => r,
            Err(err) => {
                eprintln!(
                    "[pi][session={}] ignoring unparseable stdout record: {err}",
                    self.session_id
                );
                return;
            }
        };
        match record {
            PiInboundRecord::Response(resp) => self.handle_rpc_response(resp).await,
            PiInboundRecord::ExtensionUiRequest(req) => self.handle_extension_ui(req).await,
            PiInboundRecord::AgentSettled { aborted } => self.complete_active_turn(aborted),
            PiInboundRecord::ThinkingLevelChanged { level } => {
                self.state.thinking_level = Some(level.clone());
                self.effective.effort = Some(level);
                if self.active_update.is_none() {
                    self.emit_events(vec![WireEventBody::OptionsUpdated {
                        options: self.current_wire_options(),
                    }]);
                }
            }
            other => {
                let ctx_window = self.state.model.as_ref().and_then(|m| m.context_window);
                if let Some(active) = self.active_turn.as_mut() {
                    let events = map_pi_turn_event(&mut active.stream, &other, ctx_window);
                    self.emit_events(events);
                }
            }
        }
    }

    async fn handle_rpc_response(&mut self, resp: PiRpcResponse) {
        if let Some(ref id) = resp.id {
            if self.try_handle_prompt_response(id, &resp) {
                return;
            }
            if self.try_handle_steer_response(id, &resp) {
                return;
            }
            if self.matches_active_update_step(id) {
                self.handle_update_step_response(resp).await;
                return;
            }
        }
        if !resp.success {
            let err = resp
                .error
                .unwrap_or_else(|| format!("Pi RPC '{}' failed", resp.command));
            eprintln!("[pi][session={}] RPC error: {err}", self.session_id);
        }
    }

    fn try_handle_prompt_response(&mut self, id: &str, resp: &PiRpcResponse) -> bool {
        let is_active = self
            .active_turn
            .as_ref()
            .is_some_and(|t| t.prompt_rpc_id == id);
        if !is_active {
            return false;
        }
        if !resp.success {
            let err = resp
                .error
                .clone()
                .unwrap_or_else(|| "Pi rejected prompt command".into());
            if let Some(active) = self.active_turn.take() {
                self.emit(PluginMessage::TurnCompleted {
                    request_id: Some(active.request_id),
                    session_id: self.session_id.clone(),
                    turn: active.turn,
                    stop_reason: "error".into(),
                    usage: None,
                    error: Some(err),
                });
            }
            return true;
        }
        let disposition = resp
            .data
            .as_ref()
            .and_then(|d| d.get("disposition"))
            .and_then(Value::as_str);
        if disposition == Some("handled") {
            self.complete_active_turn(false);
        }
        true
    }

    fn try_handle_steer_response(&mut self, id: &str, resp: &PiRpcResponse) -> bool {
        let Some(pending) = self.pending_steers.remove(id) else {
            return false;
        };
        let (outcome, reason) = if resp.success {
            let disp = resp
                .data
                .as_ref()
                .and_then(|d| d.get("disposition"))
                .and_then(Value::as_str);
            let mapped = if disp == Some("handled") {
                "injected"
            } else {
                "queued"
            };
            (mapped.to_string(), None)
        } else {
            (
                "rejected".to_string(),
                Some(
                    resp.error
                        .clone()
                        .unwrap_or_else(|| "Pi rejected steer command".into()),
                ),
            )
        };
        self.emit(PluginMessage::SteerAck {
            request_id: pending.request_id,
            session_id: self.session_id.clone(),
            turn: pending.turn,
            outcome,
            reason,
        });
        true
    }

    fn complete_active_turn(&mut self, aborted: bool) {
        if let Some(active) = self.active_turn.take() {
            self.pending_permissions.clear();
            self.pending_elicitations.clear();
            let summary = resolve_turn_completion(&active.stream, aborted);
            self.emit(PluginMessage::TurnCompleted {
                request_id: Some(active.request_id),
                session_id: self.session_id.clone(),
                turn: active.turn,
                stop_reason: summary.stop_reason,
                usage: summary.usage,
                error: summary.error,
            });
        }
    }

    async fn handle_extension_ui(&mut self, req: PiExtensionUiRequest) {
        let host_req_id = next_rpc_id("ui");
        match map_extension_ui_request(&self.session_id, host_req_id, self.permission_policy, &req)
        {
            ExtensionUiAction::ImmediateReply(reply) => {
                let _ = self.write_pi(&reply).await;
            }
            ExtensionUiAction::ForwardPermission {
                host_request_id,
                pending,
                host_message,
            } => {
                self.pending_permissions.insert(host_request_id, pending);
                self.emit(host_message);
            }
            ExtensionUiAction::ForwardElicitation {
                host_request_id,
                pending,
                host_message,
            } => {
                self.pending_elicitations.insert(host_request_id, pending);
                self.emit(host_message);
            }
            ExtensionUiAction::EmitNotice(body) => self.emit_events(vec![body]),
            ExtensionUiAction::Ignore => {}
        }
    }

    async fn reply_permission(&mut self, request_id: &str, allow: bool) {
        let Some(pending) = self.pending_permissions.remove(request_id) else {
            return;
        };
        let reply = build_confirm_reply(pending.pi_request_id, allow);
        if let Err(err) = self.write_pi(&reply).await {
            eprintln!(
                "[pi][session={}] failed writing confirm response: {err}",
                self.session_id
            );
        }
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
        let reply = build_elicitation_reply(pending.pi_request_id, status, answers);
        if let Err(err) = self.write_pi(&reply).await {
            eprintln!(
                "[pi][session={}] failed writing elicitation response: {err}",
                self.session_id
            );
        }
    }

    async fn handle_session_update(
        &mut self,
        request_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let parsed_policy = match permission_policy {
            Some(raw) => match PermissionPolicy::parse(&raw) {
                Ok(p) => Some(p),
                Err(err) => {
                    self.emit_update_error(request_id, BTreeMap::new(), err.to_string());
                    return;
                }
            },
            None => None,
        };

        let planned = match self.plan_updates(&options) {
            Ok(planned) => planned,
            Err(err) => {
                self.emit_update_error(request_id, BTreeMap::new(), err);
                return;
            }
        };

        if planned.steps.is_empty() {
            if let Some(policy) = parsed_policy {
                self.permission_policy = policy;
            }
            if let Some(delivery) = planned.pending_steer_delivery {
                self.effective.steer_delivery = delivery;
            }
            self.emit(PluginMessage::SessionUpdated {
                request_id,
                session_id: self.session_id.clone(),
                applied_options: planned.applied_options,
                options: self.current_wire_options(),
                error: None,
            });
            return;
        }

        self.update_queue.push_back(ActiveSessionUpdate {
            request_id,
            pending_policy: parsed_policy,
            pending_steer_delivery: planned.pending_steer_delivery,
            steps: planned.steps,
            in_flight: None,
            applied_options: planned.applied_options,
        });
        self.advance_session_updates().await;
    }

    fn plan_updates(
        &self,
        options: &BTreeMap<String, Value>,
    ) -> Result<PlannedSessionUpdate, String> {
        let mut steps = VecDeque::new();
        let mut pending_delivery = None;
        let mut applied = BTreeMap::new();

        for (key, value) in options {
            let val = parse_non_empty_option_str(key, value)?;
            match key.as_str() {
                "model" => {
                    let (provider, model_id) = resolve_model_target(
                        &val,
                        &self.models,
                        &self.plugin_config.default_provider,
                    )?;
                    let qualified = format!("{provider}/{model_id}");
                    steps.push_back(PendingUpdateStep {
                        rpc_id: next_rpc_id("set-model"),
                        kind: UpdateStepKind::SetModel {
                            provider,
                            model_id,
                            qualified,
                        },
                    });
                    steps.push_back(PendingUpdateStep {
                        rpc_id: next_rpc_id("get-thinking"),
                        kind: UpdateStepKind::RefreshThinkingLevels,
                    });
                }
                "effort" | "thinking" => {
                    validate_thinking_level(&val)?;
                    steps.push_back(PendingUpdateStep {
                        rpc_id: next_rpc_id("set-thinking"),
                        kind: UpdateStepKind::SetThinkingLevel(val),
                    });
                }
                "steering_mode" => {
                    validate_steering_mode(&val)?;
                    steps.push_back(PendingUpdateStep {
                        rpc_id: next_rpc_id("set-steer-mode"),
                        kind: UpdateStepKind::SetSteeringMode(val),
                    });
                }
                "steer_delivery" => {
                    let delivery = SteerDelivery::parse(&val)?;
                    pending_delivery = Some(delivery);
                    applied.insert(
                        "steer_delivery".into(),
                        Value::String(delivery.as_str().to_string()),
                    );
                }
                other => {
                    return Err(format!("unsupported session option '{other}' for Pi"));
                }
            }
        }
        Ok(PlannedSessionUpdate {
            steps,
            pending_steer_delivery: pending_delivery,
            applied_options: applied,
        })
    }

    async fn advance_session_updates(&mut self) {
        loop {
            if self.active_update.is_none() {
                self.active_update = self.update_queue.pop_front();
            }
            let Some(update) = self.active_update.as_mut() else {
                return;
            };
            if update.in_flight.is_some() {
                return;
            }
            let Some(step) = update.steps.pop_front() else {
                let finished = self.active_update.take().expect("active update present");
                if let Some(policy) = finished.pending_policy {
                    self.permission_policy = policy;
                }
                if let Some(delivery) = finished.pending_steer_delivery {
                    self.effective.steer_delivery = delivery;
                }
                self.emit(PluginMessage::SessionUpdated {
                    request_id: finished.request_id,
                    session_id: self.session_id.clone(),
                    applied_options: finished.applied_options,
                    options: self.current_wire_options(),
                    error: None,
                });
                continue;
            };

            let cmd = step_to_rpc_command(&step);
            if let Err(err) = self.write_pi(&cmd).await {
                let failed = self.active_update.take().expect("active update present");
                self.emit_update_error(failed.request_id, failed.applied_options, err);
                continue;
            }
            if let Some(active) = self.active_update.as_mut() {
                active.in_flight = Some(step);
            }
            return;
        }
    }

    fn matches_active_update_step(&self, id: &str) -> bool {
        self.active_update
            .as_ref()
            .and_then(|u| u.in_flight.as_ref())
            .is_some_and(|s| s.rpc_id == id)
    }

    async fn handle_update_step_response(&mut self, resp: PiRpcResponse) {
        let Some(step) = self.active_update.as_mut().and_then(|u| u.in_flight.take()) else {
            return;
        };
        if !resp.success {
            let failed = self.active_update.take().expect("active update present");
            let err = resp
                .error
                .unwrap_or_else(|| format!("Pi RPC '{}' failed", resp.command));
            self.emit_update_error(failed.request_id, failed.applied_options, err);
            self.advance_session_updates().await;
            return;
        }

        if let Some(upd) = self.active_update.as_mut() {
            match step.kind {
                UpdateStepKind::SetModel { qualified, .. } => {
                    if let Some(data) = resp.data
                        && let Ok(model_info) = serde_json::from_value::<PiModelInfo>(data)
                    {
                        self.state.model = Some(model_info);
                    }
                    self.effective.model = Some(qualified.clone());
                    upd.applied_options
                        .insert("model".into(), Value::String(qualified));
                }
                UpdateStepKind::RefreshThinkingLevels => {
                    if let Some(levels) = resp
                        .data
                        .as_ref()
                        .and_then(|d| d.get("levels"))
                        .and_then(Value::as_array)
                    {
                        let parsed: Vec<String> = levels
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect();
                        if !parsed.is_empty() {
                            self.thinking_levels = parsed;
                        }
                    }
                }
                UpdateStepKind::SetThinkingLevel(level) => {
                    self.state.thinking_level = Some(level.clone());
                    self.effective.effort = Some(level.clone());
                    upd.applied_options
                        .insert("effort".into(), Value::String(level));
                }
                UpdateStepKind::SetSteeringMode(mode) => {
                    self.state.steering_mode = Some(mode.clone());
                    self.effective.steering_mode = Some(mode.clone());
                    upd.applied_options
                        .insert("steering_mode".into(), Value::String(mode));
                }
            }
        }
        self.advance_session_updates().await;
    }

    fn current_wire_options(&self) -> Vec<WireOptionDescriptor> {
        build_option_descriptors(
            &self.models,
            &self.thinking_levels,
            Some(&self.state),
            &self.plugin_config,
            Some(&self.effective),
        )
    }

    fn fail_pending_updates(&mut self, message: &str) {
        if let Some(active) = self.active_update.take() {
            self.emit_update_error(active.request_id, active.applied_options, message.into());
        }
        while let Some(queued) = self.update_queue.pop_front() {
            self.emit_update_error(queued.request_id, queued.applied_options, message.into());
        }
    }

    fn reject_pending_steers(&mut self, reason: &str) {
        let drained: Vec<_> = self.pending_steers.drain().collect();
        for (_, steer) in drained {
            self.emit(PluginMessage::SteerAck {
                request_id: steer.request_id,
                session_id: self.session_id.clone(),
                turn: steer.turn,
                outcome: "rejected".into(),
                reason: Some(reason.into()),
            });
        }
    }

    fn emit_update_error(
        &self,
        request_id: String,
        applied_options: BTreeMap<String, Value>,
        error: String,
    ) {
        self.emit(PluginMessage::SessionUpdated {
            request_id,
            session_id: self.session_id.clone(),
            applied_options,
            options: self.current_wire_options(),
            error: Some(error),
        });
    }

    async fn fail_on_child_eof(&mut self) -> String {
        let stderr = self.proc.drain_and_read_stderr().await;
        let detail = if stderr.trim().is_empty() {
            "pi process exited unexpectedly".into()
        } else {
            format!("pi process exited unexpectedly: {}", stderr.trim())
        };
        self.fail_all_with_message(detail.clone());
        detail
    }

    fn fail_all_with_message(&mut self, message: String) {
        self.fail_pending_updates(&message);
        self.reject_pending_steers(&message);
        if let Some(active) = self.active_turn.take() {
            self.emit(PluginMessage::TurnCompleted {
                request_id: Some(active.request_id),
                session_id: self.session_id.clone(),
                turn: active.turn,
                stop_reason: "error".into(),
                usage: active.stream.last_usage,
                error: Some(message),
            });
        }
    }

    async fn write_pi(&mut self, cmd: &PiRpcCommand) -> Result<(), String> {
        let line = encode_pi_command(cmd).map_err(|e| e.to_string())?;
        self.proc
            .write_line(&line)
            .await
            .map_err(|e| format!("failed writing to pi stdin: {e}"))
    }

    fn emit(&self, msg: PluginMessage) {
        let _ = self.outbox.send(PluginEnvelope::new(msg));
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
}

fn step_to_rpc_command(step: &PendingUpdateStep) -> PiRpcCommand {
    match &step.kind {
        UpdateStepKind::SetModel {
            provider, model_id, ..
        } => PiRpcCommand::SetModel {
            id: step.rpc_id.clone(),
            provider: provider.clone(),
            model_id: model_id.clone(),
        },
        UpdateStepKind::RefreshThinkingLevels => PiRpcCommand::GetAvailableThinkingLevels {
            id: step.rpc_id.clone(),
        },
        UpdateStepKind::SetThinkingLevel(level) => PiRpcCommand::SetThinkingLevel {
            id: step.rpc_id.clone(),
            level: level.clone(),
        },
        UpdateStepKind::SetSteeringMode(mode) => PiRpcCommand::SetSteeringMode {
            id: step.rpc_id.clone(),
            mode: mode.clone(),
        },
    }
}

fn next_rpc_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4())
}

fn parse_non_empty_option_str(key: &str, value: &Value) -> Result<String, String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("option '{key}' must be a non-empty string"))
}
