use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{SecondsFormat, Utc};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;

use crate::box_client::{BoxClient, BoxWsStream};
use crate::box_types::{BoxRunEvent, BoxRunRequest, BoxToolConfirmation};
use crate::config::PermissionPolicy;
use crate::mapper::{TurnEventTranslator, TurnTerminalOutcome, extract_run_failure};
use crate::protocol::{PluginEnvelope, PluginMessage, WireEventBody};

pub struct ActiveTurnHandle {
    pub run_id: Arc<Mutex<Option<String>>>,
    pub cancel_requested: Arc<AtomicBool>,
    abort_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl ActiveTurnHandle {
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    pub async fn detach(mut self) {
        if let Some(tx) = self.abort_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

pub struct TurnLaunch {
    pub client: BoxClient,
    pub outbound: mpsc::UnboundedSender<PluginEnvelope>,
    pub request_id: String,
    pub session_id: String,
    pub turn: u64,
    pub permission_policy: Arc<Mutex<PermissionPolicy>>,
    pub run_req: BoxRunRequest,
}

pub fn spawn_turn(launch: TurnLaunch) -> ActiveTurnHandle {
    let run_id_slot = Arc::new(Mutex::new(None));
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let (abort_tx, abort_rx) = oneshot::channel();

    let task = tokio::spawn(run_prompt_turn(
        launch,
        run_id_slot.clone(),
        cancel_requested.clone(),
        abort_rx,
    ));

    ActiveTurnHandle {
        run_id: run_id_slot,
        cancel_requested,
        abort_tx: Some(abort_tx),
        task,
    }
}

enum WsPumpItem {
    Event(BoxRunEvent),
    Closed(Option<String>),
}

async fn run_prompt_turn(
    launch: TurnLaunch,
    run_id_slot: Arc<Mutex<Option<String>>>,
    cancel_requested: Arc<AtomicBool>,
    mut abort_rx: oneshot::Receiver<()>,
) {
    let TurnLaunch {
        client,
        outbound,
        request_id,
        session_id,
        turn,
        permission_policy,
        run_req,
    } = launch;

    let ws_stream = match client.connect_events_ws().await {
        Ok(s) => s,
        Err(err) => {
            send_turn_error(&outbound, request_id, session_id, turn, err.to_string());
            return;
        }
    };

    // Start pumping WS frames BEFORE POST /api/runs so fast runs never drop initial events.
    let (mut ws_rx, ws_pump) = spawn_ws_pump(ws_stream);

    let run_state = match client.start_run(&run_req).await {
        Ok(state) => state,
        Err(err) => {
            ws_pump.abort();
            send_turn_error(
                &outbound,
                request_id,
                session_id,
                turn,
                format!("failed to start eucli-box run: {err}"),
            );
            return;
        }
    };

    if run_state.status == "failed" {
        ws_pump.abort();
        let (code, message) = extract_run_failure(&run_state);
        let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
            session_id: session_id.clone(),
            turn: Some(turn),
            body: WireEventBody::Error {
                code,
                message: message.clone(),
            },
            raw: None,
        }));
        send_turn_error(&outbound, request_id, session_id, turn, message);
        return;
    }

    let run_id = run_state.id.clone();
    *run_id_slot.lock().await = Some(run_id.clone());
    if cancel_requested.load(Ordering::SeqCst) {
        let _ = client.cancel_run(&run_id).await;
    }

    let mut translator = TurnEventTranslator::new(session_id.clone(), turn);
    loop {
        tokio::select! {
            _ = &mut abort_rx => {
                ws_pump.abort();
                return;
            }
            item = ws_rx.recv() => {
                match item {
                    Some(WsPumpItem::Event(ev)) => {
                        if ev.run_id != run_id {
                            continue;
                        }
                        let mapped = translator.translate(&ev);
                        for msg in mapped.messages {
                            dispatch_translated_message(
                                &client,
                                &outbound,
                                &permission_policy,
                                &session_id,
                                turn,
                                msg,
                            )
                            .await;
                        }
                        if let Some(terminal) = mapped.terminal {
                            ws_pump.abort();
                            emit_terminal_outcome(
                                &outbound,
                                request_id,
                                session_id,
                                turn,
                                terminal,
                            );
                            return;
                        }
                    }
                    Some(WsPumpItem::Closed(reason)) => {
                        ws_pump.abort();
                        let msg = reason.unwrap_or_else(|| {
                            "eucli-box event WebSocket closed before run reached terminal state"
                                .into()
                        });
                        send_turn_error(&outbound, request_id, session_id, turn, msg);
                        return;
                    }
                    None => {
                        ws_pump.abort();
                        send_turn_error(
                            &outbound,
                            request_id,
                            session_id,
                            turn,
                            "eucli-box event stream ended unexpectedly".into(),
                        );
                        return;
                    }
                }
            }
        }
    }
}

