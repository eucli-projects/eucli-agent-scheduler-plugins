use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use eucli_plugin_opencode::protocol::{
    HostEnvelope, HostMessage, MigrationState, MigrationStatus, PluginCapabilities, PluginEnvelope,
    PluginMessage, SessionOpenMode, WireContentBlock, WireEventBody, decode_migration_report,
    decode_plugin_line, encode_host_line,
};

const IO_TIMEOUT: Duration = Duration::from_secs(15);

fn plugin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_eucli-plugin-opencode"))
}

fn mock_opencode_bin() -> String {
    env!("CARGO_BIN_EXE_mock-opencode").to_string()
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
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn eucli-plugin-opencode");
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
            let mut buf = String::new();
            let n = tokio::time::timeout(IO_TIMEOUT, self.stdout.read_line(&mut buf))
                .await
                .expect("timed out waiting for plugin message")
                .expect("read plugin stdout");
            assert!(n > 0, "plugin stdout reached EOF unexpectedly");
            let env: PluginEnvelope = decode_plugin_line(&buf).expect("decode plugin envelope");
            if matches!(env.message, PluginMessage::ProcessesUpdated { .. }) {
                continue;
            }
            return env.message;
        }
    }

    async fn handshake(&mut self, plugin_config: BTreeMap<String, Value>) {
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "opencode".into(),
            host_version: "0.2.0".into(),
            data_directory: tempdir().unwrap().path().display().to_string(),
            plugin_config,
        })
        .await;
        match self.recv().await {
            PluginMessage::Ready {
                request_id,
                plugin_id,
                capabilities,
                options,
            } => {
                assert_eq!(request_id, "hello-1");
                assert_eq!(plugin_id, "opencode");
                assert_eq!(capabilities, PluginCapabilities::opencode());
                assert!(options.iter().any(|o| o.id == "model"));
                assert!(options.iter().any(|o| o.id == "effort"));
                assert!(options.iter().any(|o| o.id == "mode"));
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
                other => panic!("expected Stopped, got {other:?}"),
            }
        }
        let status = tokio::time::timeout(IO_TIMEOUT, self.child.wait())
            .await
            .expect("plugin exit timeout")
            .expect("wait plugin");
        assert!(status.success(), "plugin exited non-zero: {status}");
    }
}

fn read_trace(path: &Path) -> Vec<Value> {
    let raw = fs::read_to_string(path).unwrap_or_default();
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid trace json"))
        .collect()
}

#[test]
fn manifest_and_config_json_are_valid_and_consistent() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(root.join("manifest.json")).unwrap()).unwrap();
    let config: Value =
        serde_json::from_str(&fs::read_to_string(root.join("config.json")).unwrap()).unwrap();

    assert_eq!(manifest["protocolVersion"], 1);
    assert_eq!(manifest["id"], "opencode");
    assert_eq!(manifest["name"], "OpenCode Native ACP Plugin");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["schedulerCompatibility"], ">=0.2.0, <1.0.0");
    assert_eq!(
        manifest["upstreamCompatibility"]["target"],
        eucli_plugin_opencode::compat::UPSTREAM_TARGET
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["protocol"],
        eucli_plugin_opencode::compat::UPSTREAM_PROTOCOL
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["verifiedVersion"],
        eucli_plugin_opencode::compat::VERIFIED_UPSTREAM_VERSION
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["testedRange"],
        eucli_plugin_opencode::compat::TESTED_UPSTREAM_RANGE
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["policy"],
        eucli_plugin_opencode::compat::TESTED_UPSTREAM_POLICY
    );
    assert_eq!(manifest["hosting"]["resident"], true);
    assert_eq!(manifest["hosting"]["start"], "lazy");
    assert_eq!(manifest["hosting"]["restart"], "on-failure");
    assert_eq!(manifest["hosting"]["stopTimeoutMs"], 5000);
    assert_eq!(manifest["binaries"].as_array().unwrap().len(), 6);
    assert_eq!(manifest["configSchema"]["additionalProperties"], false);

    let props = manifest["configSchema"]["properties"].as_object().unwrap();
    let cfg_obj = config.as_object().unwrap();
    for (k, v) in cfg_obj {
        let prop = props.get(k).unwrap_or_else(|| panic!("unknown key {k}"));
        let expected_type = prop["type"].as_str().unwrap();
        let matches = match expected_type {
            "string" => v.is_string(),
            "boolean" => v.is_boolean(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            _ => false,
        };
        assert!(
            matches,
            "config.json field '{k}' does not match schema type '{expected_type}'"
        );
    }

    let map: BTreeMap<String, Value> = cfg_obj
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let parsed = eucli_plugin_opencode::config::OpenCodeConfig::from_map(&map)
        .expect("default config.json must parse cleanly");
    assert_eq!(parsed.command, "opencode");
}

