mod common;

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{MockBoxServer, RunScript, TEST_API_KEY};
use eucli_box_plugin::mapper::STEER_REJECTED_REASON;
use eucli_box_plugin::protocol::{
    HostEnvelope, HostMessage, MigrationReport, MigrationState, MigrationStatus, PLUGIN_ID,
    PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginEnvelope, PluginMessage, SessionOpenMode,
    WireContentBlock, WireEventBody,
};
use eucli_box_plugin::runtime::{PluginRuntime, run_data_migration};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::timeout;

fn box_plugin_config(base_url: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("boxUrl".into(), json!(base_url)),
        ("boxApiKey".into(), json!(TEST_API_KEY)),
        ("defaultRoleId".into(), json!("")),
        ("requestTimeoutSecs".into(), json!(10)),
    ])
}

async fn send_child_msg(stdin: &mut tokio::process::ChildStdin, msg: HostMessage) {
    let line = serde_json::to_string(&HostEnvelope::new(msg)).unwrap() + "\n";
    stdin.write_all(line.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();
}

async fn recv_msg(rx: &mut mpsc::UnboundedReceiver<PluginEnvelope>) -> PluginMessage {
    let env = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for plugin message")
        .expect("plugin channel closed unexpectedly");
    assert_eq!(env.protocol_version, PLUGIN_PROTOCOL_VERSION);
    env.message
}

#[test]
fn data_migration_is_idempotent_and_fails_on_invalid_file_target() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("plugin-data");

    let first = run_data_migration(&target);
    let second = run_data_migration(&target);
    for report in [&first, &second] {
        assert_eq!(report.status, MigrationStatus::Success);
        assert_eq!(report.migration_state, Some(MigrationState::DataUnchanged));
        assert_eq!(report.error, None);
        assert_eq!(
            serde_json::to_string(report).unwrap(),
            r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
        );
    }
    assert!(target.is_dir());

    let blocking_file = dir.path().join("not-a-dir");
    std::fs::write(&blocking_file, b"file").unwrap();
    let failed = run_data_migration(&blocking_file);
    assert_eq!(failed.status, MigrationStatus::Error);
    assert!(failed.error.is_some());
}

#[tokio::test]
async fn hello_ping_stop_and_fail_fast_when_config_missing() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);

    // Empty hello config defaults boxUrl to http://127.0.0.1:8765 and fails fast on missing boxApiKey.
    let stop = rt
        .handle_envelope(HostEnvelope::new(HostMessage::Hello {
            request_id: "r-hello".into(),
            plugin_id: PLUGIN_ID.into(),
            host_version: "0.2.0".into(),
            data_directory: "/tmp/eucli-box".into(),
            plugin_config: BTreeMap::new(),
        }))
        .await;
    assert!(!stop);
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::Ready {
            request_id: "r-hello".into(),
            plugin_id: PLUGIN_ID.into(),
            capabilities: PluginCapabilities::eucli_box_declared(),
            options: Vec::new(),
        }
    );

    rt.handle_envelope(HostEnvelope::new(HostMessage::Ping { sequence: 42 }))
        .await;
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::Pong { sequence: 42 }
    );

    // With default boxUrl and missing boxApiKey, session_options fails fast on boxApiKey (not boxUrl).
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOptions {
        request_id: "r-opts-default".into(),
        cwd: None,
        plugin_config: None,
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "r-opts-default");
            assert!(options.is_empty());
            let err = error.unwrap_or_default();
            assert!(err.contains("boxApiKey"), "got: {err}");
        }
        other => panic!("expected SessionOptionsResult error, got {other:?}"),
    }

    // Explicitly clearing boxUrl fails fast on session_options with the default URL example.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOptions {
        request_id: "r-opts".into(),
        cwd: None,
        plugin_config: Some(BTreeMap::from([("boxUrl".into(), json!(""))])),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "r-opts");
            assert!(options.is_empty());
            let err = error.unwrap_or_default();
            assert!(err.contains("boxUrl"), "got: {err}");
            assert!(err.contains("http://127.0.0.1:8765"), "got: {err}");
        }
        other => panic!("expected SessionOptionsResult error, got {other:?}"),
    }

    // Explicitly clearing boxUrl fails fast on session_open with the default URL example.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "r-open".into(),
        session_id: "sched-1".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ".".into(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::from([("boxUrl".into(), json!(""))]),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "r-open");
            assert_eq!(session_id, "sched-1");
            assert!(external_session_id.is_none());
            let err = error.unwrap_or_default();
            assert!(err.contains("boxUrl"), "got: {err}");
            assert!(err.contains("http://127.0.0.1:8765"), "got: {err}");
        }
        other => panic!("expected SessionOpened error, got {other:?}"),
    }

    let should_stop = rt
        .handle_envelope(HostEnvelope::new(HostMessage::Stop {
            request_id: "r-stop".into(),
        }))
        .await;
    assert!(should_stop);
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::Stopped {
            request_id: "r-stop".into(),
        }
    );
}

