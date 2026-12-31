use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::codex_host::{CodexHost, CodexHostEvent, CodexHostPool};
use crate::compat::{UpstreamCompatCheck, check_initialize_response};
use crate::config::{
    ConfigError, PluginConfig, SessionLaunchOptions, map_permission_policy_to_approval,
    validate_live_approval_policy, validate_live_sandbox_mode, validate_permission_policy,
};
use crate::interactive::{
    PendingApproval, PendingElicitation, ServerRequestAction, build_approval_response,
    build_elicitation_response, handle_server_request,
};
use crate::mapper::{MappedNotification, map_notification};
use crate::options::{
    build_option_descriptors_with_current, map_content_blocks_to_user_input,
    map_sandbox_mode_to_policy,
};
use crate::process::ProcessError;
use crate::protocol::{
    PLUGIN_VERSION, PluginEnvelope, PluginMessage, SessionOpenMode, WireContentBlock,
    WireEventBody, WireManagedProcessKind, WireOptionDescriptor, WireUsage,
};
use crate::rpc::{RpcClient, RpcError, RpcId, RpcInbound, RpcTransport};

// Resource-protection ceiling for best-effort thread/unsubscribe during session close.
const UNSUBSCRIBE_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MAX_MODEL_LIST_PAGES: usize = 20;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("failed to launch codex app-server: {0}")]
    Process(#[from] ProcessError),
    #[error("codex app-server RPC error: {0}")]
    Rpc(#[from] RpcError),
    #[error("invalid session request: {0}")]
    InvalidRequest(String),
    #[error("codex app-server returned invalid response: {0}")]
    InvalidResponse(String),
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
        option_id: Option<String>,
    },
    ElicitationResponse {
        request_id: String,
        status: String,
        answers: BTreeMap<String, Value>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
    ForceDetach,
}

pub struct SessionHandle {
    pub tx: mpsc::UnboundedSender<SessionCommand>,
    pub join: tokio::task::JoinHandle<()>,
    pub host: Arc<CodexHost>,
}

pub struct OpenSessionRequest {
    pub session_id: String,
    pub mode: SessionOpenMode,
    pub external_session_id: Option<String>,
    pub cwd: String,
    pub options: BTreeMap<String, Value>,
    pub env: BTreeMap<String, String>,
    pub permission_policy: String,
    pub config: PluginConfig,
    pub use_shared_host: bool,
}

pub struct OpenedSession {
    pub handle: SessionHandle,
    pub external_session_id: String,
    pub applied_options: BTreeMap<String, Value>,
    pub options: Vec<WireOptionDescriptor>,
    pub compat_warning: Option<String>,
}

pub async fn fetch_model_list(transport: &RpcTransport) -> Result<Vec<Value>, RpcError> {
    let mut models = Vec::new();
    let mut cursor: Option<String> = None;

    for _ in 0..MAX_MODEL_LIST_PAGES {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let resp = transport.request("model/list", params).await?;
        if let Some(arr) = resp.get("data").and_then(Value::as_array) {
            models.extend(arr.iter().cloned());
        }
        cursor = resp
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    Ok(models)
}

pub async fn handshake_codex(rpc: &RpcClient) -> Result<Value, RpcError> {
    let init = rpc
        .request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "eucli-plugin-codex",
                    "version": PLUGIN_VERSION,
                },
                "capabilities": {
                    "experimentalApi": true,
                },
            }),
        )
        .await?;
    rpc.notify("initialized", json!({}))?;
    Ok(init)
}

