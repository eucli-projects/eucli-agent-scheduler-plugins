use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::claude_wire::{
    ClaudeStdinMessage, ClaudeStdoutMessage, InboundControlResponseBody, InitializeResponseData,
    OutboundControlRequest, decode_claude_stdout, encode_claude_stdin,
};
use crate::config::{EffectiveSessionOptions, PermissionPolicy, PluginConfig};
use crate::control_mapper::{build_applied_options, build_option_descriptors};
use crate::process::{ClaudeProcess, display_command_summary, now_rfc3339_utc};
use crate::protocol::{
    HostMessage, PLUGIN_ID, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode,
    WireManagedProcess, WireManagedProcessKind, WireOptionDescriptor, decode_host_line,
    encode_plugin_line,
};
use crate::session_actor::{
    ActorExitNotice, OutboxTx, SessionActor, SessionActorInit, SessionCommand,
};

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("stdio I/O failure: {0}")]
    Io(#[from] std::io::Error),
}

struct SessionOpenArgs {
    request_id: String,
    session_id: String,
    mode: SessionOpenMode,
    external_session_id: Option<String>,
    cwd: String,
    options: BTreeMap<String, Value>,
    env: BTreeMap<String, String>,
    permission_policy: String,
    plugin_config: BTreeMap<String, Value>,
}

struct ManagedSessionEntry {
    tx: mpsc::UnboundedSender<SessionCommand>,
    process: WireManagedProcess,
    generation: u64,
}

struct HostState {
    base_config: PluginConfig,
    next_generation: u64,
    sessions: HashMap<String, ManagedSessionEntry>,
    outbox: OutboxTx,
    exit_tx: mpsc::UnboundedSender<ActorExitNotice>,
}

impl HostState {
    fn new(outbox: OutboxTx, exit_tx: mpsc::UnboundedSender<ActorExitNotice>) -> Self {
        Self {
            base_config: PluginConfig::default(),
            next_generation: 1,
            sessions: HashMap::new(),
            outbox,
            exit_tx,
        }
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.outbox.send(PluginEnvelope::new(message));
    }

    fn emit_processes_updated(&self) {
        let mut processes: Vec<WireManagedProcess> = self
            .sessions
            .values()
            .map(|entry| entry.process.clone())
            .collect();
        processes.sort_by(|a, b| a.process_id.cmp(&b.process_id));
        self.send(PluginMessage::ProcessesUpdated { processes });
    }

    fn handle_actor_exited(&mut self, notice: ActorExitNotice) {
        let matches = self
            .sessions
            .get(&notice.session_id)
            .is_some_and(|e| e.generation == notice.generation);
        if !matches {
            return;
        }
        let Some(entry) = self.sessions.remove(&notice.session_id) else {
            return;
        };
        self.send(PluginMessage::SessionClosed {
            request_id: format!("process-exit:{}", entry.process.process_id),
            session_id: notice.session_id,
            error: Some(notice.reason),
        });
        self.emit_processes_updated();
    }

    async fn dispatch(&mut self, msg: HostMessage) -> bool {
        match msg {
            HostMessage::Hello {
                request_id,
                plugin_config,
                ..
            } => self.handle_hello(request_id, &plugin_config),
            HostMessage::Ping { sequence } => self.send(PluginMessage::Pong { sequence }),
            HostMessage::Stop { request_id } => {
                self.close_all_sessions().await;
                self.send(PluginMessage::Stopped { request_id });
                return false;
            }
            HostMessage::SessionOptions {
                request_id,
                cwd,
                plugin_config,
            } => self.handle_session_options(request_id, cwd, plugin_config),
            HostMessage::SessionOpen {
                request_id,
                session_id,
                mode,
                external_session_id,
                cwd,
                options,
                env,
                permission_policy,
                plugin_config,
            } => {
                self.handle_session_open(SessionOpenArgs {
                    request_id,
                    session_id,
                    mode,
                    external_session_id,
                    cwd,
                    options,
                    env,
                    permission_policy,
                    plugin_config,
                })
                .await;
            }
            HostMessage::SessionClose {
                request_id,
                session_id,
                ..
            } => self.handle_session_close(request_id, session_id).await,
            HostMessage::SessionUpdate {
                request_id,
                session_id,
                options,
                permission_policy,
            } => self.handle_session_update(request_id, session_id, options, permission_policy),
            HostMessage::ProcessStop {
                request_id,
                process_id,
                ..
            } => self.handle_process_stop(request_id, process_id).await,
            other => self.route_session_message(other),
        }
        true
    }