fn spawn_ws_pump(ws_stream: BoxWsStream) -> (mpsc::UnboundedReceiver<WsPumpItem>, JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        let (mut sink, mut source) = ws_stream.split();
        while let Some(frame) = source.next().await {
            match frame {
                Ok(WsMessage::Text(text)) => {
                    // /ws/events multiplexes RunEvent and SessionChangeEvent frames;
                    // ignore non-RunEvent frames cleanly without aborting the stream.
                    if let Ok(event) = serde_json::from_str::<BoxRunEvent>(&text)
                        && !event.run_id.is_empty()
                        && !event.event_type.is_empty()
                        && tx.send(WsPumpItem::Event(event)).is_err()
                    {
                        break;
                    }
                }
                Ok(WsMessage::Ping(payload)) => {
                    let _ = sink.send(WsMessage::Pong(payload)).await;
                }
                Ok(WsMessage::Close(_)) => {
                    let _ = tx.send(WsPumpItem::Closed(None));
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = tx.send(WsPumpItem::Closed(Some(format!(
                        "eucli-box WebSocket read error: {err}"
                    ))));
                    break;
                }
            }
        }
    });
    (rx, handle)
}

fn emit_terminal_outcome(
    outbound: &mpsc::UnboundedSender<PluginEnvelope>,
    request_id: String,
    session_id: String,
    turn: u64,
    terminal: TurnTerminalOutcome,
) {
    let message = match terminal {
        TurnTerminalOutcome::Completed { usage } => PluginMessage::TurnCompleted {
            request_id: Some(request_id),
            session_id,
            turn,
            stop_reason: "end_turn".into(),
            usage,
            error: None,
        },
        TurnTerminalOutcome::Cancelled { usage } => PluginMessage::TurnCompleted {
            request_id: Some(request_id),
            session_id,
            turn,
            stop_reason: "cancelled".into(),
            usage,
            error: None,
        },
        TurnTerminalOutcome::Failed { message, usage, .. } => PluginMessage::TurnCompleted {
            request_id: Some(request_id),
            session_id,
            turn,
            stop_reason: "error".into(),
            usage,
            error: Some(message),
        },
    };
    let _ = outbound.send(PluginEnvelope::new(message));
}

pub fn send_turn_error(
    outbound: &mpsc::UnboundedSender<PluginEnvelope>,
    request_id: String,
    session_id: String,
    turn: u64,
    error: String,
) {
    let _ = outbound.send(PluginEnvelope::new(PluginMessage::TurnCompleted {
        request_id: Some(request_id),
        session_id,
        turn,
        stop_reason: "error".into(),
        usage: None,
        error: Some(error),
    }));
}

async fn dispatch_translated_message(
    client: &BoxClient,
    outbound: &mpsc::UnboundedSender<PluginEnvelope>,
    permission_policy: &Arc<Mutex<PermissionPolicy>>,
    session_id: &str,
    turn: u64,
    msg: PluginMessage,
) {
    if let PluginMessage::PermissionRequest {
        ref request_id,
        ref title,
        ref kind,
        ..
    } = msg
    {
        let policy = *permission_policy.lock().await;
        let auto_allow = match policy {
            PermissionPolicy::Manual => None,
            PermissionPolicy::AutoApprove => Some(true),
            PermissionPolicy::DenyAll => Some(false),
            PermissionPolicy::AutoApproveReads => {
                Some(matches!(kind.as_deref(), Some("read" | "search")))
            }
        };
        if let Some(allow) = auto_allow {
            let confirmation = BoxToolConfirmation {
                id: format!("confirm-{}", Uuid::new_v4()),
                decision_id: request_id.clone(),
                approved: allow,
                remember_for_session: false,
                reason: format!(
                    "{} by session policy {policy:?}",
                    if allow { "approved" } else { "denied" }
                ),
                created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            };
            if let Err(err) = client.submit_tool_confirmation(&confirmation).await {
                let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
                    session_id: session_id.to_string(),
                    turn: Some(turn),
                    body: WireEventBody::Notice {
                        level: "warn".into(),
                        message: format!(
                            "failed to auto-submit eucli-box tool confirmation '{request_id}': {err}"
                        ),
                    },
                    raw: None,
                }));
            } else {
                let _ = outbound.send(PluginEnvelope::new(PluginMessage::Event {
                    session_id: session_id.to_string(),
                    turn: Some(turn),
                    body: WireEventBody::Notice {
                        level: "info".into(),
                        message: format!(
                            "permission '{title}' {} by policy {policy:?}",
                            if allow { "approved" } else { "denied" }
                        ),
                    },
                    raw: None,
                }));
            }
            return;
        }
    }
    let _ = outbound.send(PluginEnvelope::new(msg));
}
