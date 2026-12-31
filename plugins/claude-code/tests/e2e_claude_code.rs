use std::collections::BTreeMap;
#[cfg(windows)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use eucli_plugin_claude_code::protocol::{
    HostEnvelope, HostMessage, MigrationState, MigrationStatus, PluginMessage, SessionOpenMode,
    WireContentBlock, WireEventBody, decode_migration_report, decode_plugin_line, encode_host_line,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command as TokioCommand};
use tokio::time::timeout;

struct CompiledMock {
    _dir: TempDir,
    exe_path: PathBuf,
    #[cfg(windows)]
    cmd_shim_path: PathBuf,
}

static MOCK_BINARY: OnceLock<CompiledMock> = OnceLock::new();

fn mock_claude() -> &'static CompiledMock {
    MOCK_BINARY.get_or_init(|| {
        let dir = TempDir::new().expect("create mock tempdir");
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("support")
            .join("mock_claude.rs");
        let exe_name = if cfg!(windows) {
            "mock-claude.exe"
        } else {
            "mock-claude"
        };
        let exe_path = dir.path().join(exe_name);
        let status = Command::new("rustc")
            .arg("-D")
            .arg("warnings")
            .arg("-o")
            .arg(&exe_path)
            .arg(&src)
            .status()
            .expect("invoke rustc for mock_claude.rs");
        assert!(status.success(), "compiling mock_claude.rs failed");

        #[cfg(windows)]
        let cmd_shim_path = {
            let shim = dir.path().join("mock-claude-shim.cmd");
            let script = format!("@echo off\r\n\"{}\" %*\r\n", exe_path.display());
            fs::write(&shim, script).expect("write windows .cmd shim");
            shim
        };

        CompiledMock {
            _dir: dir,
            exe_path,
            #[cfg(windows)]
            cmd_shim_path,
        }
    })
}

fn plugin_bin() -> &'static str {
    env!("CARGO_BIN_EXE_eucli-plugin-claude-code")
}

struct PluginHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PluginHarness {
    fn spawn() -> Self {
        let mut child = TokioCommand::new(plugin_bin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn plugin binary");
        let stdin = child.stdin.take().expect("plugin stdin");
        let stdout = BufReader::new(child.stdout.take().expect("plugin stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn send(&mut self, msg: HostMessage) {
        let line = encode_host_line(&HostEnvelope::new(msg)).expect("encode host message");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write plugin stdin");
        self.stdin.flush().await.expect("flush plugin stdin");
    }

    async fn recv(&mut self) -> PluginMessage {
        loop {
            let mut line = String::new();
            let n = timeout(Duration::from_secs(15), self.stdout.read_line(&mut line))
                .await
                .expect("timed out waiting for plugin message")
                .expect("read plugin stdout");
            assert!(n > 0, "plugin stdout reached unexpected EOF");
            let msg = decode_plugin_line(&line)
                .expect("decode plugin envelope")
                .message;
            if matches!(msg, PluginMessage::ProcessesUpdated { .. }) {
                continue;
            }
            return msg;
        }
    }

    async fn hello(&mut self, command: &Path, extra_config: BTreeMap<String, Value>) {
        let mut plugin_config = extra_config;
        plugin_config.insert("command".into(), json!(command.to_string_lossy()));
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "claude-code".into(),
            host_version: "0.2.0".into(),
            data_directory: TempDir::new()
                .unwrap()
                .path()
                .to_string_lossy()
                .into_owned(),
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
                assert_eq!(plugin_id, "claude-code");
                assert!(capabilities.resume);
                assert!(capabilities.multimodal_image);
                assert!(capabilities.steering);
                assert!(capabilities.elicitation);
                assert!(capabilities.config_options);
                assert!(capabilities.commands);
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
                PluginMessage::Event { .. } | PluginMessage::SessionClosed { .. } => {}
                other => panic!("expected Stopped, got {other:?}"),
            }
        }
        let status = timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("plugin exit timeout")
            .expect("wait plugin exit");
        assert!(status.success(), "plugin exited non-zero: {status}");
    }
}

#[test]
fn data_migration_cli_prints_single_line_json_and_exits_zero() {
    let dir = TempDir::new().expect("tempdir");
    let output = Command::new(plugin_bin())
        .arg("--data-migration")
        .arg(dir.path())
        .output()
        .expect("run --data-migration");

    assert!(output.status.success(), "migration must exit 0");
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected single-line JSON, got: {stdout:?}");
    assert_eq!(
        lines[0],
        r#"{"status":"success","migrationState":"data-unchanged","error":null}"#
    );
    let report = decode_migration_report(lines[0]).expect("parse migration report");
    assert_eq!(report.status, MigrationStatus::Success);
    assert_eq!(report.migration_state, Some(MigrationState::DataUnchanged));
    assert_eq!(report.error, None);
    assert!(report.is_allowed());
}

#[tokio::test]
async fn handshake_ping_and_session_options_skip_interleaved_hooks() {
    let mock = mock_claude();
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::Ping { sequence: 42 }).await;
    assert_eq!(h.recv().await, PluginMessage::Pong { sequence: 42 });