    fn handle_hello(&mut self, request_id: String, plugin_config: &BTreeMap<String, Value>) {
        match PluginConfig::from_map(plugin_config) {
            Ok(cfg) => {
                self.base_config = cfg;
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: PLUGIN_ID.into(),
                    capabilities: PluginCapabilities::claude_code(),
                    options: Vec::new(),
                });
            }
            Err(err) => self.send(PluginMessage::Error {
                request_id: Some(request_id),
                session_id: None,
                code: "invalid_config".into(),
                message: err.to_string(),
            }),
        }
    }

    fn handle_session_options(
        &self,
        request_id: String,
        cwd: Option<String>,
        plugin_config: Option<BTreeMap<String, Value>>,
    ) {
        let merged = match plugin_config {
            Some(ref ov) => self.base_config.merged_with(ov),
            None => Ok(self.base_config.clone()),
        };
        let cfg = match merged {
            Ok(c) => c,
            Err(err) => {
                self.send(PluginMessage::SessionOptionsResult {
                    request_id,
                    options: Vec::new(),
                    error: Some(err.to_string()),
                });
                return;
            }
        };
        let outbox = self.outbox.clone();
        tokio::spawn(async move {
            let result = probe_session_options(&cfg, cwd.as_deref()).await;
            let msg = match result {
                Ok(options) => PluginMessage::SessionOptionsResult {
                    request_id,
                    options,
                    error: None,
                },
                Err(error) => PluginMessage::SessionOptionsResult {
                    request_id,
                    options: Vec::new(),
                    error: Some(error),
                },
            };
            let _ = outbox.send(PluginEnvelope::new(msg));
        });
    }

    async fn handle_session_open(&mut self, req: SessionOpenArgs) {
        if self.sessions.contains_key(&req.session_id) {
            self.send(session_open_error(
                req.request_id,
                req.session_id,
                "session already open".into(),
            ));
            return;
        }
        let cfg = match self.base_config.merged_with(&req.plugin_config) {
            Ok(c) => c,
            Err(err) => {
                self.send(session_open_error(
                    req.request_id,
                    req.session_id,
                    err.to_string(),
                ));
                return;
            }
        };
        let (cli_args, effective) = match cfg.build_session_args(
            req.mode,
            req.external_session_id.as_deref(),
            &req.options,
        ) {
            Ok(v) => v,
            Err(err) => {
                self.send(session_open_error(
                    req.request_id,
                    req.session_id,
                    err.to_string(),
                ));
                return;
            }
        };

        let permission_policy = match PermissionPolicy::parse(&req.permission_policy) {
            Ok(policy) => policy,
            Err(err) => {
                self.send(session_open_error(
                    req.request_id,
                    req.session_id,
                    err.to_string(),
                ));
                return;
            }
        };

        let merged_env = cfg.merged_env(&req.env);
        let cwd_path = (!req.cwd.trim().is_empty()).then(|| Path::new(req.cwd.as_str()));
        let mut proc = match ClaudeProcess::spawn(
            &cfg.command,
            &cli_args,
            cwd_path,
            &merged_env,
            format!("session={}", req.session_id),
        ) {
            Ok(p) => p,
            Err(err) => {
                self.send(session_open_error(
                    req.request_id,
                    req.session_id,
                    err.to_string(),
                ));
                return;
            }
        };
        let pid = proc.pid();
        let started_at = now_rfc3339_utc();

        match initialize_claude_session(&mut proc, &cfg, &effective).await {
            Ok((init_data, captured_sid)) => {
                let external_session_id = captured_sid.or(req.external_session_id);
                let applied_options = build_applied_options(&init_data, &effective);
                let options = build_option_descriptors(&init_data, &cfg, Some(&effective));
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                let generation = self.next_generation;
                self.next_generation += 1;

                let process_meta = WireManagedProcess {
                    process_id: format!("session:{}", req.session_id),
                    kind: WireManagedProcessKind::Session,
                    pid,
                    command: display_command_summary(&cfg.command),
                    cwd: (!req.cwd.trim().is_empty()).then(|| req.cwd.clone()),
                    session_ids: vec![req.session_id.clone()],
                    started_at,
                };
                self.sessions.insert(
                    req.session_id.clone(),
                    ManagedSessionEntry {
                        tx: cmd_tx,
                        process: process_meta,
                        generation,
                    },
                );
                self.emit_processes_updated();

                self.send(PluginMessage::SessionOpened {
                    request_id: req.request_id,
                    session_id: req.session_id.clone(),
                    external_session_id,
                    applied_options,
                    options,
                    error: None,
                });

                let actor = SessionActor::new(SessionActorInit {
                    session_id: req.session_id,
                    generation,
                    permission_policy,
                    init_data,
                    plugin_config: cfg,
                    effective,
                    proc,
                    outbox: self.outbox.clone(),
                    exit_tx: self.exit_tx.clone(),
                });
                tokio::spawn(actor.run(cmd_rx));
            }
            Err(err) => {
                proc.shutdown().await;
                self.send(session_open_error(req.request_id, req.session_id, err));
            }
        }
    }

    fn handle_session_update(
        &mut self,
        request_id: String,
        session_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let dead = self
            .sessions
            .get(&session_id)
            .is_some_and(|entry| entry.tx.is_closed());
        if dead {
            self.sessions.remove(&session_id);
            self.emit_processes_updated();
        }
        if let Some(entry) = self.sessions.get(&session_id)
            && entry
                .tx
                .send(SessionCommand::Update {
                    request_id: request_id.clone(),
                    options,
                    permission_policy,
                })
                .is_ok()
        {
            return;
        }
        self.send(PluginMessage::SessionUpdated {
            request_id,
            session_id: session_id.clone(),
            applied_options: BTreeMap::new(),
            options: Vec::new(),
            error: Some(format!("session '{session_id}' is not open")),
        });
    }

    async fn handle_session_close(&mut self, request_id: String, session_id: String) {
        if let Some(entry) = self.sessions.remove(&session_id) {
            let (reply_tx, reply_rx) = oneshot::channel();
            if entry
                .tx
                .send(SessionCommand::Close { reply: reply_tx })
                .is_ok()
            {
                let _ = reply_rx.await;
            }
            self.emit_processes_updated();
        }
        self.send(PluginMessage::SessionClosed {
            request_id,
            session_id,
            error: None,
        });
    }

    async fn handle_process_stop(&mut self, request_id: String, process_id: String) {
        let target_sid = self
            .sessions
            .iter()
            .find(|(_, entry)| entry.process.process_id == process_id)
            .map(|(sid, _)| sid.clone());
        let Some(session_id) = target_sid else {
            self.send(PluginMessage::ProcessStopped {
                request_id,
                process_id,
                stopped: false,
                error: None,
            });
            return;
        };
        if let Some(entry) = self.sessions.remove(&session_id) {
            let (reply_tx, reply_rx) = oneshot::channel();
            if entry
                .tx
                .send(SessionCommand::Close { reply: reply_tx })
                .is_ok()
            {
                let _ = reply_rx.await;
            }
        }
        self.send(PluginMessage::SessionClosed {
            request_id: format!("process-stop:{process_id}"),
            session_id,
            error: None,
        });
        self.emit_processes_updated();
        self.send(PluginMessage::ProcessStopped {
            request_id,
            process_id,
            stopped: true,
            error: None,
        });
    }

    fn route_session_message(&self, msg: HostMessage) {
        match msg {
            HostMessage::Prompt {
                request_id,
                session_id,
                turn,
                blocks,
            } => self.forward_or_error(
                &session_id,
                Some(request_id.clone()),
                SessionCommand::Prompt {
                    request_id,
                    turn,
                    blocks,
                },
            ),
            HostMessage::Steer {
                request_id,
                session_id,
                turn,
                blocks,
            } => {
                if let Some(entry) = self.sessions.get(&session_id)
                    && entry
                        .tx
                        .send(SessionCommand::Steer {
                            request_id: request_id.clone(),
                            turn,
                            blocks,
                        })
                        .is_ok()
                {
                    return;
                }
                self.send(PluginMessage::SteerAck {
                    request_id,
                    session_id,
                    turn,
                    outcome: "rejected".into(),
                    reason: Some("session is not open".into()),
                });
            }
            HostMessage::Cancel {
                request_id,
                session_id,
                ..
            } => self.forward_or_error(&session_id, request_id, SessionCommand::Cancel),
            HostMessage::PermissionResponse {
                request_id,
                session_id,
                allow,
                option_id,
                reason,
            } => self.forward_or_error(
                &session_id,
                Some(request_id.clone()),
                SessionCommand::PermissionResponse {
                    request_id,
                    allow,
                    option_id,
                    reason,
                },
            ),
            HostMessage::ElicitationResponse {
                request_id,
                session_id,
                status,
                answers,
            } => self.forward_or_error(
                &session_id,
                Some(request_id.clone()),
                SessionCommand::ElicitationResponse {
                    request_id,
                    status,
                    answers,
                },
            ),
            _ => {}
        }
    }

    fn forward_or_error(&self, session_id: &str, request_id: Option<String>, cmd: SessionCommand) {
        if let Some(entry) = self.sessions.get(session_id)
            && entry.tx.send(cmd).is_ok()
        {
            return;
        }
        self.send(PluginMessage::Error {
            request_id,
            session_id: Some(session_id.to_string()),
            code: "session_not_found".into(),
            message: format!("session '{session_id}' is not open"),
        });
    }

    async fn close_all_sessions(&mut self) {
        let drained: Vec<_> = self.sessions.drain().collect();
        for (_, entry) in drained {
            let (reply_tx, reply_rx) = oneshot::channel();
            if entry
                .tx
                .send(SessionCommand::Close { reply: reply_tx })
                .is_ok()
            {
                let _ = reply_rx.await;
            }
        }
    }
}

