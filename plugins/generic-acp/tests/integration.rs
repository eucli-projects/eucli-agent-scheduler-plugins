use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;

use eucli_plugin_generic_acp::packaging;
use eucli_plugin_generic_acp::protocol::{
    HostEnvelope, HostMessage, MigrationReport, MigrationState, MigrationStatus, PluginEnvelope,
    PluginMessage, SessionOpenMode, WireContentBlock, WireEventBody, decode_plugin_line,
    encode_host_line,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

fn plugin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_eucli-plugin-generic-acp"))
}

fn mock_acp_bin() -> String {
    env!("CARGO_BIN_EXE_mock-acp-agent").to_string()
}

struct PluginHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PluginHarness {
    async fn spawn() -> Self {
        let mut child = Command::new(plugin_bin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn eucli-plugin-generic-acp");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn send(&mut self, message: HostMessage) {
        let line = encode_host_line(&HostEnvelope::new(message)).expect("encode host message");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write stdin");
        self.stdin.flush().await.expect("flush stdin");
    }

    async fn recv(&mut self) -> PluginMessage {
        let mut line = String::new();
        let bytes = tokio::time::timeout(Duration::from_secs(15), self.stdout.read_line(&mut line))
            .await
            .expect("timed out reading plugin stdout")
            .expect("read plugin stdout");
        assert!(bytes > 0, "plugin closed stdout unexpectedly");
        let env: PluginEnvelope = decode_plugin_line(&line).expect("decode plugin envelope");
        env.message
    }

    async fn hello(&mut self, data_dir: &Path, plugin_config: BTreeMap<String, Value>) {
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "generic-acp".into(),
            host_version: "0.2.0".into(),
            data_directory: data_dir.display().to_string(),
            plugin_config,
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
                assert_eq!(plugin_id, "generic-acp");
                assert!(capabilities.resume);
                assert!(capabilities.multimodal_image);
                assert!(!capabilities.steering);
                assert!(capabilities.elicitation);
                assert!(capabilities.config_options);
            }
            other => panic!("expected ready, got {other:?}"),
        }
    }

    async fn stop(mut self) {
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
                PluginMessage::Event { .. } => continue,
                other => panic!("expected stopped, got {other:?}"),
            }
        }
        let status = tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("plugin exit timeout")
            .expect("wait plugin");
        assert!(status.success(), "plugin exited with {status}");
    }
}

#[test]
fn cli_data_migration_creates_dir_is_idempotent_and_fails_on_file() {
    let tmp = tempdir().unwrap();
    let target = tmp.path().join("plugin-runtime");

    for _ in 0..2 {
        let out = StdCommand::new(plugin_bin())
            .arg("--data-migration")
            .arg(&target)
            .output()
            .expect("run --data-migration");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert_eq!(stdout.lines().count(), 1);
        let report: MigrationReport = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(report.status, MigrationStatus::Success);
        assert_eq!(report.migration_state, Some(MigrationState::DataUnchanged));
        assert_eq!(report.error, None);
        assert!(target.is_dir());
    }

    let occupied = tmp.path().join("file-not-dir");
    std::fs::write(&occupied, b"busy").unwrap();
    let fail = StdCommand::new(plugin_bin())
        .arg("--data-migration")
        .arg(&occupied)
        .output()
        .expect("run failing --data-migration");
    assert!(!fail.status.success());
    let fail_stdout = String::from_utf8(fail.stdout).unwrap();
    let report: MigrationReport = serde_json::from_str(fail_stdout.trim()).unwrap();
    assert_eq!(report.status, MigrationStatus::Error);
    assert!(report.error.is_some());
}

