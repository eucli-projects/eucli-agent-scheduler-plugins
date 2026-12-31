use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use eucli_plugin_codex::protocol::{
    HostEnvelope, HostMessage, PluginEnvelope, PluginMessage, SessionOpenMode, WireContentBlock,
    WireEventBody, decode_plugin_line, encode_host_line,
};
use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const PLUGIN_BIN: &str = env!("CARGO_BIN_EXE_eucli-plugin-codex");
const MOCK_CODEX_BIN: &str = env!("CARGO_BIN_EXE_mock-codex-app-server");

struct PluginHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PluginHarness {
    async fn spawn() -> Self {
        let mut child = Command::new(PLUGIN_BIN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn eucli-plugin-codex");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn send(&mut self, msg: HostMessage) {
        let line = encode_host_line(&HostEnvelope::new(msg)).expect("encode host line");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write stdin");
        self.stdin.flush().await.expect("flush stdin");
    }

    async fn recv(&mut self) -> PluginMessage {
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(10), self.stdout.read_line(&mut line))
                .await
                .expect("timeout waiting for plugin output")
                .expect("read plugin stdout");
            assert!(n > 0, "plugin stdout closed unexpectedly");
            let env: PluginEnvelope = decode_plugin_line(&line).expect("decode plugin envelope");
            if matches!(env.message, PluginMessage::ProcessesUpdated { .. }) {
                continue;
            }
            return env.message;
        }
    }

    async fn hello(&mut self, data_dir: &str, command: &str) {
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "codex".into(),
            host_version: "0.2.0".into(),
            data_directory: data_dir.into(),
            plugin_config: BTreeMap::from([("command".into(), json!(command))]),
        })
        .await;
        match self.recv().await {
            PluginMessage::Ready {
                request_id,
                plugin_id,
                capabilities,
                ..
            } => {
                assert_eq!(request_id, "hello-1");
                assert_eq!(plugin_id, "codex");
                assert!(capabilities.resume);
                assert!(capabilities.multimodal_image);
                assert!(capabilities.steering);
                assert!(capabilities.elicitation);
                assert!(capabilities.config_options);
                assert!(!capabilities.commands);
                assert!(capabilities.plan);
                assert!(capabilities.usage);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    async fn stop_and_wait(mut self) {
        self.send(HostMessage::Stop {
            request_id: "stop-1".into(),
        })
        .await;
        loop {
            match self.recv().await {
                PluginMessage::Stopped { request_id } => {
                    assert_eq!(request_id, "stop-1");
                    break;
                }
                PluginMessage::Event { .. } => {}
                other => panic!("unexpected message during stop: {other:?}"),
            }
        }
        let status = tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("timeout waiting plugin exit")
            .expect("wait plugin");
        assert!(status.success(), "plugin exited non-zero: {status}");
    }
}

#[tokio::test]
async fn data_migration_outputs_exact_unchanged_json_and_exits_zero() {
    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("codex-data");
    let output = Command::new(PLUGIN_BIN)
        .arg("--data-migration")
        .arg(&target)
        .output()
        .await
        .expect("run --data-migration");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    assert_eq!(
        stdout.trim(),
        r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
    );
    assert!(target.is_dir());
}

#[tokio::test]
async fn handshake_ping_session_options_with_interleaved_warnings_and_stop() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    h.send(HostMessage::Ping { sequence: 42 }).await;
    assert_eq!(h.recv().await, PluginMessage::Pong { sequence: 42 });

    h.send(HostMessage::SessionOptions {
        request_id: "opts-1".into(),
        cwd: Some(dir.path().to_string_lossy().into_owned()),
        plugin_config: None,
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opts-1");
            assert_eq!(error, None);
            let model = options.iter().find(|o| o.id == "model").expect("model");
            assert_eq!(model.choices.len(), 2);
            assert!(
                model
                    .choices
                    .iter()
                    .all(|c| c.value != "codex-internal-hidden")
            );
            let effort = options.iter().find(|o| o.id == "effort").expect("effort");
            let vals: Vec<&str> = effort.choices.iter().map(|c| c.value.as_str()).collect();
            assert_eq!(vals, vec!["low", "medium", "high", "xhigh"]);
            assert!(options.iter().any(|o| o.id == "approval_policy"));
            assert!(options.iter().any(|o| o.id == "sandbox"));
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn open_new_and_resume_prompt_multimodal_stream_and_close() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-1".into(),
        session_id: "s-1".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::from([("model".into(), json!("gpt-5.3-codex"))]),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;

    let ext_id = match h.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-1");
            assert_eq!(session_id, "s-1");
            assert_eq!(error, None);
            external_session_id.expect("thread id")
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    };

    h.send(HostMessage::Prompt {
        request_id: "p-1".into(),
        session_id: "s-1".into(),
        turn: 1,
        blocks: vec![
            WireContentBlock::Text {
                text: "SCENARIO:STREAM_MULTIMODAL".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: Some("screen.png".into()),
            },
        ],
    })
    .await;

    let mut saw_thought = false;
    let mut saw_plan = false;
    let mut saw_tool_start = false;
    let mut saw_tool_out = false;
    let mut saw_tool_done = false;
    let mut saw_usage = false;
    let mut text_acc = String::new();

    loop {
        match h.recv().await {
            PluginMessage::Event { body, .. } => match body {
                WireEventBody::ThoughtDelta { .. } => saw_thought = true,
                WireEventBody::PlanUpdated { entries } => {
                    assert_eq!(entries.len(), 2);
                    assert_eq!(entries[1].status, "in_progress");
                    saw_plan = true;
                }
                WireEventBody::ToolStarted { kind, .. } => {
                    assert_eq!(kind.as_deref(), Some("execute"));
                    saw_tool_start = true;
                }
                WireEventBody::ToolOutput { delta, .. } => {
                    assert!(delta.contains("ok"));
                    saw_tool_out = true;
                }
                WireEventBody::ToolCompleted { status, .. } => {
                    assert_eq!(status, "completed");
                    saw_tool_done = true;
                }
                WireEventBody::MessageDelta { text } => text_acc.push_str(&text),
                WireEventBody::UsageUpdated { usage } => {
                    assert_eq!(usage.total_tokens, Some(75));
                    assert_eq!(usage.context_size, Some(128000));
                    saw_usage = true;
                }
                _ => {}
            },
            PluginMessage::TurnCompleted {
                request_id,
                stop_reason,
                usage,
                error,
                ..
            } => {
                assert_eq!(request_id.as_deref(), Some("p-1"));
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                assert_eq!(usage.and_then(|u| u.total_tokens), Some(75));
                break;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(
        saw_thought && saw_plan && saw_tool_start && saw_tool_out && saw_tool_done && saw_usage
    );
    assert!(text_acc.contains("Multimodal image verified."));

    h.send(HostMessage::SessionClose {
        request_id: "close-1".into(),
        session_id: "s-1".into(),
        reason: "done".into(),
    })
    .await;
    assert_eq!(
        h.recv().await,
        PluginMessage::SessionClosed {
            request_id: "close-1".into(),
            session_id: "s-1".into(),
            error: None,
        }
    );

    // Resume the previously created thread id in a new session.
    h.send(HostMessage::SessionOpen {
        request_id: "open-resume".into(),
        session_id: "s-2".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some(ext_id.clone()),
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some(ext_id.as_str()));
        }
        other => panic!("expected resumed SessionOpened, got {other:?}"),
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn native_steer_and_cancel_interrupt_work_end_to_end() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-s".into(),
        session_id: "s-ctrl".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Steer with no active turn must be cleanly rejected.
    h.send(HostMessage::Steer {
        request_id: "steer-idle".into(),
        session_id: "s-ctrl".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "nope".into(),
        }],
    })
    .await;
    match h.recv().await {
        PluginMessage::SteerAck { outcome, .. } => assert_eq!(outcome, "rejected"),
        other => panic!("expected rejected SteerAck, got {other:?}"),
    }

    // Active turn steering via turn/steer.
    h.send(HostMessage::Prompt {
        request_id: "p-steer".into(),
        session_id: "s-ctrl".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:STEER".into(),
        }],
    })
    .await;
    // Wait until turn is live and emitted initial delta.
    loop {
        if let PluginMessage::Event {
            body: WireEventBody::MessageDelta { text },
            ..
        } = h.recv().await
            && text.contains("ready-for-steer")
        {
            break;
        }
    }
    h.send(HostMessage::Steer {
        request_id: "steer-live".into(),
        session_id: "s-ctrl".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "focus on tests".into(),
        }],
    })
    .await;

    let mut saw_ack = false;
    let mut steered_output = String::new();
    let mut saw_done = false;
    while !(saw_ack && saw_done) {
        match h.recv().await {
            PluginMessage::SteerAck {
                request_id,
                outcome,
                ..
            } => {
                assert_eq!(request_id, "steer-live");
                assert_eq!(outcome, "injected");
                saw_ack = true;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => steered_output.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                saw_done = true;
            }
            _ => {}
        }
    }
    assert!(steered_output.contains("steered:focus on tests"));

    // Active turn cancellation via turn/interrupt.
    h.send(HostMessage::Prompt {
        request_id: "p-cancel".into(),
        session_id: "s-ctrl".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:CANCEL".into(),
        }],
    })
    .await;
    loop {
        if let PluginMessage::Event {
            body: WireEventBody::MessageDelta { text },
            ..
        } = h.recv().await
            && text.contains("ready-for-cancel")
        {
            break;
        }
    }
    h.send(HostMessage::Cancel {
        request_id: Some("cancel-1".into()),
        session_id: "s-ctrl".into(),
        target_request_id: Some("p-cancel".into()),
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "cancelled");
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected during cancel: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn bidirectional_approvals_and_elicitations_work_end_to_end() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-i".into(),
        session_id: "s-inter".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // 1. Command approval -> allow with acceptForSession.
    h.send(HostMessage::Prompt {
        request_id: "p-cmd".into(),
        session_id: "s-inter".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:APPROVAL_CMD".into(),
        }],
    })
    .await;
    let perm_req_id = match h.recv().await {
        PluginMessage::PermissionRequest {
            request_id,
            options,
            ..
        } => {
            assert!(options.iter().any(|o| o.id == "acceptForSession"));
            request_id
        }
        other => panic!("expected PermissionRequest, got {other:?}"),
    };
    h.send(HostMessage::PermissionResponse {
        request_id: perm_req_id,
        session_id: "s-inter".into(),
        allow: true,
        option_id: Some("acceptForSession".into()),
        reason: None,
    })
    .await;
    let mut out_cmd = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out_cmd.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out_cmd, "cmd_decision=acceptForSession");

    // 2. File change approval -> deny.
    h.send(HostMessage::Prompt {
        request_id: "p-file".into(),
        session_id: "s-inter".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:APPROVAL_FILE".into(),
        }],
    })
    .await;
    let file_req_id = match h.recv().await {
        PluginMessage::PermissionRequest { request_id, .. } => request_id,
        other => panic!("expected file PermissionRequest, got {other:?}"),
    };
    h.send(HostMessage::PermissionResponse {
        request_id: file_req_id,
        session_id: "s-inter".into(),
        allow: false,
        option_id: Some("decline".into()),
        reason: Some("rejected by user".into()),
    })
    .await;
    let mut out_file = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out_file.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out_file, "file_decision=decline");

    // 3. Tool requestUserInput elicitation.
    h.send(HostMessage::Prompt {
        request_id: "p-ui".into(),
        session_id: "s-inter".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:ELICIT_USER_INPUT".into(),
        }],
    })
    .await;
    let ui_req_id = match h.recv().await {
        PluginMessage::ElicitationRequest {
            request_id, fields, ..
        } => {
            assert_eq!(fields.len(), 1);
            assert_eq!(fields[0].id, "target");
            assert_eq!(fields[0].options.len(), 2);
            request_id
        }
        other => panic!("expected ElicitationRequest, got {other:?}"),
    };
    h.send(HostMessage::ElicitationResponse {
        request_id: ui_req_id,
        session_id: "s-inter".into(),
        status: "submitted".into(),
        answers: BTreeMap::from([("target".into(), json!("staging"))]),
    })
    .await;
    let mut out_ui = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out_ui.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out_ui, "user_input=staging");

    // 4. MCP elicitation (form mode).
    h.send(HostMessage::Prompt {
        request_id: "p-mcp".into(),
        session_id: "s-inter".into(),
        turn: 4,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:ELICIT_MCP".into(),
        }],
    })
    .await;
    let mcp_req_id = match h.recv().await {
        PluginMessage::ElicitationRequest {
            request_id, fields, ..
        } => {
            assert_eq!(fields.len(), 1);
            assert_eq!(fields[0].id, "tag");
            request_id
        }
        other => panic!("expected MCP ElicitationRequest, got {other:?}"),
    };
    h.send(HostMessage::ElicitationResponse {
        request_id: mcp_req_id,
        session_id: "s-inter".into(),
        status: "submitted".into(),
        answers: BTreeMap::from([("tag".into(), json!("v1.2.3"))]),
    })
    .await;
    let mut out_mcp = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out_mcp.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out_mcp, "mcp=accept:v1.2.3");

    h.stop_and_wait().await;
}