async fn probe_session_options(
    cfg: &PluginConfig,
    cwd: Option<&str>,
) -> Result<Vec<WireOptionDescriptor>, String> {
    let args = cfg.build_probe_args();
    let cwd_path = cwd.map(str::trim).filter(|s| !s.is_empty()).map(Path::new);
    let mut proc = ClaudeProcess::spawn(
        &cfg.command,
        &args,
        cwd_path,
        &cfg.env,
        "probe-options".into(),
    )
    .map_err(|e| e.to_string())?;

    let init_res = send_control_and_await(
        &mut proc,
        OutboundControlRequest::Initialize {
            append_system_prompt: None,
        },
    )
    .await;
    proc.shutdown().await;

    let (value, _) = init_res?;
    let init_data: InitializeResponseData = serde_json::from_value(value)
        .map_err(|e| format!("failed to parse claude initialize response: {e}"))?;
    Ok(build_option_descriptors(&init_data, cfg, None))
}

async fn initialize_claude_session(
    proc: &mut ClaudeProcess,
    cfg: &PluginConfig,
    effective: &EffectiveSessionOptions,
) -> Result<(InitializeResponseData, Option<String>), String> {
    let append_system_prompt =
        (!cfg.append_system_prompt.trim().is_empty()).then(|| cfg.append_system_prompt.clone());
    let (init_val, mut captured_sid) = send_control_and_await(
        proc,
        OutboundControlRequest::Initialize {
            append_system_prompt,
        },
    )
    .await?;

    let init_data: InitializeResponseData = serde_json::from_value(init_val)
        .map_err(|e| format!("failed to parse claude initialize response: {e}"))?;

    if let Some(model) = &effective.explicit_model {
        let (_, sid) = send_control_and_await(
            proc,
            OutboundControlRequest::SetModel {
                model: Some(model.clone()),
            },
        )
        .await?;
        captured_sid = captured_sid.or(sid);
    }
    if let Some(mode) = &effective.explicit_permission_mode {
        let (_, sid) = send_control_and_await(
            proc,
            OutboundControlRequest::SetPermissionMode { mode: mode.clone() },
        )
        .await?;
        captured_sid = captured_sid.or(sid);
    }

    Ok((init_data, captured_sid))
}