pub async fn open_session(
    req: OpenSessionRequest,
    pool: CodexHostPool,
    host_event_tx: mpsc::UnboundedSender<CodexHostEvent>,
    host_tx: mpsc::UnboundedSender<PluginEnvelope>,
) -> Result<OpenedSession, SessionError> {
    let resume_thread_id = validate_open_mode(req.mode, req.external_session_id.as_deref())?;
    let launch_opts = req
        .config
        .resolve_session_options(&req.options, &req.permission_policy)?;

    let mut env = req.config.env.clone();
    env.extend(req.env.clone());
    let cwd_path = (!req.cwd.trim().is_empty()).then(|| Path::new(req.cwd.as_str()));

    let host = if req.use_shared_host {
        pool.get_or_spawn_shared(&req.config, cwd_path, host_event_tx)
            .await?
    } else {
        pool.spawn_isolated(&req.session_id, &req.config, cwd_path, &env, host_event_tx)
            .await?
    };

    let (method, params) = build_thread_open_params(resume_thread_id, &req.cwd, &launch_opts);
    let resp = match host.transport.request(method, params).await {
        Ok(val) => val,
        Err(err) => {
            if host.kind == WireManagedProcessKind::Session {
                host.terminate().await;
            }
            return Err(SessionError::Rpc(err));
        }
    };

    let Some(thread_id) = resp
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        if host.kind == WireManagedProcessKind::Session {
            host.terminate().await;
        }
        return Err(SessionError::InvalidResponse(
            "missing result.thread.id".into(),
        ));
    };

    let applied_options = extract_applied_options(&resp, &launch_opts);
    let inbound_rx = host.register_route(thread_id.clone());
    let options =
        build_option_descriptors_with_current(&host.models_data, &req.config, Some(&launch_opts));
    let compat_warning = host.compat_warning.clone();

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let actor = SessionActor {
        session_id: req.session_id,
        thread_id: thread_id.clone(),
        cwd: req.cwd,
        plugin_config: req.config,
        launch_opts,
        permission_policy: req.permission_policy,
        host: Arc::clone(&host),
        host_tx,
        active_turn: None,
        pending_permissions: HashMap::new(),
        pending_elicitations: HashMap::new(),
        next_req_seq: 1,
    };
    let join = tokio::spawn(actor.run(cmd_rx, inbound_rx));

    Ok(OpenedSession {
        handle: SessionHandle {
            tx: cmd_tx,
            join,
            host,
        },
        external_session_id: thread_id,
        applied_options,
        options,
        compat_warning,
    })
}

pub fn evaluate_upstream_compat(init_resp: &Value) -> Option<String> {
    match check_initialize_response(init_resp) {
        UpstreamCompatCheck::Compatible { .. } => None,
        UpstreamCompatCheck::Untested { warning, .. } => {
            tracing::warn!("{warning}");
            Some(warning)
        }
        UpstreamCompatCheck::Unparseable { diagnostic, .. } => {
            tracing::warn!("{diagnostic}");
            None
        }
    }
}

fn validate_open_mode(
    mode: SessionOpenMode,
    external_session_id: Option<&str>,
) -> Result<Option<&str>, SessionError> {
    match mode {
        SessionOpenMode::New => Ok(None),
        SessionOpenMode::Resume => {
            let id = external_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    SessionError::InvalidRequest(
                        "resume mode requires a non-empty externalSessionId".into(),
                    )
                })?;
            Ok(Some(id))
        }
    }
}

fn build_thread_open_params(
    resume_thread_id: Option<&str>,
    cwd: &str,
    opts: &SessionLaunchOptions,
) -> (&'static str, Value) {
    let mut map = Map::new();
    if let Some(tid) = resume_thread_id {
        map.insert("threadId".to_string(), json!(tid));
    }
    if !cwd.is_empty() {
        map.insert("cwd".to_string(), json!(cwd));
    }
    if let Some(model) = &opts.model {
        map.insert("model".to_string(), json!(model));
    }
    if let Some(policy) = &opts.approval_policy {
        map.insert("approvalPolicy".to_string(), json!(policy));
    }
    if let Some(sandbox) = &opts.sandbox_mode {
        map.insert("sandbox".to_string(), json!(sandbox));
    }
    if !opts.config_overrides.is_empty() {
        map.insert(
            "config".to_string(),
            Value::Object(opts.config_overrides.clone()),
        );
    }
    let method = if resume_thread_id.is_some() {
        "thread/resume"
    } else {
        "thread/start"
    };
    (method, Value::Object(map))
}

