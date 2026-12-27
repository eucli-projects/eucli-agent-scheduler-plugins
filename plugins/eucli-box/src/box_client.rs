use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Client, Method, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use url::Url;

use crate::box_types::{
    BoxCapabilities, BoxCreateSessionRequest, BoxErrorEnvelope, BoxModelGroup, BoxProvider,
    BoxProviderSummary, BoxRoleSummary, BoxRunRequest, BoxRunState, BoxSession, BoxSuccessEnvelope,
    BoxToolConfirmation, BoxUpdateSessionSettingsRequest, BoxWorkspace, BoxWorkspaceSummary,
};
use crate::compat::{UPSTREAM_VERSION_HEADER, extract_version_from_json};
use crate::config::ConnectionConfig;

pub type BoxWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Error)]
pub enum BoxClientError {
    #[error("eucli-box HTTP error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("eucli-box transport error: {0}")]
    Transport(String),
    #[error("eucli-box response parse error: {0}")]
    Decode(String),
    #[error("eucli-box WebSocket error: {0}")]
    WebSocket(String),
}

impl BoxClientError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api { status: 404, .. })
    }
}

#[derive(Debug, Clone)]
pub struct BoxClient {
    http: Client,
    config: ConnectionConfig,
}

impl BoxClient {
    pub fn new(config: ConnectionConfig) -> Result<Self, BoxClientError> {
        let http = Client::builder()
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .build()
            .map_err(|err| BoxClientError::Transport(err.to_string()))?;
        Ok(Self { http, config })
    }

    pub fn config(&self) -> &ConnectionConfig {
        &self.config
    }

    fn build_url(&self, segments: &[&str]) -> Result<Url, BoxClientError> {
        let mut url = self.config.base_url.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|()| BoxClientError::Transport("base URL cannot be a base".into()))?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    async fn send_json<Req: Serialize + ?Sized>(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&Req>,
    ) -> Result<Response, BoxClientError> {
        let url = self.build_url(segments)?;
        let bearer = format!("Bearer {}", self.config.api_key);
        let mut req = self
            .http
            .request(method, url)
            .header(AUTHORIZATION, bearer)
            .header(ACCEPT, "application/json");
        if let Some(payload) = body {
            req = req.json(payload);
        }
        req.send()
            .await
            .map_err(|err| BoxClientError::Transport(err.to_string()))
    }

    async fn get_data<T: DeserializeOwned>(&self, segments: &[&str]) -> Result<T, BoxClientError> {
        let resp = self.send_json::<()>(Method::GET, segments, None).await?;
        decode_data_response(resp).await
    }