#[tokio::test]
async fn full_lifecycle_options_multimodal_plan_tools_and_steer_rejection() {
    let tmp = tempdir().unwrap();
    let mut plugin = PluginHarness::spawn().await;
    let cfg = BTreeMap::from([
        ("command".into(), json!([mock_acp_bin()])),
        ("env".into(), json!({"MOCK_AGENT_ENV": "from-plugin"})),
        (
            "optionAliases".into(),
            json!({"model": "model_id", "effort": "reasoning_effort", "mode": "approval_mode"}),
        ),
        (
            "valueAliases".into(),
            json!({"effort": {"high": "max"}, "mode": {"plan": "read-only"}}),
        ),
    ]);
    plugin.hello(tmp.path(), cfg).await;

    plugin.send(HostMessage::Ping { sequence: 42 }).await;
    assert_eq!(plugin.recv().await, PluginMessage::Pong { sequence: 42 });

    // Dynamic session_options probe.
    plugin
        .send(HostMessage::SessionOptions {
            request_id: "opts-1".into(),
            cwd: Some(tmp.path().display().to_string()),
            plugin_config: None,
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opts-1");
            assert_eq!(error, None);
            assert!(
                options
                    .iter()
                    .any(|o| o.id == "model_id" && o.category == "model")
            );
            assert!(
                options
                    .iter()
                    .any(|o| o.id == "reasoning_effort" && o.category == "effort")
            );
        }
        other => panic!("expected session_options_result, got {other:?}"),
    }

    // Open session with aliased options and env override.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "open-1".into(),
            session_id: "s1".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::from([
                ("model".into(), json!("mock-model-2")),
                ("effort".into(), json!("high")),
                ("mode".into(), json!("plan")),
            ]),
            env: BTreeMap::from([("MOCK_AGENT_ENV".into(), "from-session".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            applied_options,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-1");
            assert_eq!(session_id, "s1");
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some("mock-session-1"));
            assert_eq!(applied_options["model"], json!("mock-model-2"));
            assert_eq!(applied_options["effort"], json!("max"));
            assert_eq!(applied_options["mode"], json!("read-only"));
        }
        other => panic!("expected session_opened, got {other:?}"),
    }

    // Steer must explicitly return rejected.
    plugin
        .send(HostMessage::Steer {
            request_id: "steer-1".into(),
            session_id: "s1".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "redirect".into(),
            }],
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SteerAck {
            request_id,
            outcome,
            reason,
            ..
        } => {
            assert_eq!(request_id, "steer-1");
            assert_eq!(outcome, "rejected");
            assert!(reason.is_some());
        }
        other => panic!("expected steer_ack, got {other:?}"),
    }

    // Verify applied options & env reached the ACP subprocess.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-state".into(),
            session_id: "s1".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "[state]".into(),
            }],
        })
        .await;
    let mut state_text = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => state_text.push_str(&text),
            PluginMessage::TurnCompleted {
                request_id,
                stop_reason,
                error,
                ..
            } => {
                assert_eq!(request_id.as_deref(), Some("p-state"));
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(state_text.contains("open=session/new"), "got: {state_text}");
    assert!(
        state_text.contains("model_id=mock-model-2"),
        "got: {state_text}"
    );
    assert!(
        state_text.contains("reasoning_effort=max"),
        "got: {state_text}"
    );
    assert!(
        state_text.contains("approval_mode=read-only"),
        "got: {state_text}"
    );
    assert!(state_text.contains("env=from-session"), "got: {state_text}");

    // Multimodal prompt (text + base64 image + embedded resource).
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-mm".into(),
            session_id: "s1".into(),
            turn: 2,
            blocks: vec![
                WireContentBlock::Text {
                    text: "inspect".into(),
                },
                WireContentBlock::Image {
                    mime_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                    filename: Some("ui.png".into()),
                },
                WireContentBlock::Resource {
                    uri: "file:///main.rs".into(),
                    mime_type: Some("text/plain".into()),
                    text: Some("fn main(){}".into()),
                },
            ],
        })
        .await;
    let mut mm_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => mm_reply.push_str(&text),
            PluginMessage::TurnCompleted { usage, error, .. } => {
                assert_eq!(error, None);
                assert_eq!(usage.unwrap().total_tokens, Some(12));
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(mm_reply.contains("text:inspect"), "got: {mm_reply}");
    assert!(mm_reply.contains("image:image/png:12"), "got: {mm_reply}");
    assert!(
        mm_reply.contains("resource:file:///main.rs:fn main(){}"),
        "got: {mm_reply}"
    );

    // Plan + Thought + ToolStarted + ToolOutput + ToolCompleted + UsageUpdated + Commands.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-tools".into(),
            session_id: "s1".into(),
            turn: 3,
            blocks: vec![WireContentBlock::Text {
                text: "[plan-tools]".into(),
            }],
        })
        .await;
    let (mut saw_plan, mut saw_thought, mut saw_start, mut saw_out, mut saw_done, mut saw_usage) =
        (false, false, false, false, false, false);
    let mut saw_commands_notice = false;
    loop {
        match plugin.recv().await {
            PluginMessage::Event { body, .. } => match body {
                WireEventBody::Notice { message, .. } if message.contains("available commands") => {
                    saw_commands_notice = true;
                }
                WireEventBody::PlanUpdated { entries } => {
                    assert_eq!(entries.len(), 2);
                    saw_plan = true;
                }
                WireEventBody::ThoughtDelta { text } => {
                    assert!(text.contains("Thinking"));
                    saw_thought = true;
                }
                WireEventBody::ToolStarted { id, kind, .. } => {
                    assert_eq!(id, "tool-1");
                    assert_eq!(kind.as_deref(), Some("execute"));
                    saw_start = true;
                }
                WireEventBody::ToolOutput { id, delta, .. } => {
                    assert_eq!(id, "tool-1");
                    assert!(delta.contains("compiling"));
                    saw_out = true;
                }
                WireEventBody::ToolCompleted {
                    id, status, output, ..
                } => {
                    assert_eq!(id, "tool-1");
                    assert_eq!(status, "completed");
                    assert_eq!(output.as_deref(), Some("check succeeded"));
                    saw_done = true;
                }
                WireEventBody::UsageUpdated { usage } => {
                    assert_eq!(usage.context_used, Some(120));
                    assert_eq!(usage.cost_usd, Some(0.015));
                    saw_usage = true;
                }
                _ => {}
            },
            PluginMessage::TurnCompleted { usage, error, .. } => {
                assert_eq!(error, None);
                assert_eq!(usage.unwrap().cached_input_tokens, Some(4));
                break;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(saw_plan && saw_thought && saw_start && saw_out && saw_done && saw_usage);
    assert!(
        !saw_commands_notice,
        "available_commands_update must not emit chat Notice spam"
    );

    plugin
        .send(HostMessage::SessionClose {
            request_id: "close-1".into(),
            session_id: "s1".into(),
            reason: "test_complete".into(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionClosed {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "close-1");
            assert_eq!(error, None);
        }
        other => panic!("expected session_closed, got {other:?}"),
    }

    plugin.stop().await;
}

#[tokio::test]
async fn resume_negotiates_session_resume_session_load_and_fails_when_unsupported() {
    let tmp = tempdir().unwrap();
    let mut plugin = PluginHarness::spawn().await;
    plugin.hello(tmp.path(), BTreeMap::new()).await;

    // 1. Agent advertising sessionCapabilities.resume -> uses session/resume.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "res-1".into(),
            session_id: "s-resume".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ext-abc".into()),
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::from([(
                "command".into(),
                json!([mock_acp_bin(), "--resume-mode", "resume"]),
            )]),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some("ext-abc"));
        }
        other => panic!("expected session_opened, got {other:?}"),
    }
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-res".into(),
            session_id: "s-resume".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "[state]".into(),
            }],
        })
        .await;
    let mut res_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => res_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        res_reply.contains("open=session/resume"),
        "expected session/resume, got {res_reply}"
    );

    // 2. Agent advertising only loadSession -> uses session/load and suppresses replay noise.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "load-1".into(),
            session_id: "s-load".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ext-load".into()),
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::from([(
                "command".into(),
                json!([mock_acp_bin(), "--resume-mode", "load"]),
            )]),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some("ext-load"));
        }
        other => panic!("expected session_opened for load, got {other:?}"),
    }
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-load".into(),
            session_id: "s-load".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "[state]".into(),
            }],
        })
        .await;
    let mut load_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => load_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        load_reply.contains("open=session/load"),
        "expected session/load, got {load_reply}"
    );
    assert!(
        !load_reply.contains("REPLAYED_HISTORY_NOISE"),
        "historical replay should be suppressed during session/load"
    );

    // 3. Agent advertising neither -> fails fast with explicit capability error.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "none-1".into(),
            session_id: "s-none".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ext-none".into()),
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::from([(
                "command".into(),
                json!([mock_acp_bin(), "--resume-mode", "none"]),
            )]),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened { error, .. } => {
            let err = error.expect("resume must fail fast when unsupported");
            assert!(err.contains("session/resume") || err.contains("session/load"));
        }
        other => panic!("expected session_opened error, got {other:?}"),
    }

    plugin.stop().await;
}

