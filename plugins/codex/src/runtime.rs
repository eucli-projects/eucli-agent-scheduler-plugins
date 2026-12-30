use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};

use crate::config::PluginConfig;
use crate::options::build_option_descriptors;
use crate::process::spawn_codex_app_server;
use crate::protocol::{
    HostMessage, PLUGIN_ID, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode,
    WireContentBlock, WireEventBody, WireOptionDescriptor, decode_host_line, encode_plugin_line,
};
use crate::rpc::RpcClient;
use crate::session::{
    OpenSessionRequest, SessionCommand, SessionHandle, evaluate_upstream_compat, fetch_model_list,
    handshake_codex, open_session,
};

type SessionMap = Arc<Mutex<HashMap<String, SessionHandle>>>;

struct SessionOpenPayload {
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

struct HostDispatcher {
    base_config: PluginConfig,
    sessions: SessionMap,
    host_tx: mpsc::UnboundedSender<PluginEnvelope>,
}

pub async fn run_host_loop<R, W>(mut reader: R, mut writer: W) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (host_tx, mut host_rx) = mpsc::unbounded_channel::<PluginEnvelope>();
    let writer_task = tokio::spawn(async move {
        while let Some(env) = host_rx.recv().await {
            let line = match encode_plugin_line(&env) {
                Ok(encoded) => encoded,
                Err(err) => {
                    tracing::error!(%err, "failed to encode plugin message");
                    continue;
                }
            };
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut dispatcher = HostDispatcher {
        base_config: PluginConfig::default(),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        host_tx: host_tx.clone(),
    };

    let mut line = String::new();
    let mut stop_request_id: Option<String> = None;
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                if line.trim().is_empty() {
                    continue;
                }
                match decode_host_line(&line) {
                    Ok(env) => {
                        if let HostMessage::Stop { request_id } = env.message {
                            stop_request_id = Some(request_id);
                            break;
                        }
                        dispatcher.dispatch(env.message).await;
                    }
                    Err(err) => {
                        dispatcher.send(PluginMessage::Error {
                            request_id: None,
                            session_id: None,
                            code: "invalid_protocol_frame".to_string(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            Err(err) => return Err(format!("host stdin read error: {err}")),
        }
    }

    dispatcher.shutdown_all_sessions().await;
    if let Some(request_id) = stop_request_id {
        dispatcher.send(PluginMessage::Stopped { request_id });
    }
    drop(dispatcher);
    drop(host_tx);
    let _ = writer_task.await;
    Ok(())
}

impl HostDispatcher {
    async fn dispatch(&mut self, msg: HostMessage) {
        match msg {
            HostMessage::Hello {
                request_id,
                plugin_id,
                plugin_config,
                ..
            } => self.handle_hello(request_id, plugin_id, &plugin_config),
            HostMessage::Ping { sequence } => self.send(PluginMessage::Pong { sequence }),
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
            } => self.handle_session_open(SessionOpenPayload {
                request_id,
                session_id,
                mode,
                external_session_id,
                cwd,
                options,
                env,
                permission_policy,
                plugin_config,
            }),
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
            } => {
                self.handle_session_update(request_id, session_id, options, permission_policy)
                    .await;
            }
            HostMessage::Prompt {
                request_id,
                session_id,
                turn,
                blocks,
            } => {
                self.handle_prompt(request_id, session_id, turn, blocks)
                    .await
            }
            HostMessage::Steer {
                request_id,
                session_id,
                turn,
                blocks,
            } => {
                self.handle_steer(request_id, session_id, turn, blocks)
                    .await
            }
            HostMessage::Cancel { session_id, .. } => {
                let _ = self
                    .send_session_cmd(&session_id, SessionCommand::Cancel)
                    .await;
            }
            HostMessage::PermissionResponse {
                request_id,
                session_id,
                allow,
                option_id,
                ..
            } => {
                let _ = self
                    .send_session_cmd(
                        &session_id,
                        SessionCommand::PermissionResponse {
                            request_id,
                            allow,
                            option_id,
                        },
                    )
                    .await;
            }
            HostMessage::ElicitationResponse {
                request_id,
                session_id,
                status,
                answers,
            } => {
                let _ = self
                    .send_session_cmd(
                        &session_id,
                        SessionCommand::ElicitationResponse {
                            request_id,
                            status,
                            answers,
                        },
                    )
                    .await;
            }
            HostMessage::Stop { .. } => {}
        }
    }

    fn handle_hello(
        &mut self,
        request_id: String,
        plugin_id: String,
        plugin_config: &BTreeMap<String, Value>,
    ) {
        match PluginConfig::from_map(plugin_config) {
            Ok(cfg) => {
                self.base_config = cfg;
                let effective_id = if plugin_id.trim().is_empty() {
                    PLUGIN_ID.to_string()
                } else {
                    plugin_id
                };
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: effective_id,
                    capabilities: PluginCapabilities::codex_native(),
                    options: Vec::new(),
                });
            }
            Err(err) => {
                self.send(PluginMessage::Error {
                    request_id: Some(request_id),
                    session_id: None,
                    code: "invalid_config".to_string(),
                    message: err.to_string(),
                });
            }
        }
    }

    fn handle_session_options(
        &self,
        request_id: String,
        cwd: Option<String>,
        plugin_config: Option<BTreeMap<String, Value>>,
    ) {
        let merged = match plugin_config {
            Some(ref overrides) => self.base_config.merged_with(overrides),
            None => Ok(self.base_config.clone()),
        };
        let cfg = match merged {
            Ok(cfg) => cfg,
            Err(err) => {
                self.send(PluginMessage::SessionOptionsResult {
                    request_id,
                    options: Vec::new(),
                    error: Some(err.to_string()),
                });
                return;
            }
        };

        let host_tx = self.host_tx.clone();
        tokio::spawn(async move {
            let reply = match probe_session_options(&cfg, cwd.as_deref()).await {
                Ok(options) => PluginMessage::SessionOptionsResult {
                    request_id,
                    options,
                    error: None,
                },
                Err(err) => PluginMessage::SessionOptionsResult {
                    request_id,
                    options: Vec::new(),
                    error: Some(err),
                },
            };
            let _ = host_tx.send(PluginEnvelope::new(reply));
        });
    }

    fn handle_session_open(&self, req: SessionOpenPayload) {
        let cfg = match self.base_config.merged_with(&req.plugin_config) {
            Ok(cfg) => cfg,
            Err(err) => {
                self.send(PluginMessage::SessionOpened {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    external_session_id: None,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(err.to_string()),
                });
                return;
            }
        };

        let sessions = Arc::clone(&self.sessions);
        let host_tx = self.host_tx.clone();
        tokio::spawn(async move {
            let open_req = OpenSessionRequest {
                session_id: req.session_id.clone(),
                mode: req.mode,
                external_session_id: req.external_session_id,
                cwd: req.cwd,
                options: req.options,
                env: req.env,
                permission_policy: req.permission_policy,
                config: cfg,
            };
            let (reply, warning_event) = match open_session(open_req, host_tx.clone()).await {
                Ok(opened) => {
                    let mut guard = sessions.lock().await;
                    if let Some(prev) = guard.insert(req.session_id.clone(), opened.handle) {
                        drop(prev.tx);
                    }
                    let notice = opened.compat_warning.map(|message| PluginMessage::Event {
                        session_id: req.session_id.clone(),
                        turn: None,
                        body: WireEventBody::Notice {
                            level: "warn".to_string(),
                            message,
                        },
                        raw: None,
                    });
                    (
                        PluginMessage::SessionOpened {
                            request_id: req.request_id,
                            session_id: req.session_id,
                            external_session_id: Some(opened.external_session_id),
                            applied_options: opened.applied_options,
                            options: opened.options,
                            error: None,
                        },
                        notice,
                    )
                }
                Err(err) => (
                    PluginMessage::SessionOpened {
                        request_id: req.request_id,
                        session_id: req.session_id,
                        external_session_id: None,
                        applied_options: BTreeMap::new(),
                        options: Vec::new(),
                        error: Some(err.to_string()),
                    },
                    None,
                ),
            };
            let _ = host_tx.send(PluginEnvelope::new(reply));
            if let Some(notice) = warning_event {
                let _ = host_tx.send(PluginEnvelope::new(notice));
            }
        });
    }

    async fn handle_session_update(
        &self,
        request_id: String,
        session_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let ok = self
            .send_session_cmd(
                &session_id,
                SessionCommand::Update {
                    request_id: request_id.clone(),
                    options,
                    permission_policy,
                },
            )
            .await;
        if !ok {
            self.send(PluginMessage::SessionUpdated {
                request_id,
                session_id: session_id.clone(),
                applied_options: BTreeMap::new(),
                options: Vec::new(),
                error: Some(format!("session '{session_id}' is not open")),
            });
        }
    }

    async fn handle_session_close(&self, request_id: String, session_id: String) {
        let removed = self.sessions.lock().await.remove(&session_id);
        match removed {
            Some(handle) => {
                if handle
                    .tx
                    .send(SessionCommand::Close {
                        request_id: request_id.clone(),
                    })
                    .is_err()
                {
                    self.send(PluginMessage::SessionClosed {
                        request_id,
                        session_id,
                        error: None,
                    });
                }
            }
            None => {
                self.send(PluginMessage::SessionClosed {
                    request_id,
                    session_id,
                    error: Some("session is not open".to_string()),
                });
            }
        }
    }

    async fn handle_prompt(
        &self,
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) {
        let ok = self
            .send_session_cmd(
                &session_id,
                SessionCommand::Prompt {
                    request_id: request_id.clone(),
                    turn,
                    blocks,
                },
            )
            .await;
        if !ok {
            self.send(PluginMessage::TurnCompleted {
                request_id: Some(request_id),
                session_id,
                turn,
                stop_reason: "error".to_string(),
                usage: None,
                error: Some("session is not running".to_string()),
            });
        }
    }

    async fn handle_steer(
        &self,
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) {
        let ok = self
            .send_session_cmd(
                &session_id,
                SessionCommand::Steer {
                    request_id: request_id.clone(),
                    turn,
                    blocks,
                },
            )
            .await;
        if !ok {
            self.send(PluginMessage::SteerAck {
                request_id,
                session_id,
                turn,
                outcome: "rejected".to_string(),
                reason: Some("session is not running".to_string()),
            });
        }
    }

    async fn send_session_cmd(&self, session_id: &str, cmd: SessionCommand) -> bool {
        let guard = self.sessions.lock().await;
        guard
            .get(session_id)
            .is_some_and(|handle| handle.tx.send(cmd).is_ok())
    }

    async fn shutdown_all_sessions(&self) {
        let handles: Vec<SessionHandle> =
            self.sessions.lock().await.drain().map(|(_, h)| h).collect();
        for handle in handles {
            drop(handle.tx);
            let _ = handle.join.await;
        }
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.host_tx.send(PluginEnvelope::new(message));
    }
}

async fn probe_session_options(
    cfg: &PluginConfig,
    cwd: Option<&str>,
) -> Result<Vec<WireOptionDescriptor>, String> {
    let child = spawn_codex_app_server(&cfg.command, &cfg.extra_args, cwd.map(Path::new), &cfg.env)
        .map_err(|e| e.to_string())?;
    let (rpc, _inbound_rx) = RpcClient::from_child(child).map_err(|e| e.to_string())?;

    let probe_res = async {
        let init_resp = handshake_codex(&rpc).await.map_err(|e| e.to_string())?;
        let _ = evaluate_upstream_compat(&init_resp);
        let models = fetch_model_list(&rpc).await.map_err(|e| e.to_string())?;
        Ok::<_, String>(build_option_descriptors(&models, cfg))
    }
    .await;

    rpc.shutdown().await;
    probe_res
}
