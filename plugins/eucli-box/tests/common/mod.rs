use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, broadcast, oneshot};

pub const TEST_API_KEY: &str = "box-test-secret-key";

#[derive(Debug, Clone)]
pub enum RunScript {
    StreamSuccessWithToolAndUsage,
    RequireConfirmation {
        decision_id: String,
        tool_name: String,
    },
    WaitForCancel,
    FailWithError {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct RecordedRunRequest {
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct RecordedConfirmation {
    pub decision_id: String,
    pub approved: bool,
    pub remember_for_session: bool,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct StoredSession {
    pub id: String,
    pub role_id: String,
    pub workspace_id: String,
    pub title: String,
    pub metadata: BTreeMap<String, String>,
}

pub struct MockBoxState {
    pub api_key: String,
    pub roles: Vec<Value>,
    pub providers: Vec<Value>,
    pub model_groups: Vec<Value>,
    pub capabilities: Value,
    pub workspaces: Vec<Value>,
    pub sessions: Mutex<BTreeMap<String, StoredSession>>,
    pub next_session_seq: AtomicUsize,
    pub next_run_seq: AtomicUsize,
    pub delete_session_calls: AtomicUsize,
    pub recorded_runs: Mutex<Vec<RecordedRunRequest>>,
    pub recorded_settings_patches: Mutex<Vec<(String, Value)>>,
    pub recorded_confirmations: Mutex<Vec<RecordedConfirmation>>,
    pub cancelled_runs: Mutex<Vec<String>>,
    pub next_script: Mutex<RunScript>,
    pub pending_confirmations: Mutex<BTreeMap<String, oneshot::Sender<RecordedConfirmation>>>,
    pub active_run_cancels: Mutex<BTreeMap<String, oneshot::Sender<()>>>,
    pub health_version: Mutex<Option<String>>,
    pub capabilities_version_header: Mutex<Option<String>>,
    pub ws_tx: broadcast::Sender<String>,
}

pub struct MockBoxServer {
    pub base_url: String,
    pub state: Arc<MockBoxState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl Drop for MockBoxServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl MockBoxServer {
    pub async fn start(workspace_dir: &str) -> Self {
        let (ws_tx, _) = broadcast::channel(256);
        let state = Arc::new(MockBoxState {
            api_key: TEST_API_KEY.into(),
            roles: vec![
                json!({"id": "developer", "name": "Developer"}),
                json!({"id": "reviewer", "name": "Code Reviewer"}),
            ],
            providers: vec![json!({
                "id": "prov-openai",
                "name": "OpenAI",
                "connectionMode": "api",
                "protocol": "openai",
                "registeredModels": [
                    {"id": "gpt-5", "sourceModelId": "gpt-5", "supportsReasoning": true, "defaultReasoningEffort": "medium"},
                    {"id": "gpt-5-mini", "sourceModelId": "gpt-5-mini", "supportsReasoning": false}
                ]
            })],
            model_groups: vec![json!({
                "id": "grp-fast",
                "name": "Fast Pool",
                "models": [
                    {"id": "auto-fast", "strategy": "fallback", "supportsReasoning": true}
                ]
            })],
            capabilities: json!({
                "connectionModes": [],
                "protocols": [],
                "reasoningEfforts": [
                    {"value": "auto", "label": "Auto", "description": "Model default"},
                    {"value": "low", "label": "Low", "description": "Fast thinking"},
                    {"value": "medium", "label": "Medium", "description": "Balanced"},
                    {"value": "high", "label": "High", "description": "Deep thinking"},
                    {"value": "xhigh", "label": "Extra High", "description": "Extended"},
                    {"value": "max", "label": "Max", "description": "Maximum"}
                ],
                "permissionModes": [
                    {"value": "strict", "label": "Strict", "description": "Always ask"},
                    {"value": "standard", "label": "Standard", "description": "Default fence"},
                    {"value": "auto", "label": "Auto", "description": "Auto approve whitelisted"}
                ]
            }),
            workspaces: vec![json!({
                "id": "ws-alpha",
                "name": "Alpha Workspace",
                "description": "Primary repo",
                "directories": [
                    {"path": workspace_dir, "alias": "root", "description": "Main dir"}
                ],
                "registeredRoleIds": ["reviewer", "developer"]
            })],
            sessions: Mutex::new(BTreeMap::new()),
            next_session_seq: AtomicUsize::new(1),
            next_run_seq: AtomicUsize::new(1),
            delete_session_calls: AtomicUsize::new(0),
            recorded_runs: Mutex::new(Vec::new()),
            recorded_settings_patches: Mutex::new(Vec::new()),
            recorded_confirmations: Mutex::new(Vec::new()),
            cancelled_runs: Mutex::new(Vec::new()),
            next_script: Mutex::new(RunScript::StreamSuccessWithToolAndUsage),
            pending_confirmations: Mutex::new(BTreeMap::new()),
            active_run_cancels: Mutex::new(BTreeMap::new()),
            health_version: Mutex::new(None),
            capabilities_version_header: Mutex::new(None),
            ws_tx,
        });

        let app = Router::new()
            .route("/health", get(get_health))
            .route("/api/v1/health", get(get_health))
            .route("/api/roles", get(list_roles))
            .route("/api/providers", get(list_providers))
            .route("/api/providers/{providerID}", get(load_provider))
            .route("/api/model-groups", get(load_model_groups))
            .route("/api/capabilities", get(load_capabilities))
            .route("/api/workspaces", get(list_workspaces))
            .route("/api/workspaces/{workspaceID}", get(load_workspace))
            .route(
                "/api/roles/{roleID}/sessions/create",
                post(create_role_session),
            )
            .route(
                "/api/roles/{roleID}/sessions/{sessionID}",
                get(load_role_session),
            )
            .route(
                "/api/roles/{roleID}/sessions/{sessionID}",
                delete(delete_any_session),
            )
            .route(
                "/api/roles/{roleID}/sessions/{sessionID}/settings",
                patch(patch_role_session_settings),
            )
            .route(
                "/api/workspaces/{workspaceID}/roles/{roleID}/sessions/create",
                post(create_workspace_session),
            )
            .route(
                "/api/workspaces/{workspaceID}/roles/{roleID}/sessions/{sessionID}",
                get(load_workspace_session),
            )
            .route(
                "/api/workspaces/{workspaceID}/roles/{roleID}/sessions/{sessionID}",
                delete(delete_any_session),
            )
            .route(
                "/api/workspaces/{workspaceID}/roles/{roleID}/sessions/{sessionID}/settings",
                patch(patch_workspace_session_settings),
            )
            .route("/api/runs", post(start_run))
            .route("/api/runs/{runID}/cancel", post(cancel_run))
            .route("/api/tool-confirmations", post(submit_tool_confirmation))
            .route("/ws/events", get(events_ws))
            .with_state(state.clone());

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind mock box server");
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Self {
            base_url: format!("http://{addr}"),
            state,
            shutdown_tx: Some(shutdown_tx),
        }
    }

    pub async fn set_script(&self, script: RunScript) {
        *self.state.next_script.lock().await = script;
    }

    pub async fn set_health_version(&self, version: Option<&str>) {
        *self.state.health_version.lock().await = version.map(str::to_string);
    }

    pub async fn set_capabilities_version_header(&self, version: Option<&str>) {
        *self.state.capabilities_version_header.lock().await = version.map(str::to_string);
    }

    pub async fn seed_session(
        &self,
        id: &str,
        role_id: &str,
        workspace_id: &str,
        metadata: BTreeMap<String, String>,
    ) {
        let key = session_key(workspace_id, role_id, id);
        self.state.sessions.lock().await.insert(
            key,
            StoredSession {
                id: id.into(),
                role_id: role_id.into(),
                workspace_id: workspace_id.into(),
                title: "Seeded Session".into(),
                metadata,
            },
        );
    }
}

fn session_key(workspace_id: &str, role_id: &str, session_id: &str) -> String {
    if workspace_id.is_empty() {
        format!("role:{role_id}:{session_id}")
    } else {
        format!("ws:{workspace_id}:{role_id}:{session_id}")
    }
}

fn check_auth(headers: &HeaderMap, state: &MockBoxState) -> Result<(), Response> {
    let expected = format!("Bearer {}", state.api_key);
    let actual = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if actual == expected {
        Ok(())
    } else {
        Err(box_error(
            StatusCode::UNAUTHORIZED,
            "gateway.unauthorized",
            "eucli-box key mismatch",
        ))
    }
}

fn box_ok(status: StatusCode, data: Value) -> Response {
    (status, Json(json!({ "data": data }))).into_response()
}

fn box_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
                "system": "gateway-system"
            }
        })),
    )
        .into_response()
}