#[tokio::test]
async fn session_options_fetches_roles_models_thought_level_and_permission_mode() {
    let ws_dir = tempdir().unwrap();
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let server = MockBoxServer::start(&ws_path).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);

    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h1".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_path.clone(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOptions {
        request_id: "opt-1".into(),
        cwd: Some(ws_path.clone()),
        plugin_config: None,
    }))
    .await;

    let options = match recv_msg(&mut rx).await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opt-1");
            assert!(error.is_none(), "unexpected error: {error:?}");
            options
        }
        other => panic!("unexpected message: {other:?}"),
    };

    let role = options
        .iter()
        .find(|o| o.id == "role")
        .expect("role option");
    assert_eq!(role.category, "mode");
    assert_eq!(role.default_value, Some(json!("reviewer")));
    let role_values: Vec<&str> = role.choices.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(role_values, vec!["developer", "reviewer"]);

    let model = options
        .iter()
        .find(|o| o.id == "model")
        .expect("model option");
    assert_eq!(model.category, "model");
    let model_values: Vec<&str> = model.choices.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(
        model_values,
        vec![
            "default",
            "group/grp-fast/auto-fast",
            "provider/prov-openai/gpt-5",
            "provider/prov-openai/gpt-5-mini"
        ]
    );

    let thought = options
        .iter()
        .find(|o| o.id == "thought_level")
        .expect("thought_level option");
    assert_eq!(thought.category, "effort");
    let thought_values: Vec<&str> = thought.choices.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(
        thought_values,
        vec!["auto", "low", "medium", "high", "xhigh", "max"]
    );

    let perm = options
        .iter()
        .find(|o| o.id == "permission_mode")
        .expect("permission_mode option");
    let perm_values: Vec<&str> = perm.choices.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(perm_values, vec!["strict", "standard", "auto"]);
}