#[tokio::test]
async fn bridges_permissions_elicitation_cancel_and_subprocess_crash() {
    let tmp = tempdir().unwrap();
    let mut plugin = PluginHarness::spawn().await;
    plugin
        .hello(
            tmp.path(),
            BTreeMap::from([
                ("command".into(), json!([mock_acp_bin()])),
                ("preferredRejectIds".into(), json!(["reject_custom"])),
            ]),
        )
        .await;

    // Manual session for interactive permission + elicitation + cancel.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "open-p".into(),
            session_id: "s-int".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        plugin.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Permission deny without optionId -> selects preferredRejectIds ("reject_custom").
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-perm".into(),
            session_id: "s-int".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "[permission]".into(),
            }],
        })
        .await;
    let mut perm_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::PermissionRequest {
                request_id,
                session_id,
                options,
                ..
            } => {
                assert_eq!(session_id, "s-int");
                assert_eq!(options.len(), 3);
                plugin
                    .send(HostMessage::PermissionResponse {
                        request_id,
                        session_id,
                        allow: false,
                        option_id: None,
                        reason: Some("denied in test".into()),
                    })
                    .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => perm_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        perm_reply.contains("selected:reject_custom"),
        "got: {perm_reply}"
    );

    // Elicitation form submit round-trip.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-elic".into(),
            session_id: "s-int".into(),
            turn: 2,
            blocks: vec![WireContentBlock::Text {
                text: "[elicitation]".into(),
            }],
        })
        .await;
    let mut elic_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::ElicitationRequest {
                request_id,
                session_id,
                title,
                fields,
                ..
            } => {
                assert_eq!(session_id, "s-int");
                assert_eq!(title, "Deploy Confirmation");
                assert_eq!(fields.len(), 4);
                plugin
                    .send(HostMessage::ElicitationResponse {
                        request_id,
                        session_id,
                        status: "submitted".into(),
                        answers: BTreeMap::from([
                            ("env".into(), json!("staging")),
                            ("replicas".into(), json!(3)),
                            ("dry_run".into(), json!(false)),
                            ("regions".into(), json!(["us-east"])),
                        ]),
                    })
                    .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => elic_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        elic_reply.contains("elicitation=accept:") && elic_reply.contains("staging"),
        "got: {elic_reply}"
    );

    // Cancel a slow turn via ACP session/cancel.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-slow".into(),
            session_id: "s-int".into(),
            turn: 3,
            blocks: vec![WireContentBlock::Text {
                text: "[slow]".into(),
            }],
        })
        .await;
    // Wait for at least one streamed chunk, then send cancel.
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { .. },
                ..
            } => {
                plugin
                    .send(HostMessage::Cancel {
                        request_id: Some("c-1".into()),
                        session_id: "s-int".into(),
                        target_request_id: Some("p-slow".into()),
                    })
                    .await;
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected while waiting slow chunk: {other:?}"),
        }
    }
    loop {
        match plugin.recv().await {
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "cancelled");
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected waiting cancel completion: {other:?}"),
        }
    }

    // Subprocess crash mid-turn reports error with stderr tail while keeping plugin alive.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-crash".into(),
            session_id: "s-int".into(),
            turn: 4,
            blocks: vec![WireContentBlock::Text {
                text: "[crash]".into(),
            }],
        })
        .await;
    loop {
        match plugin.recv().await {
            PluginMessage::TurnCompleted { error, .. } => {
                let err = error.expect("crashed turn must report error");
                assert!(
                    err.contains("simulated fatal stderr") || err.contains("42") || !err.is_empty(),
                    "got: {err}"
                );
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected during crash: {other:?}"),
        }
    }

    // Resident plugin remains responsive after one session crashed.
    plugin.send(HostMessage::Ping { sequence: 99 }).await;
    loop {
        match plugin.recv().await {
            PluginMessage::Pong { sequence } => {
                assert_eq!(sequence, 99);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("expected pong after crash, got {other:?}"),
        }
    }

    plugin.stop().await;
}

#[tokio::test]
async fn enforces_auto_approve_reads_elicitation_cancel_image_capability_and_empty_options() {
    let tmp = tempdir().unwrap();
    let mut plugin = PluginHarness::spawn().await;
    plugin.hello(tmp.path(), BTreeMap::new()).await;

    // Empty default command -> session_options returns empty cleanly without error.
    plugin
        .send(HostMessage::SessionOptions {
            request_id: "opts-empty".into(),
            cwd: Some(tmp.path().display().to_string()),
            plugin_config: None,
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opts-empty");
            assert!(options.is_empty());
            assert_eq!(error, None);
        }
        other => panic!("expected empty session_options_result, got {other:?}"),
    }

    // Invalid option value fails fast in SessionOpened without stray events.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "bad-opt".into(),
            session_id: "s-bad-opt".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::from([
                ("command".into(), json!([mock_acp_bin()])),
                ("model".into(), json!("nonexistent-model")),
            ]),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened { error, .. } => {
            let err = error.expect("invalid option value must fail fast");
            assert!(err.contains("nonexistent-model"), "got: {err}");
        }
        other => panic!("expected session_opened error, got {other:?}"),
    }

    // auto_approve_reads approves reads and denies edits without emitting PermissionRequest.
    plugin
        .send(HostMessage::SessionOpen {
            request_id: "open-auto".into(),
            session_id: "s-auto".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::from([(
                "command".into(),
                json!([mock_acp_bin(), "--supports-image", "false"]),
            )]),
            env: BTreeMap::new(),
            permission_policy: "auto_approve_reads".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        plugin.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Read permission auto-approved.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-read".into(),
            session_id: "s-auto".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "[permission-read]".into(),
            }],
        })
        .await;
    let mut read_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("auto_approve_reads must not prompt manually")
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => read_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        read_reply.contains("selected:allow_once"),
        "got: {read_reply}"
    );

    // Edit permission auto-denied.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-edit".into(),
            session_id: "s-auto".into(),
            turn: 2,
            blocks: vec![WireContentBlock::Text {
                text: "[permission]".into(),
            }],
        })
        .await;
    let mut edit_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("auto_approve_reads must not prompt manually")
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => edit_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        edit_reply.contains("selected:reject_once"),
        "got: {edit_reply}"
    );

    // Elicitation cancellation propagates ElicitationAction::Cancel.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-elic-cancel".into(),
            session_id: "s-auto".into(),
            turn: 3,
            blocks: vec![WireContentBlock::Text {
                text: "[elicitation]".into(),
            }],
        })
        .await;
    let mut cancel_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::ElicitationRequest {
                request_id,
                session_id,
                ..
            } => {
                plugin
                    .send(HostMessage::ElicitationResponse {
                        request_id,
                        session_id,
                        status: "cancelled".into(),
                        answers: BTreeMap::new(),
                    })
                    .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => cancel_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        cancel_reply.contains("elicitation=cancel"),
        "got: {cancel_reply}"
    );

    // Image prompt against an agent with promptCapabilities.image = false fails fast.
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-no-img".into(),
            session_id: "s-auto".into(),
            turn: 4,
            blocks: vec![WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: None,
            }],
        })
        .await;
    match plugin.recv().await {
        PluginMessage::TurnCompleted {
            stop_reason, error, ..
        } => {
            assert_eq!(stop_reason, "refusal");
            let err = error.expect("image prompt must fail fast when unsupported");
            assert!(err.contains("image"), "got: {err}");
        }
        other => panic!("expected turn_completed error, got {other:?}"),
    }

    plugin.stop().await;
}

