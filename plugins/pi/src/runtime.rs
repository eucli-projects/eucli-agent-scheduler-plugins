use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{self, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::compat::{UpstreamVersionStatus, check_upstream_version};
use crate::config::{EffectiveSessionOptions, PermissionPolicy, PluginConfig, SessionStorageMode};
use crate::options::{build_applied_options, build_option_descriptors, parse_list_models_output};
use crate::pi_wire::{
    PiCommandInfo, PiInboundRecord, PiModelInfo, PiRpcCommand, PiSessionState, decode_pi_record,
    encode_pi_command,
};
use crate::process::{
    LfLineReader, PiProcess, display_command_summary, now_rfc3339_utc, run_cli_probe,
};
use crate::protocol::{
    HostMessage, PLUGIN_ID, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode,
    WireEventBody, WireManagedProcess, WireManagedProcessKind, WireOptionDescriptor,
    decode_host_line, encode_plugin_line,
};
use crate::session_actor::{
    ActorExitNotice, OutboxTx, PiSessionInitData, SessionActor, SessionActorInit, SessionCommand,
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
    data_directory: Option<PathBuf>,
    next_generation: u64,
    sessions: HashMap<String, ManagedSessionEntry>,
    outbox: OutboxTx,
    exit_tx: mpsc::UnboundedSender<ActorExitNotice>,
}

impl HostState {
    fn new(outbox: OutboxTx, exit_tx: mpsc::UnboundedSender<ActorExitNotice>) -> Self {
        Self {
            base_config: PluginConfig::default(),
            data_directory: None,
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
                data_directory,
                plugin_config,
                ..
            } => self.handle_hello(request_id, data_directory, &plugin_config),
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
            HostMessage::SessionUpdate {
                request_id,
                session_id,
                options,
                permission_policy,
            } => self.handle_session_update(request_id, session_id, options, permission_policy),
            HostMessage::SessionClose {
                request_id,
                session_id,
                ..
            } => self.handle_session_close(request_id, session_id).await,
            HostMessage::ProcessStop {
                request_id,
                process_id,
                ..
            } => self.handle_process_stop(request_id, process_id).await,
            other => self.route_session_message(other),
        }
        true
    }

    fn handle_hello(
        &mut self,
        request_id: String,
        data_directory: String,
        plugin_config: &BTreeMap<String, Value>,
    ) {
        match PluginConfig::from_map(plugin_config) {
            Ok(cfg) => {
                self.base_config = cfg;
                let trimmed_dir = data_directory.trim();
                self.data_directory = (!trimmed_dir.is_empty()).then(|| PathBuf::from(trimmed_dir));
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: PLUGIN_ID.into(),
                    capabilities: PluginCapabilities::pi_native(),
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
            let reply = match probe_session_options(&cfg, cwd.as_deref()).await {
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
            let _ = outbox.send(PluginEnvelope::new(reply));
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
        let plan = match cfg.build_session_launch(
            &req.session_id,
            req.mode,
            req.external_session_id.as_deref(),
            self.data_directory.as_deref(),
            &req.options,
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

        let merged_env = cfg.merged_env(&req.env);
        let cwd_path = (!req.cwd.trim().is_empty()).then(|| Path::new(req.cwd.as_str()));
        let mut proc = match PiProcess::spawn(
            &cfg.command,
            &plan.cli_args,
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

        let (init_res, compat_warning) = tokio::join!(
            initialize_pi_session(&mut proc, &plan.effective),
            probe_upstream_compat(&cfg.command, cwd_path, &merged_env),
        );

        match init_res {
            Ok(init_data) => {
                let external_session_id = resolve_external_session_id(
                    cfg.session_storage_mode,
                    &init_data.state,
                    &plan.effective,
                    req.external_session_id,
                );
                let applied_options = build_applied_options(&init_data.state, &plan.effective);
                let options = build_option_descriptors(
                    &init_data.models,
                    &init_data.thinking_levels,
                    Some(&init_data.state),
                    &cfg,
                    Some(&plan.effective),
                );
                let commands_notice = format_commands_notice(&init_data.commands);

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

                if let Some(warning) = compat_warning {
                    self.send(PluginMessage::Event {
                        session_id: req.session_id.clone(),
                        turn: None,
                        body: WireEventBody::Notice {
                            level: "warn".into(),
                            message: warning,
                        },
                        raw: None,
                    });
                }
                if let Some(msg) = commands_notice {
                    self.send(PluginMessage::Event {
                        session_id: req.session_id.clone(),
                        turn: None,
                        body: WireEventBody::Notice {
                            level: "info".into(),
                            message: msg,
                        },
                        raw: None,
                    });
                }

                let actor = SessionActor::new(SessionActorInit {
                    session_id: req.session_id,
                    generation,
                    permission_policy,
                    plugin_config: cfg,
                    effective: plan.effective,
                    init_data,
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
        if self
            .sessions
            .get(&session_id)
            .is_some_and(|entry| entry.tx.is_closed())
        {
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
                ..
            } => self.forward_or_error(
                &session_id,
                Some(request_id.clone()),
                SessionCommand::PermissionResponse { request_id, allow },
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
    let cwd_path = cwd.map(str::trim).filter(|s| !s.is_empty()).map(Path::new);
    match probe_options_via_rpc(cfg, cwd_path).await {
        Ok(opts) => Ok(opts),
        Err(rpc_err) => {
            let fallback_args = cfg.build_list_models_args();
            if let Ok(raw_table) =
                run_cli_probe(&cfg.command, &fallback_args, cwd_path, &cfg.env).await
            {
                let models = parse_list_models_output(&raw_table);
                if !models.is_empty() {
                    return Ok(build_option_descriptors(&models, &[], None, cfg, None));
                }
            }
            Err(rpc_err)
        }
    }
}

async fn probe_options_via_rpc(
    cfg: &PluginConfig,
    cwd_path: Option<&Path>,
) -> Result<Vec<WireOptionDescriptor>, String> {
    let args = cfg.build_rpc_probe_args();
    let mut proc = PiProcess::spawn(
        &cfg.command,
        &args,
        cwd_path,
        &cfg.env,
        "probe-options".into(),
    )
    .map_err(|e| e.to_string())?;

    let probe_res = async {
        let state = rpc_get_state(&mut proc).await?;
        let models = rpc_get_available_models(&mut proc).await?;
        let levels = rpc_get_thinking_levels(&mut proc).await.unwrap_or_default();
        Ok::<_, String>(build_option_descriptors(
            &models,
            &levels,
            Some(&state),
            cfg,
            None,
        ))
    }
    .await;

    proc.shutdown().await;
    probe_res
}

async fn initialize_pi_session(
    proc: &mut PiProcess,
    effective: &EffectiveSessionOptions,
) -> Result<PiSessionInitData, String> {
    if let Some(ref steering_mode) = effective.steering_mode {
        let id = format!("init-steer-{}", Uuid::new_v4());
        let cmd = PiRpcCommand::SetSteeringMode {
            id: id.clone(),
            mode: steering_mode.clone(),
        };
        let _ = send_rpc_and_await(proc, &id, &cmd).await?;
    }
    let state = rpc_get_state(proc).await?;
    let models = rpc_get_available_models(proc).await.unwrap_or_default();
    let thinking_levels = rpc_get_thinking_levels(proc).await.unwrap_or_default();
    let commands = rpc_get_commands(proc).await.unwrap_or_default();

    Ok(PiSessionInitData {
        state,
        models,
        thinking_levels,
        commands,
    })
}

async fn probe_upstream_compat(
    command: &str,
    cwd: Option<&Path>,
    env_overrides: &BTreeMap<String, String>,
) -> Option<String> {
    let args = vec!["--version".to_string()];
    let raw = match run_cli_probe(command, &args, cwd, env_overrides).await {
        Ok(out) => out,
        Err(err) => {
            eprintln!("[pi] skipped upstream version check: {err}");
            return None;
        }
    };
    let first_line = raw.lines().next().map(str::trim);
    match check_upstream_version(first_line) {
        UpstreamVersionStatus::InRange { .. } => None,
        UpstreamVersionStatus::Untested { warning, .. } => {
            eprintln!("[pi] {warning}");
            Some(warning)
        }
        UpstreamVersionStatus::Missing => None,
        UpstreamVersionStatus::Unparseable { raw } => {
            eprintln!("[pi] unable to parse pi --version output '{raw}'; continuing normally");
            None
        }
    }
}

async fn rpc_get_state(proc: &mut PiProcess) -> Result<PiSessionState, String> {
    let id = format!("state-{}", Uuid::new_v4());
    let val = send_rpc_and_await(proc, &id, &PiRpcCommand::GetState { id: id.clone() }).await?;
    serde_json::from_value(val).map_err(|e| format!("failed to parse Pi get_state data: {e}"))
}

async fn rpc_get_available_models(proc: &mut PiProcess) -> Result<Vec<PiModelInfo>, String> {
    let id = format!("models-{}", Uuid::new_v4());
    let val = send_rpc_and_await(
        proc,
        &id,
        &PiRpcCommand::GetAvailableModels { id: id.clone() },
    )
    .await?;
    let models_val = val
        .get("models")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    serde_json::from_value(models_val)
        .map_err(|e| format!("failed to parse Pi get_available_models data: {e}"))
}

async fn rpc_get_thinking_levels(proc: &mut PiProcess) -> Result<Vec<String>, String> {
    let id = format!("think-{}", Uuid::new_v4());
    let val = send_rpc_and_await(
        proc,
        &id,
        &PiRpcCommand::GetAvailableThinkingLevels { id: id.clone() },
    )
    .await?;
    let levels_val = val
        .get("levels")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    serde_json::from_value(levels_val)
        .map_err(|e| format!("failed to parse Pi get_available_thinking_levels data: {e}"))
}

async fn rpc_get_commands(proc: &mut PiProcess) -> Result<Vec<PiCommandInfo>, String> {
    let id = format!("cmds-{}", Uuid::new_v4());
    let val = send_rpc_and_await(proc, &id, &PiRpcCommand::GetCommands { id: id.clone() }).await?;
    let cmds_val = val
        .get("commands")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    serde_json::from_value(cmds_val)
        .map_err(|e| format!("failed to parse Pi get_commands data: {e}"))
}

async fn send_rpc_and_await(
    proc: &mut PiProcess,
    req_id: &str,
    cmd: &PiRpcCommand,
) -> Result<Value, String> {
    let encoded = encode_pi_command(cmd).map_err(|e| e.to_string())?;
    proc.write_line(&encoded)
        .await
        .map_err(|e| format!("failed sending RPC command '{req_id}' to pi: {e}"))?;

    loop {
        let next = proc
            .stdout_frames
            .next_frame()
            .await
            .map_err(|e| format!("failed reading pi stdout during handshake: {e}"))?;
        let Some(line) = next else {
            let stderr = proc.drain_and_read_stderr().await;
            return Err(format_eof_handshake_error(req_id, &stderr));
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = decode_pi_record(&line) else {
            continue;
        };
        if let PiInboundRecord::Response(resp) = record
            && resp.id.as_deref() == Some(req_id)
        {
            return if resp.success {
                Ok(resp.data.unwrap_or_else(|| Value::Object(Map::new())))
            } else {
                Err(resp
                    .error
                    .unwrap_or_else(|| format!("pi RPC '{}' failed", resp.command)))
            };
        }
    }
}

fn resolve_external_session_id(
    storage_mode: SessionStorageMode,
    state: &PiSessionState,
    effective: &EffectiveSessionOptions,
    requested_external_id: Option<String>,
) -> Option<String> {
    if storage_mode == SessionStorageMode::Ephemeral {
        return None;
    }
    state
        .session_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            effective
                .managed_session_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .or_else(|| {
            state
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .or(requested_external_id)
}

fn format_commands_notice(commands: &[PiCommandInfo]) -> Option<String> {
    let names: Vec<String> = commands
        .iter()
        .map(|c| c.name.trim())
        .filter(|n| !n.is_empty())
        .map(|n| format!("/{n}"))
        .collect();
    (!names.is_empty()).then(|| format!("Available Pi slash commands: {}", names.join(", ")))
}

fn format_eof_handshake_error(req_id: &str, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        format!("pi exited before replying to RPC request '{req_id}'")
    } else {
        format!(
            "pi exited before replying to RPC request '{req_id}': {}",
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
                        eprintln!("[pi] stdout write failed: {err}");
                        break;
                    }
                    if let Err(err) = stdout.flush().await {
                        eprintln!("[pi] stdout flush failed: {err}");
                        break;
                    }
                }
                Err(err) => eprintln!("[pi] failed to encode plugin envelope: {err}"),
            }
        }
    });

    let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<ActorExitNotice>();
    let mut host = HostState::new(outbox_tx, exit_tx);
    let mut stdin_frames = LfLineReader::new(BufReader::new(io::stdin()));

    loop {
        tokio::select! {
            biased;
            Some(exited) = exit_rx.recv() => {
                host.handle_actor_exited(exited);
            }
            next_frame = stdin_frames.next_frame() => {
                let Some(line) = next_frame? else {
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
