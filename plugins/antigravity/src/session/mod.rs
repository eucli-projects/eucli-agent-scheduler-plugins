mod driver;
mod handshake;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::acp_host::{AcpHost, AcpHostEvent, AcpHostPool};
use crate::config::{AntigravityConfig, PermissionPolicy};
use crate::mapper;
use crate::protocol::{
    PluginEnvelope, SessionOpenMode, WireContentBlock, WireManagedProcessKind, WireOptionDescriptor,
};
use crate::session::driver::{SessionDriver, SessionDriverInit};
use crate::session::handshake::{open_session_on_host, validate_launch_preconditions};

#[derive(Debug)]
pub struct SessionLaunch {
    pub session_id: String,
    pub mode: SessionOpenMode,
    pub external_session_id: Option<String>,
    pub cwd: PathBuf,
    pub options: BTreeMap<String, Value>,
    pub env: BTreeMap<String, String>,
    pub permission_policy: PermissionPolicy,
    pub plugin_config: AntigravityConfig,
    pub use_shared_host: bool,
}

#[derive(Debug)]
pub struct SessionOpenOutcome {
    pub external_session_id: String,
    pub applied_options: BTreeMap<String, Value>,
    pub options: Vec<WireOptionDescriptor>,
    pub compat_warning: Option<String>,
}

#[derive(Debug)]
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
    Cancel,
    PermissionResponse {
        request_id: String,
        allow: bool,
        option_id: Option<String>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
    ForceDetach,
}

pub struct SessionHandle {
    pub cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    pub task: JoinHandle<()>,
    pub host: Arc<AcpHost>,
}

pub async fn spawn_session(
    launch: SessionLaunch,
    pool: AcpHostPool,
    host_event_tx: mpsc::UnboundedSender<AcpHostEvent>,
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
) -> Result<(SessionOpenOutcome, SessionHandle), String> {
    let settings = validate_launch_preconditions(&launch)?;

    let host = if launch.use_shared_host {
        pool.get_or_spawn_shared(&launch.plugin_config, &launch.cwd, host_event_tx)
            .await?
    } else {
        pool.spawn_isolated(
            &launch.session_id,
            &launch.plugin_config,
            settings.sandbox_active,
            &launch.cwd,
            &launch.env,
            host_event_tx,
        )
        .await?
    };

    let (handshaked, channels) =
        match open_session_on_host(&host, &launch, &settings, &outbound).await {
            Ok(parts) => parts,
            Err(err) => {
                if host.kind == WireManagedProcessKind::Session {
                    host.terminate().await;
                }
                return Err(err);
            }
        };

    let wire_options = mapper::merge_wire_options(
        &handshaked.options,
        &launch.plugin_config,
        settings.sandbox_active,
        settings.auto_review_active,
    );
    let outcome = SessionOpenOutcome {
        external_session_id: handshaked.acp_session_id.clone(),
        applied_options: handshaked.applied_options,
        options: wire_options,
        compat_warning: handshaked.compat_warning,
    };

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let driver_host = Arc::clone(&host);
    let task = tokio::spawn(async move {
        let mut driver = SessionDriver::new(SessionDriverInit {
            session_id: launch.session_id,
            acp_session_id: handshaked.acp_session_id,
            policy: launch.permission_policy,
            plugin_config: launch.plugin_config,
            settings,
            options: handshaked.options,
            host: driver_host,
            outbound,
            cmd_rx,
            channels,
        });
        driver.drive().await;
        if let Some(done) = driver.take_close_waiter() {
            let _ = done.send(());
        }
    });

    Ok((outcome, SessionHandle { cmd_tx, task, host }))
}