fn session_json(session: &StoredSession) -> Value {
    json!({
        "id": session.id,
        "roleId": session.role_id,
        "workspaceId": session.workspace_id,
        "title": session.title,
        "status": "created",
        "version": 1,
        "messages": [],
        "metadata": session.metadata
    })
}

async fn list_roles(headers: HeaderMap, State(state): State<Arc<MockBoxState>>) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    box_ok(StatusCode::OK, Value::Array(state.roles.clone()))
}

async fn list_providers(headers: HeaderMap, State(state): State<Arc<MockBoxState>>) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    let summaries: Vec<Value> = state
        .providers
        .iter()
        .map(|p| {
            json!({
                "id": p["id"],
                "name": p["name"],
                "connectionMode": p["connectionMode"],
                "protocol": p["protocol"]
            })
        })
        .collect();
    box_ok(StatusCode::OK, Value::Array(summaries))
}

async fn load_provider(
    headers: HeaderMap,
    Path(provider_id): Path<String>,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    match state
        .providers
        .iter()
        .find(|p| p["id"].as_str() == Some(provider_id.as_str()))
    {
        Some(provider) => box_ok(StatusCode::OK, provider.clone()),
        None => box_error(
            StatusCode::NOT_FOUND,
            "provider.not_found",
            "provider not found",
        ),
    }
}

