use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::box_client::BoxClient;
use crate::box_types::{
    BoxModelCoordinate, BoxRoleSummary, BoxRunRequest, BoxSession, BoxToolConfirmation,
    BoxUpdateSessionSettingsRequest,
};
use crate::catalog::{
    applied_options_from_session, build_option_descriptors, fetch_catalog, match_workspace_by_cwd,
    model_override_from_metadata, resolve_default_role_id, resolve_requested_options,
    resolve_session_update_options,
};
use crate::compat;
use crate::config::{PermissionPolicy, PluginConfig};
use crate::mapper::{STEER_REJECTED_REASON, map_content_blocks};
use crate::protocol::{
    HostEnvelope, HostMessage, MigrationReport, MigrationState, MigrationStatus, PLUGIN_ID,
    PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode, WireContentBlock,
    WireEventBody,
};
use crate::turn_runner::{ActiveTurnHandle, TurnLaunch, send_turn_error, spawn_turn};

pub fn run_data_migration(data_dir: &Path) -> MigrationReport {
    if data_dir.as_os_str().is_empty() {
        return MigrationReport {
            status: MigrationStatus::Error,
            migration_state: None,
            error: Some("data directory path must not be empty".into()),
        };
    }
    if let Err(err) = fs::create_dir_all(data_dir) {
        return MigrationReport {
            status: MigrationStatus::Error,
            migration_state: None,
            error: Some(format!(
                "failed to prepare plugin data directory '{}': {err}",
                data_dir.display()
            )),
        };
    }
    MigrationReport {
        status: MigrationStatus::Success,
        migration_state: Some(MigrationState::DataUnchanged),
        error: None,
    }
}

struct SessionOpenParams {
    request_id: String,
    session_id: String,
    mode: SessionOpenMode,
    external_session_id: Option<String>,
    cwd: String,
    options: BTreeMap<String, Value>,
    permission_policy: String,
    plugin_config: BTreeMap<String, Value>,
}

struct ActiveSession {
    client: BoxClient,
    box_session_id: String,
    role_id: String,
    default_role_id: Option<String>,
    workspace_id: Option<String>,
    model_override: Option<BoxModelCoordinate>,
    reasoning_effort: Option<String>,
    permission_mode: Option<String>,
    metadata: BTreeMap<String, String>,
    permission_policy: Arc<Mutex<PermissionPolicy>>,
    active_turn: Option<ActiveTurnHandle>,
}

impl ActiveSession {
    async fn detach_active_turn(&mut self) {
        if let Some(handle) = self.active_turn.take() {
            handle.detach().await;
        }
    }
}

pub struct PluginRuntime {
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    base_config: PluginConfig,
    sessions: HashMap<String, ActiveSession>,
}

impl PluginRuntime {
    pub fn new(outbound: mpsc::UnboundedSender<PluginEnvelope>) -> Self {
        Self {
            outbound,
            base_config: PluginConfig::default(),
            sessions: HashMap::new(),
        }
    }

    fn send(&self, message: PluginMessage) {
        let _ = self.outbound.send(PluginEnvelope::new(message));
    }