fn extract_applied_options(
    resp: &Value,
    launch_opts: &SessionLaunchOptions,
) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Some(model) = resp
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(launch_opts.model.as_deref())
    {
        out.insert("model".to_string(), json!(model));
    }
    if let Some(effort) = resp
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(launch_opts.effort.as_deref())
    {
        out.insert("effort".to_string(), json!(effort));
    }
    if let Some(policy) = resp
        .get("approvalPolicy")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(launch_opts.approval_policy.as_deref())
    {
        out.insert("approval_policy".to_string(), json!(policy));
    }
    if let Some(sandbox) = &launch_opts.sandbox_mode {
        out.insert("sandbox".to_string(), json!(sandbox));
    }
    out
}

struct ActiveTurn {
    host_request_id: String,
    host_turn: u64,
    codex_turn_id: String,
    last_usage: Option<WireUsage>,
    streamed_agent_items: HashSet<String>,
}

struct SessionActor {
    session_id: String,
    thread_id: String,
    cwd: String,
    plugin_config: PluginConfig,
    launch_opts: SessionLaunchOptions,
    permission_policy: String,
    host: Arc<CodexHost>,
    host_tx: mpsc::UnboundedSender<PluginEnvelope>,
    active_turn: Option<ActiveTurn>,
    pending_permissions: HashMap<String, PendingApproval>,
    pending_elicitations: HashMap<String, PendingElicitation>,
    next_req_seq: u64,
}