#[tokio::test]
async fn cli_version_and_data_migration_contract() {
    let ver = Command::new(plugin_bin())
        .arg("--version")
        .output()
        .await
        .expect("run --version");
    assert!(ver.status.success());
    let ver_out = String::from_utf8(ver.stdout).unwrap();
    assert!(ver_out.contains(env!("CARGO_PKG_VERSION")));

    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("opencode-data");

    let out = Command::new(plugin_bin())
        .arg("--data-migration")
        .arg(&data_dir)
        .output()
        .await
        .expect("run --data-migration");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let report = decode_migration_report(&stdout).unwrap();
    assert_eq!(report.status, MigrationStatus::Success);
    assert_eq!(report.migration_state, Some(MigrationState::DataUnchanged));
    assert_eq!(report.error, None);
    assert!(data_dir.is_dir());

    let file_target = dir.path().join("not-a-directory");
    fs::write(&file_target, b"occupied").unwrap();
    let bad = Command::new(plugin_bin())
        .arg("--data-migration")
        .arg(&file_target)
        .output()
        .await
        .expect("run --data-migration on file");
    assert!(!bad.status.success());
    let bad_report = decode_migration_report(&String::from_utf8(bad.stdout).unwrap()).unwrap();
    assert_eq!(bad_report.status, MigrationStatus::Error);
    assert!(bad_report.error.is_some());
}

#[tokio::test]
async fn hello_ping_models_discovery_and_flags() {
    let dir = tempdir().unwrap();
    let trace_file = dir.path().join("models-trace.jsonl");
    let mut harness = PluginHarness::spawn().await;

    // Wrong plugin_id fails fast
    harness
        .send(HostMessage::Hello {
            request_id: "bad-hello".into(),
            plugin_id: "wrong-id".into(),
            host_version: "0.2.0".into(),
            data_directory: dir.path().display().to_string(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::Error {
            request_id, code, ..
        } => {
            assert_eq!(request_id.as_deref(), Some("bad-hello"));
            assert_eq!(code, "plugin_id_mismatch");
        }
        other => panic!("expected Error, got {other:?}"),
    }

    // Valid hello with standalone + defaults
    harness
        .handshake(BTreeMap::from([
            ("command".into(), json!(mock_opencode_bin())),
            ("standalone".into(), json!(true)),
            ("defaultModel".into(), json!("openai/gpt-5.4")),
            ("defaultAgent".into(), json!("plan")),
            (
                "env".into(),
                json!({ "MOCK_OPENCODE_TRACE_FILE": trace_file.display().to_string() }),
            ),
        ]))
        .await;

    // Ping -> Pong (health check)
    harness.send(HostMessage::Ping { sequence: 77 }).await;
    assert_eq!(harness.recv().await, PluginMessage::Pong { sequence: 77 });

    // Live session_options discovery via `mock-opencode models --standalone`
    harness
        .send(HostMessage::SessionOptions {
            request_id: "opts-1".into(),
            cwd: None,
            plugin_config: None,
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opts-1");
            assert_eq!(error, None);
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.choices.len(), 4);
            assert_eq!(model_opt.choices[0].value, "anthropic/claude-sonnet-4-6");
            assert_eq!(model_opt.choices[0].label, "anthropic / claude-sonnet-4-6");
            assert_eq!(model_opt.default_value, Some(json!("openai/gpt-5.4")));
            let mode_opt = options.iter().find(|o| o.id == "mode").unwrap();
            assert_eq!(mode_opt.default_value, Some(json!("plan")));
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    // Override with serverUrl (clearing standalone) passes `--server <url>`
    harness
        .send(HostMessage::SessionOptions {
            request_id: "opts-server".into(),
            cwd: None,
            plugin_config: Some(BTreeMap::from([
                ("standalone".into(), json!(false)),
                ("serverUrl".into(), json!("http://127.0.0.1:4096")),
            ])),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "opts-server");
            assert_eq!(error, None);
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    // Reject standalone + serverUrl combined
    harness
        .send(HostMessage::SessionOptions {
            request_id: "opts-conflict".into(),
            cwd: None,
            plugin_config: Some(BTreeMap::from([(
                "serverUrl".into(),
                json!("http://127.0.0.1:4096"),
            )])),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "opts-conflict");
            assert!(error.unwrap_or_default().contains("cannot be combined"));
        }
        other => panic!("expected SessionOptionsResult conflict error, got {other:?}"),
    }

    // Failing models probe reports stderr detail
    harness
        .send(HostMessage::SessionOptions {
            request_id: "opts-fail".into(),
            cwd: None,
            plugin_config: Some(BTreeMap::from([(
                "env".into(),
                json!({ "MOCK_OPENCODE_MODELS_FAIL": "1" }),
            )])),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "opts-fail");
            assert!(
                error
                    .unwrap_or_default()
                    .contains("failed to connect to provider")
            );
        }
        other => panic!("expected SessionOptionsResult failure, got {other:?}"),
    }

    harness.stop_and_wait().await;

    let trace = read_trace(&trace_file);
    assert!(trace.iter().any(|e| {
        e["cmd"] == "models"
            && e["argv"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == "--standalone"))
    }));
    assert!(trace.iter().any(|e| {
        e["cmd"] == "models"
            && e["argv"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == "--server"))
            && e["argv"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == "http://127.0.0.1:4096"))
    }));
}