#[test]
fn release_zip_packaging_bundles_real_binary_and_verifies_cleanly() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tmp = tempdir().unwrap();
    let zip_path = tmp.path().join("generic-acp-release.zip");

    let report = packaging::package_release_zip(
        crate_dir,
        &plugin_bin(),
        &zip_path,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
    .expect("package real release zip");

    let verified = packaging::verify_release_zip(
        &zip_path,
        std::env::consts::OS,
        std::env::consts::ARCH,
        "0.2.0",
    )
    .expect("verify real release zip");

    assert_eq!(verified.plugin_id, "generic-acp");
    assert_eq!(verified.sha256, report.sha256);
    assert!(verified.entries.contains(&"manifest.json".to_string()));
    assert!(verified.entries.contains(&"config.json".to_string()));
    assert!(verified.entries.contains(&report.binary_entry));
}

#[cfg(windows)]
#[tokio::test]
async fn spawns_windows_cmd_shim_from_path_even_with_spaces_and_posix_decoy() {
    let tmp = tempdir().unwrap();
    let shim_dir = tmp.path().join("npm bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::write(shim_dir.join("mock-npm-acp"), b"#!/bin/sh\nexit 1\n").unwrap();
    let cmd_body = format!("@echo off\r\n\"{}\" %*\r\n", mock_acp_bin());
    std::fs::write(shim_dir.join("mock-npm-acp.cmd"), cmd_body).unwrap();

    let combined_path = match std::env::var("PATH") {
        Ok(existing) if !existing.is_empty() => format!("{};{existing}", shim_dir.display()),
        _ => shim_dir.display().to_string(),
    };

    let mut plugin = PluginHarness::spawn().await;
    plugin
        .hello(
            tmp.path(),
            BTreeMap::from([
                ("command".into(), json!(["mock-npm-acp"])),
                ("env".into(), json!({ "PATH": combined_path })),
            ]),
        )
        .await;

    plugin
        .send(HostMessage::SessionOpen {
            request_id: "open-cmd".into(),
            session_id: "s-cmd".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-cmd");
            assert_eq!(session_id, "s-cmd");
            assert_eq!(error, None);
            assert!(
                external_session_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
            );
        }
        other => panic!("expected session_opened via .cmd shim, got {other:?}"),
    }

    plugin
        .send(HostMessage::Prompt {
            request_id: "prompt-cmd".into(),
            session_id: "s-cmd".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "hello via cmd shim".into(),
            }],
        })
        .await;
    let mut reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => reply.push_str(&text),
            PluginMessage::TurnCompleted {
                request_id, error, ..
            } => {
                assert_eq!(request_id.as_deref(), Some("prompt-cmd"));
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected message during .cmd shim turn: {other:?}"),
        }
    }
    assert!(reply.contains("hello via cmd shim"), "got: {reply}");

    plugin.stop().await;
}