#[cfg(windows)]
#[tokio::test]
async fn launches_windows_cmd_shim_end_to_end() {
    let dir = tempdir().expect("tempdir");
    let shim_path = dir.path().join("codex-shim.cmd");
    let shim_content = format!("@echo off\r\n\"{MOCK_CODEX_BIN}\" %*\r\n");
    std::fs::write(&shim_path, shim_content).expect("write cmd shim");

    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), &shim_path.to_string_lossy())
        .await;
    h.send(HostMessage::SessionOptions {
        request_id: "opts-cmd".into(),
        cwd: Some(dir.path().to_string_lossy().into_owned()),
        plugin_config: None,
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOptionsResult { options, error, .. } => {
            assert_eq!(error, None);
            assert!(options.iter().any(|o| o.id == "model"));
        }
        other => panic!("expected SessionOptionsResult via .cmd shim, got {other:?}"),
    }
    h.stop_and_wait().await;
}

#[tokio::test]
async fn policy_auto_approve_deny_all_turn_failure_and_resume_validation() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    // Resume without externalSessionId must fail fast.
    h.send(HostMessage::SessionOpen {
        request_id: "open-bad-resume".into(),
        session_id: "s-bad".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOpened { error, .. } => {
            assert!(error.as_deref().is_some_and(|e| e.contains("resume")));
        }
        other => panic!("expected error SessionOpened, got {other:?}"),
    }

    // auto_approve resolves command approval locally without prompting host.
    h.send(HostMessage::SessionOpen {
        request_id: "open-auto".into(),
        session_id: "s-auto".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "auto_approve".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    h.send(HostMessage::Prompt {
        request_id: "p-auto".into(),
        session_id: "s-auto".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:APPROVAL_CMD".into(),
        }],
    })
    .await;
    let mut out_auto = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out_auto.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            other => panic!("unexpected during auto_approve: {other:?}"),
        }
    }
    assert_eq!(out_auto, "cmd_decision=accept");

    // Failed turn surfaces Error event + TurnCompleted(stop_reason=error, error=Some(...)).
    h.send(HostMessage::Prompt {
        request_id: "p-fail".into(),
        session_id: "s-auto".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:TURN_FAILED".into(),
        }],
    })
    .await;
    let mut saw_err_event = false;
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::Error { message, .. },
                ..
            } => {
                assert!(message.contains("upstream model error"));
                saw_err_event = true;
            }
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "error");
                assert!(
                    error
                        .as_deref()
                        .is_some_and(|m| m.contains("upstream model error"))
                );
                break;
            }
            other => panic!("unexpected during turn fail: {other:?}"),
        }
    }
    assert!(saw_err_event);

    h.stop_and_wait().await;
}