#[tokio::test]
async fn session_open_new_and_resume_with_workspace_and_global_scopes() {
    let ws_dir = tempdir().unwrap();
    let other_dir = tempdir().unwrap();
    let ws_sub = ws_dir.path().join("nested");
    std::fs::create_dir_all(&ws_sub).unwrap();
    let server = MockBoxServer::start(&ws_dir.path().to_string_lossy()).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);
    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h1".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_dir.path().to_string_lossy().into(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    // 1. Nested path inside workspace matches ws-alpha & picks its registered role "reviewer".
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-ws".into(),
        session_id: "sched-ws".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_sub.to_string_lossy().into(),
        options: BTreeMap::from([
            ("model".into(), json!("provider/prov-openai/gpt-5")),
            ("thought_level".into(), json!("high")),
            ("permission_mode".into(), json!("strict")),
        ]),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;

    let ws_ext_id = match recv_msg(&mut rx).await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            applied_options,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-ws");
            assert_eq!(session_id, "sched-ws");
            assert!(error.is_none(), "error: {error:?}");
            assert_eq!(applied_options.get("role"), Some(&json!("reviewer")));
            assert_eq!(
                applied_options.get("model"),
                Some(&json!("provider/prov-openai/gpt-5"))
            );
            assert_eq!(applied_options.get("thought_level"), Some(&json!("high")));
            assert_eq!(
                applied_options.get("permission_mode"),
                Some(&json!("strict"))
            );
            external_session_id.expect("native eucli-box session id")
        }
        other => panic!("unexpected: {other:?}"),
    };

    // Verify workspace session was created under ws-alpha/reviewer in mock eucli-box.
    {
        let sessions = server.state.sessions.lock().await;
        let stored = sessions
            .get(&format!("ws:ws-alpha:reviewer:{ws_ext_id}"))
            .expect("workspace session stored in eucli-box");
        assert_eq!(stored.metadata.get("reasoningEffort"), Some(&"high".into()));
        assert_eq!(
            stored.metadata.get("permissionMode"),
            Some(&"strict".into())
        );
        assert_eq!(
            stored.metadata.get("modelOverride.modelId"),
            Some(&"gpt-5".into())
        );
    }

    // 2. Non-matching cwd falls back to global role session.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-global".into(),
        session_id: "sched-global".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: other_dir.path().to_string_lossy().into(),
        options: BTreeMap::from([("role".into(), json!("developer"))]),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    let global_ext_id = match recv_msg(&mut rx).await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert!(error.is_none(), "error: {error:?}");
            external_session_id.unwrap()
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert!(
        server
            .state
            .sessions
            .lock()
            .await
            .contains_key(&format!("role:developer:{global_ext_id}"))
    );

    // 3. Resume existing workspace session by native externalSessionId.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "resume-ws".into(),
        session_id: "sched-resumed".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some(ws_ext_id.clone()),
        cwd: ws_sub.to_string_lossy().into(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOpened {
            request_id,
            external_session_id,
            applied_options,
            error,
            ..
        } => {
            assert_eq!(request_id, "resume-ws");
            assert!(error.is_none(), "error: {error:?}");
            assert_eq!(external_session_id.as_deref(), Some(ws_ext_id.as_str()));
            assert_eq!(applied_options.get("thought_level"), Some(&json!("high")));
            assert_eq!(
                applied_options.get("permission_mode"),
                Some(&json!("strict"))
            );
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 4. Resume missing session fails fast instead of silently creating a new one.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "resume-missing".into(),
        session_id: "sched-missing".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some("does-not-exist".into()),
        cwd: other_dir.path().to_string_lossy().into(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOpened { error, .. } => {
            assert!(error.is_some(), "missing resume session must error");
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[tokio::test]
async fn prompt_multimodal_streaming_tool_usage_steer_and_non_destructive_close() {
    let ws_dir = tempdir().unwrap();
    let server = MockBoxServer::start(&ws_dir.path().to_string_lossy()).await;
    server
        .set_script(RunScript::StreamSuccessWithToolAndUsage)
        .await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);
    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h1".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_dir.path().to_string_lossy().into(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-1".into(),
        session_id: "s1".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_dir.path().to_string_lossy().into(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    // Steer must explicitly reject with clear reason.
    rt.handle_envelope(HostEnvelope::new(HostMessage::Steer {
        request_id: "st-1".into(),
        session_id: "s1".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "pivot".into(),
        }],
    }))
    .await;
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::SteerAck {
            request_id: "st-1".into(),
            session_id: "s1".into(),
            turn: 1,
            outcome: "rejected".into(),
            reason: Some(STEER_REJECTED_REASON.into()),
        }
    );

    // Send multimodal prompt (text + PNG image).
    rt.handle_envelope(HostEnvelope::new(HostMessage::Prompt {
        request_id: "p1".into(),
        session_id: "s1".into(),
        turn: 1,
        blocks: vec![
            WireContentBlock::Text {
                text: "Describe this screenshot".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: Some("screen.png".into()),
            },
        ],
    }))
    .await;

    let mut thoughts = String::new();
    let mut deltas = String::new();
    let mut tool_outputs = String::new();
    let mut saw_tool_started = false;
    let mut saw_tool_completed = false;
    let mut saw_usage_event = false;
    let turn_done = loop {
        match recv_msg(&mut rx).await {
            PluginMessage::Event { body, .. } => match body {
                WireEventBody::ThoughtDelta { text } => thoughts.push_str(&text),
                WireEventBody::MessageDelta { text } => deltas.push_str(&text),
                WireEventBody::ToolStarted { id, kind, .. } => {
                    assert_eq!(id, "call-ref-1");
                    assert_eq!(kind.as_deref(), Some("read"));
                    saw_tool_started = true;
                }
                WireEventBody::ToolOutput { id, delta, .. } => {
                    assert_eq!(id, "call-ref-1");
                    tool_outputs.push_str(&delta);
                }
                WireEventBody::ToolCompleted {
                    id, status, output, ..
                } => {
                    assert_eq!(id, "call-ref-1");
                    assert_eq!(status, "completed");
                    assert_eq!(output.as_deref(), Some("line1\nline2"));
                    saw_tool_completed = true;
                }
                WireEventBody::UsageUpdated { usage }
                    if usage.total_tokens == Some(420) || usage.context_used == Some(420) =>
                {
                    saw_usage_event = true;
                }
                _ => {}
            },
            PluginMessage::TurnCompleted {
                request_id,
                stop_reason,
                usage,
                error,
                ..
            } => break (request_id, stop_reason, usage, error),
            other => panic!("unexpected message during prompt: {other:?}"),
        }
    };

    assert_eq!(thoughts, "Checking workspace files...");
    assert_eq!(deltas, "Hello world!");
    assert_eq!(tool_outputs, "line1\nline2");
    assert!(saw_tool_started);
    assert!(saw_tool_completed);
    assert!(saw_usage_event);
    assert_eq!(turn_done.0.as_deref(), Some("p1"));
    assert_eq!(turn_done.1, "end_turn");
    assert!(turn_done.3.is_none());
    let usage = turn_done.2.expect("turn usage");
    assert_eq!(usage.input_tokens, Some(300));
    assert_eq!(usage.output_tokens, Some(120));
    assert_eq!(usage.total_tokens, Some(420));
    assert_eq!(usage.context_used, Some(420));

    // Verify exact multimodal attachment sent to eucli-box POST /api/runs.
    let runs = server.state.recorded_runs.lock().await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].raw["message"], json!("Describe this screenshot"));
    assert_eq!(runs[0].raw["attachments"][0]["kind"], json!("image"));
    assert_eq!(runs[0].raw["attachments"][0]["name"], json!("screen.png"));
    assert_eq!(runs[0].raw["attachments"][0]["mime"], json!("image/png"));
    assert_eq!(
        runs[0].raw["attachments"][0]["dataUrl"],
        json!("data:image/png;base64,iVBORw0KGgo=")
    );
    drop(runs);

    // Close session: must detach cleanly WITHOUT deleting eucli-box persisted history!
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionClose {
        request_id: "c1".into(),
        session_id: "s1".into(),
        reason: "caller".into(),
    }))
    .await;
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionClosed {
            request_id: "c1".into(),
            session_id: "s1".into(),
            error: None,
        }
    );
    assert_eq!(server.state.delete_session_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn tool_confirmation_round_trip_and_mid_turn_cancel() {
    let ws_dir = tempdir().unwrap();
    let server = MockBoxServer::start(&ws_dir.path().to_string_lossy()).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);
    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h1".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_dir.path().to_string_lossy().into(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-1".into(),
        session_id: "s-perm".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_dir.path().to_string_lossy().into(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    // 1. Tool confirmation round-trip (allow_session -> rememberForSession: true).
    server
        .set_script(RunScript::RequireConfirmation {
            decision_id: "dec-shell-99".into(),
            tool_name: "shell_command".into(),
        })
        .await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::Prompt {
        request_id: "p-perm".into(),
        session_id: "s-perm".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "Run cargo test".into(),
        }],
    }))
    .await;

    let perm_req = loop {
        match recv_msg(&mut rx).await {
            PluginMessage::PermissionRequest {
                request_id,
                session_id,
                tool_call_id,
                title,
                kind,
                options,
                ..
            } => break (request_id, session_id, tool_call_id, title, kind, options),
            PluginMessage::Event { .. } => continue,
            other => panic!("expected PermissionRequest, got {other:?}"),
        }
    };
    assert_eq!(perm_req.0, "dec-shell-99");
    assert_eq!(perm_req.1, "s-perm");
    assert_eq!(perm_req.2.as_deref(), Some("call-perm-1"));
    assert!(perm_req.3.contains("shell_command"));
    assert_eq!(perm_req.4.as_deref(), Some("execute"));
    assert!(perm_req.5.iter().any(|o| o.id == "allow_session"));

    rt.handle_envelope(HostEnvelope::new(HostMessage::PermissionResponse {
        request_id: "dec-shell-99".into(),
        session_id: "s-perm".into(),
        allow: true,
        option_id: Some("allow_session".into()),
        reason: Some("trusted test command".into()),
    }))
    .await;

    let mut post_confirm_text = String::new();
    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => post_confirm_text.push_str(&text),
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "end_turn");
                assert!(error.is_none());
                break;
            }
            _ => {}
        }
    }
    assert_eq!(post_confirm_text, "Approved and ran.");
    let confs = server.state.recorded_confirmations.lock().await;
    assert_eq!(confs.len(), 1);
    assert_eq!(confs[0].decision_id, "dec-shell-99");
    assert!(confs[0].approved);
    assert!(confs[0].remember_for_session);
    assert_eq!(confs[0].reason, "trusted test command");
    drop(confs);

    // 1b. Tool confirmation rejection round-trip (allow: false -> approved: false).
    server
        .set_script(RunScript::RequireConfirmation {
            decision_id: "dec-shell-reject".into(),
            tool_name: "shell_command".into(),
        })
        .await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::Prompt {
        request_id: "p-perm-reject".into(),
        session_id: "s-perm".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "Run dangerous cmd".into(),
        }],
    }))
    .await;
    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::PermissionRequest { request_id, .. }
                if request_id == "dec-shell-reject" =>
            {
                break;
            }
            PluginMessage::Event { .. } => continue,
            other => panic!("expected PermissionRequest for reject, got {other:?}"),
        }
    }
    rt.handle_envelope(HostEnvelope::new(HostMessage::PermissionResponse {
        request_id: "dec-shell-reject".into(),
        session_id: "s-perm".into(),
        allow: false,
        option_id: Some("reject_once".into()),
        reason: Some("denied by policy".into()),
    }))
    .await;
    let mut reject_text = String::new();
    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => reject_text.push_str(&text),
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "end_turn");
                assert!(error.is_none());
                break;
            }
            _ => {}
        }
    }
    assert_eq!(reject_text, "Rejected by operator.");
    {
        let confs = server.state.recorded_confirmations.lock().await;
        assert_eq!(confs.len(), 2);
        assert_eq!(confs[1].decision_id, "dec-shell-reject");
        assert!(!confs[1].approved);
        assert!(!confs[1].remember_for_session);
        assert_eq!(confs[1].reason, "denied by policy");
    }

    // 2. Mid-turn cancel + concurrent ping responsiveness!
    server.set_script(RunScript::WaitForCancel).await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::Prompt {
        request_id: "p-cancel".into(),
        session_id: "s-perm".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "Long running task".into(),
        }],
    }))
    .await;

    // Wait until first streaming delta proves run is active.
    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } if text == "Working..." => break,
            _ => {}
        }
    }

    // Ping must be answered immediately while turn is still running.
    rt.handle_envelope(HostEnvelope::new(HostMessage::Ping { sequence: 77 }))
        .await;
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::Pong { sequence: 77 }
    );

    // Cancel active turn.
    rt.handle_envelope(HostEnvelope::new(HostMessage::Cancel {
        request_id: Some("c-req".into()),
        session_id: "s-perm".into(),
        target_request_id: Some("p-cancel".into()),
    }))
    .await;

    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::TurnCompleted {
                stop_reason,
                turn,
                error,
                ..
            } => {
                assert_eq!(turn, 3);
                assert_eq!(stop_reason, "cancelled");
                assert!(error.is_none());
                break;
            }
            PluginMessage::Event { .. } => continue,
            other => panic!("unexpected while cancelling: {other:?}"),
        }
    }
    assert_eq!(server.state.cancelled_runs.lock().await.len(), 1);

    // 3. Run failure maps to error event + TurnCompleted with error.
    server
        .set_script(RunScript::FailWithError {
            code: "model.upstream_error".into(),
            message: "upstream model quota exceeded".into(),
        })
        .await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::Prompt {
        request_id: "p-fail".into(),
        session_id: "s-perm".into(),
        turn: 4,
        blocks: vec![WireContentBlock::Text {
            text: "Trigger error".into(),
        }],
    }))
    .await;

    let mut saw_error_event = false;
    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::Event {
                body: WireEventBody::Error { code, message },
                ..
            } => {
                assert_eq!(code.as_deref(), Some("model.upstream_error"));
                assert!(message.contains("quota exceeded"));
                saw_error_event = true;
            }
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "error");
                assert!(error.unwrap_or_default().contains("quota exceeded"));
                break;
            }
            _ => {}
        }
    }
    assert!(saw_error_event);
}