async fn load_model_groups(headers: HeaderMap, State(state): State<Arc<MockBoxState>>) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    box_ok(StatusCode::OK, Value::Array(state.model_groups.clone()))
}

async fn get_health(State(state): State<Arc<MockBoxState>>) -> Response {
    let version = state.health_version.lock().await.clone();
    let payload = match version {
        Some(ver) => json!({ "status": "ok", "version": ver }),
        None => json!({ "status": "ok" }),
    };
    (StatusCode::OK, Json(payload)).into_response()
}

async fn load_capabilities(headers: HeaderMap, State(state): State<Arc<MockBoxState>>) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    let mut resp = box_ok(StatusCode::OK, state.capabilities.clone());
    if let Some(ver) = state.capabilities_version_header.lock().await.clone()
        && let Ok(val) = HeaderValue::from_str(&ver)
    {
        resp.headers_mut().insert("x-eucli-box-version", val);
    }
    resp
}

async fn list_workspaces(headers: HeaderMap, State(state): State<Arc<MockBoxState>>) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    let summaries: Vec<Value> = state
        .workspaces
        .iter()
        .map(|w| json!({"id": w["id"], "name": w["name"]}))
        .collect();
    box_ok(StatusCode::OK, Value::Array(summaries))
}

async fn load_workspace(
    headers: HeaderMap,
    Path(workspace_id): Path<String>,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    match state
        .workspaces
        .iter()
        .find(|w| w["id"].as_str() == Some(workspace_id.as_str()))
    {
        Some(ws) => box_ok(StatusCode::OK, ws.clone()),
        None => box_error(
            StatusCode::NOT_FOUND,
            "workspace.not_found",
            "workspace not found",
        ),
    }
}

async fn create_role_session(
    headers: HeaderMap,
    Path(role_id): Path<String>,
    State(state): State<Arc<MockBoxState>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    create_session_inner(&state, "", &role_id, body).await
}

async fn create_workspace_session(
    headers: HeaderMap,
    Path((workspace_id, role_id)): Path<(String, String)>,
    State(state): State<Arc<MockBoxState>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    create_session_inner(&state, &workspace_id, &role_id, body).await
}

