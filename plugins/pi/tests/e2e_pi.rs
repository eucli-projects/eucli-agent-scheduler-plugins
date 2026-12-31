use std::collections::BTreeMap;
#[cfg(windows)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use eucli_plugin_pi::protocol::{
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

fn mock_pi() -> &'static CompiledMock {
    MOCK_BINARY.get_or_init(|| {
        let dir = TempDir::new().expect("create mock tempdir");
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("support")
            .join("mock_pi.rs");
        let exe_name = if cfg!(windows) {
            "mock-pi.exe"
        } else {
            "mock-pi"
        };
        let exe_path = dir.path().join(exe_name);
        let status = Command::new("rustc")
            .arg("--edition=2024")
            .arg("-D")
            .arg("warnings")
            .arg("-o")
            .arg(&exe_path)
            .arg(&src)
            .status()
            .expect("invoke rustc for mock_pi.rs");
        assert!(status.success(), "compiling mock_pi.rs failed");

        #[cfg(windows)]
        let cmd_shim_path = {
            let shim = dir.path().join("mock-pi-shim.cmd");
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
    env!("CARGO_BIN_EXE_eucli-plugin-pi")
}

struct PluginHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    _data_dir: TempDir,
    data_dir_path: PathBuf,
}

impl PluginHarness {
    fn spawn() -> Self {
        let data_dir = TempDir::new().expect("data tempdir");
        let data_dir_path = data_dir.path().to_path_buf();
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
            _data_dir: data_dir,
            data_dir_path,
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
            plugin_id: "pi".into(),
            host_version: "0.2.0".into(),
            data_directory: self.data_dir_path.to_string_lossy().into_owned(),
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
                assert_eq!(plugin_id, "pi");
                assert!(capabilities.resume);
                assert!(capabilities.multimodal_image);
                assert!(capabilities.steering);
                assert!(capabilities.elicitation);
                assert!(capabilities.config_options);
                assert!(capabilities.commands);
                assert!(!capabilities.plan);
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
fn cli_version_and_data_migration_conform_to_contract() {
    let ver_out = Command::new(plugin_bin())
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(ver_out.status.success(), "--version must exit 0");
    let ver_stdout = String::from_utf8(ver_out.stdout).expect("utf8 version");
    assert!(
        ver_stdout.contains(env!("CARGO_PKG_VERSION")),
        "unexpected version: {ver_stdout}"
    );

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
    assert!(report.is_allowed());
}

#[tokio::test]
async fn handshake_ping_options_probe_and_list_models_fallback() {
    let mock = mock_pi();
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::Ping { sequence: 77 }).await;
    assert_eq!(h.recv().await, PluginMessage::Pong { sequence: 77 });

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
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.choices.len(), 3);
            assert!(
                model_opt
                    .choices
                    .iter()
                    .any(|c| c.value == "huggingface/moonshotai/Kimi-K2.7-Code"),
                "must preserve provider/modelId even when modelId contains '/': {:?}",
                model_opt.choices
            );
            let effort_opt = options.iter().find(|o| o.id == "effort").unwrap();
            let effort_vals: Vec<&str> = effort_opt
                .choices
                .iter()
                .map(|c| c.value.as_str())
                .collect();
            assert_eq!(
                effort_vals,
                vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"]
            );
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    // Also test fallback to `--list-models` when RPC probe fails.
    h.send(HostMessage::SessionOptions {
        request_id: "opts-fallback".into(),
        cwd: None,
        plugin_config: Some(BTreeMap::from([(
            "env".into(),
            json!({"MOCK_PI_RPC_FAIL": "1"}),
        )])),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opts-fallback");
            assert_eq!(error, None);
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.choices.len(), 3);
        }
        other => panic!("expected fallback SessionOptionsResult, got {other:?}"),
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn streaming_unicode_lf_framing_tools_usage_image_and_handled_prompt() {
    let mock = mock_pi();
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
    let managed_path = match h.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-1");
            assert_eq!(session_id, "s-stream");
            assert_eq!(error, None);
            let ext = external_session_id.expect("managed external_session_id");
            assert!(
                ext.ends_with(".jsonl"),
                "managed session must expose jsonl file path: {ext}"
            );
            assert!(
                Path::new(&ext).starts_with(h.data_dir_path.join("sessions")),
                "managed file must live inside dataDirectory/sessions: {ext}"
            );
            ext
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    };

    h.send(HostMessage::Prompt {
        request_id: "p-stream".into(),
        session_id: "s-stream".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:stream".into(),
        }],
    })
    .await;

    let mut text_acc = String::new();
    let mut thought_acc = String::new();
    let mut tool_outputs = Vec::new();
    let mut saw_tool_start = false;
    let mut saw_tool_done = false;
    let mut saw_usage = false;
    let mut saw_warn_notice = false;

    loop {
        match h.recv().await {
            PluginMessage::Event { body, .. } => match body {
                WireEventBody::MessageDelta { text } => text_acc.push_str(&text),
                WireEventBody::ThoughtDelta { text } => thought_acc.push_str(&text),
                WireEventBody::ToolStarted {
                    id,
                    title,
                    kind,
                    input,
                } => {
                    assert_eq!(id, "call_1");
                    assert_eq!(title, "bash");
                    assert_eq!(kind.as_deref(), Some("execute"));
                    assert_eq!(input, Some(json!({"command": "echo hi"})));
                    saw_tool_start = true;
                }
                WireEventBody::ToolOutput { id, delta, .. } => {
                    assert_eq!(id, "call_1");
                    tool_outputs.push(delta);
                }
                WireEventBody::ToolCompleted {
                    id, status, output, ..
                } => {
                    assert_eq!(id, "call_1");
                    assert_eq!(status, "completed");
                    assert_eq!(output.as_deref(), Some("line1\nline2\n"));
                    saw_tool_done = true;
                }
                WireEventBody::UsageUpdated { usage } => {
                    assert_eq!(usage.input_tokens, Some(120));
                    assert_eq!(usage.output_tokens, Some(45));
                    assert_eq!(usage.cached_input_tokens, Some(30));
                    assert_eq!(usage.total_tokens, Some(200));
                    assert_eq!(usage.context_size, Some(262_144));
                    assert_eq!(usage.cost_usd, Some(0.033));
                    saw_usage = true;
                }
                WireEventBody::Notice { level, .. } if level == "warn" => {
                    saw_warn_notice = true;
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
                assert_eq!(request_id.as_deref(), Some("p-stream"));
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                assert!(usage.is_some());
                break;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    assert_eq!(thought_acc, "Thinking carefully...");
    assert_eq!(
        text_acc, "Hello \u{2028}world\u{2029}!",
        "strict LF framing must preserve U+2028 and U+2029 inside JSON strings"
    );
    assert!(saw_tool_start);
    assert_eq!(
        tool_outputs,
        vec!["line1\n", "line2\n"],
        "cumulative partialResult must emit incremental delta"
    );
    assert!(saw_tool_done);
    assert!(saw_usage);
    assert!(!saw_warn_notice, "in-range version must not warn");

    // Test multimodal image attachment
    h.send(HostMessage::Prompt {
        request_id: "p-img".into(),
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
    let img_reply = collect_turn_text(&mut h).await;
    assert_eq!(img_reply, "image:image:image/png:iVBORw0KGgo=");

    // Test synchronous handled prompt (extension command disposition = "handled")
    h.send(HostMessage::Prompt {
        request_id: "p-handled".into(),
        session_id: "s-stream".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:handled".into(),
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
                assert_eq!(request_id.as_deref(), Some("p-handled"));
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during handled turn: {other:?}"),
        }
    }

    // Persist a user message to the managed session file, close, and verify lossless native resume!
    h.send(HostMessage::Prompt {
        request_id: "p-persist".into(),
        session_id: "s-stream".into(),
        turn: 4,
        blocks: vec![WireContentBlock::Text {
            text: "remember-this-secret-42".into(),
        }],
    })
    .await;
    assert_eq!(
        collect_turn_text(&mut h).await,
        "echo:remember-this-secret-42"
    );
    assert!(
        Path::new(&managed_path).is_file(),
        "managed JSONL session file must exist on disk: {managed_path}"
    );

    h.send(HostMessage::SessionClose {
        request_id: "close-1".into(),
        session_id: "s-stream".into(),
        reason: "done".into(),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionClosed { error: None, .. }
    ));

    // Reopen with mode = Resume using external_session_id and verify prior history is loaded!
    h.send(HostMessage::SessionOpen {
        request_id: "open-resume".into(),
        session_id: "s-resumed".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some(managed_path.clone()),
        cwd: cwd.path().to_string_lossy().into_owned(),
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
            assert_eq!(external_session_id.as_deref(), Some(managed_path.as_str()));
        }
        other => panic!("expected SessionOpened on resume, got {other:?}"),
    }

    h.send(HostMessage::Prompt {
        request_id: "p-hist".into(),
        session_id: "s-resumed".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:history".into(),
        }],
    })
    .await;
    let hist = collect_turn_text(&mut h).await;
    assert!(
        hist.contains("history_count=1") && hist.contains("remember-this-secret-42"),
        "resumed session must recover persisted history: {hist}"
    );

    h.stop_and_wait().await;
}

#[tokio::test]
async fn extension_ui_confirm_select_input_editor_notify_and_permission_policies() {
    let mock = mock_pi();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-ui".into(),
        session_id: "s-ui".into(),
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

    // confirm -> PermissionRequest (allow)
    h.send(HostMessage::Prompt {
        request_id: "p-c1".into(),
        session_id: "s-ui".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:confirm".into(),
        }],
    })
    .await;
    let mut out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::PermissionRequest {
                request_id,
                title,
                kind,
                ..
            } => {
                assert_eq!(title, "Delete file?");
                assert_eq!(kind.as_deref(), Some("confirm"));
                h.send(HostMessage::PermissionResponse {
                    request_id,
                    session_id: "s-ui".into(),
                    allow: true,
                    option_id: Some("allow_once".into()),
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
            other => panic!("unexpected during confirm: {other:?}"),
        }
    }
    assert_eq!(out, "CONFIRMED:true");

    // Hot-update permission_policy -> deny_all, then confirm must auto-deny without asking host!
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-deny".into(),
        session_id: "s-ui".into(),
        options: BTreeMap::new(),
        permission_policy: Some("deny_all".into()),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionUpdated { error: None, .. }
    ));
    h.send(HostMessage::Prompt {
        request_id: "p-c2".into(),
        session_id: "s-ui".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:confirm".into(),
        }],
    })
    .await;
    assert_eq!(collect_turn_text(&mut h).await, "CONFIRMED:false");

    // Hot-update permission_policy -> auto_approve, confirm must auto-allow!
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-allow".into(),
        session_id: "s-ui".into(),
        options: BTreeMap::new(),
        permission_policy: Some("auto_approve".into()),
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionUpdated { error: None, .. }
    ));
    h.send(HostMessage::Prompt {
        request_id: "p-c3".into(),
        session_id: "s-ui".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:confirm".into(),
        }],
    })
    .await;
    assert_eq!(collect_turn_text(&mut h).await, "CONFIRMED:true");

    // select -> ElicitationRequest (submitted)
    h.send(HostMessage::Prompt {
        request_id: "p-sel".into(),
        session_id: "s-ui".into(),
        turn: 4,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:select".into(),
        }],
    })
    .await;
    out.clear();
    loop {
        match h.recv().await {
            PluginMessage::ElicitationRequest {
                request_id,
                title,
                fields,
                ..
            } => {
                assert_eq!(title, "Pick target");
                assert_eq!(fields.len(), 1);
                assert_eq!(fields[0].kind, "select");
                assert_eq!(fields[0].options.len(), 2);
                h.send(HostMessage::ElicitationResponse {
                    request_id,
                    session_id: "s-ui".into(),
                    status: "submitted".into(),
                    answers: BTreeMap::from([("value".into(), json!("prod"))]),
                })
                .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected during select: {other:?}"),
        }
    }
    assert_eq!(out, "SELECTED:prod");

    // input -> ElicitationRequest (submitted)
    h.send(HostMessage::Prompt {
        request_id: "p-inp".into(),
        session_id: "s-ui".into(),
        turn: 5,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:input".into(),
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
                assert_eq!(title, "Release tag");
                assert_eq!(description.as_deref(), Some("v1.0.0"));
                assert_eq!(fields[0].kind, "text");
                h.send(HostMessage::ElicitationResponse {
                    request_id,
                    session_id: "s-ui".into(),
                    status: "submitted".into(),
                    answers: BTreeMap::from([("value".into(), json!("v2.3.4"))]),
                })
                .await;
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected during input: {other:?}"),
        }
    }
    assert_eq!(out, "INPUT:v2.3.4");

    // editor -> ElicitationRequest (declined -> cancelled)
    h.send(HostMessage::Prompt {
        request_id: "p-ed".into(),
        session_id: "s-ui".into(),
        turn: 6,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:editor".into(),
        }],
    })
    .await;
    out.clear();
    loop {
        match h.recv().await {
            PluginMessage::ElicitationRequest {
                request_id, fields, ..
            } => {
                assert_eq!(fields[0].default_value, Some(json!("feat: initial")));
                h.send(HostMessage::ElicitationResponse {
                    request_id,
                    session_id: "s-ui".into(),
                    status: "cancelled".into(),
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
            other => panic!("unexpected during editor: {other:?}"),
        }
    }
    assert_eq!(out, "EDITOR:cancelled");

    // notify -> Notice event
    h.send(HostMessage::Prompt {
        request_id: "p-not".into(),
        session_id: "s-ui".into(),
        turn: 7,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:notify".into(),
        }],
    })
    .await;
    let mut saw_notify = false;
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::Notice { level, message },
                ..
            } if level == "warn" && message == "Watch out" => {
                saw_notify = true;
            }
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => break,
            other => panic!("unexpected during notify: {other:?}"),
        }
    }
    assert!(saw_notify);

    h.stop_and_wait().await;
}