    async fn post_data<Req: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &Req,
    ) -> Result<T, BoxClientError> {
        let resp = self.send_json(Method::POST, segments, Some(body)).await?;
        decode_data_response(resp).await
    }

    async fn patch_data<Req: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &Req,
    ) -> Result<T, BoxClientError> {
        let resp = self.send_json(Method::PATCH, segments, Some(body)).await?;
        decode_data_response(resp).await
    }

    pub async fn list_roles(&self) -> Result<Vec<BoxRoleSummary>, BoxClientError> {
        self.get_data(&["api", "roles"]).await
    }

    pub async fn list_providers(&self) -> Result<Vec<BoxProviderSummary>, BoxClientError> {
        self.get_data(&["api", "providers"]).await
    }

    pub async fn load_provider(&self, provider_id: &str) -> Result<BoxProvider, BoxClientError> {
        self.get_data(&["api", "providers", provider_id]).await
    }

    pub async fn load_model_groups(&self) -> Result<Vec<BoxModelGroup>, BoxClientError> {
        self.get_data(&["api", "model-groups"]).await
    }

    pub async fn load_capabilities(&self) -> Result<BoxCapabilities, BoxClientError> {
        let (caps, _) = self.load_capabilities_with_version().await?;
        Ok(caps)
    }

    pub async fn load_capabilities_with_version(
        &self,
    ) -> Result<(BoxCapabilities, Option<String>), BoxClientError> {
        let resp = self
            .send_json::<()>(Method::GET, &["api", "capabilities"], None)
            .await?;
        decode_data_response_with_version(resp).await
    }

    /// Best-effort probe of `/health` (and fallback `/api/v1/health`) for an upstream version.
    ///
    /// Never fails or blocks session opening; returns `None` if endpoints are absent or unversioned.
    pub async fn probe_health_version(&self) -> Option<String> {
        for segments in [&["health"][..], &["api", "v1", "health"][..]] {
            let Ok(resp) = self.send_json::<()>(Method::GET, segments, None).await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let header_version = extract_version_header(resp.headers());
            let body_version = resp
                .text()
                .await
                .ok()
                .and_then(|text| extract_version_from_json(&text));
            if let Some(version) = header_version.or(body_version) {
                return Some(version);
            }
        }
        None
    }

    pub async fn list_workspaces(&self) -> Result<Vec<BoxWorkspaceSummary>, BoxClientError> {
        self.get_data(&["api", "workspaces"]).await
    }

    pub async fn load_workspace(&self, workspace_id: &str) -> Result<BoxWorkspace, BoxClientError> {
        self.get_data(&["api", "workspaces", workspace_id]).await
    }

    pub async fn create_session(
        &self,
        workspace_id: Option<&str>,
        role_id: &str,
        title: &str,
    ) -> Result<BoxSession, BoxClientError> {
        let body = BoxCreateSessionRequest {
            title: title.to_string(),
        };
        match workspace_id {
            Some(ws_id) => {
                self.post_data(
                    &[
                        "api",
                        "workspaces",
                        ws_id,
                        "roles",
                        role_id,
                        "sessions",
                        "create",
                    ],
                    &body,
                )
                .await
            }
            None => {
                self.post_data(&["api", "roles", role_id, "sessions", "create"], &body)
                    .await
            }
        }
    }

    pub async fn load_session(
        &self,
        workspace_id: Option<&str>,
        role_id: &str,
        session_id: &str,
    ) -> Result<BoxSession, BoxClientError> {
        match workspace_id {
            Some(ws_id) => {
                self.get_data(&[
                    "api",
                    "workspaces",
                    ws_id,
                    "roles",
                    role_id,
                    "sessions",
                    session_id,
                ])
                .await
            }
            None => {
                self.get_data(&["api", "roles", role_id, "sessions", session_id])
                    .await
            }
        }
    }

    pub async fn update_session_settings(
        &self,
        workspace_id: Option<&str>,
        role_id: &str,
        session_id: &str,
        patch: &BoxUpdateSessionSettingsRequest,
    ) -> Result<BoxSession, BoxClientError> {
        match workspace_id {
            Some(ws_id) => {
                self.patch_data(
                    &[
                        "api",
                        "workspaces",
                        ws_id,
                        "roles",
                        role_id,
                        "sessions",
                        session_id,
                        "settings",
                    ],
                    patch,
                )
                .await
            }
            None => {
                self.patch_data(
                    &["api", "roles", role_id, "sessions", session_id, "settings"],
                    patch,
                )
                .await
            }
        }
    }

    pub async fn start_run(&self, req: &BoxRunRequest) -> Result<BoxRunState, BoxClientError> {
        self.post_data(&["api", "runs"], req).await
    }

    pub async fn cancel_run(&self, run_id: &str) -> Result<(), BoxClientError> {
        let resp = self
            .send_json::<()>(Method::POST, &["api", "runs", run_id, "cancel"], None)
            .await?;
        decode_empty_response(resp).await
    }

    pub async fn submit_tool_confirmation(
        &self,
        confirmation: &BoxToolConfirmation,
    ) -> Result<(), BoxClientError> {
        let resp = self
            .send_json(
                Method::POST,
                &["api", "tool-confirmations"],
                Some(confirmation),
            )
            .await?;
        decode_empty_response(resp).await
    }

    pub async fn connect_events_ws(&self) -> Result<BoxWsStream, BoxClientError> {
        let mut request = self
            .config
            .ws_events_url
            .as_str()
            .into_client_request()
            .map_err(|err| BoxClientError::WebSocket(err.to_string()))?;
        let auth_value = HeaderValue::from_str(&format!("Bearer {}", self.config.api_key))
            .map_err(|err| BoxClientError::WebSocket(format!("invalid bearer header: {err}")))?;
        request.headers_mut().insert(AUTHORIZATION, auth_value);

        let connect_fut = connect_async(request);
        let (stream, _) = tokio::time::timeout(self.config.connect_timeout, connect_fut)
            .await
            .map_err(|_| {
                BoxClientError::WebSocket(format!(
                    "WebSocket handshake to {} timed out after {}s",
                    self.config.ws_events_url,
                    self.config.connect_timeout.as_secs()
                ))
            })?
            .map_err(|err| BoxClientError::WebSocket(err.to_string()))?;
        Ok(stream)
    }
}

fn extract_version_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get(UPSTREAM_VERSION_HEADER)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

async fn decode_data_response<T: DeserializeOwned>(resp: Response) -> Result<T, BoxClientError> {
    let (data, _) = decode_data_response_with_version(resp).await?;
    Ok(data)
}

async fn decode_data_response_with_version<T: DeserializeOwned>(
    resp: Response,
) -> Result<(T, Option<String>), BoxClientError> {
    let status = resp.status();
    let header_version = extract_version_header(resp.headers());
    let text = resp
        .text()
        .await
        .map_err(|err| BoxClientError::Transport(err.to_string()))?;
    if !status.is_success() {
        return Err(parse_api_error(status.as_u16(), &text));
    }
    let version = header_version.or_else(|| extract_version_from_json(&text));
    let envelope: BoxSuccessEnvelope<T> = serde_json::from_str(&text)
        .map_err(|err| BoxClientError::Decode(format!("{err}: {text}")))?;
    Ok((envelope.data, version))
}

async fn decode_empty_response(resp: Response) -> Result<(), BoxClientError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let text = resp
        .text()
        .await
        .map_err(|err| BoxClientError::Transport(err.to_string()))?;
    Err(parse_api_error(status.as_u16(), &text))
}

fn parse_api_error(status: u16, body: &str) -> BoxClientError {
    if let Ok(env) = serde_json::from_str::<BoxErrorEnvelope>(body) {
        let msg = env.error.display_message();
        if !msg.is_empty() {
            return BoxClientError::Api {
                status,
                message: msg,
            };
        }
    }
    let trimmed = body.trim();
    let message = if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        trimmed.to_string()
    };
    BoxClientError::Api { status, message }
}