#[tokio::test]
async fn session_open_streaming_events_suppresses_commands_and_dedups_categories() {
    let dir = tempdir().unwrap();
    let trace_file = dir.path().join("stream-trace.jsonl");
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([
            ("command".into(), json!(mock_opencode_bin())),
            ("args".into(), json!(["--log-level", "warn"])),
            ("standalone".into(), json!(true)),
            ("defaultModel".into(), json!("openai/gpt-5.4")),
            ("defaultAgent".into(), json!("plan")),
            (
                "env".into(),
                json!({
                    "MOCK_OPENCODE_TRACE_FILE": trace_file.display().to_string(),
                    "MOCK_OPENCODE_CUSTOM_OPTION_IDS": "1"
                }),
            ),
        ]))
        .await;

    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-1".into(),
            session_id: "sess-1".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;

    match harness.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            applied_options,
            options,
            error,
        } => {
            assert_eq!(request_id, "open-1");
            assert_eq!(session_id, "sess-1");
            assert_eq!(external_session_id.as_deref(), Some("ses_opencode_mock_1"));
            assert_eq!(error, None);
            assert_eq!(applied_options.get("model"), Some(&json!("openai/gpt-5.4")));
            assert_eq!(applied_options.get("mode"), Some(&json!("plan")));

            // Critical: even with custom ACP option IDs (opencode_model / reasoning_variant / primary_agent),
            // semantic category deduplication MUST yield exactly ONE option per category!
            let model_count = options.iter().filter(|o| o.category == "model").count();
            let effort_count = options.iter().filter(|o| o.category == "effort").count();
            let mode_count = options.iter().filter(|o| o.category == "mode").count();
            assert_eq!(model_count, 1, "duplicate model dropdown: {options:?}");
            assert_eq!(effort_count, 1, "duplicate effort dropdown: {options:?}");
            assert_eq!(mode_count, 1, "duplicate mode dropdown: {options:?}");
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // Send multimodal prompt triggering every event type
    harness
        .send(HostMessage::Prompt {
            request_id: "prompt-1".into(),
            session_id: "sess-1".into(),
            turn: 1,
            blocks: vec![
                WireContentBlock::Text {
                    text: "TRIGGER_ALL_EVENTS".into(),
                },
                WireContentBlock::Image {
                    mime_type: "image/png".into(),
                    data_base64: "iVBORw0KGgo=".into(),
                    filename: Some("shot.png".into()),
                },
                WireContentBlock::Resource {
                    uri: "file:///src/lib.rs".into(),
                    mime_type: Some("text/plain".into()),
                    text: Some("pub fn ok() {}".into()),
                },
            ],
        })
        .await;

    let mut saw_commands_notice = false;
    let mut saw_thought = false;
    let mut saw_plan = false;
    let mut saw_tool_started = false;
    let mut saw_tool_output = false;
    let mut saw_tool_completed_content = false;
    let mut saw_tool_completed_raw = false;
    let mut saw_tool_completed_buffered = false;
    let mut saw_mode_notice = false;
    let mut saw_options_updated = false;
    let mut saw_usage_event = false;
    let mut saw_message = false;

    loop {
        match harness.recv().await {
            PluginMessage::Event {
                session_id,
                turn,
                body,
                ..
            } => {
                assert_eq!(session_id, "sess-1");
                assert_eq!(turn, Some(1));
                match body {
                    WireEventBody::Notice { message, .. }
                        if message.contains("review") || message.contains("compact") =>
                    {
                        saw_commands_notice = true;
                    }
                    WireEventBody::Notice { level, message }
                        if level == "info" && message.contains("mode updated to plan") =>
                    {
                        saw_mode_notice = true;
                    }
                    WireEventBody::ThoughtDelta { text } if text == "inspecting repository" => {
                        saw_thought = true;
                    }
                    WireEventBody::PlanUpdated { entries } if entries.len() == 2 => {
                        saw_plan = true;
                    }
                    WireEventBody::ToolStarted { id, .. } if id == "tc-exec" => {
                        saw_tool_started = true;
                    }
                    WireEventBody::ToolOutput { id, delta, .. }
                        if id == "tc-exec" && delta.contains("running 6 tests") =>
                    {
                        saw_tool_output = true;
                    }
                    WireEventBody::ToolCompleted {
                        id, status, output, ..
                    } if id == "tc-exec"
                        && status == "completed"
                        && output.as_deref() == Some("test result: ok") =>
                    {
                        saw_tool_completed_content = true;
                    }
                    WireEventBody::ToolCompleted {
                        id, status, output, ..
                    } if id == "tc-raw"
                        && status == "completed"
                        && output.as_deref() == Some("manifest-raw-body") =>
                    {
                        saw_tool_completed_raw = true;
                    }
                    WireEventBody::ToolCompleted {
                        id, status, output, ..
                    } if id == "tc-buf"
                        && status == "completed"
                        && output.as_deref() == Some("buffered-line-1\n") =>
                    {
                        saw_tool_completed_buffered = true;
                    }
                    WireEventBody::OptionsUpdated { options } if !options.is_empty() => {
                        saw_options_updated = true;
                    }
                    WireEventBody::UsageUpdated { usage } if usage.context_used == Some(1024) => {
                        saw_usage_event = true;
                    }
                    WireEventBody::MessageDelta { text }
                        if text == "All OpenCode events streamed!" =>
                    {
                        saw_message = true;
                    }
                    _ => {}
                }
            }
            PluginMessage::TurnCompleted {
                request_id,
                session_id,
                turn,
                stop_reason,
                usage,
                error,
            } => {
                assert_eq!(request_id.as_deref(), Some("prompt-1"));
                assert_eq!(session_id, "sess-1");
                assert_eq!(turn, 1);
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                let u = usage.expect("turn usage");
                assert_eq!(u.input_tokens, Some(240));
                assert_eq!(u.output_tokens, Some(80));
                assert_eq!(u.cached_input_tokens, Some(40));
                assert_eq!(u.total_tokens, Some(320));
                break;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    assert!(
        !saw_commands_notice,
        "available_commands_update must never emit chat Notice spam"
    );
    assert!(saw_thought);
    assert!(saw_plan);
    assert!(saw_tool_started);
    assert!(saw_tool_output);
    assert!(saw_tool_completed_content);
    assert!(saw_tool_completed_raw);
    assert!(saw_tool_completed_buffered);
    assert!(saw_mode_notice);
    assert!(saw_options_updated);
    assert!(saw_usage_event);
    assert!(saw_message);

    harness
        .send(HostMessage::SessionClose {
            request_id: "close-1".into(),
            session_id: "sess-1".into(),
            reason: "done".into(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionClosed { error: None, .. }
    ));

    harness.stop_and_wait().await;

    let trace = read_trace(&trace_file);
    let acp_argv = trace
        .iter()
        .find(|e| e["cmd"] == "acp")
        .unwrap()
        .get("argv")
        .unwrap()
        .as_array()
        .unwrap();
    let argv_strs: Vec<&str> = acp_argv.iter().filter_map(Value::as_str).collect();
    assert_eq!(argv_strs, vec!["acp", "--log-level", "warn"]);
    assert!(trace.iter().any(|e| e["method"] == "session/close"));
}

#[tokio::test]
async fn resume_falls_back_to_session_load_only_on_method_not_found() {
    let dir = tempdir().unwrap();
    let trace_1 = dir.path().join("res-1.jsonl");
    let trace_2 = dir.path().join("res-2.jsonl");
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([(
            "command".into(),
            json!(mock_opencode_bin()),
        )]))
        .await;

    // 1. Direct session/resume succeeds
    harness
        .send(HostMessage::SessionOpen {
            request_id: "r1".into(),
            session_id: "s1".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ses_resume_ok".into()),
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([(
                "MOCK_OPENCODE_TRACE_FILE".into(),
                trace_1.display().to_string(),
            )]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some("ses_resume_ok"));
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // 2. -32601 falls back cleanly to session/load
    harness
        .send(HostMessage::SessionOpen {
            request_id: "r2".into(),
            session_id: "s2".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ses_load_fb".into()),
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([
                ("MOCK_OPENCODE_RESUME_UNSUPPORTED".into(), "1".into()),
                (
                    "MOCK_OPENCODE_TRACE_FILE".into(),
                    trace_2.display().to_string(),
                ),
            ]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOpened {
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(error, None);
            assert_eq!(external_session_id.as_deref(), Some("ses_load_fb"));
        }
        other => panic!("expected SessionOpened fallback, got {other:?}"),
    }

    // 3. Non -32601 error fails fast without calling session/load
    harness
        .send(HostMessage::SessionOpen {
            request_id: "r3".into(),
            session_id: "s3".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ses_expired".into()),
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_OPENCODE_RESUME_FAIL".into(), "1".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOpened { error, .. } => {
            assert!(error.unwrap_or_default().contains("session expired"));
        }
        other => panic!("expected SessionOpened failure, got {other:?}"),
    }

    harness.stop_and_wait().await;

    assert!(
        read_trace(&trace_1)
            .iter()
            .any(|e| e["method"] == "session/resume" && e["params"]["sessionId"] == "ses_resume_ok")
    );
    assert!(
        read_trace(&trace_2)
            .iter()
            .any(|e| e["method"] == "session/load" && e["params"]["sessionId"] == "ses_load_fb")
    );
}

async fn run_prompt_collect_text(
    harness: &mut PluginHarness,
    session_id: &str,
    turn: u64,
    text: &str,
) -> (String, String) {
    harness
        .send(HostMessage::Prompt {
            request_id: format!("p-{session_id}-{turn}"),
            session_id: session_id.into(),
            turn,
            blocks: vec![WireContentBlock::Text { text: text.into() }],
        })
        .await;
    let mut out = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("unexpected PermissionRequest for automated policy");
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(error, None);
                return (out, stop_reason);
            }
            other => panic!("unexpected msg: {other:?}"),
        }
    }
}

#[tokio::test]
async fn all_four_permission_policies_and_cancel() {
    let dir = tempdir().unwrap();
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([(
            "command".into(),
            json!(mock_opencode_bin()),
        )]))
        .await;

    // 1. manual: explicit allow + implicit deny + cancel
    harness
        .send(HostMessage::SessionOpen {
            request_id: "o-manual".into(),
            session_id: "s-manual".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Manual allow
    harness
        .send(HostMessage::Prompt {
            request_id: "pm-1".into(),
            session_id: "s-manual".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_PERMISSION_EDIT".into(),
            }],
        })
        .await;
    let perm_id = match harness.recv().await {
        PluginMessage::PermissionRequest { request_id, .. } => request_id,
        other => panic!("expected PermissionRequest, got {other:?}"),
    };
    harness
        .send(HostMessage::PermissionResponse {
            request_id: perm_id,
            session_id: "s-manual".into(),
            allow: true,
            option_id: Some("allow_once".into()),
            reason: None,
        })
        .await;
    let mut manual_out = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => manual_out.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(manual_out, "perm:selected:allow_once");

    // Cancel active turn
    harness
        .send(HostMessage::Prompt {
            request_id: "pm-cancel".into(),
            session_id: "s-manual".into(),
            turn: 2,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_CANCEL".into(),
            }],
        })
        .await;
    match harness.recv().await {
        PluginMessage::Event {
            body: WireEventBody::MessageDelta { text },
            ..
        } => assert_eq!(text, "waiting_for_cancel"),
        other => panic!("expected waiting_for_cancel, got {other:?}"),
    }
    harness
        .send(HostMessage::Cancel {
            request_id: Some("c-1".into()),
            session_id: "s-manual".into(),
            target_request_id: Some("pm-cancel".into()),
        })
        .await;
    match harness.recv().await {
        PluginMessage::TurnCompleted {
            stop_reason, error, ..
        } => {
            assert_eq!(stop_reason, "cancelled");
            assert_eq!(error, None);
        }
        other => panic!("expected cancelled TurnCompleted, got {other:?}"),
    }

    // 2. auto_approve: approves edit
    harness
        .send(HostMessage::SessionOpen {
            request_id: "o-auto".into(),
            session_id: "s-auto".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "auto_approve".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));
    let (auto_res, _) =
        run_prompt_collect_text(&mut harness, "s-auto", 1, "TRIGGER_PERMISSION_EDIT").await;
    assert_eq!(auto_res, "perm:selected:allow_once");

    // 3. auto_approve_reads: approves read, denies edit
    harness
        .send(HostMessage::SessionOpen {
            request_id: "o-reads".into(),
            session_id: "s-reads".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "auto_approve_reads".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));
    let (read_ok, _) =
        run_prompt_collect_text(&mut harness, "s-reads", 1, "TRIGGER_PERMISSION_READ").await;
    assert_eq!(read_ok, "perm:selected:allow_once");
    let (edit_denied, _) =
        run_prompt_collect_text(&mut harness, "s-reads", 2, "TRIGGER_PERMISSION_EDIT").await;
    assert_eq!(edit_denied, "perm:selected:reject_once");

    // 4. auto_deny: denies read as well
    harness
        .send(HostMessage::SessionOpen {
            request_id: "o-deny".into(),
            session_id: "s-deny".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "auto_deny".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));
    let (deny_res, _) =
        run_prompt_collect_text(&mut harness, "s-deny", 1, "TRIGGER_PERMISSION_READ").await;
    assert_eq!(deny_res, "perm:selected:reject_once");

    harness.stop_and_wait().await;
}

#[tokio::test]
async fn session_update_hot_switches_model_agent_effort_policy_and_legacy_modes() {
    let dir = tempdir().unwrap();
    let trace_file = dir.path().join("update-trace.jsonl");
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([
            ("command".into(), json!(mock_opencode_bin())),
            (
                "env".into(),
                json!({ "MOCK_OPENCODE_TRACE_FILE": trace_file.display().to_string() }),
            ),
        ]))
        .await;

    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-upd".into(),
            session_id: "s-upd".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Hot-switch model, agent (maps to mode), effort, and permission_policy
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-1".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([
                ("model".into(), json!("anthropic/claude-opus-4-6")),
                ("agent".into(), json!("plan")),
                ("effort".into(), json!("high")),
            ]),
            permission_policy: Some("auto_approve".into()),
        })
        .await;
    match harness.recv().await {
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
                Some(&json!("anthropic/claude-opus-4-6"))
            );
            assert_eq!(applied_options.get("agent"), Some(&json!("plan")));
            assert_eq!(applied_options.get("effort"), Some(&json!("high")));
            let mode_opt = options.iter().find(|o| o.category == "mode").unwrap();
            assert_eq!(mode_opt.current_value, Some(json!("plan")));
            let effort_opt = options.iter().find(|o| o.category == "effort").unwrap();
            assert_eq!(effort_opt.current_value, Some(json!("high")));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    // Policy switched live to auto_approve
    let (res, _) =
        run_prompt_collect_text(&mut harness, "s-upd", 1, "TRIGGER_PERMISSION_EDIT").await;
    assert_eq!(res, "perm:selected:allow_once");

    // Legacy modes/models dispatch via session/set_mode and session/set_model
    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-legacy".into(),
            session_id: "s-legacy".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_OPENCODE_LEGACY_OPTIONS".into(), "1".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-legacy".into(),
            session_id: "s-legacy".into(),
            options: BTreeMap::from([
                ("model".into(), json!("openai/gpt-5.4")),
                ("mode".into(), json!("plan")),
            ]),
            permission_policy: None,
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionUpdated { error: None, .. }
    ));

    // Reject conflicting mode + agent in one update
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-conflict".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([
                ("mode".into(), json!("build")),
                ("agent".into(), json!("plan")),
            ]),
            permission_policy: None,
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionUpdated { error, .. } => {
            assert!(error.unwrap_or_default().contains("conflicting"));
        }
        other => panic!("expected conflict SessionUpdated error, got {other:?}"),
    }

    harness.stop_and_wait().await;

    let trace = read_trace(&trace_file);
    assert!(trace.iter().any(|e| {
        e["method"] == "session/set_config_option"
            && e["params"]["configId"] == "mode"
            && e["params"]["value"] == "plan"
    }));
    assert!(
        trace
            .iter()
            .any(|e| { e["method"] == "session/set_mode" && e["params"]["modeId"] == "plan" })
    );
    assert!(trace.iter().any(|e| {
        e["method"] == "session/set_model" && e["params"]["modelId"] == "openai/gpt-5.4"
    }));
}