    /// Handles a single host message. Returns `true` when the plugin should exit cleanly.
    pub async fn handle_envelope(&mut self, envelope: HostEnvelope) -> bool {
        match envelope.message {
            HostMessage::Hello {
                request_id,
                plugin_config,
                ..
            } => {
                self.handle_hello(request_id, plugin_config);
                false
            }
            HostMessage::Ping { sequence } => {
                self.send(PluginMessage::Pong { sequence });
                false
            }
            HostMessage::Stop { request_id } => {
                self.shutdown().await;
                self.send(PluginMessage::Stopped { request_id });
                true
            }
            HostMessage::SessionOptions {
                request_id,
                cwd,
                plugin_config,
            } => {
                self.handle_session_options(request_id, cwd, plugin_config)
                    .await;
                false
            }
            HostMessage::SessionOpen {
                request_id,
                session_id,
                mode,
                external_session_id,
                cwd,
                options,
                permission_policy,
                plugin_config,
                ..
            } => {
                self.handle_session_open(SessionOpenParams {
                    request_id,
                    session_id,
                    mode,
                    external_session_id,
                    cwd,
                    options,
                    permission_policy,
                    plugin_config,
                })
                .await;
                false
            }
            HostMessage::SessionUpdate {
                request_id,
                session_id,
                options,
                permission_policy,
            } => {
                self.handle_session_update(request_id, session_id, options, permission_policy)
                    .await;
                false
            }
            HostMessage::SessionClose {
                request_id,
                session_id,
                ..
            } => {
                self.handle_session_close(request_id, session_id).await;
                false
            }
            HostMessage::Prompt {
                request_id,
                session_id,
                turn,
                blocks,
            } => {
                self.handle_prompt(request_id, session_id, turn, blocks)
                    .await;
                false
            }
            HostMessage::Steer {
                request_id,
                session_id,
                turn,
                ..
            } => {
                self.send(PluginMessage::SteerAck {
                    request_id,
                    session_id,
                    turn,
                    outcome: "rejected".into(),
                    reason: Some(STEER_REJECTED_REASON.into()),
                });
                false
            }
            HostMessage::Cancel { session_id, .. } => {
                self.handle_cancel(&session_id).await;
                false
            }
            HostMessage::PermissionResponse {
                request_id,
                session_id,
                allow,
                option_id,
                reason,
            } => {
                self.handle_permission_response(request_id, session_id, allow, option_id, reason);
                false
            }
            HostMessage::ElicitationResponse {
                request_id,
                session_id,
                ..
            } => {
                self.send(PluginMessage::Error {
                    request_id: Some(request_id),
                    session_id: Some(session_id),
                    code: "unsupported_capability".into(),
                    message: "eucli-box plugin does not support elicitation".into(),
                });
                false
            }
        }
    }

    pub async fn shutdown(&mut self) {
        let drained: Vec<ActiveSession> = self.sessions.drain().map(|(_, s)| s).collect();
        for mut session in drained {
            session.detach_active_turn().await;
        }
    }

    fn handle_hello(&mut self, request_id: String, plugin_config: BTreeMap<String, Value>) {
        match PluginConfig::from_map(&plugin_config) {
            Ok(cfg) => {
                self.base_config = cfg;
                self.send(PluginMessage::Ready {
                    request_id,
                    plugin_id: PLUGIN_ID.into(),
                    capabilities: PluginCapabilities::eucli_box_declared(),
                    options: Vec::new(),
                });
            }
            Err(err) => {
                self.send(PluginMessage::Error {
                    request_id: Some(request_id),
                    session_id: None,
                    code: "invalid_config".into(),
                    message: err.to_string(),
                });
            }
        }
    }

    fn resolve_client(
        &self,
        overlay: Option<&BTreeMap<String, Value>>,
    ) -> Result<BoxClient, String> {
        let merged = match overlay {
            Some(map) if !map.is_empty() => self
                .base_config
                .merge_overlay(map)
                .map_err(|err| err.to_string())?,
            _ => self.base_config.clone(),
        };
        let conn = merged.resolve_connection().map_err(|err| err.to_string())?;
        BoxClient::new(conn).map_err(|err| err.to_string())
    }

