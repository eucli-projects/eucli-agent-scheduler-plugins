use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, CloseSessionRequest, CreateElicitationRequest,
    CreateElicitationResponse, ElicitationCapabilities, ElicitationFormCapabilities,
    Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest, NewSessionRequest,
    PromptRequest, RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SessionId, SessionNotification, SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Builder, Client, ConnectionTo, JsonRpcMessage, JsonRpcRequest,
    JsonRpcResponse, LineDirection, Responder, UntypedMessage,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::acp_map::{self, AcpConfigOption};
use crate::acp_turn::{
    self, ActiveTurn, PendingElicitation, PendingPermission, PromptFuture, TurnResponder,
};
use crate::compat;
use crate::config::{
    PermissionPolicy, PluginConfig, RESERVED_COMMAND_OPTION, prepare_subprocess_command,
};
use crate::protocol::{
    PluginEnvelope, PluginMessage, SessionOpenMode, WireContentBlock, WireEventBody,
    WireOptionDescriptor,
};

/// Bounded timeout for ACP subprocess handshake (`initialize` + open/resume + initial options).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded timeout for short-lived `session_options` discovery probes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded timeout for cooperative ACP `session/close` before transport teardown.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_TAIL_LINES: usize = 20;

type OpenSlot = Arc<Mutex<Option<oneshot::Sender<Result<SessionOpenOutcome, String>>>>>;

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
pub(crate) struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    fn push(&self, line: &str) {
        if let Ok(mut lines) = self.0.lock() {
            if lines.len() == STDERR_TAIL_LINES {
                lines.pop_front();
            }
            lines.push_back(line.to_string());
        }
    }

    pub(crate) fn text(&self) -> String {
        self.0
            .lock()
            .map(|lines| lines.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct SessionLaunch {
    pub session_id: String,
    pub mode: SessionOpenMode,
    pub external_session_id: Option<String>,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub options: BTreeMap<String, Value>,
    pub permission_policy: PermissionPolicy,
    pub plugin_config: PluginConfig,
}

#[derive(Debug)]
pub struct SessionOpenOutcome {
    pub external_session_id: String,
    pub applied_options: BTreeMap<String, Value>,
    pub options: Vec<WireOptionDescriptor>,
    pub compatibility_warnings: Vec<String>,
}

#[derive(Debug)]
pub enum SessionCommand {
    Prompt {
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
}

pub struct SessionHandle {
    pub cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    pub task: JoinHandle<()>,
}

pub async fn spawn_session(
    launch: SessionLaunch,
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
) -> Result<(SessionOpenOutcome, SessionHandle), String> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (open_tx, open_rx) = oneshot::channel();
    let task = tokio::spawn(run_session_task(launch, cmd_rx, outbound, open_tx));

    match open_rx.await {
        Ok(Ok(outcome)) => Ok((outcome, SessionHandle { cmd_tx, task })),
        Ok(Err(err)) => {
            let _ = task.await;
            Err(err)
        }
        Err(_) => {
            let _ = task.await;
            Err("ACP session task terminated before completing handshake".to_string())
        }
    }
}

pub async fn probe_session_options(
    command: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
) -> Result<Vec<WireOptionDescriptor>, String> {
    let (agent, stderr, display_prog) = build_acp_agent(&command, &env)?;
    let (result_tx, result_rx) = oneshot::channel();
    let slot = Arc::new(Mutex::new(Some(result_tx)));
    let slot_inner = slot.clone();

    let connect_fut =
        Builder::new(Client).connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            let probe = async {
                let init = send_initialize(&cx).await?;
                if let Some(warning) = compat::evaluate_protocol_compatibility(
                    init.protocol_version,
                    init.agent_info.as_ref(),
                ) {
                    tracing::warn!("{warning}");
                }
                let created = cx
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await
                    .map_err(|e| describe_acp_error(&e))?;
                let raw = serde_json::to_value(&created).unwrap_or(Value::Null);
                let options = acp_map::parse_config_options(&raw)
                    .into_iter()
                    .map(|opt| opt.to_wire())
                    .collect::<Vec<_>>();
                if init.agent_capabilities.session_capabilities.close.is_some() {
                    let _ = tokio::time::timeout(
                        CLOSE_TIMEOUT,
                        cx.send_request(CloseSessionRequest::new(created.session_id))
                            .block_task(),
                    )
                    .await;
                }
                Ok::<Vec<WireOptionDescriptor>, String>(options)
            };
            let outcome = match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
                Ok(res) => res,
                Err(_) => Err(format!(
                    "timed out probing ACP session options after {}s",
                    PROBE_TIMEOUT.as_secs()
                )),
            };
            if let Ok(mut guard) = slot_inner.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(outcome);
            }
            Ok(())
        });

    match tokio::time::timeout(PROBE_TIMEOUT + CLOSE_TIMEOUT, connect_fut).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let msg = format_process_error(&display_prog, &describe_acp_error(&err), &stderr);
            if let Ok(mut guard) = slot.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(Err(msg));
            }
        }
        Err(_) => {
            let msg = format!(
                "timed out waiting for ACP probe process '{display_prog}' after {}s",
                PROBE_TIMEOUT.as_secs()
            );
            if let Ok(mut guard) = slot.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(Err(msg));
            }
        }
    }

    match result_rx.await {
        Ok(res) => res,
        Err(_) => Err(format!(
            "ACP probe process '{display_prog}' exited without returning options"
        )),
    }
}