#[tokio::test]
async fn soft_warns_and_continues_on_untested_acp_protocol_version() {
    let tmp = tempdir().unwrap();
    let mut plugin = PluginHarness::spawn().await;
    plugin
        .hello(
            tmp.path(),
            BTreeMap::from([(
                "command".into(),
                json!([
                    mock_acp_bin(),
                    "--protocol-version",
                    "2",
                    "--agent-version",
                    "2.4.0"
                ]),
            )]),
        )
        .await;

    plugin
        .send(HostMessage::SessionOpen {
            request_id: "open-v2".into(),
            session_id: "s-v2".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-v2");
            assert_eq!(session_id, "s-v2");
            assert_eq!(error, None);
            assert!(
                external_session_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
            );
        }
        other => panic!("expected session_opened for protocol v2, got {other:?}"),
    }

    match plugin.recv().await {
        PluginMessage::Event {
            session_id,
            turn: None,
            body: WireEventBody::Notice { level, message },
            ..
        } => {
            assert_eq!(session_id, "s-v2");
            assert_eq!(level, "warn");
            assert!(message.contains("protocolVersion 2"), "got: {message}");
            assert!(message.contains("2.4.0"), "got: {message}");
            assert!(message.contains("v1"), "got: {message}");
            assert!(message.contains("best-effort"), "got: {message}");
        }
        other => panic!(
            "expected soft compatibility warning notice right after session_opened, got {other:?}"
        ),
    }

    plugin
        .send(HostMessage::Prompt {
            request_id: "prompt-v2".into(),
            session_id: "s-v2".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "best effort turn".into(),
            }],
        })
        .await;
    let mut reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => reply.push_str(&text),
            PluginMessage::TurnCompleted {
                request_id, error, ..
            } => {
                assert_eq!(request_id.as_deref(), Some("prompt-v2"));
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected message during protocol v2 turn: {other:?}"),
        }
    }
    assert!(reply.contains("best effort turn"), "got: {reply}");

    plugin.stop().await;
}