    async fn handle_session_options(
        &self,
        request_id: String,
        cwd: Option<String>,
        plugin_config: Option<BTreeMap<String, Value>>,
    ) {
        let client = match self.resolve_client(plugin_config.as_ref()) {
            Ok(c) => c,
            Err(err) => {
                self.send_options_error(request_id, err);
                return;
            }
        };

        let snapshot = match fetch_catalog(&client).await {
            Ok(s) => s,
            Err(err) => {
                self.send_options_error(request_id, err);
                return;
            }
        };

        let workspace = match cwd.as_deref() {
            Some(path) if !path.trim().is_empty() => {
                match match_workspace_by_cwd(&client, path).await {
                    Ok(ws) => ws,
                    Err(err) => {
                        self.send_options_error(request_id, err);
                        return;
                    }
                }
            }
            _ => None,
        };

        let default_role = resolve_default_role_id(
            &snapshot.roles,
            workspace.as_ref(),
            client.config().default_role_id.as_deref(),
        )
        .ok();
        let options = build_option_descriptors(
            &snapshot,
            default_role.as_deref(),
            default_role.as_deref(),
            &BTreeMap::new(),
        );
        self.send(PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error: None,
        });
    }

    fn send_options_error(&self, request_id: String, error: String) {
        self.send(PluginMessage::SessionOptionsResult {
            request_id,
            options: Vec::new(),
            error: Some(error),
        });
    }

    async fn handle_session_open(&mut self, params: SessionOpenParams) {
        let SessionOpenParams {
            request_id,
            session_id,
            mode,
            external_session_id,
            cwd,
            options,
            permission_policy,
            plugin_config,
        } = params;
        let parsed_policy = match PermissionPolicy::parse(&permission_policy) {
            Ok(policy) => policy,
            Err(err) => {
                self.send_session_open_error(request_id, session_id, err.to_string());
                return;
            }
        };
        let client = match self.resolve_client(Some(&plugin_config)) {
            Ok(c) => c,
            Err(err) => {
                self.send_session_open_error(request_id, session_id, err);
                return;
            }
        };

        let snapshot = match fetch_catalog(&client).await {
            Ok(s) => s,
            Err(err) => {
                self.send_session_open_error(request_id, session_id, err);
                return;
            }
        };

        let workspace = match match_workspace_by_cwd(&client, &cwd).await {
            Ok(ws) => ws,
            Err(err) => {
                self.send_session_open_error(request_id, session_id, err);
                return;
            }
        };
        let workspace_id = workspace.as_ref().map(|w| w.id.clone());

        let resolved = match resolve_requested_options(
            &snapshot,
            workspace.as_ref(),
            client.config().default_role_id.as_deref(),
            &options,
        ) {
            Ok(r) => r,
            Err(err) => {
                self.send_session_open_error(request_id, session_id, err);
                return;
            }
        };

        let mut box_session = match open_or_resume_box_session(
            &client,
            mode,
            external_session_id.as_deref(),
            workspace_id.as_deref(),
            &resolved.role_id,
            resolved.explicit_role,
            &snapshot.roles,
        )
        .await
        {
            Ok(s) => s,
            Err(err) => {
                self.send_session_open_error(request_id, session_id, err);
                return;
            }
        };

        let effective_workspace_id =
            (!box_session.workspace_id.trim().is_empty()).then(|| box_session.workspace_id.clone());
        let effective_role_id = box_session.role_id.clone();

        if resolved.explicit_model
            || resolved.thought_level.is_some()
            || resolved.permission_mode.is_some()
        {
            let patch = BoxUpdateSessionSettingsRequest {
                stream_enabled: Some(true),
                reasoning_effort: resolved.thought_level.clone(),
                model_override: if resolved.explicit_model {
                    Some(
                        resolved
                            .model_override
                            .clone()
                            .unwrap_or(BoxModelCoordinate {
                                kind: String::new(),
                                group_id: String::new(),
                                provider_id: String::new(),
                                provider_name: String::new(),
                                model_id: String::new(),
                            }),
                    )
                } else {
                    None
                },
                permission_mode: resolved.permission_mode.clone(),
            };
            match client
                .update_session_settings(
                    effective_workspace_id.as_deref(),
                    &effective_role_id,
                    &box_session.id,
                    &patch,
                )
                .await
            {
                Ok(updated) => box_session = updated,
                Err(err) => {
                    self.send_session_open_error(
                        request_id,
                        session_id,
                        format!("failed to apply eucli-box session settings: {err}"),
                    );
                    return;
                }
            }
        }

        let default_role = resolve_default_role_id(
            &snapshot.roles,
            workspace.as_ref(),
            client.config().default_role_id.as_deref(),
        )
        .ok();
        let descriptors = build_option_descriptors(
            &snapshot,
            default_role.as_deref(),
            Some(&effective_role_id),
            &box_session.metadata,
        );
        let applied_options =
            applied_options_from_session(&effective_role_id, &box_session.metadata);

        let compat_warning =
            detect_upstream_compat_warning(&client, snapshot.upstream_version.as_deref()).await;

        let native_id = box_session.id.clone();
        if let Some(mut old) = self.sessions.remove(&session_id) {
            old.detach_active_turn().await;
        }
        self.sessions.insert(
            session_id.clone(),
            ActiveSession {
                client,
                box_session_id: native_id.clone(),
                role_id: effective_role_id,
                default_role_id: default_role,
                workspace_id: effective_workspace_id,
                model_override: model_override_from_metadata(&box_session.metadata),
                reasoning_effort: box_session
                    .metadata
                    .get("reasoningEffort")
                    .filter(|v| !v.trim().is_empty())
                    .cloned(),
                permission_mode: box_session
                    .metadata
                    .get("permissionMode")
                    .filter(|v| !v.trim().is_empty())
                    .cloned(),
                metadata: box_session.metadata,
                permission_policy: Arc::new(Mutex::new(parsed_policy)),
                active_turn: None,
            },
        );

        self.send(PluginMessage::SessionOpened {
            request_id,
            session_id: session_id.clone(),
            external_session_id: Some(native_id),
            applied_options,
            options: descriptors,
            error: None,
        });
        self.emit_compat_warning(session_id, compat_warning);
    }

    fn emit_compat_warning(&self, session_id: String, warning: Option<String>) {
        if let Some(message) = warning {
            eprintln!("[eucli-box-plugin] WARN: {message}");
            self.send(PluginMessage::Event {
                session_id,
                turn: None,
                body: WireEventBody::Notice {
                    level: "warn".into(),
                    message,
                },
                raw: None,
            });
        }
    }

    fn send_session_open_error(&self, request_id: String, session_id: String, error: String) {
        self.send(PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id: None,
            applied_options: BTreeMap::new(),
            options: Vec::new(),
            error: Some(error),
        });
    }

    async fn handle_session_update(
        &mut self,
        request_id: String,
        session_id: String,
        options: BTreeMap<String, Value>,
        permission_policy: Option<String>,
    ) {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            self.send(PluginMessage::SessionUpdated {
                request_id,
                session_id: session_id.clone(),
                applied_options: BTreeMap::new(),
                options: Vec::new(),
                error: Some(format!("session '{session_id}' is not open")),
            });
            return;
        };

        let parsed_policy = match permission_policy {
            Some(raw) => match PermissionPolicy::parse(&raw) {
                Ok(policy) => Some(policy),
                Err(err) => {
                    self.send(PluginMessage::SessionUpdated {
                        request_id,
                        session_id,
                        applied_options: BTreeMap::new(),
                        options: Vec::new(),
                        error: Some(err.to_string()),
                    });
                    return;
                }
            },
            None => None,
        };

        let snapshot = match fetch_catalog(&session.client).await {
            Ok(s) => s,
            Err(err) => {
                self.send(PluginMessage::SessionUpdated {
                    request_id,
                    session_id,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(err),
                });
                return;
            }
        };

        let resolved = match resolve_session_update_options(&snapshot, &session.role_id, &options) {
            Ok(res) => res,
            Err(err) => {
                let descriptors = build_option_descriptors(
                    &snapshot,
                    session.default_role_id.as_deref(),
                    Some(&session.role_id),
                    &session.metadata,
                );
                self.send(PluginMessage::SessionUpdated {
                    request_id,
                    session_id,
                    applied_options: BTreeMap::new(),
                    options: descriptors,
                    error: Some(err),
                });
                return;
            }
        };

        if resolved.has_settings_patch {
            match session
                .client
                .update_session_settings(
                    session.workspace_id.as_deref(),
                    &session.role_id,
                    &session.box_session_id,
                    &resolved.patch,
                )
                .await
            {
                Ok(updated) => {
                    session.model_override = model_override_from_metadata(&updated.metadata);
                    session.reasoning_effort = updated
                        .metadata
                        .get("reasoningEffort")
                        .filter(|v| !v.trim().is_empty())
                        .cloned();
                    session.permission_mode = updated
                        .metadata
                        .get("permissionMode")
                        .filter(|v| !v.trim().is_empty())
                        .cloned();
                    session.metadata = updated.metadata;
                }
                Err(err) => {
                    let descriptors = build_option_descriptors(
                        &snapshot,
                        session.default_role_id.as_deref(),
                        Some(&session.role_id),
                        &session.metadata,
                    );
                    self.send(PluginMessage::SessionUpdated {
                        request_id,
                        session_id,
                        applied_options: BTreeMap::new(),
                        options: descriptors,
                        error: Some(format!(
                            "failed to update eucli-box session settings: {err}"
                        )),
                    });
                    return;
                }
            }
        }

        if let Some(policy) = parsed_policy {
            *session.permission_policy.lock().await = policy;
        }

        let descriptors = build_option_descriptors(
            &snapshot,
            session.default_role_id.as_deref(),
            Some(&session.role_id),
            &session.metadata,
        );
        self.send(PluginMessage::SessionUpdated {
            request_id,
            session_id,
            applied_options: resolved.applied_options,
            options: descriptors,
            error: None,
        });
    }

    async fn handle_session_close(&mut self, request_id: String, session_id: String) {
        if let Some(mut session) = self.sessions.remove(&session_id) {
            // Detach WS stream cleanly without deleting persisted eucli-box session history.
            session.detach_active_turn().await;
        }
        self.send(PluginMessage::SessionClosed {
            request_id,
            session_id,
            error: None,
        });
    }

    async fn handle_prompt(
        &mut self,
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            send_turn_error(
                &self.outbound,
                request_id,
                session_id,
                turn,
                "session is not open".into(),
            );
            return;
        };

        if session
            .active_turn
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
        {
            send_turn_error(
                &self.outbound,
                request_id,
                session_id,
                turn,
                "session already has an active turn in progress".into(),
            );
            return;
        }
        session.active_turn = None;

        let (message, attachments) = match map_content_blocks(&blocks) {
            Ok(mapped) => mapped,
            Err(err) => {
                send_turn_error(&self.outbound, request_id, session_id, turn, err);
                return;
            }
        };

        let run_req = BoxRunRequest {
            role_id: session.role_id.clone(),
            workspace_id: session.workspace_id.clone(),
            session_id: session.box_session_id.clone(),
            message,
            attachments,
            origin: Some("message".into()),
            model_override: session.model_override.clone(),
            reasoning_effort: session.reasoning_effort.clone(),
            stream: Some(true),
            permission_mode: session.permission_mode.clone(),
        };

        session.active_turn = Some(spawn_turn(TurnLaunch {
            client: session.client.clone(),
            outbound: self.outbound.clone(),
            request_id,
            session_id,
            turn,
            permission_policy: session.permission_policy.clone(),
            run_req,
        }));
    }

    async fn handle_cancel(&mut self, session_id: &str) {
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        let Some(handle) = &session.active_turn else {
            return;
        };
        handle.cancel_requested.store(true, Ordering::SeqCst);
        let run_id = handle.run_id.lock().await.clone();
        if let Some(id) = run_id {
            let client = session.client.clone();
            let outbound = self.outbound.clone();
            let sid = session_id.to_string();
            tokio::spawn(async move {
                if let Err(err) = client.cancel_run(&id).await {
                    let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
                        session_id: sid,
                        turn: None,
                        body: WireEventBody::Notice {
                            level: "warn".into(),
                            message: format!("failed to cancel eucli-box run '{id}': {err}"),
                        },
                        raw: None,
                    }));
                }
            });
        }
    }

    fn handle_permission_response(
        &self,
        request_id: String,
        session_id: String,
        allow: bool,
        option_id: Option<String>,
        reason: Option<String>,
    ) {
        let Some(session) = self.sessions.get(&session_id) else {
            self.send(PluginMessage::Error {
                request_id: Some(request_id),
                session_id: Some(session_id),
                code: "session_not_found".into(),
                message: "cannot submit tool confirmation for unknown session".into(),
            });
            return;
        };

        let remember_for_session = allow && option_id.as_deref() == Some("allow_session");
        let confirmation = BoxToolConfirmation {
            id: format!("confirm-{}", Uuid::new_v4()),
            decision_id: request_id.clone(),
            approved: allow,
            remember_for_session,
            reason: reason.unwrap_or_default(),
            created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        };
        let client = session.client.clone();
        let outbound = self.outbound.clone();
        tokio::spawn(async move {
            if let Err(err) = client.submit_tool_confirmation(&confirmation).await {
                let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
                    session_id,
                    turn: None,
                    body: WireEventBody::Notice {
                        level: "warn".into(),
                        message: format!(
                            "failed to submit eucli-box tool confirmation '{request_id}': {err}"
                        ),
                    },
                    raw: None,
                }));
            }
        });
    }
}