impl SessionActor {
    async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
        mut inbound_rx: mpsc::UnboundedReceiver<RpcInbound>,
    ) {
        let mut close_done: Option<oneshot::Sender<()>> = None;
        let mut graceful_close = false;
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    None | Some(SessionCommand::ForceDetach) => break,
                    Some(SessionCommand::Close { done }) => {
                        close_done = Some(done);
                        graceful_close = true;
                        break;
                    }
                    Some(other) => self.handle_command(other).await,
                },
                inbound = inbound_rx.recv() => match inbound {
                    None => {
                        if !self.host.was_intentionally_stopped() {
                            self.handle_child_disconnect();
                        }
                        break;
                    }
                    Some(msg) => self.handle_inbound(msg),
                },
            }
        }

        if graceful_close && self.host.is_alive() {
            let _ = tokio::time::timeout(
                UNSUBSCRIBE_SHUTDOWN_GRACE,
                self.host
                    .transport
                    .request("thread/unsubscribe", json!({ "threadId": self.thread_id })),
            )
            .await;
        }
        self.host.unregister_route(&self.thread_id);

        if let Some(done) = close_done {
            let _ = done.send(());
        }
    }

    async fn handle_command(&mut self, cmd: SessionCommand) {
        match cmd {
            SessionCommand::Update {
                request_id,
                options,
                permission_policy,
            } => self.handle_session_update(request_id, options, permission_policy),
            SessionCommand::Prompt {
                request_id,
                turn,
                blocks,
            } => self.start_turn(request_id, turn, blocks).await,
            SessionCommand::Steer {
                request_id,
                turn,
                blocks,
            } => self.handle_steer(request_id, turn, blocks),
            SessionCommand::Cancel => self.handle_cancel(),
            SessionCommand::PermissionResponse {
                request_id,
                allow,
                option_id,
            } => self.handle_permission_response(&request_id, allow, option_id.as_deref()),
            SessionCommand::ElicitationResponse {
                request_id,
                status,
                answers,
            } => self.handle_elicitation_response(&request_id, &status, &answers),
            SessionCommand::Close { .. } | SessionCommand::ForceDetach => {}
        }
    }

    async fn start_turn(&mut self, request_id: String, turn: u64, blocks: Vec<WireContentBlock>) {
        if self.active_turn.is_some() {
            self.send_host(PluginMessage::TurnCompleted {
                request_id: Some(request_id),
                session_id: self.session_id.clone(),
                turn,
                stop_reason: "error".to_string(),
                usage: None,
                error: Some("another turn is already active in this session".to_string()),
            });
            return;
        }

        let params = self.build_turn_start_params(&blocks);
        match self.host.transport.request("turn/start", params).await {
            Ok(resp) => {
                let codex_turn_id = resp
                    .pointer("/turn/id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.active_turn = Some(ActiveTurn {
                    host_request_id: request_id,
                    host_turn: turn,
                    codex_turn_id,
                    last_usage: None,
                    streamed_agent_items: HashSet::new(),
                });
            }
            Err(err) => {
                self.send_host(PluginMessage::TurnCompleted {
                    request_id: Some(request_id),
                    session_id: self.session_id.clone(),
                    turn,
                    stop_reason: "error".to_string(),
                    usage: None,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    fn build_turn_start_params(&self, blocks: &[WireContentBlock]) -> Value {
        let mut map = Map::new();
        map.insert("threadId".to_string(), json!(self.thread_id));
        map.insert(
            "input".to_string(),
            Value::Array(map_content_blocks_to_user_input(blocks)),
        );
        if !self.cwd.is_empty() {
            map.insert("cwd".to_string(), json!(self.cwd));
        }
        if let Some(model) = &self.launch_opts.model {
            map.insert("model".to_string(), json!(model));
        }
        if let Some(effort) = &self.launch_opts.effort {
            map.insert("effort".to_string(), json!(effort));
        }
        if let Some(policy) = &self.launch_opts.approval_policy {
            map.insert("approvalPolicy".to_string(), json!(policy));
        }
        if let Some(policy_obj) = self
            .launch_opts
            .sandbox_mode
            .as_deref()
            .and_then(map_sandbox_mode_to_policy)
        {
            map.insert("sandboxPolicy".to_string(), policy_obj);
        }
        Value::Object(map)
    }

    fn handle_steer(&self, request_id: String, turn: u64, blocks: Vec<WireContentBlock>) {
        let Some(active) = &self.active_turn else {
            self.send_host(PluginMessage::SteerAck {
                request_id,
                session_id: self.session_id.clone(),
                turn,
                outcome: "rejected".to_string(),
                reason: Some("no active turn to steer".to_string()),
            });
            return;
        };

        let transport = self.host.transport.clone();
        let host_tx = self.host_tx.clone();
        let session_id = self.session_id.clone();
        let params = json!({
            "threadId": self.thread_id,
            "expectedTurnId": active.codex_turn_id,
            "input": map_content_blocks_to_user_input(&blocks),
        });

        tokio::spawn(async move {
            let (outcome, reason) = match transport.request("turn/steer", params).await {
                Ok(_) => ("injected".to_string(), None),
                Err(err) => ("rejected".to_string(), Some(err.to_string())),
            };
            let _ = host_tx.send(PluginEnvelope::new(PluginMessage::SteerAck {
                request_id,
                session_id,
                turn,
                outcome,
                reason,
            }));
        });
    }

    fn handle_cancel(&self) {
        let Some(active) = &self.active_turn else {
            return;
        };
        let transport = self.host.transport.clone();
        let params = json!({
            "threadId": self.thread_id,
            "turnId": active.codex_turn_id,
        });
        tokio::spawn(async move {
            if let Err(err) = transport.request("turn/interrupt", params).await {
                tracing::warn!(%err, "turn/interrupt failed");
            }
        });
    }

    fn handle_permission_response(
        &mut self,
        request_id: &str,
        allow: bool,
        option_id: Option<&str>,
    ) {
        let Some(pending) = self.pending_permissions.remove(request_id) else {
            tracing::warn!(
                request_id,
                "received permission_response for unknown request"
            );
            return;
        };
        let result = build_approval_response(&pending.kind, allow, option_id);
        if let Err(err) = self.host.transport.respond_ok(pending.rpc_id, result) {
            tracing::warn!(%err, "failed to send approval response to codex app-server");
        }
    }

    fn handle_elicitation_response(
        &mut self,
        request_id: &str,
        status: &str,
        answers: &BTreeMap<String, Value>,
    ) {
        let Some(pending) = self.pending_elicitations.remove(request_id) else {
            tracing::warn!(
                request_id,
                "received elicitation_response for unknown request"
            );
            return;
        };
        let result = build_elicitation_response(&pending.kind, status, answers);
        if let Err(err) = self.host.transport.respond_ok(pending.rpc_id, result) {
            tracing::warn!(%err, "failed to send elicitation response to codex app-server");
        }
    }

    fn handle_inbound(&mut self, inbound: RpcInbound) {
        match inbound {
            RpcInbound::Notification { method, params } => {
                self.handle_notification(&method, &params);
            }
            RpcInbound::ServerRequest { id, method, params } => {
                self.handle_server_request(id, &method, &params);
            }
        }
    }

    fn handle_notification(&mut self, method: &str, params: &Value) {
        let mut fallback_set = HashSet::new();
        let streamed = self
            .active_turn
            .as_mut()
            .map_or(&mut fallback_set, |t| &mut t.streamed_agent_items);

        match map_notification(method, params, streamed) {
            MappedNotification::Event(body) => {
                self.send_host(PluginMessage::Event {
                    session_id: self.session_id.clone(),
                    turn: self.active_turn.as_ref().map(|t| t.host_turn),
                    body,
                    raw: None,
                });
            }
            MappedNotification::Usage(usage) => {
                if let Some(active) = self.active_turn.as_mut() {
                    active.last_usage = Some(usage.clone());
                }
                self.send_host(PluginMessage::Event {
                    session_id: self.session_id.clone(),
                    turn: self.active_turn.as_ref().map(|t| t.host_turn),
                    body: WireEventBody::UsageUpdated { usage },
                    raw: None,
                });
            }
            MappedNotification::TurnStarted { codex_turn_id } => {
                if let Some(active) = self.active_turn.as_mut()
                    && active.codex_turn_id.is_empty()
                {
                    active.codex_turn_id = codex_turn_id;
                }
            }
            MappedNotification::TurnCompleted(outcome) => {
                let matches_active = self.active_turn.as_ref().is_some_and(|a| {
                    a.codex_turn_id.is_empty()
                        || outcome.codex_turn_id.is_empty()
                        || a.codex_turn_id == outcome.codex_turn_id
                });
                if !matches_active {
                    return;
                }
                if let Some(active) = self.active_turn.take() {
                    self.pending_permissions.clear();
                    self.pending_elicitations.clear();
                    self.send_host(PluginMessage::TurnCompleted {
                        request_id: Some(active.host_request_id),
                        session_id: self.session_id.clone(),
                        turn: active.host_turn,
                        stop_reason: outcome.stop_reason,
                        usage: active.last_usage,
                        error: outcome.error,
                    });
                }
            }
            MappedNotification::Ignore => {}
        }
    }

    fn handle_server_request(&mut self, rpc_id: RpcId, method: &str, params: &Value) {
        let seq = self.next_req_seq;
        self.next_req_seq += 1;
        let host_request_id = format!("codex-{}-{seq}", self.session_id);

        match handle_server_request(
            &self.session_id,
            host_request_id,
            &self.permission_policy,
            rpc_id,
            method,
            params,
        ) {
            ServerRequestAction::ImmediateResponse { rpc_id, result } => {
                if let Err(err) = self.host.transport.respond_ok(rpc_id, result) {
                    tracing::warn!(%err, "failed to send immediate policy approval response");
                }
            }
            ServerRequestAction::ForwardPermission {
                host_request_id,
                pending,
                host_message,
            } => {
                self.pending_permissions.insert(host_request_id, pending);
                self.send_host(host_message);
            }
            ServerRequestAction::ForwardElicitation {
                host_request_id,
                pending,
                host_message,
            } => {
                self.pending_elicitations.insert(host_request_id, pending);
                self.send_host(host_message);
            }
            ServerRequestAction::UnsupportedMethod { rpc_id, method } => {
                let _ = self.host.transport.respond_error(
                    rpc_id,
                    -32601,
                    format!("unsupported codex server request: {method}"),
                );
            }
        }
    }

    fn handle_child_disconnect(&mut self) {
        let stderr = self.host.transport.stderr_snapshot();
        let message = if stderr.is_empty() {
            "codex app-server exited unexpectedly".to_string()
        } else {
            format!("codex app-server exited unexpectedly; stderr: {stderr}")
        };
        if let Some(active) = self.active_turn.take() {
            self.send_host(PluginMessage::TurnCompleted {
                request_id: Some(active.host_request_id),
                session_id: self.session_id.clone(),
                turn: active.host_turn,
                stop_reason: "error".to_string(),
                usage: active.last_usage,
                error: Some(message.clone()),
            });
        }
        self.send_host(PluginMessage::Event {
            session_id: self.session_id.clone(),
            turn: None,
            body: WireEventBody::Error {
                code: Some("process_exited".to_string()),
                message,
            },
            raw: None,
        });
    }

    fn current_wire_options(&self) -> Vec<WireOptionDescriptor> {
        build_option_descriptors_with_current(
            &self.host.models_data,
            &self.plugin_config,
            Some(&self.launch_opts),
        )
    }

    fn handle_session_update(
        &mut self,
        request_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let validated_policy = match permission_policy {
            Some(raw) => match validate_permission_policy(&raw) {
                Ok(norm) => Some(norm),
                Err(err) => {
                    self.send_host(PluginMessage::SessionUpdated {
                        request_id,
                        session_id: self.session_id.clone(),
                        applied_options: BTreeMap::new(),
                        options: self.current_wire_options(),
                        error: Some(err),
                    });
                    return;
                }
            },
            None => None,
        };

        let mut next_opts = self.launch_opts.clone();
        let mut applied_options = BTreeMap::new();
        let mut explicit_approval = false;
        let mut seen_sandbox: Option<String> = None;

        for (key, value) in &options {
            let parsed = match parse_non_empty_option_string(key, value) {
                Ok(v) => v,
                Err(err) => {
                    self.send_update_error(request_id, err);
                    return;
                }
            };
            match key.as_str() {
                "model" => next_opts.model = Some(parsed.clone()),
                "effort" => next_opts.effort = Some(parsed.clone()),
                "approval_policy" => {
                    if let Err(err) = validate_live_approval_policy(&parsed) {
                        self.send_update_error(request_id, err);
                        return;
                    }
                    explicit_approval = true;
                    next_opts.approval_policy = Some(parsed.clone());
                }
                "sandbox" | "sandbox_mode" => {
                    if let Err(err) = validate_live_sandbox_mode(&parsed) {
                        self.send_update_error(request_id, err);
                        return;
                    }
                    if let Some(prev) = &seen_sandbox
                        && prev != &parsed
                    {
                        self.send_update_error(
                            request_id,
                            "conflicting values for 'sandbox' and 'sandbox_mode'".into(),
                        );
                        return;
                    }
                    seen_sandbox = Some(parsed.clone());
                    next_opts.sandbox_mode = Some(parsed.clone());
                }
                other => {
                    self.send_update_error(
                        request_id,
                        format!("unsupported session option '{other}' for Codex"),
                    );
                    return;
                }
            }
            applied_options.insert(key.clone(), Value::String(parsed));
        }

        if let Some(policy) = validated_policy {
            if !explicit_approval && let Some(mapped) = map_permission_policy_to_approval(&policy) {
                next_opts.approval_policy = Some(mapped.to_string());
            }
            self.permission_policy = policy;
        }
        self.launch_opts = next_opts;

        self.send_host(PluginMessage::SessionUpdated {
            request_id,
            session_id: self.session_id.clone(),
            applied_options,
            options: self.current_wire_options(),
            error: None,
        });
    }

    fn send_update_error(&self, request_id: String, error: String) {
        self.send_host(PluginMessage::SessionUpdated {
            request_id,
            session_id: self.session_id.clone(),
            applied_options: BTreeMap::new(),
            options: self.current_wire_options(),
            error: Some(error),
        });
    }

    fn send_host(&self, message: PluginMessage) {
        let _ = self.host_tx.send(PluginEnvelope::new(message));
    }
}

fn parse_non_empty_option_string(key: &str, value: &Value) -> Result<String, String> {
    let raw = value
        .as_str()
        .ok_or_else(|| format!("session option '{key}' must be a string"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("session option '{key}' must not be empty"));
    }
    Ok(trimmed.to_string())
}
