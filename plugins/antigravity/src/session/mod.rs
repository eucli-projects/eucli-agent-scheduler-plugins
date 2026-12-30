mod driver;
mod handshake;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::acp::spawn_acp_subprocess;
use crate::config::{AntigravityConfig, PermissionPolicy};
use crate::mapper;
use crate::process::resolve_executable;
use crate::protocol::{PluginEnvelope, SessionOpenMode, WireContentBlock, WireOptionDescriptor};
use crate::session::driver::{SessionDriver, SessionDriverInit};
use crate::session::handshake::{extract_runtime_settings, perform_handshake};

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
            Err("Antigravity session task terminated before completing handshake".to_string())
        }
    }
}

async fn run_session_task(
    launch: SessionLaunch,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    outbound: mpsc::UnboundedSender<PluginEnvelope>,
    open_tx: oneshot::Sender<Result<SessionOpenOutcome, String>>,
) {
    let settings = match extract_runtime_settings(&launch) {
        Ok(s) => s,
        Err(err) => {
            let _ = open_tx.send(Err(err));
            return;
        }
    };

    let resolved = match resolve_executable(&launch.plugin_config.command) {
        Ok(path) => path,
        Err(err) => {
            let _ = open_tx.send(Err(err));
            return;
        }
    };

    let acp_args = launch
        .plugin_config
        .build_acp_args(Some(settings.sandbox_active));
    let (rpc, process, channels) =
        match spawn_acp_subprocess(&resolved, &acp_args, &launch.cwd, &launch.env) {
            Ok(parts) => parts,
            Err(err) => {
                let _ = open_tx.send(Err(err));
                return;
            }
        };

    let handshake = perform_handshake(&rpc, &launch, &settings, &outbound).await;
    let handshaked = match handshake {
        Ok(data) => data,
        Err(err) => {
            drop(rpc);
            process.shutdown().await;
            let _ = open_tx.send(Err(err));
            return;
        }
    };

    let wire_options = mapper::merge_wire_options(
        &handshaked.options,
        &launch.plugin_config,
        settings.sandbox_active,
        settings.auto_review_active,
    );
    let _ = open_tx.send(Ok(SessionOpenOutcome {
        external_session_id: handshaked.acp_session_id.clone(),
        applied_options: handshaked.applied_options,
        options: wire_options,
        compat_warning: handshaked.compat_warning,
    }));

    let mut driver = SessionDriver::new(SessionDriverInit {
        session_id: launch.session_id,
        acp_session_id: handshaked.acp_session_id,
        caps: handshaked.caps,
        policy: launch.permission_policy,
        plugin_config: launch.plugin_config,
        settings,
        options: handshaked.options,
        rpc,
        outbound,
        cmd_rx,
        channels,
    });

    driver.drive().await;
    let close_waiter = driver.take_close_waiter();
    drop(driver);
    process.shutdown().await;
    if let Some(done) = close_waiter {
        let _ = done.send(());
    }
}