#[tokio::test]
async fn untested_upstream_codex_version_emits_soft_warning_without_blocking() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-untested".into(),
        session_id: "s-untested".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::from([(
            "MOCK_CODEX_USER_AGENT".into(),
            "eucli-plugin-codex/0.999.0 (Windows 10.0.26200; x86_64)".into(),
        )]),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;

    // 1. SessionOpened MUST succeed (never blocked).
    match h.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-untested");
            assert_eq!(session_id, "s-untested");
            assert_eq!(error, None);
            assert!(external_session_id.is_some());
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // 2. Soft warning Notice { level: "warn" } arrives immediately after SessionOpened.
    match h.recv().await {
        PluginMessage::Event {
            session_id,
            turn,
            body: WireEventBody::Notice { level, message },
            ..
        } => {
            assert_eq!(session_id, "s-untested");
            assert_eq!(turn, None);
            assert_eq!(level, "warn");
            assert!(message.contains("0.999.0"));
            assert!(message.contains(eucli_plugin_codex::compat::TESTED_UPSTREAM_RANGE));
        }
        other => panic!("expected soft warning Notice event, got {other:?}"),
    }

    // 3. Subsequent prompt MUST still execute and succeed normally.
    h.send(HostMessage::Prompt {
        request_id: "p-untested".into(),
        session_id: "s-untested".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:STREAM_MULTIMODAL".into(),
        }],
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::TurnCompleted {
                request_id,
                stop_reason,
                error,
                ..
            } => {
                assert_eq!(request_id.as_deref(), Some("p-untested"));
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected during prompt on untested version: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

#[test]
fn manifest_and_default_config_stay_aligned_with_code() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest_raw = std::fs::read_to_string(root.join("manifest.json")).expect("manifest.json");
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).expect("manifest json");
    assert_eq!(manifest["protocolVersion"], 1);
    assert_eq!(manifest["id"], "codex");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        manifest["upstreamCompatibility"]["target"],
        eucli_plugin_codex::compat::UPSTREAM_TARGET
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["protocol"],
        eucli_plugin_codex::compat::UPSTREAM_PROTOCOL
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["verifiedVersion"],
        eucli_plugin_codex::compat::VERIFIED_UPSTREAM_VERSION
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["testedRange"],
        eucli_plugin_codex::compat::TESTED_UPSTREAM_RANGE
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["policy"],
        eucli_plugin_codex::compat::UPSTREAM_POLICY
    );
    assert_eq!(manifest["hosting"]["resident"], true);
    assert_eq!(manifest["hosting"]["start"], "lazy");
    assert_eq!(manifest["hosting"]["restart"], "on-failure");
    assert_eq!(manifest["hosting"]["stopTimeoutMs"], 5000);
    assert_eq!(manifest["binaries"].as_array().map(Vec::len), Some(6));
    assert_eq!(manifest["configSchema"]["additionalProperties"], false);

    let caps: eucli_plugin_codex::protocol::PluginCapabilities =
        serde_json::from_value(manifest["capabilities"].clone()).expect("capabilities");
    assert_eq!(
        caps,
        eucli_plugin_codex::protocol::PluginCapabilities::codex_native()
    );

    let cfg_raw = std::fs::read_to_string(root.join("config.json")).expect("config.json");
    let cfg_map: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&cfg_raw).expect("config json");
    let parsed = eucli_plugin_codex::config::PluginConfig::from_map(&cfg_map)
        .expect("default config.json must satisfy PluginConfig");
    assert_eq!(parsed.command, "codex");
    assert_eq!(parsed.approval_policy.as_deref(), Some("on-request"));
    assert_eq!(parsed.sandbox_mode.as_deref(), Some("workspace-write"));
}