    h.send(HostMessage::SessionOptions {
        request_id: "opts-1".into(),
        cwd: None,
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
            let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
            assert!(ids.contains(&"model"), "missing model option: {ids:?}");
            assert!(ids.contains(&"effort"), "missing effort option: {ids:?}");
            assert!(
                ids.contains(&"permission_mode"),
                "missing permission_mode option: {ids:?}"
            );
            assert!(
                ids.contains(&"output_style"),
                "missing output_style option: {ids:?}"
            );
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.choices.len(), 2);
            assert_eq!(model_opt.choices[0].value, "claude-sonnet-4-6");
            assert_eq!(model_opt.choices[0].label, "Claude Sonnet 4.6");
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn streaming_deltas_todo_plan_tool_result_usage_and_image_blocks() {
    let mock = mock_claude();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-1".into(),
        session_id: "s-stream".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-1");
            assert_eq!(session_id, "s-stream");
            assert_eq!(external_session_id.as_deref(), Some("claude-sess-001"));
            assert_eq!(error, None);
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    h.send(HostMessage::Prompt {
        request_id: "p-1".into(),
        session_id: "s-stream".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:stream".into(),
        }],
    })
    .await;

    let mut text_acc = String::new();
    let mut thought_acc = String::new();
    let mut saw_tool_start = 0usize;
    let mut saw_tool_done = false;
    let mut saw_plan = false;
    let mut saw_usage_event = false;
    let mut saw_notice = false;
    let mut saw_warn_notice = false;

    loop {
        match h.recv().await {
            PluginMessage::Event { body, .. } => match body {
                WireEventBody::MessageDelta { text } => text_acc.push_str(&text),
                WireEventBody::ThoughtDelta { text } => thought_acc.push_str(&text),
                WireEventBody::ToolStarted { id, title, .. } => {
                    assert_eq!(id, "toolu_todo_1");
                    assert_eq!(title, "TodoWrite");
                    saw_tool_start += 1;
                }
                WireEventBody::ToolCompleted {
                    id, status, output, ..
                } => {
                    assert_eq!(id, "toolu_todo_1");
                    assert_eq!(status, "completed");
                    assert_eq!(output.as_deref(), Some("Todos updated"));
                    saw_tool_done = true;
                }
                WireEventBody::PlanUpdated { entries } => {
                    assert_eq!(entries.len(), 2);
                    assert_eq!(entries[0].content, "Write tests");
                    assert_eq!(entries[0].status, "completed");
                    saw_plan = true;
                }
                WireEventBody::UsageUpdated { usage } => {
                    assert_eq!(usage.input_tokens, Some(120));
                    assert_eq!(usage.output_tokens, Some(45));
                    assert_eq!(usage.cached_input_tokens, Some(30));
                    assert_eq!(usage.context_size, Some(200_000));
                    assert_eq!(usage.cost_usd, Some(0.0125));
                    saw_usage_event = true;
                }
                WireEventBody::Notice { level, message } => {
                    if level == "warn" {
                        saw_warn_notice = true;
                    }
                    if message.contains("/review") {
                        saw_notice = true;
                    }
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
                assert!(usage.is_some());
                break;
            }
            other => panic!("unexpected message during stream turn: {other:?}"),
        }
    }

    assert_eq!(thought_acc, "Planning steps...");
    assert_eq!(text_acc, "Hello world!");
    assert_eq!(saw_tool_start, 1, "must not emit duplicate ToolStarted");
    assert!(saw_tool_done);
    assert!(saw_plan);
    assert!(saw_usage_event);
    assert!(saw_notice);
    assert!(!saw_warn_notice, "in-range version must remain silent");

    h.send(HostMessage::Prompt {
        request_id: "p-2".into(),
        session_id: "s-stream".into(),
        turn: 2,
        blocks: vec![
            WireContentBlock::Text {
                text: "scenario:image".into(),
            },
            WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
                filename: Some("pixel.png".into()),
            },
        ],
    })
    .await;