#[tokio::test]
async fn untested_version_warns_without_blocking_and_eof_shuts_down_cleanly() {
    let dir = tempdir().unwrap();
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([(
            "command".into(),
            json!(mock_opencode_bin()),
        )]))
        .await;

    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-v3".into(),
            session_id: "s-v3".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_OPENCODE_VERSION".into(), "3.1.0".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;

    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    match harness.recv().await {
        PluginMessage::Event {
            session_id,
            turn: None,
            body: WireEventBody::Notice { level, message },
            ..
        } => {
            assert_eq!(session_id, "s-v3");
            assert_eq!(level, "warn");
            assert!(message.contains("3.1.0"));
            assert!(message.contains(">=2.6.0, <3.0.0"));
        }
        other => panic!("expected soft warning Notice, got {other:?}"),
    }

    // Steer rejected cleanly
    harness
        .send(HostMessage::Steer {
            request_id: "st-1".into(),
            session_id: "s-v3".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text { text: "hi".into() }],
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SteerAck { outcome, .. } if outcome == "rejected"
    ));

    // EOF shuts down cleanly with exit code 0
    drop(harness.stdin);
    let status = tokio::time::timeout(IO_TIMEOUT, harness.child.wait())
        .await
        .expect("EOF shutdown timeout")
        .expect("wait plugin");
    assert!(status.success(), "expected clean exit on EOF: {status}");
}