#[tokio::test]
async fn real_binary_handles_data_migration_and_stdio_ndjson_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_eucli-box-plugin");
    let dir = tempdir().unwrap();

    // 1. Verify --data-migration CLI contract on real compiled binary.
    let output = Command::new(bin)
        .arg("--data-migration")
        .arg(dir.path().join("migrated"))
        .output()
        .await
        .expect("run --data-migration");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "must output exactly one JSON line");
    assert_eq!(
        lines[0],
        r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
    );
    let parsed: MigrationReport = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parsed.status, MigrationStatus::Success);

    // 2. Verify live stdio NDJSON session against mock eucli-box server.
    let server = MockBoxServer::start(&dir.path().to_string_lossy()).await;
    server
        .set_script(RunScript::StreamSuccessWithToolAndUsage)
        .await;

    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn eucli-box-plugin binary");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout_lines = BufReader::new(child.stdout.take().unwrap()).lines();

    send_child_msg(
        &mut stdin,
        HostMessage::Hello {
            request_id: "bin-h1".into(),
            plugin_id: PLUGIN_ID.into(),
            host_version: "0.2.0".into(),
            data_directory: dir.path().to_string_lossy().into(),
            plugin_config: box_plugin_config(&server.base_url),
        },
    )
    .await;
    let ready_line = timeout(Duration::from_secs(5), stdout_lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ready: PluginEnvelope = serde_json::from_str(&ready_line).unwrap();
    assert!(matches!(ready.message, PluginMessage::Ready { .. }));

    send_child_msg(
        &mut stdin,
        HostMessage::SessionOpen {
            request_id: "bin-open".into(),
            session_id: "bin-s1".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().to_string_lossy().into(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        },
    )
    .await;
    let opened_line = timeout(Duration::from_secs(5), stdout_lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let opened: PluginEnvelope = serde_json::from_str(&opened_line).unwrap();
    assert!(matches!(
        opened.message,
        PluginMessage::SessionOpened {
            external_session_id: Some(_),
            error: None,
            ..
        }
    ));

    send_child_msg(
        &mut stdin,
        HostMessage::Stop {
            request_id: "bin-stop".into(),
        },
    )
    .await;
    let stopped_line = timeout(Duration::from_secs(5), stdout_lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let stopped: PluginEnvelope = serde_json::from_str(&stopped_line).unwrap();
    assert_eq!(
        stopped.message,
        PluginMessage::Stopped {
            request_id: "bin-stop".into()
        }
    );

    let exit = timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(exit.success());
}

#[tokio::test]
async fn cross_role_resume_model_group_override_and_unauthorized_key_fail_fast() {
    let ws_dir = tempdir().unwrap();
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let server = MockBoxServer::start(&ws_path).await;

    // Seed a workspace session owned by "developer" (whereas ws-alpha's default role is "reviewer").
    server
        .seed_session(
            "seeded-dev-7",
            "developer",
            "ws-alpha",
            BTreeMap::from([("reasoningEffort".into(), "xhigh".into())]),
        )
        .await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);
    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h1".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_path.clone(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    // Resume without explicitly specifying role: discovers "developer" and applies model group override.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "res-cross".into(),
        session_id: "s-cross".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some("seeded-dev-7".into()),
        cwd: ws_path.clone(),
        options: BTreeMap::from([("model".into(), json!("group/grp-fast/auto-fast"))]),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOpened {
            external_session_id,
            applied_options,
            error,
            ..
        } => {
            assert!(error.is_none(), "error: {error:?}");
            assert_eq!(external_session_id.as_deref(), Some("seeded-dev-7"));
            assert_eq!(applied_options.get("role"), Some(&json!("developer")));
            assert_eq!(
                applied_options.get("model"),
                Some(&json!("group/grp-fast/auto-fast"))
            );
            assert_eq!(applied_options.get("thought_level"), Some(&json!("xhigh")));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Wrong API key fails fast with eucli-box's 401 diagnostic.
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOptions {
        request_id: "bad-auth".into(),
        cwd: None,
        plugin_config: Some(BTreeMap::from([("boxApiKey".into(), json!("wrong-key"))])),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionOptionsResult { error, .. } => {
            let msg = error.expect("must fail with 401");
            assert!(
                msg.contains("401") || msg.contains("mismatch"),
                "got: {msg}"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[tokio::test]
async fn upstream_version_in_range_is_silent_and_newer_version_emits_soft_warning() {
    let ws_dir = tempdir().unwrap();
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let server = MockBoxServer::start(&ws_path).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);
    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h-compat".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_path.clone(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    // 1) In-range version (0.1.0) on /health must open silently with no warning notice.
    server.set_health_version(Some("0.1.0")).await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-ok".into(),
        session_id: "s-ok".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_path.clone(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    assert!(matches!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionOpened { error: None, .. }
    ));
    rt.handle_envelope(HostEnvelope::new(HostMessage::Ping { sequence: 99 }))
        .await;
    assert_eq!(
        recv_msg(&mut rx).await,
        PluginMessage::Pong { sequence: 99 }
    );

    // 2) Newer version (2.0.0) on /health must NEVER block and must emit a warn Notice right after session_opened.
    server.set_health_version(Some("2.0.0")).await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-newer".into(),
        session_id: "s-newer".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_path.clone(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    assert!(matches!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionOpened {
            session_id,
            external_session_id: Some(_),
            error: None,
            ..
        } if session_id == "s-newer"
    ));
    match recv_msg(&mut rx).await {
        PluginMessage::Event {
            session_id,
            turn: None,
            body: WireEventBody::Notice { level, message },
            ..
        } => {
            assert_eq!(session_id, "s-newer");
            assert_eq!(level, "warn");
            assert!(message.contains("2.0.0"), "got: {message}");
            assert!(message.contains(">=0.1.0, <1.0.0"), "got: {message}");
            assert!(message.contains("best-effort"), "got: {message}");
        }
        other => panic!("expected soft warning notice after session_opened, got {other:?}"),
    }

    // 3) Newer version via x-eucli-box-version header on /api/capabilities also warns without blocking.
    server.set_health_version(None).await;
    server.set_capabilities_version_header(Some("1.5.0")).await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-hdr".into(),
        session_id: "s-hdr".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_path.clone(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    assert!(matches!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionOpened {
            session_id,
            external_session_id: Some(_),
            error: None,
            ..
        } if session_id == "s-hdr"
    ));
    match recv_msg(&mut rx).await {
        PluginMessage::Event {
            session_id,
            turn: None,
            body: WireEventBody::Notice { level, message },
            ..
        } => {
            assert_eq!(session_id, "s-hdr");
            assert_eq!(level, "warn");
            assert!(message.contains("1.5.0"), "got: {message}");
            assert!(message.contains(">=0.1.0, <1.0.0"), "got: {message}");
        }
        other => panic!("expected header-based warning notice, got {other:?}"),
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn session_update_patches_box_settings_policy_and_rejects_role_change() {
    let ws_dir = tempdir().unwrap();
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let server = MockBoxServer::start(&ws_path).await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut rt = PluginRuntime::new(tx);
    rt.handle_envelope(HostEnvelope::new(HostMessage::Hello {
        request_id: "h-upd".into(),
        plugin_id: PLUGIN_ID.into(),
        host_version: "0.2.0".into(),
        data_directory: ws_path.clone(),
        plugin_config: box_plugin_config(&server.base_url),
    }))
    .await;
    let _ = recv_msg(&mut rx).await;

    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionOpen {
        request_id: "open-upd".into(),
        session_id: "s-upd".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: ws_path.clone(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    }))
    .await;
    assert!(matches!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Update model, thought_level, permission_mode, and permission_policy live
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionUpdate {
        request_id: "upd-1".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([
            ("model".into(), json!("provider/prov-openai/gpt-5")),
            ("thought_level".into(), json!("xhigh")),
            ("permission_mode".into(), json!("auto")),
        ]),
        permission_policy: Some("auto_approve".into()),
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionUpdated {
            request_id,
            session_id,
            applied_options,
            options,
            error,
        } => {
            assert_eq!(request_id, "upd-1");
            assert_eq!(session_id, "s-upd");
            assert_eq!(error, None);
            assert_eq!(
                applied_options.get("model"),
                Some(&json!("provider/prov-openai/gpt-5"))
            );
            assert_eq!(applied_options.get("thought_level"), Some(&json!("xhigh")));
            assert_eq!(applied_options.get("permission_mode"), Some(&json!("auto")));
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(
                model_opt.current_value,
                Some(json!("provider/prov-openai/gpt-5"))
            );
            let thought_opt = options.iter().find(|o| o.id == "thought_level").unwrap();
            assert_eq!(thought_opt.current_value, Some(json!("xhigh")));
            let perm_opt = options.iter().find(|o| o.id == "permission_mode").unwrap();
            assert_eq!(perm_opt.current_value, Some(json!("auto")));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    assert_eq!(server.state.recorded_settings_patches.lock().await.len(), 1);

    // Run with tool confirmation: auto_approve must auto-submit without prompting host
    server
        .set_script(RunScript::RequireConfirmation {
            decision_id: "dec-live-auto".into(),
            tool_name: "shell_command".into(),
        })
        .await;
    rt.handle_envelope(HostEnvelope::new(HostMessage::Prompt {
        request_id: "p-auto".into(),
        session_id: "s-upd".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "Run after update".into(),
        }],
    }))
    .await;
    let mut reply_text = String::new();
    loop {
        match recv_msg(&mut rx).await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("auto_approve after session_update must not prompt host");
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => reply_text.push_str(&text),
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(reply_text, "Approved and ran.");

    {
        let runs = server.state.recorded_runs.lock().await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].raw["reasoningEffort"], json!("xhigh"));
        assert_eq!(runs[0].raw["permissionMode"], json!("auto"));
        assert_eq!(runs[0].raw["modelOverride"]["modelId"], json!("gpt-5"));
    }

    // Reject changing role mid-session
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionUpdate {
        request_id: "upd-role".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([("role".into(), json!("developer"))]),
        permission_policy: None,
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-role");
            assert!(error.unwrap_or_default().contains("role"));
        }
        other => panic!("expected SessionUpdated role error, got {other:?}"),
    }

    // Reject unknown option, invalid permission_policy, and unknown session
    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionUpdate {
        request_id: "upd-unknown".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([("nope".into(), json!("x"))]),
        permission_policy: None,
    }))
    .await;
    assert!(matches!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionUpdated {
            request_id,
            error: Some(_),
            ..
        } if request_id == "upd-unknown"
    ));

    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionUpdate {
        request_id: "upd-bad-pol".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::new(),
        permission_policy: Some("bogus".into()),
    }))
    .await;
    assert!(matches!(
        recv_msg(&mut rx).await,
        PluginMessage::SessionUpdated {
            request_id,
            error: Some(_),
            ..
        } if request_id == "upd-bad-pol"
    ));

    rt.handle_envelope(HostEnvelope::new(HostMessage::SessionUpdate {
        request_id: "upd-missing".into(),
        session_id: "missing-session".into(),
        options: BTreeMap::new(),
        permission_policy: None,
    }))
    .await;
    match recv_msg(&mut rx).await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-missing");
            assert!(error.unwrap_or_default().contains("not open"));
        }
        other => panic!("expected SessionUpdated missing error, got {other:?}"),
    }

    rt.shutdown().await;
}