    let mut img_reply = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => img_reply.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            other => panic!("unexpected message on image turn: {other:?}"),
        }
    }
    assert_eq!(img_reply, "image:base64:image/png:iVBORw0KGgo=");

    h.send(HostMessage::SessionClose {
        request_id: "close-1".into(),
        session_id: "s-stream".into(),
        reason: "done".into(),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionClosed {
            request_id,
            session_id,
            error,
        } => {
            assert_eq!(request_id, "close-1");
            assert_eq!(session_id, "s-stream");
            assert_eq!(error, None);
        }
        other => panic!("expected SessionClosed, got {other:?}"),
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn permissions_allow_deny_and_elicitation_accept_decline() {
    let mock = mock_claude();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-p".into(),
        session_id: "s-ctrl".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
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

    h.send(HostMessage::Prompt {
        request_id: "p-allow".into(),
        session_id: "s-ctrl".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:permission".into(),
        }],
    })
    .await;

    let mut out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::PermissionRequest {
                request_id,
                tool_call_id,
                kind,
                input,
                options,
                ..
            } => {
                assert_eq!(tool_call_id.as_deref(), Some("toolu_perm_1"));
                assert_eq!(kind.as_deref(), Some("Bash"));
                assert_eq!(input, Some(json!({"command": "echo hi"})));
                assert_eq!(options.len(), 4);
                h.send(HostMessage::PermissionResponse {
                    request_id,
                    session_id: "s-ctrl".into(),
                    allow: true,
                    option_id: Some("allow_always".into()),
                    reason: None,
                })
                .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(out, "ALLOWED:echo hi:user_permanent");

    h.send(HostMessage::Prompt {
        request_id: "p-deny".into(),
        session_id: "s-ctrl".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:permission".into(),
        }],
    })
    .await;

    out.clear();
    loop {
        match h.recv().await {
            PluginMessage::PermissionRequest { request_id, .. } => {
                h.send(HostMessage::PermissionResponse {
                    request_id,
                    session_id: "s-ctrl".into(),
                    allow: false,
                    option_id: Some("deny_interrupt".into()),
                    reason: Some("unsafe command".into()),
                })
                .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(out, "DENIED:unsafe command:interrupt=true:user_reject");

    h.send(HostMessage::Prompt {
        request_id: "p-elicit-ok".into(),
        session_id: "s-ctrl".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:elicitation".into(),
        }],
    })
    .await;

    out.clear();
    loop {
        match h.recv().await {
            PluginMessage::ElicitationRequest {
                request_id,
                title,
                description,
                fields,
                ..
            } => {
                assert_eq!(title, "deploy-mcp");
                assert_eq!(description.as_deref(), Some("Choose target environment"));
                assert_eq!(fields.len(), 2);
                let env_field = fields.iter().find(|f| f.id == "env").unwrap();
                assert_eq!(env_field.kind, "select");
                assert!(env_field.required);
                assert_eq!(env_field.options.len(), 2);
                h.send(HostMessage::ElicitationResponse {
                    request_id,
                    session_id: "s-ctrl".into(),
                    status: "submitted".into(),
                    answers: BTreeMap::from([("env".into(), json!("prod"))]),
                })
                .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(out, "ELICIT:accept:prod");

    h.send(HostMessage::Prompt {
        request_id: "p-elicit-no".into(),
        session_id: "s-ctrl".into(),
        turn: 4,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:elicitation".into(),
        }],
    })
    .await;

    out.clear();
    loop {
        match h.recv().await {
            PluginMessage::ElicitationRequest { request_id, .. } => {
                h.send(HostMessage::ElicitationResponse {
                    request_id,
                    session_id: "s-ctrl".into(),
                    status: "declined".into(),
                    answers: BTreeMap::new(),
                })
                .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(out, "ELICIT:decline:none");

    h.stop_and_wait().await;
}

#[tokio::test]
async fn steer_cancel_resume_and_config_flags_end_to_end() {
    let mock = mock_claude();
    let cwd = TempDir::new().expect("cwd");
    let extra_dir = TempDir::new().expect("add-dir");
    let mut h = PluginHarness::spawn();

    #[cfg(windows)]
    let command_path = &mock.cmd_shim_path;
    #[cfg(not(windows))]
    let command_path = &mock.exe_path;

    let mut cfg = BTreeMap::new();
    cfg.insert(
        "addDirs".into(),
        json!([extra_dir.path().to_string_lossy()]),
    );
    cfg.insert("allowedTools".into(), json!(["Read", "Bash(git *)"]));
    cfg.insert("disallowedTools".into(), json!(["Write"]));
    cfg.insert("dangerouslySkipPermissions".into(), json!(true));
    cfg.insert("forwardSubagentText".into(), json!(true));
    cfg.insert("appendSystemPrompt".into(), json!("Be terse."));
    h.hello(command_path, cfg).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-r".into(),
        session_id: "s-res".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some("resumed-xyz".into()),
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::from([
            ("model".into(), json!("claude-opus-4-6")),
            ("effort".into(), json!("high")),
            ("permission_mode".into(), json!("acceptEdits")),
        ]),
        env: BTreeMap::from([("MOCK_CUSTOM_ENV".into(), "hello-env".into())]),
        permission_policy: "auto_approve".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            applied_options,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some("resumed-xyz"));
            assert_eq!(
                applied_options.get("model"),
                Some(&json!("claude-opus-4-6"))
            );
            assert_eq!(applied_options.get("effort"), Some(&json!("high")));
            assert_eq!(
                applied_options.get("permission_mode"),
                Some(&json!("acceptEdits"))
            );
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    h.send(HostMessage::Prompt {
        request_id: "p-args".into(),
        session_id: "s-res".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:args".into(),
        }],
    })
    .await;
    let mut args_out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => args_out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(args_out.contains("--resume resumed-xyz"), "{args_out}");
    assert!(args_out.contains("--model claude-opus-4-6"), "{args_out}");
    assert!(args_out.contains("--effort high"), "{args_out}");
    assert!(
        args_out.contains("--permission-mode acceptEdits"),
        "{args_out}"
    );
    assert!(
        args_out.contains("--dangerously-skip-permissions"),
        "{args_out}"
    );
    assert!(args_out.contains("--forward-subagent-text"), "{args_out}");
    assert!(args_out.contains("append=Be terse."), "{args_out}");
    assert!(args_out.contains("env=hello-env"), "{args_out}");

    h.send(HostMessage::Prompt {
        request_id: "p-auto".into(),
        session_id: "s-res".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:permission".into(),
        }],
    })
    .await;
    let mut auto_out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => auto_out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("auto_approve should not prompt host, got {other:?}"),
        }
    }
    assert!(auto_out.starts_with("ALLOWED:echo hi:"), "{auto_out}");

    h.send(HostMessage::Steer {
        request_id: "st-idle".into(),
        session_id: "s-res".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "too late".into(),
        }],
    })
    .await;
    match h.recv().await {
        PluginMessage::SteerAck {
            request_id,
            outcome,
            ..
        } => {
            assert_eq!(request_id, "st-idle");
            assert_eq!(outcome, "rejected");
        }
        other => panic!("expected SteerAck rejected, got {other:?}"),
    }

    h.send(HostMessage::Prompt {
        request_id: "p-steer".into(),
        session_id: "s-res".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:steer".into(),
        }],
    })
    .await;
    let mut steer_out = String::new();
    let mut sent_steer = false;
    let mut saw_steer_ack = false;
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                if text == "waiting-for-steer" && !sent_steer {
                    sent_steer = true;
                    h.send(HostMessage::Steer {
                        request_id: "st-1".into(),
                        session_id: "s-res".into(),
                        turn: 3,
                        blocks: vec![WireContentBlock::Text {
                            text: "change course".into(),
                        }],
                    })
                    .await;
                }
                steer_out.push_str(&text);
            }
            PluginMessage::SteerAck {
                request_id,
                outcome,
                ..
            } => {
                assert_eq!(request_id, "st-1");
                assert_eq!(outcome, "injected");
                saw_steer_ack = true;
            }
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected during steer: {other:?}"),
        }
    }
    assert!(saw_steer_ack);
    assert!(
        steer_out.contains("STEERED:now:change course"),
        "{steer_out}"
    );

    h.send(HostMessage::Prompt {
        request_id: "p-cancel".into(),
        session_id: "s-res".into(),
        turn: 4,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:cancel".into(),
        }],
    })
    .await;
    let mut sent_cancel = false;
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                if text == "working-until-cancel" && !sent_cancel {
                    sent_cancel = true;
                    h.send(HostMessage::Cancel {
                        request_id: Some("c-1".into()),
                        session_id: "s-res".into(),
                        target_request_id: Some("p-cancel".into()),
                    })
                    .await;
                }
            }
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "cancelled");
                break;
            }
            other => panic!("unexpected during cancel: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn deny_all_policy_and_unexpected_child_exit_fail_fast_with_stderr() {
    let mock = mock_claude();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-deny".into(),
        session_id: "s-deny".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "deny_all".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    h.send(HostMessage::Prompt {
        request_id: "p-deny-policy".into(),
        session_id: "s-deny".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:permission".into(),
        }],
    })
    .await;
    let mut denied_out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => denied_out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            other => panic!("deny_all should not prompt host, got {other:?}"),
        }
    }
    assert!(
        denied_out.contains("DENIED:Denied by session policy:"),
        "{denied_out}"
    );

    h.send(HostMessage::Prompt {
        request_id: "p-crash".into(),
        session_id: "s-deny".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:crash".into(),
        }],
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted {
                request_id,
                stop_reason,
                error,
                ..
            } => {
                assert_eq!(request_id.as_deref(), Some("p-crash"));
                assert_eq!(stop_reason, "error");
                assert!(
                    error
                        .as_deref()
                        .is_some_and(|e| e.contains("exited unexpectedly")),
                    "expected exit diagnostic, got {error:?}"
                );
                break;
            }
            other => panic!("unexpected during crash test: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn untested_upstream_version_emits_soft_warning_and_succeeds() {
    let mock = mock_claude();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-v3".into(),
        session_id: "s-v3".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::from([("MOCK_CLAUDE_VERSION".into(), "3.0.0".into())]),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    h.send(HostMessage::Prompt {
        request_id: "p-v3".into(),
        session_id: "s-v3".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "hello-v3".into(),
        }],
    })
    .await;

    let mut warn_messages = Vec::new();
    let mut reply_text = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event { body, .. } => match body {
                WireEventBody::Notice { level, message } if level == "warn" => {
                    warn_messages.push(message);
                }
                WireEventBody::MessageDelta { text } => reply_text.push_str(&text),
                _ => {}
            },
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during untested-version turn: {other:?}"),
        }
    }

    assert_eq!(reply_text, "echo:hello-v3");
    assert_eq!(
        warn_messages.len(),
        1,
        "expected exactly one soft warning notice, got: {warn_messages:?}"
    );
    assert!(warn_messages[0].contains("3.0.0"), "{warn_messages:?}");
    assert!(
        warn_messages[0].contains(">=2.1.0, <2.2.0"),
        "{warn_messages:?}"
    );

    h.stop_and_wait().await;
}