fn build_acp_agent(
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<(AcpAgent, StderrTail, String), String> {
    let prepared = prepare_subprocess_command(command, env)?;
    let stderr = StderrTail::default();
    let tail = stderr.clone();
    let agent = AcpAgent::new(
        AcpAgentConfig::new(&prepared.program)
            .args(prepared.args)
            .envs(env.iter().map(|(k, v)| (k.clone(), v.clone()))),
    )
    .with_debug(move |line, direction| {
        if matches!(direction, LineDirection::Stderr) {
            tail.push(line);
        }
    });
    Ok((agent, stderr, prepared.display_program))
}

async fn send_initialize(cx: &ConnectionTo<Agent>) -> Result<InitializeResponse, String> {
    let caps = ClientCapabilities::new()
        .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
    let req = InitializeRequest::new(ProtocolVersion::V1)
        .client_info(Implementation::new(
            "eucli-plugin-generic-acp",
            env!("CARGO_PKG_VERSION"),
        ))
        .client_capabilities(caps);
    cx.send_request(req)
        .block_task()
        .await
        .map_err(|err| describe_acp_error(&err))
}

pub(crate) fn describe_acp_error(error: &agent_client_protocol::Error) -> String {
    serde_json::to_value(error)
        .ok()
        .and_then(|value| {
            value.get("data").and_then(|d| match d {
                Value::String(s) => Some(s.clone()),
                Value::Object(map) => map
                    .get("details")
                    .or_else(|| map.get("message"))
                    .or_else(|| map.get("error"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
        })
        .unwrap_or_else(|| error.to_string())
}

pub(crate) fn format_process_error(program: &str, detail: &str, stderr: &StderrTail) -> String {
    let tail = stderr.text();
    if tail.is_empty() || detail.contains(tail.trim()) {
        format!("{program}: {detail}")
    } else {
        format!("{program}: {detail}\n{tail}")
    }
}

async fn run_session_task(
    launch: SessionLaunch,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    open_tx: oneshot::Sender<Result<SessionOpenOutcome, String>>,
) {
    let session_id = launch.session_id.clone();
    let (agent, stderr, display_prog) = match build_acp_agent(&launch.command, &launch.env) {
        Ok(parts) => parts,
        Err(err) => {
            let _ = open_tx.send(Err(err));
            return;
        }
    };

    let (notify_tx, notify_rx) = mpsc::unbounded_channel::<Value>();
    let (perm_tx, perm_rx) = mpsc::unbounded_channel::<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>();
    let (elic_tx, elic_rx) = mpsc::unbounded_channel::<(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    )>();

    let open_slot = Arc::new(Mutex::new(Some(open_tx)));
    let session_opened = Arc::new(AtomicBool::new(false));
    let active_turn_meta: Arc<Mutex<Option<(String, u64)>>> = Arc::default();
    let closed_by_command = Arc::new(AtomicBool::new(false));
    let close_waiter: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::default();

    let driver = SessionDriver {
        launch,
        cmd_rx,
        outbound: outbound.clone(),
        notify_rx,
        perm_rx,
        elic_rx,
        stderr: stderr.clone(),
        display_prog: display_prog.clone(),
        open_slot: open_slot.clone(),
        session_opened: session_opened.clone(),
        active_turn_meta: active_turn_meta.clone(),
        closed_by_command: closed_by_command.clone(),
        close_waiter: close_waiter.clone(),
    };

    let conn_result = Builder::new(Client)
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if let Ok(val) = serde_json::to_value(&notification) {
                    let _ = notify_tx.send(val);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                let _ = perm_tx.send((request, responder));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CreateElicitationRequest, responder, _cx| {
                let _ = elic_tx.send((request, responder));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            driver
                .drive(cx)
                .await
                .map_err(|msg| agent_client_protocol::Error::internal_error().data(msg))
        })
        .await;

    let failure_msg = match conn_result {
        Ok(()) => None,
        Err(err) => Some(format_process_error(
            &display_prog,
            &describe_acp_error(&err),
            &stderr,
        )),
    };

    if let Ok(mut guard) = open_slot.lock()
        && let Some(tx) = guard.take()
    {
        let reason = failure_msg.clone().unwrap_or_else(|| {
            format_process_error(&display_prog, "agent exited before session opened", &stderr)
        });
        let _ = tx.send(Err(reason));
    }

    if let Ok(mut guard) = active_turn_meta.lock()
        && let Some((request_id, turn)) = guard.take()
    {
        let message = failure_msg.clone().unwrap_or_else(|| {
            format_process_error(&display_prog, "ACP agent exited mid-turn", &stderr)
        });
        let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
            session_id: session_id.clone(),
            turn: Some(turn),
            body: WireEventBody::Error {
                code: Some("acp_process_exited".into()),
                message: message.clone(),
            },
            raw: None,
        }));
        let _ = outbound.send(PluginEnvelope::new(PluginMessage::TurnCompleted {
            request_id: Some(request_id),
            session_id: session_id.clone(),
            turn,
            stop_reason: "refusal".into(),
            usage: None,
            error: Some(message),
        }));
    } else if session_opened.load(Ordering::SeqCst)
        && !closed_by_command.load(Ordering::SeqCst)
        && let Some(message) = failure_msg
    {
        let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
            session_id,
            turn: None,
            body: WireEventBody::Error {
                code: Some("acp_process_exited".into()),
                message,
            },
            raw: None,
        }));
    }

    if let Ok(mut guard) = close_waiter.lock()
        && let Some(done) = guard.take()
    {
        let _ = done.send(());
    }
}