async fn send_control_and_await(
    proc: &mut ClaudeProcess,
    request: OutboundControlRequest,
) -> Result<(Value, Option<String>), String> {
    let req_id = format!("ctrl-{}", Uuid::new_v4());
    let encoded = encode_claude_stdin(&ClaudeStdinMessage::ControlRequest {
        request_id: req_id.clone(),
        request,
    })
    .map_err(|e| e.to_string())?;
    proc.write_line(&encoded)
        .await
        .map_err(|e| format!("failed sending control_request to claude: {e}"))?;

    let mut captured_session_id = None;
    loop {
        let next = proc
            .stdout_lines
            .next_line()
            .await
            .map_err(|e| format!("failed reading claude stdout during handshake: {e}"))?;
        let Some(line) = next else {
            let stderr = proc.recent_stderr().await;
            return Err(format_eof_handshake_error(&req_id, &stderr));
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(parsed) = decode_claude_stdout(&line) else {
            continue;
        };
        match parsed {
            ClaudeStdoutMessage::System(sys) => {
                if let Some(sid) = sys.session_id.filter(|s| !s.trim().is_empty()) {
                    captured_session_id = Some(sid);
                }
            }
            ClaudeStdoutMessage::ControlResponse { response }
                if response.request_id() == req_id =>
            {
                return match response {
                    InboundControlResponseBody::Success { response, .. } => Ok((
                        response.unwrap_or_else(|| Value::Object(Map::new())),
                        captured_session_id,
                    )),
                    InboundControlResponseBody::Error { error, .. } => {
                        Err(format!("claude control_request failed: {error}"))
                    }
                };
            }
            _ => {}
        }
    }
}

fn format_eof_handshake_error(req_id: &str, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        format!("claude exited before replying to control_request '{req_id}'")
    } else {
        format!(
            "claude exited before replying to control_request '{req_id}': {}",
            stderr.trim()
        )
    }
}