#[tokio::test]
async fn session_update_applies_live_controls_policy_and_rejects_immutable_options() {
    let mock = mock_claude();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-upd".into(),
        session_id: "s-upd".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::from([
            ("model".into(), json!("claude-sonnet-4-6")),
            ("effort".into(), json!("low")),
            ("permission_mode".into(), json!("default")),
        ]),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::new(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Live mid-session update: model + permission_mode + permission_policy
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-1".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([
            ("model".into(), json!("claude-opus-4-6")),
            ("permission_mode".into(), json!("acceptEdits")),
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
                Some(&json!("claude-opus-4-6"))
            );
            assert_eq!(
                applied_options.get("permission_mode"),
                Some(&json!("acceptEdits"))
            );
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.current_value, Some(json!("claude-opus-4-6")));
            let mode_opt = options.iter().find(|o| o.id == "permission_mode").unwrap();
            assert_eq!(mode_opt.current_value, Some(json!("acceptEdits")));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    // Confirm mock-claude actually received set_model and set_permission_mode
    h.send(HostMessage::Prompt {
        request_id: "p-args-after-upd".into(),
        session_id: "s-upd".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:args".into(),
        }],
    })
    .await;
    let mut args_out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => args_out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during args prompt: {other:?}"),
        }
    }
    assert!(args_out.contains("model=claude-opus-4-6"), "{args_out}");
    assert!(args_out.contains("mode=acceptEdits"), "{args_out}");

    // Confirm permission_policy switched live to auto_approve (no PermissionRequest emitted)
    h.send(HostMessage::Prompt {
        request_id: "p-perm-after-upd".into(),
        session_id: "s-upd".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:permission".into(),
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
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during permission prompt: {other:?}"),
        }
    }
    assert!(perm_out.starts_with("ALLOWED:echo hi:"), "{perm_out}");

    // Reject changing launch-only effort mid-session
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-effort".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::from([("effort".into(), json!("max"))]),
        permission_policy: None,
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-effort");
            assert!(error.unwrap_or_default().contains("effort"));
        }
        other => panic!("expected SessionUpdated effort error, got {other:?}"),
    }

    // Reject invalid permission_policy and unknown session
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-bad-pol".into(),
        session_id: "s-upd".into(),
        options: BTreeMap::new(),
        permission_policy: Some("bogus".into()),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-bad-pol");
            assert!(error.is_some());
        }
        other => panic!("expected SessionUpdated policy error, got {other:?}"),
    }

    h.send(HostMessage::SessionUpdate {
        request_id: "upd-missing".into(),
        session_id: "not-open".into(),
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