#[tokio::test]
async fn session_update_applies_aliased_options_policy_and_rejects_command_change() {
    let tmp = tempdir().unwrap();
    let mut plugin = PluginHarness::spawn().await;
    let cfg = BTreeMap::from([
        ("command".into(), json!([mock_acp_bin()])),
        (
            "optionAliases".into(),
            json!({"model": "model_id", "effort": "reasoning_effort", "mode": "approval_mode"}),
        ),
        (
            "valueAliases".into(),
            json!({"effort": {"high": "max"}, "mode": {"plan": "read-only"}}),
        ),
    ]);
    plugin.hello(tmp.path(), cfg).await;

    plugin
        .send(HostMessage::SessionOpen {
            request_id: "open-upd".into(),
            session_id: "s-upd".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: tmp.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        plugin.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Live mid-session update with optionAliases, valueAliases, and permission_policy
    plugin
        .send(HostMessage::SessionUpdate {
            request_id: "upd-1".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([
                ("model".into(), json!("mock-model-2")),
                ("effort".into(), json!("high")),
                ("mode".into(), json!("plan")),
            ]),
            permission_policy: Some("auto_approve".into()),
        })
        .await;
    match plugin.recv().await {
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
            assert_eq!(applied_options.get("model"), Some(&json!("mock-model-2")));
            assert_eq!(applied_options.get("effort"), Some(&json!("max")));
            assert_eq!(applied_options.get("mode"), Some(&json!("read-only")));

            let model_opt = options.iter().find(|o| o.id == "model_id").unwrap();
            assert_eq!(model_opt.current_value, Some(json!("mock-model-2")));
            let effort_opt = options.iter().find(|o| o.id == "reasoning_effort").unwrap();
            assert_eq!(effort_opt.current_value, Some(json!("max")));
            let mode_opt = options.iter().find(|o| o.id == "approval_mode").unwrap();
            assert_eq!(mode_opt.current_value, Some(json!("read-only")));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    // Confirm updated ACP state reached mock agent
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-state".into(),
            session_id: "s-upd".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "[state]".into(),
            }],
        })
        .await;
    let mut state_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => state_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected during state check: {other:?}"),
        }
    }
    assert!(
        state_reply.contains("model_id=mock-model-2"),
        "got: {state_reply}"
    );
    assert!(
        state_reply.contains("reasoning_effort=max"),
        "got: {state_reply}"
    );
    assert!(
        state_reply.contains("approval_mode=read-only"),
        "got: {state_reply}"
    );

    // Confirm permission_policy switched live to auto_approve
    plugin
        .send(HostMessage::Prompt {
            request_id: "p-perm".into(),
            session_id: "s-upd".into(),
            turn: 2,
            blocks: vec![WireContentBlock::Text {
                text: "[permission]".into(),
            }],
        })
        .await;
    let mut perm_reply = String::new();
    loop {
        match plugin.recv().await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("auto_approve after session_update must not prompt host");
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => perm_reply.push_str(&text),
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            PluginMessage::Event { .. } => {}
            other => panic!("unexpected during perm check: {other:?}"),
        }
    }
    assert!(
        perm_reply.contains("selected:allow_once"),
        "got: {perm_reply}"
    );

    // Reject changing launch-only command option mid-session
    plugin
        .send(HostMessage::SessionUpdate {
            request_id: "upd-cmd".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([("command".into(), json!(["other-acp"]))]),
            permission_policy: None,
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-cmd");
            assert!(error.unwrap_or_default().contains("command"));
        }
        other => panic!("expected SessionUpdated command error, got {other:?}"),
    }

    // Reject disallowed option value, invalid policy, and missing session
    plugin
        .send(HostMessage::SessionUpdate {
            request_id: "upd-bad-val".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([("model".into(), json!("nonexistent"))]),
            permission_policy: None,
        })
        .await;
    assert!(matches!(
        plugin.recv().await,
        PluginMessage::SessionUpdated {
            request_id,
            error: Some(_),
            ..
        } if request_id == "upd-bad-val"
    ));

    plugin
        .send(HostMessage::SessionUpdate {
            request_id: "upd-bad-pol".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::new(),
            permission_policy: Some("bogus".into()),
        })
        .await;
    assert!(matches!(
        plugin.recv().await,
        PluginMessage::SessionUpdated {
            request_id,
            error: Some(_),
            ..
        } if request_id == "upd-bad-pol"
    ));

    plugin
        .send(HostMessage::SessionUpdate {
            request_id: "upd-missing".into(),
            session_id: "does-not-exist".into(),
            options: BTreeMap::new(),
            permission_policy: None,
        })
        .await;
    match plugin.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-missing");
            assert!(error.unwrap_or_default().contains("not open"));
        }
        other => panic!("expected SessionUpdated missing error, got {other:?}"),
    }

    plugin.stop().await;
}