#[tokio::test]
async fn rejects_missing_resume_id_disabled_images_and_invalid_session_updates() {
    let dir = tempdir().unwrap();
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([(
            "command".into(),
            json!(mock_opencode_bin()),
        )]))
        .await;

    // 1. Resume without externalSessionId fails fast
    harness
        .send(HostMessage::SessionOpen {
            request_id: "res-none".into(),
            session_id: "s-none".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOpened { error, .. } => {
            assert!(error.unwrap_or_default().contains("externalSessionId"));
        }
        other => panic!("expected SessionOpened error, got {other:?}"),
    }

    // 2. Session with image capability disabled rejects image blocks cleanly
    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-noimg".into(),
            session_id: "s-noimg".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_OPENCODE_NO_IMAGE".into(), "1".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    harness
        .send(HostMessage::Prompt {
            request_id: "p-noimg".into(),
            session_id: "s-noimg".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Image {
                mime_type: "image/png".into(),
                data_base64: "AAAA".into(),
                filename: None,
            }],
        })
        .await;
    match harness.recv().await {
        PluginMessage::TurnCompleted {
            stop_reason, error, ..
        } => {
            assert_eq!(stop_reason, "refusal");
            assert!(
                error
                    .unwrap_or_default()
                    .contains("promptCapabilities.image")
            );
        }
        other => panic!("expected TurnCompleted refusal, got {other:?}"),
    }

    // 3. Invalid update policy, unknown option, and missing session fail cleanly
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "u-bad-pol".into(),
            session_id: "s-noimg".into(),
            options: BTreeMap::new(),
            permission_policy: Some("bogus".into()),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionUpdated { error: Some(_), .. }
    ));

    harness
        .send(HostMessage::SessionUpdate {
            request_id: "u-unknown-opt".into(),
            session_id: "s-noimg".into(),
            options: BTreeMap::from([("nonexistent_key".into(), json!("x"))]),
            permission_policy: None,
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionUpdated { error: Some(_), .. }
    ));

    harness
        .send(HostMessage::SessionUpdate {
            request_id: "u-missing-sess".into(),
            session_id: "missing-session".into(),
            options: BTreeMap::new(),
            permission_policy: None,
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionUpdated { error, .. } => {
            assert!(error.unwrap_or_default().contains("not open"));
        }
        other => panic!("expected SessionUpdated error, got {other:?}"),
    }

    harness.stop_and_wait().await;
}