struct SessionDriver {
    launch: SessionLaunch,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    notify_rx: mpsc::UnboundedReceiver<Value>,
    perm_rx: mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
    elic_rx: mpsc::UnboundedReceiver<(
        CreateElicitationRequest,
        Responder<CreateElicitationResponse>,
    )>,
    stderr: StderrTail,
    display_prog: String,
    open_slot: OpenSlot,
    session_opened: Arc<AtomicBool>,
    active_turn_meta: Arc<Mutex<Option<(String, u64)>>>,
    closed_by_command: Arc<AtomicBool>,
    close_waiter: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl SessionDriver {
    fn turn_responder(&self) -> TurnResponder<'_> {
        TurnResponder {
            session_id: &self.launch.session_id,
            permission_policy: self.launch.permission_policy,
            plugin_config: &self.launch.plugin_config,
            outbound: &self.outbound,
            stderr: &self.stderr,
            display_prog: &self.display_prog,
            active_turn_meta: &self.active_turn_meta,
        }
    }

    fn complete_open(&self, outcome: Result<SessionOpenOutcome, String>) {
        if outcome.is_ok() {
            self.session_opened.store(true, Ordering::SeqCst);
        }
        if let Ok(mut guard) = self.open_slot.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(outcome);
        }
    }

    async fn drive(mut self, cx: ConnectionTo<Agent>) -> Result<(), String> {
        let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, self.perform_handshake(&cx)).await;
        let (init, acp_session_id, mut options, applied_options) = match handshake {
            Ok(Ok(data)) => data,
            Ok(Err(err)) => {
                self.complete_open(Err(err.clone()));
                return Err(err);
            }
            Err(_) => {
                let msg = format!(
                    "ACP session handshake timed out after {}s",
                    HANDSHAKE_TIMEOUT.as_secs()
                );
                self.complete_open(Err(msg.clone()));
                return Err(msg);
            }
        };

        let supports_close = init.agent_capabilities.session_capabilities.close.is_some();
        let prompt_caps = init.agent_capabilities.prompt_capabilities.clone();
        let wire_options: Vec<WireOptionDescriptor> =
            options.iter().map(AcpConfigOption::to_wire).collect();
        let mut compatibility_warnings = Vec::new();
        if let Some(warning) =
            compat::evaluate_protocol_compatibility(init.protocol_version, init.agent_info.as_ref())
        {
            tracing::warn!(session_id = %self.launch.session_id, "{warning}");
            compatibility_warnings.push(warning);
        }

        self.complete_open(Ok(SessionOpenOutcome {
            external_session_id: acp_session_id.to_string(),
            applied_options,
            options: wire_options,
            compatibility_warnings,
        }));

        let mut active_turn: Option<ActiveTurn> = None;
        let mut pending_perms: BTreeMap<String, PendingPermission> = BTreeMap::new();
        let mut pending_elics: BTreeMap<String, PendingElicitation> = BTreeMap::new();
        let mut next_perm_id: u64 = 0;
        let mut next_elic_id: u64 = 0;
        let mut notify_closed = false;
        let mut perm_closed = false;
        let mut elic_closed = false;

        loop {
            if active_turn.is_none() && notify_closed {
                acp_turn::cancel_all_pending(&mut pending_perms, &mut pending_elics);
                return Ok(());
            }

            tokio::select! {
                biased;
                maybe_notif = self.notify_rx.recv(), if !notify_closed => {
                    match maybe_notif {
                        Some(notif) => self.turn_responder().on_notification(&notif, active_turn.as_mut(), &mut options),
                        None => notify_closed = true,
                    }
                }
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        None => {
                            acp_turn::cancel_all_pending(&mut pending_perms, &mut pending_elics);
                            return Ok(());
                        }
                        Some(SessionCommand::Close { done }) => {
                            acp_turn::cancel_all_pending(&mut pending_perms, &mut pending_elics);
                            self.closed_by_command.store(true, Ordering::SeqCst);
                            if let Ok(mut guard) = self.close_waiter.lock() {
                                *guard = Some(done);
                            }
                            if supports_close {
                                let _ = tokio::time::timeout(
                                    CLOSE_TIMEOUT,
                                    cx.send_request(CloseSessionRequest::new(acp_session_id.clone()))
                                        .block_task(),
                                ).await;
                            }
                            return Ok(());
                        }
                        Some(SessionCommand::Prompt { request_id, turn, blocks }) => {
                            let responder = self.turn_responder();
                            if active_turn.is_some() {
                                responder.send(PluginMessage::TurnCompleted {
                                    request_id: Some(request_id),
                                    session_id: self.launch.session_id.clone(),
                                    turn,
                                    stop_reason: "refusal".into(),
                                    usage: None,
                                    error: Some("another turn is already active on this session".into()),
                                });
                                continue;
                            }
                            match acp_map::map_content_blocks(&blocks, &prompt_caps) {
                                Ok(acp_blocks) => {
                                    if let Ok(mut guard) = self.active_turn_meta.lock() {
                                        *guard = Some((request_id.clone(), turn));
                                    }
                                    let cx_clone = cx.clone();
                                    let req = RawPromptRequest(PromptRequest::new(
                                        acp_session_id.clone(),
                                        acp_blocks,
                                    ));
                                    let future: PromptFuture = Box::pin(async move {
                                        cx_clone.send_request(req).block_task().await.map(|r| r.0)
                                    });
                                    active_turn = Some(ActiveTurn {
                                        request_id,
                                        turn,
                                        terminal_buf: HashMap::new(),
                                        future,
                                    });
                                }
                                Err(err) => {
                                    responder.send(PluginMessage::TurnCompleted {
                                        request_id: Some(request_id),
                                        session_id: self.launch.session_id.clone(),
                                        turn,
                                        stop_reason: "refusal".into(),
                                        usage: None,
                                        error: Some(err),
                                    });
                                }
                            }
                        }
                        Some(SessionCommand::Cancel) => {
                            if active_turn.is_some() {
                                let _ = cx.send_notification(CancelNotification::new(acp_session_id.clone()));
                                acp_turn::cancel_all_pending(&mut pending_perms, &mut pending_elics);
                            }
                        }
                        Some(SessionCommand::PermissionResponse { request_id, allow, option_id }) => {
                            self.turn_responder().answer_permission(&mut pending_perms, request_id, allow, option_id);
                        }
                        Some(SessionCommand::ElicitationResponse { request_id, status, answers }) => {
                            self.turn_responder().answer_elicitation(&mut pending_elics, request_id, &status, &answers);
                        }
                    }
                }
                maybe_perm = self.perm_rx.recv(), if !perm_closed => {
                    match maybe_perm {
                        Some((req, responder)) => {
                            next_perm_id += 1;
                            let id = format!("{}-perm-{next_perm_id}", self.launch.session_id);
                            let turn = active_turn.as_ref().map(|t| t.turn);
                            if let Some(pending) = self.turn_responder().handle_permission(id.clone(), turn, req, responder) {
                                pending_perms.insert(id, pending);
                            }
                        }
                        None => perm_closed = true,
                    }
                }
                maybe_elic = self.elic_rx.recv(), if !elic_closed => {
                    match maybe_elic {
                        Some((req, responder)) => {
                            next_elic_id += 1;
                            let id = format!("{}-elic-{next_elic_id}", self.launch.session_id);
                            let turn = active_turn.as_ref().map(|t| t.turn);
                            if let Some(pending) = self.turn_responder().handle_elicitation(id.clone(), turn, req, responder) {
                                pending_elics.insert(id, pending);
                            }
                        }
                        None => elic_closed = true,
                    }
                }
                done = async {
                    (&mut active_turn.as_mut().expect("guarded").future).await
                }, if active_turn.is_some() => {
                    let mut finished = active_turn.take().expect("guarded");
                    while let Ok(notif) = self.notify_rx.try_recv() {
                        self.turn_responder()
                            .on_notification(&notif, Some(&mut finished), &mut options);
                    }
                    acp_turn::cancel_turn_pending(&mut pending_perms, &mut pending_elics, finished.turn);
                    self.turn_responder().finish_turn(finished, done);
                }
            }
        }
    }

    async fn perform_handshake(
        &mut self,
        cx: &ConnectionTo<Agent>,
    ) -> Result<
        (
            InitializeResponse,
            SessionId,
            Vec<AcpConfigOption>,
            BTreeMap<String, Value>,
        ),
        String,
    > {
        let init = send_initialize(cx).await?;
        let (acp_session_id, mut options) = match self.launch.mode {
            SessionOpenMode::New => {
                let created = cx
                    .send_request(NewSessionRequest::new(self.launch.cwd.clone()))
                    .block_task()
                    .await
                    .map_err(|e| describe_acp_error(&e))?;
                let raw = serde_json::to_value(&created).unwrap_or(Value::Null);
                let sid = SessionId::new(created.session_id.to_string());
                (sid, acp_map::parse_config_options(&raw))
            }
            SessionOpenMode::Resume => {
                let ext = self
                    .launch
                    .external_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "session_open mode 'resume' requires a non-empty externalSessionId"
                            .to_string()
                    })?
                    .to_string();
                let sid = SessionId::new(ext);
                if init
                    .agent_capabilities
                    .session_capabilities
                    .resume
                    .is_some()
                {
                    let resumed = cx
                        .send_request(ResumeSessionRequest::new(
                            sid.clone(),
                            self.launch.cwd.clone(),
                        ))
                        .block_task()
                        .await
                        .map_err(|e| describe_acp_error(&e))?;
                    let raw = serde_json::to_value(&resumed).unwrap_or(Value::Null);
                    (sid, acp_map::parse_config_options(&raw))
                } else if init.agent_capabilities.load_session {
                    let loaded = cx
                        .send_request(LoadSessionRequest::new(
                            sid.clone(),
                            self.launch.cwd.clone(),
                        ))
                        .block_task()
                        .await
                        .map_err(|e| describe_acp_error(&e))?;
                    let raw = serde_json::to_value(&loaded).unwrap_or(Value::Null);
                    let mut opts = acp_map::parse_config_options(&raw);
                    while let Ok(notif) = self.notify_rx.try_recv() {
                        if let Some(update) = notif.get("update") {
                            acp_turn::apply_option_update_only(update, &mut opts);
                        }
                    }
                    (sid, opts)
                } else {
                    return Err(
                        "ACP agent does not advertise session/resume or session/load capability"
                            .to_string(),
                    );
                }
            }
        };

        let applied = self
            .apply_initial_options(cx, &acp_session_id, &mut options)
            .await?;
        Ok((init, acp_session_id, options, applied))
    }

    async fn apply_initial_options(
        &self,
        cx: &ConnectionTo<Agent>,
        session_id: &SessionId,
        options: &mut Vec<AcpConfigOption>,
    ) -> Result<BTreeMap<String, Value>, String> {
        let mut applied = BTreeMap::new();
        for (key, raw_val) in &self.launch.options {
            if key == RESERVED_COMMAND_OPTION {
                continue;
            }
            let raw_str = value_to_option_str(key, raw_val)?;
            let aliased_id = self.launch.plugin_config.map_option_alias(key);
            let Some(target) = acp_map::find_option(options, key, aliased_id).cloned() else {
                self.turn_responder().emit_notice(
                    None,
                    "warn",
                    format!("ACP agent offers no option matching '{key}' (alias '{aliased_id}')"),
                );
                continue;
            };
            let mapped = self
                .launch
                .plugin_config
                .map_value_alias(key, &target.id, &raw_str)
                .to_string();
            if !target.allows(&mapped) {
                let allowed = if target.is_boolean() {
                    "true, false".to_string()
                } else {
                    target
                        .choices
                        .iter()
                        .map(|(v, _, _)| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(format!(
                    "value '{mapped}' is not allowed for ACP option '{}'; allowed: {allowed}",
                    target.id
                ));
            }
            self.set_acp_option(cx, session_id, options, &target, &mapped)
                .await?;
            let applied_val = if target.is_boolean() {
                Value::Bool(mapped == "true")
            } else {
                Value::String(mapped)
            };
            applied.insert(key.clone(), applied_val);
        }
        Ok(applied)
    }

    async fn set_acp_option(
        &self,
        cx: &ConnectionTo<Agent>,
        session_id: &SessionId,
        options: &mut Vec<AcpConfigOption>,
        target: &AcpConfigOption,
        value: &str,
    ) -> Result<(), String> {
        if target.legacy_mode {
            cx.send_request(SetSessionModeRequest::new(
                session_id.clone(),
                value.to_string(),
            ))
            .block_task()
            .await
            .map_err(|e| describe_acp_error(&e))?;
            if let Some(opt) = options.iter_mut().find(|o| o.id == target.id) {
                opt.current = value.to_string();
            }
            return Ok(());
        }

        let req = if target.is_boolean() {
            SetSessionConfigOptionRequest::new(
                session_id.clone(),
                target.id.clone(),
                value == "true",
            )
        } else {
            SetSessionConfigOptionRequest::new(session_id.clone(), target.id.clone(), value)
        };
        let resp = cx
            .send_request(req)
            .block_task()
            .await
            .map_err(|e| describe_acp_error(&e))?;
        let resp_json = serde_json::to_value(&resp).unwrap_or(Value::Null);
        let legacy: Vec<AcpConfigOption> =
            options.iter().filter(|o| o.legacy_mode).cloned().collect();
        let parsed = acp_map::parse_config_options(&json!({
            "configOptions": resp_json.get("configOptions").cloned().unwrap_or(Value::Null)
        }));
        if !parsed.is_empty() {
            *options = parsed;
            if !options
                .iter()
                .any(|o| o.id == "mode" || o.category.as_deref() == Some("mode"))
            {
                options.extend(legacy);
            }
        } else if let Some(opt) = options.iter_mut().find(|o| o.id == target.id) {
            opt.current = value.to_string();
        }
        Ok(())
    }
}

fn value_to_option_str(key: &str, value: &Value) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(format!(
            "option '{key}' expects a string, boolean, or number value; got {other}"
        )),
    }
}