fn session_open_error(request_id: String, session_id: String, error: String) -> PluginMessage {
    PluginMessage::SessionOpened {
        request_id,
        session_id,
        external_session_id: None,
        applied_options: BTreeMap::new(),
        options: Vec::new(),
        error: Some(error),
    }
}

pub async fn run_stdio_runtime() -> Result<(), RuntimeError> {
    let (outbox_tx, mut outbox_rx) = mpsc::unbounded_channel::<PluginEnvelope>();
    let writer_task = tokio::spawn(async move {
        let mut stdout = io::stdout();
        while let Some(envelope) = outbox_rx.recv().await {
            match encode_plugin_line(&envelope) {
                Ok(line) => {
                    if let Err(err) = stdout.write_all(line.as_bytes()).await {
                        eprintln!("[claude-code] stdout write failed: {err}");
                        break;
                    }
                    if let Err(err) = stdout.flush().await {
                        eprintln!("[claude-code] stdout flush failed: {err}");
                        break;
                    }
                }
                Err(err) => eprintln!("[claude-code] failed to encode plugin envelope: {err}"),
            }
        }
    });

    let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<ActorExitNotice>();
    let mut host = HostState::new(outbox_tx, exit_tx);
    let mut stdin_lines = BufReader::new(io::stdin()).lines();

    loop {
        tokio::select! {
            biased;
            Some(exited) = exit_rx.recv() => {
                host.handle_actor_exited(exited);
            }
            next_line = stdin_lines.next_line() => {
                let Some(line) = next_line? else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                let envelope = match decode_host_line(&line) {
                    Ok(env) => env,
                    Err(err) => {
                        host.send(PluginMessage::Error {
                            request_id: None,
                            session_id: None,
                            code: "protocol_error".into(),
                            message: err.to_string(),
                        });
                        continue;
                    }
                };
                if !host.dispatch(envelope.message).await {
                    break;
                }
            }
        }
    }

    host.close_all_sessions().await;
    drop(host);
    let _ = writer_task.await;
    Ok(())
}