async fn create_session_inner(
    state: &MockBoxState,
    workspace_id: &str,
    role_id: &str,
    body: Value,
) -> Response {
    let seq = state.next_session_seq.fetch_add(1, Ordering::SeqCst);
    let session_id = format!("box-sess-{seq}");
    let title = body["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("新聊天")
        .to_string();
    let stored = StoredSession {
        id: session_id.clone(),
        role_id: role_id.into(),
        workspace_id: workspace_id.into(),
        title,
        metadata: BTreeMap::new(),
    };
    let resp = session_json(&stored);
    state
        .sessions
        .lock()
        .await
        .insert(session_key(workspace_id, role_id, &session_id), stored);
    box_ok(StatusCode::CREATED, resp)
}

async fn load_role_session(
    headers: HeaderMap,
    Path((role_id, session_id)): Path<(String, String)>,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    load_session_inner(&state, "", &role_id, &session_id).await
}

async fn load_workspace_session(
    headers: HeaderMap,
    Path((workspace_id, role_id, session_id)): Path<(String, String, String)>,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    load_session_inner(&state, &workspace_id, &role_id, &session_id).await
}

async fn load_session_inner(
    state: &MockBoxState,
    workspace_id: &str,
    role_id: &str,
    session_id: &str,
) -> Response {
    let key = session_key(workspace_id, role_id, session_id);
    match state.sessions.lock().await.get(&key) {
        Some(session) => box_ok(StatusCode::OK, session_json(session)),
        None => box_error(
            StatusCode::NOT_FOUND,
            "storage.not_found",
            "session not found",
        ),
    }
}

async fn patch_role_session_settings(
    headers: HeaderMap,
    Path((role_id, session_id)): Path<(String, String)>,
    State(state): State<Arc<MockBoxState>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    patch_settings_inner(&state, "", &role_id, &session_id, body).await
}

async fn patch_workspace_session_settings(
    headers: HeaderMap,
    Path((workspace_id, role_id, session_id)): Path<(String, String, String)>,
    State(state): State<Arc<MockBoxState>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    patch_settings_inner(&state, &workspace_id, &role_id, &session_id, body).await
}

async fn patch_settings_inner(
    state: &MockBoxState,
    workspace_id: &str,
    role_id: &str,
    session_id: &str,
    body: Value,
) -> Response {
    let key = session_key(workspace_id, role_id, session_id);
    state
        .recorded_settings_patches
        .lock()
        .await
        .push((key.clone(), body.clone()));
    let mut sessions = state.sessions.lock().await;
    let Some(session) = sessions.get_mut(&key) else {
        return box_error(
            StatusCode::NOT_FOUND,
            "storage.not_found",
            "session not found",
        );
    };
    if let Some(effort) = body.get("reasoningEffort").and_then(Value::as_str) {
        if effort.is_empty() {
            session.metadata.remove("reasoningEffort");
        } else {
            session
                .metadata
                .insert("reasoningEffort".into(), effort.into());
        }
    }
    if let Some(mode) = body.get("permissionMode").and_then(Value::as_str) {
        if mode == "standard" {
            session.metadata.remove("permissionMode");
        } else {
            session
                .metadata
                .insert("permissionMode".into(), mode.into());
        }
    }
    if let Some(ov) = body.get("modelOverride").and_then(Value::as_object) {
        let model_id = ov.get("modelId").and_then(Value::as_str).unwrap_or("");
        if model_id.is_empty() {
            session.metadata.remove("modelOverride.kind");
            session.metadata.remove("modelOverride.providerId");
            session.metadata.remove("modelOverride.groupId");
            session.metadata.remove("modelOverride.modelId");
        } else {
            if let Some(kind) = ov.get("kind").and_then(Value::as_str) {
                session
                    .metadata
                    .insert("modelOverride.kind".into(), kind.into());
            }
            if let Some(pid) = ov.get("providerId").and_then(Value::as_str) {
                session
                    .metadata
                    .insert("modelOverride.providerId".into(), pid.into());
            }
            if let Some(gid) = ov.get("groupId").and_then(Value::as_str) {
                session
                    .metadata
                    .insert("modelOverride.groupId".into(), gid.into());
            }
            session
                .metadata
                .insert("modelOverride.modelId".into(), model_id.into());
        }
    }
    box_ok(StatusCode::OK, session_json(session))
}

async fn delete_any_session(
    headers: HeaderMap,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    state.delete_session_calls.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT.into_response()
}

async fn start_run(
    headers: HeaderMap,
    State(state): State<Arc<MockBoxState>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    state
        .recorded_runs
        .lock()
        .await
        .push(RecordedRunRequest { raw: body.clone() });

    let seq = state.next_run_seq.fetch_add(1, Ordering::SeqCst);
    let run_id = format!("run-{seq}");
    let role_id = body["roleId"].as_str().unwrap_or("").to_string();
    let workspace_id = body["workspaceId"].as_str().unwrap_or("").to_string();
    let session_id = body["sessionId"].as_str().unwrap_or("").to_string();

    let script = state.next_script.lock().await.clone();
    let state_bg = state.clone();
    let run_id_bg = run_id.clone();
    let role_id_bg = role_id.clone();
    let workspace_id_bg = workspace_id.clone();
    let session_id_bg = session_id.clone();

    tokio::spawn(async move {
        run_script_task(
            state_bg,
            script,
            run_id_bg,
            role_id_bg,
            workspace_id_bg,
            session_id_bg,
        )
        .await;
    });

    box_ok(
        StatusCode::CREATED,
        json!({
            "id": run_id,
            "roleId": role_id,
            "workspaceId": workspace_id,
            "sessionId": session_id,
            "stream": true,
            "status": "running"
        }),
    )
}

async fn cancel_run(
    headers: HeaderMap,
    Path(run_id): Path<String>,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    state.cancelled_runs.lock().await.push(run_id.clone());
    if let Some(tx) = state.active_run_cancels.lock().await.remove(&run_id) {
        let _ = tx.send(());
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn submit_tool_confirmation(
    headers: HeaderMap,
    State(state): State<Arc<MockBoxState>>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    let decision_id = body["decisionId"].as_str().unwrap_or("").to_string();
    if decision_id.is_empty() {
        return box_error(
            StatusCode::BAD_REQUEST,
            "gateway.invalid_request",
            "confirmation decisionId is required",
        );
    }
    let rec = RecordedConfirmation {
        decision_id: decision_id.clone(),
        approved: body["approved"].as_bool().unwrap_or(false),
        remember_for_session: body["rememberForSession"].as_bool().unwrap_or(false),
        reason: body["reason"].as_str().unwrap_or("").to_string(),
    };
    state.recorded_confirmations.lock().await.push(rec.clone());
    if let Some(tx) = state
        .pending_confirmations
        .lock()
        .await
        .remove(&decision_id)
    {
        let _ = tx.send(rec);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn events_ws(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<MockBoxState>>,
) -> Response {
    if let Err(resp) = check_auth(&headers, &state) {
        return resp;
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: Arc<MockBoxState>) {
    let mut rx = state.ws_tx.subscribe();
    loop {
        tokio::select! {
            item = rx.recv() => {
                match item {
                    Ok(frame) => {
                        if socket.send(WsMessage::Text(frame.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

fn broadcast_json(state: &MockBoxState, value: Value) {
    let _ = state.ws_tx.send(value.to_string());
}

async fn run_script_task(
    state: Arc<MockBoxState>,
    script: RunScript,
    run_id: String,
    role_id: String,
    workspace_id: String,
    session_id: String,
) {
    tokio::task::yield_now().await;
    // Emit a real eucli-box SessionChangeEvent alongside RunEvents to prove it is ignored cleanly.
    broadcast_json(
        &state,
        json!({
            "targetKind": "message",
            "location": {"kind": "role", "roleId": role_id, "sessionId": session_id},
            "changeType": "message_added",
            "version": 1,
            "occurredAt": "2026-12-27T08:50:00Z"
        }),
    );

    broadcast_json(
        &state,
        json!({
            "id": "ev-start",
            "runId": run_id,
            "workspaceId": workspace_id,
            "type": "run_started",
            "payload": {"id": run_id, "roleId": role_id, "sessionId": session_id, "status": "running"}
        }),
    );

    match script {
        RunScript::StreamSuccessWithToolAndUsage => {
            broadcast_json(
                &state,
                json!({
                    "id": "ev-d1",
                    "runId": run_id,
                    "type": "assistant_message_delta",
                    "payload": {
                        "runId": run_id,
                        "sessionId": session_id,
                        "messageId": "msg-a1",
                        "reasoningDelta": "Checking workspace files...",
                        "contentDelta": "Hello "
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-tool-req",
                    "runId": run_id,
                    "type": "tool_requested",
                    "payload": {
                        "id": "plan-1",
                        "action": {
                            "id": "act-1",
                            "callRef": "call-ref-1",
                            "toolName": "file_reader",
                            "arguments": {"path": "README.md"}
                        },
                        "decision": {"id": "dec-1", "status": "allowed"},
                        "planStatus": "ready"
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-tool-out1",
                    "runId": run_id,
                    "type": "tool_output_update",
                    "payload": {
                        "runId": run_id,
                        "sessionId": session_id,
                        "callId": "call-ref-1",
                        "toolName": "file_reader",
                        "bytes": 5,
                        "preview": "line1"
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-tool-out2",
                    "runId": run_id,
                    "type": "tool_output_update",
                    "payload": {
                        "runId": run_id,
                        "sessionId": session_id,
                        "callId": "call-ref-1",
                        "toolName": "file_reader",
                        "bytes": 11,
                        "preview": "line1\nline2"
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-msg-upd",
                    "runId": run_id,
                    "type": "assistant_message_update",
                    "payload": {
                        "runId": run_id,
                        "sessionId": session_id,
                        "status": "running",
                        "message": {
                            "id": "msg-a1",
                            "type": "assistant",
                            "content": "Hello ",
                            "contextTokens": 420,
                            "parts": [{
                                "id": "call-ref-1",
                                "type": "tool",
                                "callId": "call-ref-1",
                                "toolName": "file_reader",
                                "state": "completed",
                                "result": {
                                    "id": "res-1",
                                    "actionId": "act-1",
                                    "toolName": "file_reader",
                                    "status": "success",
                                    "content": "line1\nline2"
                                }
                            }]
                        }
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-d2",
                    "runId": run_id,
                    "type": "assistant_message_delta",
                    "payload": {
                        "runId": run_id,
                        "sessionId": session_id,
                        "messageId": "msg-a1",
                        "contentDelta": "world!"
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-model-out",
                    "runId": run_id,
                    "type": "model_output",
                    "payload": {
                        "id": "mr-1",
                        "content": "Hello world!",
                        "usage": {"inputTokens": 300, "outputTokens": 120, "totalTokens": 420},
                        "contextTotalTokens": 420
                    }
                }),
            );
            broadcast_json(
                &state,
                json!({
                    "id": "ev-done",
                    "runId": run_id,
                    "type": "run_completed",
                    "payload": {"id": run_id, "roleId": role_id, "sessionId": session_id, "status": "completed"}
                }),
            );
        }
        RunScript::RequireConfirmation {
            decision_id,
            tool_name,
        } => {
            let (tx, rx) = oneshot::channel();
            state
                .pending_confirmations
                .lock()
                .await
                .insert(decision_id.clone(), tx);

            broadcast_json(
                &state,
                json!({
                    "id": "ev-perm-req",
                    "runId": run_id,
                    "type": "tool_confirmation_required",
                    "payload": {
                        "id": "plan-perm",
                        "action": {
                            "id": "act-perm",
                            "callRef": "call-perm-1",
                            "toolName": tool_name,
                            "arguments": {"command": "cargo test"}
                        },
                        "decision": {
                            "id": decision_id,
                            "actionId": "act-perm",
                            "toolName": tool_name,
                            "status": "needs_confirmation",
                            "reason": "command executes shell"
                        },
                        "planStatus": "needs_confirmation"
                    }
                }),
            );

            if let Ok(conf) = rx.await {
                let ev_type = if conf.approved {
                    "tool_confirmation_applied"
                } else {
                    "tool_confirmation_rejected"
                };
                broadcast_json(
                    &state,
                    json!({
                        "id": "ev-perm-done",
                        "runId": run_id,
                        "type": ev_type,
                        "payload": {
                            "id": conf.decision_id,
                            "actionId": "act-perm",
                            "toolName": tool_name,
                            "status": if conf.approved { "allowed" } else { "denied" }
                        }
                    }),
                );
                broadcast_json(
                    &state,
                    json!({
                        "id": "ev-after-perm",
                        "runId": run_id,
                        "type": "assistant_message_delta",
                        "payload": {
                            "runId": run_id,
                            "sessionId": session_id,
                            "messageId": "msg-perm",
                            "contentDelta": if conf.approved { "Approved and ran." } else { "Rejected by operator." }
                        }
                    }),
                );
                broadcast_json(
                    &state,
                    json!({
                        "id": "ev-done",
                        "runId": run_id,
                        "type": "run_completed",
                        "payload": {"id": run_id, "roleId": role_id, "sessionId": session_id, "status": "completed"}
                    }),
                );
            }
        }
        RunScript::WaitForCancel => {
            let (tx, rx) = oneshot::channel();
            state
                .active_run_cancels
                .lock()
                .await
                .insert(run_id.clone(), tx);
            broadcast_json(
                &state,
                json!({
                    "id": "ev-delta-before-cancel",
                    "runId": run_id,
                    "type": "assistant_message_delta",
                    "payload": {
                        "runId": run_id,
                        "sessionId": session_id,
                        "messageId": "msg-cancel",
                        "contentDelta": "Working..."
                    }
                }),
            );
            let _ = rx.await;
            broadcast_json(
                &state,
                json!({
                    "id": "ev-cancelled",
                    "runId": run_id,
                    "type": "run_cancelled",
                    "payload": {"id": run_id, "roleId": role_id, "sessionId": session_id, "status": "cancelled", "reason": "cancelled"}
                }),
            );
        }
        RunScript::FailWithError { code, message } => {
            broadcast_json(
                &state,
                json!({
                    "id": "ev-failed",
                    "runId": run_id,
                    "type": "run_failed",
                    "payload": {
                        "id": run_id,
                        "roleId": role_id,
                        "sessionId": session_id,
                        "status": "failed",
                        "reason": message,
                        "error": {"code": code, "message": message}
                    }
                }),
            );
        }
    }
}