#[tokio::test]
async fn live_session_update_steer_follow_up_cancel_and_config_flags() {
    let mock = mock_pi();
    let cwd = TempDir::new().expect("cwd");
    let custom_sessions = TempDir::new().expect("custom sessions");
    let mut h = PluginHarness::spawn();

    #[cfg(windows)]
    let command_path = &mock.cmd_shim_path;
    #[cfg(not(windows))]
    let command_path = &mock.exe_path;

    let cfg = BTreeMap::from([
        (
            "sessionDir".into(),
            json!(custom_sessions.path().to_string_lossy()),
        ),
        ("defaultProvider".into(), json!("anthropic")),
        ("defaultModel".into(), json!("claude-sonnet-4-6")),
        ("defaultThinking".into(), json!("low")),
        ("tools".into(), json!(["read", "bash"])),
        ("excludeTools".into(), json!(["write"])),
        ("noExtensions".into(), json!(true)),
        ("noSkills".into(), json!(true)),
    ]);
    h.hello(command_path, cfg).await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-live".into(),
        session_id: "s-live".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::from([("MOCK_CUSTOM_ENV".into(), "pi-env-ok".into())]),
        permission_policy: "manual".into(),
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
            let ext = external_session_id.expect("managed file under sessionDir");
            assert!(Path::new(&ext).starts_with(custom_sessions.path()));
            assert_eq!(
                applied_options.get("model"),
                Some(&json!("anthropic/claude-sonnet-4-6"))
            );
            assert_eq!(applied_options.get("effort"), Some(&json!("low")));
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // Live hot-switch model + effort + steering_mode + steer_delivery!
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-1".into(),
        session_id: "s-live".into(),
        options: BTreeMap::from([
            (
                "model".into(),
                json!("huggingface/moonshotai/Kimi-K2.7-Code"),
            ),
            ("effort".into(), json!("xhigh")),
            ("steering_mode".into(), json!("all")),
        ]),
        permission_policy: None,
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::Event { .. } => {}
            PluginMessage::SessionUpdated {
                request_id,
                applied_options,
                error,
                ..
            } => {
                assert_eq!(request_id, "upd-1");
                assert_eq!(error, None);
                assert_eq!(
                    applied_options.get("model"),
                    Some(&json!("huggingface/moonshotai/Kimi-K2.7-Code"))
                );
                assert_eq!(applied_options.get("effort"), Some(&json!("xhigh")));
                assert_eq!(applied_options.get("steering_mode"), Some(&json!("all")));
                break;
            }
            other => panic!("unexpected during session_update: {other:?}"),
        }
    }

    // Verify args + hot-switched state via scenario:args
    h.send(HostMessage::Prompt {
        request_id: "p-args".into(),
        session_id: "s-live".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:args".into(),
        }],
    })
    .await;
    let args_out = collect_turn_text(&mut h).await;
    assert!(
        args_out.contains("model=huggingface/moonshotai/Kimi-K2.7-Code"),
        "{args_out}"
    );
    assert!(args_out.contains("thinking=xhigh"), "{args_out}");
    assert!(args_out.contains("steering=all"), "{args_out}");
    assert!(args_out.contains("--tools read,bash"), "{args_out}");
    assert!(args_out.contains("--exclude-tools write"), "{args_out}");
    assert!(args_out.contains("--no-extensions"), "{args_out}");
    assert!(args_out.contains("--no-skills"), "{args_out}");
    assert!(args_out.contains("env=pi-env-ok"), "{args_out}");

    // Steer while idle -> rejected
    h.send(HostMessage::Steer {
        request_id: "st-idle".into(),
        session_id: "s-live".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "too late".into(),
        }],
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SteerAck {
            ref request_id,
            ref outcome,
            ..
        } if request_id == "st-idle" && outcome == "rejected"
    ));

    // Steer while active -> Pi RPC `steer`
    h.send(HostMessage::Prompt {
        request_id: "p-steer".into(),
        session_id: "s-live".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:steer".into(),
        }],
    })
    .await;
    let (steer_out, steer_outcome) = run_steer_turn(&mut h, "s-live", 2, "pivot now").await;
    assert_eq!(steer_outcome, "queued");
    assert!(steer_out.contains("STEERED:steer:pivot now"), "{steer_out}");

    // Switch steer_delivery -> follow_up and steer again -> Pi RPC `follow_up`
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-fu".into(),
        session_id: "s-live".into(),
        options: BTreeMap::from([("steer_delivery".into(), json!("follow_up"))]),
        permission_policy: None,
    })
    .await;
    assert!(matches!(
        h.recv().await,
        PluginMessage::SessionUpdated { error: None, .. }
    ));

    h.send(HostMessage::Prompt {
        request_id: "p-fu".into(),
        session_id: "s-live".into(),
        turn: 3,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:steer".into(),
        }],
    })
    .await;
    let (fu_out, fu_outcome) = run_steer_turn(&mut h, "s-live", 3, "after this").await;
    assert_eq!(fu_outcome, "queued");
    assert!(fu_out.contains("STEERED:follow_up:after this"), "{fu_out}");

    // Cancel running turn -> Pi RPC `abort` -> TurnCompleted { stop_reason: "cancelled" }
    h.send(HostMessage::Prompt {
        request_id: "p-cancel".into(),
        session_id: "s-live".into(),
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
            } if text == "working-until-cancel" && !sent_cancel => {
                sent_cancel = true;
                h.send(HostMessage::Cancel {
                    request_id: Some("cn-1".into()),
                    session_id: "s-live".into(),
                    target_request_id: Some("p-cancel".into()),
                })
                .await;
            }
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted {
                request_id,
                stop_reason,
                ..
            } => {
                assert_eq!(request_id.as_deref(), Some("p-cancel"));
                assert_eq!(stop_reason, "cancelled");
                break;
            }
            other => panic!("unexpected during cancel: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn untested_upstream_version_warns_softly_without_blocking_and_crash_fails_turn() {
    let mock = mock_pi();
    let cwd = TempDir::new().expect("cwd");
    let mut h = PluginHarness::spawn();
    h.hello(
        &mock.exe_path,
        BTreeMap::from([("env".into(), json!({"MOCK_PI_VERSION": "1.99.0"}))]),
    )
    .await;

    h.send(HostMessage::SessionOpen {
        request_id: "open-warn".into(),
        session_id: "s-warn".into(),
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

    // Untested version should emit a soft warning Notice without blocking the session.
    match h.recv().await {
        PluginMessage::Event {
            body: WireEventBody::Notice { level, message },
            ..
        } => {
            assert_eq!(level, "warn");
            assert!(message.contains("1.99.0"), "{message}");
        }
        other => panic!("expected soft compat warning Notice, got {other:?}"),
    }

    // Trigger child crash mid-turn and verify TurnCompleted { stop_reason: "error" }
    h.send(HostMessage::Prompt {
        request_id: "p-crash".into(),
        session_id: "s-warn".into(),
        turn: 1,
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
                let err_msg = error.expect("crash must include error text");
                assert!(err_msg.contains("simulated pi fatal crash"), "{err_msg}");
                break;
            }
            other => panic!("unexpected during crash: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

#[tokio::test]
async fn edge_cases_ephemeral_default_mode_and_session_update_validation() {
    let mock = mock_pi();
    let cwd = TempDir::new().expect("cwd");
    let default_dir = TempDir::new().expect("default sessionDir");
    let mut h = PluginHarness::spawn();
    h.hello(&mock.exe_path, BTreeMap::new()).await;

    // Ephemeral mode: New returns external_session_id = None, Resume returns explicit error.
    h.send(HostMessage::SessionOpen {
        request_id: "open-eph".into(),
        session_id: "s-eph".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::from([("sessionStorageMode".into(), json!("ephemeral"))]),
    })
    .await;
    match h.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id, None);
        }
        other => panic!("expected ephemeral SessionOpened, got {other:?}"),
    }

    h.send(HostMessage::SessionOpen {
        request_id: "open-eph-res".into(),
        session_id: "s-eph-res".into(),
        mode: SessionOpenMode::Resume,
        external_session_id: Some("ignored.jsonl".into()),
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::from([("sessionStorageMode".into(), json!("ephemeral"))]),
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::Event { .. } => {}
            PluginMessage::SessionOpened {
                request_id, error, ..
            } if request_id == "open-eph-res" => {
                let msg = error.expect("ephemeral resume must return error");
                assert!(msg.contains("ephemeral"), "{msg}");
                break;
            }
            other => panic!("expected SessionOpened error, got {other:?}"),
        }
    }

    // Default storage mode with custom sessionDir
    h.send(HostMessage::SessionOpen {
        request_id: "open-def".into(),
        session_id: "s-def".into(),
        mode: SessionOpenMode::New,
        external_session_id: None,
        cwd: cwd.path().to_string_lossy().into_owned(),
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        permission_policy: "manual".into(),
        plugin_config: BTreeMap::from([
            ("sessionStorageMode".into(), json!("default")),
            (
                "sessionDir".into(),
                json!(default_dir.path().to_string_lossy()),
            ),
        ]),
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::Event { .. } => {}
            PluginMessage::SessionOpened {
                request_id,
                external_session_id,
                error,
                ..
            } if request_id == "open-def" => {
                assert_eq!(error, None);
                let ext = external_session_id.expect("default mode returns sessionFile");
                assert!(Path::new(&ext).starts_with(default_dir.path()));
                break;
            }
            other => panic!("unexpected during default mode open: {other:?}"),
        }
    }

    // Invalid model triggers RPC error without breaking subsequent valid updates
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-bad-model".into(),
        session_id: "s-def".into(),
        options: BTreeMap::from([("model".into(), json!("anthropic/nonexistent-model"))]),
        permission_policy: None,
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::Event { .. } => {}
            PluginMessage::SessionUpdated {
                request_id, error, ..
            } if request_id == "upd-bad-model" => {
                let msg = error.expect("invalid model must report error");
                assert!(msg.contains("Model not found"), "{msg}");
                break;
            }
            other => panic!("unexpected during bad model update: {other:?}"),
        }
    }

    // Switching to non-reasoning model refreshes available effort choices to ["off"]
    h.send(HostMessage::SessionUpdate {
        request_id: "upd-mini".into(),
        session_id: "s-def".into(),
        options: BTreeMap::from([("model".into(), json!("openai/gpt-4o-mini"))]),
        permission_policy: None,
    })
    .await;
    loop {
        match h.recv().await {
            PluginMessage::Event { .. } => {}
            PluginMessage::SessionUpdated {
                request_id,
                applied_options,
                options,
                error,
                ..
            } if request_id == "upd-mini" => {
                assert_eq!(error, None);
                assert_eq!(
                    applied_options.get("model"),
                    Some(&json!("openai/gpt-4o-mini"))
                );
                let effort_opt = options
                    .iter()
                    .find(|o| o.id == "effort")
                    .expect("effort descriptor");
                let vals: Vec<&str> = effort_opt
                    .choices
                    .iter()
                    .map(|c| c.value.as_str())
                    .collect();
                assert_eq!(vals, vec!["off"]);
                break;
            }
            other => panic!("unexpected during non-reasoning model switch: {other:?}"),
        }
    }

    h.stop_and_wait().await;
}

async fn collect_turn_text(h: &mut PluginHarness) -> String {
    let mut out = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                return out;
            }
            other => panic!("unexpected message while collecting turn: {other:?}"),
        }
    }
}

async fn run_steer_turn(
    h: &mut PluginHarness,
    session_id: &str,
    turn: u64,
    steer_text: &str,
) -> (String, String) {
    let mut out = String::new();
    let mut sent = false;
    let mut ack_outcome = String::new();
    loop {
        match h.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                if text == "waiting-for-steer" && !sent {
                    sent = true;
                    h.send(HostMessage::Steer {
                        request_id: format!("st-{turn}"),
                        session_id: session_id.into(),
                        turn,
                        blocks: vec![WireContentBlock::Text {
                            text: steer_text.into(),
                        }],
                    })
                    .await;
                }
                out.push_str(&text);
            }
            PluginMessage::SteerAck { outcome, .. } => ack_outcome = outcome,
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { .. } => return (out, ack_outcome),
            other => panic!("unexpected during steer turn: {other:?}"),
        }
    }
}