#[tokio::test]
async fn session_update_updates_turn_options_descriptors_and_permission_policy() {
    let dir = tempdir().expect("tempdir");
    let mut h = PluginHarness::spawn().await;
    h.hello(&dir.path().to_string_lossy(), MOCK_CODEX_BIN).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-upd".into(),
        session_id: "s-upd".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: dir.path().to_string_lossy().into_owned(),
        options: BTreeMap::from([("model".into(), json!("gpt-5.3-codex"))]),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOpened { options, error, .. } => {
            assert_eq!(error, None);
            let model_opt = options.iter().find(|o| o.id == "model").expect("model");
            assert_eq!(model_opt.choices.len(), 2);
            assert_eq!(model_opt.current_value, Some(json!("gpt-5.3-codex")));
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // Update model, effort, approval_policy, sandbox, and permission_policy live
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-1".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([
            ("model".into(), json!("gpt-5.3-codex-spark")),
            ("effort".into(), json!("xhigh")),
            ("approval_policy".into(), json!("never")),
            ("sandbox".into(), json!("read-only")),
        ]),
        permission_policy: Some("auto_approve".into()),
    })
    .await;
    match h.recv().await {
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
                Some(&json!("gpt-5.3-codex-spark"))
            );
            assert_eq!(applied_options.get("effort"), Some(&json!("xhigh")));
            assert_eq!(
                applied_options.get("approval_policy"),
                Some(&json!("never"))
            );
            assert_eq!(applied_options.get("sandbox"), Some(&json!("read-only")));

            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.choices.len(), 2);
            assert_eq!(model_opt.current_value, Some(json!("gpt-5.3-codex-spark")));
            let effort_opt = options.iter().find(|o| o.id == "effort").unwrap();
            assert_eq!(effort_opt.current_value, Some(json!("xhigh")));
            let approval_opt = options.iter().find(|o| o.id == "approval_policy").unwrap();
            assert_eq!(approval_opt.current_value, Some(json!("never")));
            let sandbox_opt = options.iter().find(|o| o.id == "sandbox").unwrap();
            assert_eq!(sandbox_opt.current_value, Some(json!("read-only")));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    // Verify next turn/start transmits all updated parameters over JSON-RPC
    h.send(HostMessage::Prompt {
        request_id: "p-echo".into(),
        session_id: "s-upd".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:ECHO_TURN_PARAMS".into(),
        }],
    })
    .await;
    let mut echoed = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => echoed.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during echo turn: {other:?}"),
        }
    }
    assert_eq!(
        echoed,
        "model=gpt-5.3-codex-spark|effort=xhigh|approval=never|sandbox=readOnly"
    );

    // Verify permission_policy switched live to auto_approve
    h.send(HostMessage::Prompt {
        request_id: "p-perm".into(),
        session_id: "s-upd".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:APPROVAL_CMD".into(),
        }],
    })
    .await;
    let mut perm_out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("auto_approve after session_update must not prompt host");
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => perm_out.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during auto_approve turn: {other:?}"),
        }
    }
    assert_eq!(perm_out, "cmd_decision=accept");

    // Reject invalid sandbox, invalid policy, unknown option, and missing session
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-bad-sandbox".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([("sandbox".into(), json!("unlimited"))]),
        permission_policy: None,
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-bad-sandbox");
            assert!(error.unwrap_or_default().contains("sandbox"));
        }
        other => panic!("expected SessionUpdated error, got {other:?}"),
    }

    h.send(HostMessage::SessionUpdate {
        request_id: "upd-bad-policy".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::new(),
        permission_policy: Some("bogus".into()),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-bad-policy");
            assert!(error.is_some());
        }
        other => panic!("expected SessionUpdated policy error, got {other:?}"),
    }

    h.send(HostMessage::SessionUpdate {
        request_id: "upd-missing".into(),
        session_id: "no-such".into(),
        options: BTreeMap::new(),
        permission_policy: None,
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-missing");
            assert!(error.unwrap_or_default().contains("not open"));
        }
        other => panic!("expected SessionUpdated missing error, got {other:?}"),
    }

    h.stop_and_wait().await;
}