async fn open_or_resume_box_session(
    client: &BoxClient,
    mode: SessionOpenMode,
    external_session_id: Option<&str>,
    workspace_id: Option<&str>,
    preferred_role_id: &str,
    explicit_role: bool,
    roles: &[BoxRoleSummary],
) -> Result<BoxSession, String> {
    match mode {
        SessionOpenMode::New => client
            .create_session(workspace_id, preferred_role_id, "")
            .await
            .map_err(|err| format!("failed to create eucli-box session: {err}")),
        SessionOpenMode::Resume => {
            let target_id = external_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "session_open mode 'resume' requires a non-empty externalSessionId".to_string()
                })?;
            load_existing_session(
                client,
                workspace_id,
                preferred_role_id,
                explicit_role,
                roles,
                target_id,
            )
            .await
        }
    }
}

async fn load_existing_session(
    client: &BoxClient,
    workspace_id: Option<&str>,
    preferred_role_id: &str,
    explicit_role: bool,
    roles: &[BoxRoleSummary],
    session_id: &str,
) -> Result<BoxSession, String> {
    match client
        .load_session(workspace_id, preferred_role_id, session_id)
        .await
    {
        Ok(session) => return Ok(session),
        Err(err) if !err.is_not_found() => {
            return Err(format!(
                "failed to load eucli-box session '{session_id}': {err}"
            ));
        }
        Err(_) => {}
    }

    if !explicit_role {
        for role in roles {
            if role.id == preferred_role_id {
                continue;
            }
            match client
                .load_session(workspace_id, &role.id, session_id)
                .await
            {
                Ok(session) => return Ok(session),
                Err(err) if err.is_not_found() => continue,
                Err(err) => {
                    return Err(format!(
                        "failed to load eucli-box session '{session_id}': {err}"
                    ));
                }
            }
        }
    }

    if workspace_id.is_some() {
        for role in roles {
            if explicit_role && role.id != preferred_role_id {
                continue;
            }
            match client.load_session(None, &role.id, session_id).await {
                Ok(session) => return Ok(session),
                Err(err) if err.is_not_found() => continue,
                Err(err) => {
                    return Err(format!(
                        "failed to load eucli-box session '{session_id}': {err}"
                    ));
                }
            }
        }
    }

    Err(format!(
        "eucli-box session '{session_id}' was not found for resume"
    ))
}

async fn detect_upstream_compat_warning(
    client: &BoxClient,
    observed: Option<&str>,
) -> Option<String> {
    let detected = match observed {
        Some(ver) if !ver.trim().is_empty() => Some(ver.to_string()),
        _ => client.probe_health_version().await,
    };
    detected
        .as_deref()
        .and_then(compat::evaluate_upstream_version)
}
