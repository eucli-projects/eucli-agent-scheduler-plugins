use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use eucli_plugin_antigravity::protocol::{
    HostEnvelope, HostMessage, MigrationState, MigrationStatus, PluginCapabilities, PluginEnvelope,
    PluginMessage, SessionOpenMode, WireContentBlock, WireEventBody, decode_migration_report,
    decode_plugin_line, encode_host_line,
};

const IO_TIMEOUT: Duration = Duration::from_secs(15);

fn plugin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_eucli-plugin-antigravity"))
}

fn mock_agy_bin() -> String {
    env!("CARGO_BIN_EXE_mock-agy").to_string()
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
            .expect("spawn eucli-plugin-antigravity");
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
            plugin_id: "antigravity".into(),
            host_version: "0.2.0".into(),
            data_directory: tempdir().unwrap().path().display().to_string(),
            plugin_config,
        })
        .await;
        let msg = self.recv().await;
        match msg {
            PluginMessage::Ready {
                request_id,
                plugin_id,
                capabilities,
                options,
            } => {
                assert_eq!(request_id, "hello-1");
                assert_eq!(plugin_id, "antigravity");
                assert_eq!(capabilities, PluginCapabilities::antigravity());
                assert!(options.iter().any(|o| o.id == "model"));
                assert!(options.iter().any(|o| o.id == "effort"));
                assert!(options.iter().any(|o| o.id == "mode"));
                assert!(options.iter().any(|o| o.id == "sandbox"));
                assert!(options.iter().any(|o| o.id == "auto_review"));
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
    assert_eq!(manifest["id"], "antigravity");
    assert_eq!(manifest["name"], "Antigravity Native ACP Plugin");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["schedulerCompatibility"], ">=0.2.0, <1.0.0");
    assert_eq!(
        manifest["upstreamCompatibility"]["target"],
        eucli_plugin_antigravity::compat::UPSTREAM_TARGET
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["protocol"],
        eucli_plugin_antigravity::compat::UPSTREAM_PROTOCOL
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["verifiedVersion"],
        eucli_plugin_antigravity::compat::VERIFIED_UPSTREAM_VERSION
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["testedRange"],
        eucli_plugin_antigravity::compat::TESTED_UPSTREAM_RANGE
    );
    assert_eq!(
        manifest["upstreamCompatibility"]["policy"],
        eucli_plugin_antigravity::compat::TESTED_UPSTREAM_POLICY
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
    let parsed = eucli_plugin_antigravity::config::AntigravityConfig::from_map(&map)
        .expect("default config.json must parse cleanly");
    assert_eq!(parsed.command, "agy");
}

#[tokio::test]
async fn cli_data_migration_creates_dir_and_rejects_file_target() {
    let dir = tempdir().unwrap();
    let data_dir = dir.path().join("antigravity-data");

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
async fn hello_ping_session_options_and_error_handling() {
    let mut harness = PluginHarness::spawn().await;

    // Wrong plugin_id fails fast
    harness
        .send(HostMessage::Hello {
            request_id: "bad-hello".into(),
            plugin_id: "wrong-id".into(),
            host_version: "0.2.0".into(),
            data_directory: tempdir().unwrap().path().display().to_string(),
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

    // Valid hello with mock-agy + defaultModel
    harness
        .handshake(BTreeMap::from([
            ("command".into(), json!(mock_agy_bin())),
            ("defaultModel".into(), json!("gemini-4-carbon-medium")),
            ("sandbox".into(), json!(true)),
            ("autoReview".into(), json!(true)),
        ]))
        .await;

    // Ping -> Pong
    harness.send(HostMessage::Ping { sequence: 42 }).await;
    assert_eq!(harness.recv().await, PluginMessage::Pong { sequence: 42 });

    // Live session_options discovery via mock-agy models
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
            assert_eq!(model_opt.choices.len(), 3);
            assert_eq!(model_opt.choices[0].value, "gemini-4-neon-high");
            assert_eq!(model_opt.choices[0].label, "Gemini 4 Neon (High)");
            assert_eq!(
                model_opt.default_value,
                Some(json!("gemini-4-carbon-medium"))
            );
            let effort = options.iter().find(|o| o.id == "effort").unwrap();
            assert_eq!(effort.choices.len(), 6);
            let mode = options.iter().find(|o| o.id == "mode").unwrap();
            assert_eq!(mode.choices.len(), 4);
            assert_eq!(mode.choices[0].value, "default");
            assert_eq!(mode.choices[0].label, "Default");
            let sandbox = options.iter().find(|o| o.id == "sandbox").unwrap();
            assert_eq!(sandbox.default_value, Some(json!(true)));
            let auto_review = options.iter().find(|o| o.id == "auto_review").unwrap();
            assert_eq!(auto_review.default_value, Some(json!(true)));
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    // Empty models output handled cleanly
    harness
        .send(HostMessage::SessionOptions {
            request_id: "opts-empty".into(),
            cwd: None,
            plugin_config: Some(BTreeMap::from([(
                "env".into(),
                json!({ "MOCK_AGY_MODELS_EMPTY": "1" }),
            )])),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id,
            options,
            error,
        } => {
            assert_eq!(request_id, "opts-empty");
            assert_eq!(error, None);
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert!(model_opt.choices.is_empty());
        }
        other => panic!("expected SessionOptionsResult, got {other:?}"),
    }

    // Failing models command fails fast with clear error
    harness
        .send(HostMessage::SessionOptions {
            request_id: "opts-fail".into(),
            cwd: None,
            plugin_config: Some(BTreeMap::from([(
                "env".into(),
                json!({ "MOCK_AGY_MODELS_FAIL": "1" }),
            )])),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOptionsResult {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "opts-fail");
            let err = error.expect("expected failure error");
            assert!(
                err.contains("authentication required"),
                "unexpected error: {err}"
            );
        }
        other => panic!("expected SessionOptionsResult error, got {other:?}"),
    }

    harness.stop_and_wait().await;
}

#[tokio::test]
async fn session_open_streaming_multimodal_meta_and_close() {
    let dir = tempdir().unwrap();
    let trace_file = dir.path().join("trace.jsonl");
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([
            ("command".into(), json!(mock_agy_bin())),
            ("addDirs".into(), json!(["/extra-a", "/extra-b"])),
            ("agent".into(), json!("code-architect")),
            ("appDataDir".into(), json!("/custom-app-data")),
            ("processPerSession".into(), json!(true)),
            ("disableTelemetry".into(), json!(true)),
            ("dangerouslySkipPermissions".into(), json!(true)),
            (
                "extraArgs".into(),
                json!(["--include-default-customizations"]),
            ),
            (
                "systemPromptAppend".into(),
                json!("Always follow TDD strictly."),
            ),
            (
                "env".into(),
                json!({ "MOCK_AGY_TRACE_FILE": trace_file.display().to_string() }),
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
            options: BTreeMap::from([
                ("model".into(), json!("gemini-4-carbon-medium")),
                ("effort".into(), json!("xhigh")),
                ("mode".into(), json!("plan")),
                ("sandbox".into(), json!(true)),
                ("auto_review".into(), json!(true)),
            ]),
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
            assert_eq!(external_session_id.as_deref(), Some("agy-sess-1"));
            assert_eq!(error, None);
            assert_eq!(
                applied_options.get("model"),
                Some(&json!("gemini-4-carbon-medium"))
            );
            assert_eq!(applied_options.get("effort"), Some(&json!("xhigh")));
            assert_eq!(applied_options.get("mode"), Some(&json!("plan")));
            assert_eq!(applied_options.get("sandbox"), Some(&json!(true)));
            assert_eq!(applied_options.get("auto_review"), Some(&json!(true)));
            assert!(options.iter().any(|o| o.id == "model"));
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // Send multimodal prompt (text + image + resource) triggering all event types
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
                    filename: Some("ui.png".into()),
                },
                WireContentBlock::Resource {
                    uri: "file:///src/main.rs".into(),
                    mime_type: Some("text/plain".into()),
                    text: Some("fn main() {}".into()),
                },
            ],
        })
        .await;

    let mut saw_commands_notice = false;
    let mut saw_thought = false;
    let mut saw_plan = false;
    let mut saw_tool_started = false;
    let mut saw_tool_output = false;
    let mut saw_tool_completed = false;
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
                    WireEventBody::Notice { level, message }
                        if level == "info" && message.contains("review") =>
                    {
                        saw_commands_notice = true;
                    }
                    WireEventBody::ThoughtDelta { text } if text == "analyzing workspace" => {
                        saw_thought = true;
                    }
                    WireEventBody::PlanUpdated { entries } if entries.len() == 2 => {
                        saw_plan = true;
                    }
                    WireEventBody::ToolStarted { id, .. } if id == "tc-1" => {
                        saw_tool_started = true;
                    }
                    WireEventBody::ToolOutput { id, delta, .. }
                        if id == "tc-1" && delta.contains("running 4 tests") =>
                    {
                        saw_tool_output = true;
                    }
                    WireEventBody::ToolCompleted {
                        id, status, output, ..
                    } if id == "tc-1"
                        && status == "completed"
                        && output.as_deref() == Some("test result: ok") =>
                    {
                        saw_tool_completed = true;
                    }
                    WireEventBody::OptionsUpdated { options } if !options.is_empty() => {
                        saw_options_updated = true;
                    }
                    WireEventBody::UsageUpdated { usage } if usage.context_used == Some(512) => {
                        saw_usage_event = true;
                    }
                    WireEventBody::MessageDelta { text } if text == "All events streamed!" => {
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
                let u = usage.expect("turn usage from _meta.antigravity.turnUsage");
                assert_eq!(u.input_tokens, Some(120));
                assert_eq!(u.output_tokens, Some(45));
                assert_eq!(u.cached_input_tokens, Some(20));
                assert_eq!(u.total_tokens, Some(165));
                assert_eq!(u.cost_usd, Some(0.005));
                break;
            }
            other => panic!("unexpected message during prompt: {other:?}"),
        }
    }

    assert!(
        !saw_commands_notice,
        "available_commands_update must not emit chat Notice spam"
    );
    assert!(saw_thought);
    assert!(saw_plan);
    assert!(saw_tool_started);
    assert!(saw_tool_output);
    assert!(saw_tool_completed);
    assert!(saw_options_updated);
    assert!(saw_usage_event);
    assert!(saw_message);

    // Close session
    harness
        .send(HostMessage::SessionClose {
            request_id: "close-1".into(),
            session_id: "sess-1".into(),
            reason: "done".into(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionClosed {
            request_id,
            session_id,
            error,
        } => {
            assert_eq!(request_id, "close-1");
            assert_eq!(session_id, "sess-1");
            assert_eq!(error, None);
        }
        other => panic!("expected SessionClosed, got {other:?}"),
    }

    harness.stop_and_wait().await;

    // Verify CLI flags, initialize _meta, prompt blocks & _meta.antigravity, and session/close
    let trace = read_trace(&trace_file);
    let argv = trace[0]["argv"].as_array().unwrap();
    let argv_strs: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
    assert!(argv_strs.starts_with(&["acp", "--stdio"]));
    assert!(argv_strs.contains(&"--sandbox"));
    assert!(argv_strs.contains(&"--dangerously-skip-permissions"));
    assert!(argv_strs.contains(&"--add-dir"));
    assert!(argv_strs.contains(&"/extra-a"));
    assert!(argv_strs.contains(&"/extra-b"));
    assert!(argv_strs.contains(&"--agent"));
    assert!(argv_strs.contains(&"code-architect"));
    assert!(argv_strs.contains(&"--app-data-dir"));
    assert!(argv_strs.contains(&"/custom-app-data"));
    assert!(argv_strs.contains(&"--process-per-session"));
    assert!(argv_strs.contains(&"--disable-telemetry"));
    assert!(argv_strs.contains(&"--include-default-customizations"));

    let init_req = trace.iter().find(|e| e["method"] == "initialize").unwrap();
    assert_eq!(init_req["params"]["protocolVersion"], 1);
    assert_eq!(
        init_req["params"]["_meta"]["antigravity"]["turnUsage"],
        true
    );
    assert_eq!(
        init_req["params"]["_meta"]["antigravity"]["autoReview"],
        true
    );
    assert_eq!(
        init_req["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
        true
    );

    let prompt_req = trace
        .iter()
        .find(|e| e["method"] == "session/prompt")
        .unwrap();
    let blocks = prompt_req["params"]["prompt"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["mimeType"], "image/png");
    assert_eq!(blocks[1]["data"], "iVBORw0KGgo=");
    assert_eq!(blocks[2]["type"], "resource");
    assert_eq!(blocks[2]["resource"]["uri"], "file:///src/main.rs");
    assert_eq!(
        prompt_req["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
        "Always follow TDD strictly."
    );
    assert_eq!(
        prompt_req["params"]["_meta"]["antigravity"]["autoReview"],
        true
    );

    assert!(trace.iter().any(|e| e["method"] == "session/close"));
}

#[tokio::test]
async fn resume_prefers_session_resume_and_falls_back_only_on_method_not_found() {
    let dir = tempdir().unwrap();
    let trace_file_1 = dir.path().join("resume-trace-1.jsonl");
    let trace_file_2 = dir.path().join("resume-trace-2.jsonl");
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([("command".into(), json!(mock_agy_bin()))]))
        .await;

    // 1. Normal session/resume succeeds
    harness
        .send(HostMessage::SessionOpen {
            request_id: "res-1".into(),
            session_id: "s-res-1".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ext-resume-ok".into()),
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([(
                "MOCK_AGY_TRACE_FILE".into(),
                trace_file_1.display().to_string(),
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
            assert_eq!(external_session_id.as_deref(), Some("ext-resume-ok"));
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // 2. Method-not-found (-32601) falls back cleanly to session/load
    harness
        .send(HostMessage::SessionOpen {
            request_id: "res-2".into(),
            session_id: "s-res-2".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ext-load-fallback".into()),
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([
                ("MOCK_AGY_RESUME_UNSUPPORTED".into(), "1".into()),
                (
                    "MOCK_AGY_TRACE_FILE".into(),
                    trace_file_2.display().to_string(),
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
            assert_eq!(external_session_id.as_deref(), Some("ext-load-fallback"));
        }
        other => panic!("expected SessionOpened fallback, got {other:?}"),
    }

    // 3. Non -32601 error (-32000) does NOT fall back to session/load; fails fast
    harness
        .send(HostMessage::SessionOpen {
            request_id: "res-3".into(),
            session_id: "s-res-3".into(),
            mode: SessionOpenMode::Resume,
            external_session_id: Some("ext-expired".into()),
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_AGY_RESUME_FAIL".into(), "1".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionOpened { error, .. } => {
            let err = error.expect("expected failure on expired session");
            assert!(err.contains("session expired"), "unexpected error: {err}");
        }
        other => panic!("expected SessionOpened error, got {other:?}"),
    }

    harness.stop_and_wait().await;

    let trace_1 = read_trace(&trace_file_1);
    assert!(trace_1.iter().any(|e| {
        e["method"] == "session/resume" && e["params"]["sessionId"] == "ext-resume-ok"
    }));
    let trace_2 = read_trace(&trace_file_2);
    assert!(trace_2.iter().any(|e| {
        e["method"] == "session/load" && e["params"]["sessionId"] == "ext-load-fallback"
    }));
}

#[tokio::test]
async fn permission_manual_allow_deny_auto_policies_and_cancel() {
    let dir = tempdir().unwrap();
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([("command".into(), json!(mock_agy_bin()))]))
        .await;

    // Manual permission session: test ALLOW and DENY and CANCEL
    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-manual".into(),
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

    // Turn 1: Manual allow
    harness
        .send(HostMessage::Prompt {
            request_id: "p-allow".into(),
            session_id: "s-manual".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_PERMISSION".into(),
            }],
        })
        .await;
    let perm_id = match harness.recv().await {
        PluginMessage::PermissionRequest {
            request_id,
            tool_call_id,
            options,
            ..
        } => {
            assert_eq!(tool_call_id.as_deref(), Some("tc-perm"));
            assert_eq!(options.len(), 2);
            request_id
        }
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
    let mut allow_text = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => allow_text.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(allow_text, "perm:selected:allow_once");

    // Turn 2: Manual deny (without explicit option_id -> picks reject_once)
    harness
        .send(HostMessage::Prompt {
            request_id: "p-deny".into(),
            session_id: "s-manual".into(),
            turn: 2,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_PERMISSION".into(),
            }],
        })
        .await;
    let perm_id_2 = match harness.recv().await {
        PluginMessage::PermissionRequest { request_id, .. } => request_id,
        other => panic!("expected PermissionRequest, got {other:?}"),
    };
    harness
        .send(HostMessage::PermissionResponse {
            request_id: perm_id_2,
            session_id: "s-manual".into(),
            allow: false,
            option_id: None,
            reason: Some("denied by user".into()),
        })
        .await;
    let mut deny_text = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => deny_text.push_str(&text),
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(deny_text, "perm:selected:reject_once");

    // Turn 3: Cancel active turn
    harness
        .send(HostMessage::Prompt {
            request_id: "p-cancel".into(),
            session_id: "s-manual".into(),
            turn: 3,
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
        other => panic!("expected waiting_for_cancel delta, got {other:?}"),
    }
    harness
        .send(HostMessage::Cancel {
            request_id: Some("c-1".into()),
            session_id: "s-manual".into(),
            target_request_id: Some("p-cancel".into()),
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

    // Auto-approve policy session
    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-auto".into(),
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
    harness
        .send(HostMessage::Prompt {
            request_id: "p-auto".into(),
            session_id: "s-auto".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_PERMISSION".into(),
            }],
        })
        .await;
    let mut auto_text = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => auto_text.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            other => panic!("unexpected msg in auto_approve: {other:?}"),
        }
    }
    assert_eq!(auto_text, "perm:selected:allow_once");

    // Deny-all policy session
    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-deny".into(),
            session_id: "s-deny".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "deny_all".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));
    harness
        .send(HostMessage::Prompt {
            request_id: "p-deny-all".into(),
            session_id: "s-deny".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_PERMISSION".into(),
            }],
        })
        .await;
    let mut deny_all_text = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => deny_all_text.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            other => panic!("unexpected msg in deny_all: {other:?}"),
        }
    }
    assert_eq!(deny_all_text, "perm:selected:reject_once");

    harness.stop_and_wait().await;
}

#[tokio::test]
async fn rejects_missing_resume_id_unsupported_image_steer_and_handles_stdin_eof() {
    let dir = tempdir().unwrap();
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([("command".into(), json!(mock_agy_bin()))]))
        .await;

    // 1. Resume without externalSessionId fails fast
    harness
        .send(HostMessage::SessionOpen {
            request_id: "res-missing".into(),
            session_id: "s-missing".into(),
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

    // 2. Steer is explicitly rejected (capability steering = false)
    harness
        .send(HostMessage::Steer {
            request_id: "steer-1".into(),
            session_id: "s-no-img".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "redirect".into(),
            }],
        })
        .await;
    match harness.recv().await {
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
        other => panic!("expected SteerAck, got {other:?}"),
    }

    // 3. Session with image capability disabled rejects image blocks cleanly
    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-no-img".into(),
            session_id: "s-no-img".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_AGY_NO_IMAGE".into(), "1".into())]),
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
            request_id: "p-img".into(),
            session_id: "s-no-img".into(),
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

    // 4. Closing stdin EOF cleanly shuts down active session and exits 0
    drop(harness.stdin);
    let status = tokio::time::timeout(IO_TIMEOUT, harness.child.wait())
        .await
        .expect("plugin EOF shutdown timeout")
        .expect("wait plugin on EOF");
    assert!(status.success(), "plugin exited non-zero on EOF: {status}");
}

#[tokio::test]
async fn untested_upstream_version_emits_soft_warning_and_never_blocks() {
    let dir = tempdir().unwrap();
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([("command".into(), json!(mock_agy_bin()))]))
        .await;

    harness
        .send(HostMessage::SessionOpen {
            request_id: "open-untested".into(),
            session_id: "s-untested".into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: dir.path().display().to_string(),
            options: BTreeMap::new(),
            env: BTreeMap::from([("MOCK_AGY_VERSION".into(), "2.0.0".into())]),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;

    // 1. Session MUST open cleanly (never blocked!)
    match harness.recv().await {
        PluginMessage::SessionOpened {
            request_id,
            session_id,
            external_session_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "open-untested");
            assert_eq!(session_id, "s-untested");
            assert_eq!(external_session_id.as_deref(), Some("agy-sess-1"));
            assert_eq!(error, None);
        }
        other => panic!("expected SessionOpened, got {other:?}"),
    }

    // 2. Immediately followed by soft Notice { level: "warn" }
    match harness.recv().await {
        PluginMessage::Event {
            session_id,
            turn,
            body: WireEventBody::Notice { level, message },
            raw,
        } => {
            assert_eq!(session_id, "s-untested");
            assert_eq!(turn, None);
            assert_eq!(level, "warn");
            assert_eq!(raw, None);
            assert!(message.contains("2.0.0"), "unexpected notice: {message}");
            assert!(
                message.contains(">=1.6.0, <1.7.0"),
                "unexpected notice: {message}"
            );
        }
        other => panic!("expected soft-warning Notice right after SessionOpened, got {other:?}"),
    }

    // 3. Subsequent prompt MUST still execute and succeed normally
    harness
        .send(HostMessage::Prompt {
            request_id: "p-untested".into(),
            session_id: "s-untested".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "hello-untested".into(),
            }],
        })
        .await;
    let mut reply = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => reply.push_str(&text),
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected message on untested prompt: {other:?}"),
        }
    }
    assert_eq!(reply, "echo:hello-untested");

    harness.stop_and_wait().await;
}

#[tokio::test]
async fn session_update_applies_live_options_policy_and_rejects_sandbox_change() {
    let dir = tempdir().unwrap();
    let trace_file = dir.path().join("update-trace.jsonl");
    let mut harness = PluginHarness::spawn().await;
    harness
        .handshake(BTreeMap::from([
            ("command".into(), json!(mock_agy_bin())),
            (
                "env".into(),
                json!({ "MOCK_AGY_TRACE_FILE": trace_file.display().to_string() }),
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
            options: BTreeMap::from([
                ("sandbox".into(), json!(false)),
                ("auto_review".into(), json!(false)),
            ]),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    assert!(matches!(
        harness.recv().await,
        PluginMessage::SessionOpened { error: None, .. }
    ));

    // Live mid-session update: model, effort, mode, auto_review, and permission_policy
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-1".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([
                ("model".into(), json!("claude-opus-5-5-high")),
                ("effort".into(), json!("xhigh")),
                ("mode".into(), json!("default")),
                ("auto_review".into(), json!(true)),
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
                Some(&json!("claude-opus-5-5-high"))
            );
            assert_eq!(applied_options.get("effort"), Some(&json!("xhigh")));
            assert_eq!(applied_options.get("mode"), Some(&json!("default")));
            assert_eq!(applied_options.get("auto_review"), Some(&json!(true)));
            let model_opt = options.iter().find(|o| o.id == "model").unwrap();
            assert_eq!(model_opt.current_value, Some(json!("claude-opus-5-5-high")));
            let mode_opt = options.iter().find(|o| o.id == "mode").unwrap();
            assert_eq!(mode_opt.current_value, Some(json!("default")));
            let review_opt = options.iter().find(|o| o.id == "auto_review").unwrap();
            assert_eq!(review_opt.current_value, Some(json!(true)));
        }
        other => panic!("expected SessionUpdated, got {other:?}"),
    }

    // Verify permission_policy switched live to auto_approve and autoReview meta is sent
    harness
        .send(HostMessage::Prompt {
            request_id: "p-upd-perm".into(),
            session_id: "s-upd".into(),
            turn: 1,
            blocks: vec![WireContentBlock::Text {
                text: "TRIGGER_PERMISSION".into(),
            }],
        })
        .await;
    let mut perm_out = String::new();
    loop {
        match harness.recv().await {
            PluginMessage::PermissionRequest { .. } => {
                panic!("auto_approve after session_update must not prompt host");
            }
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => perm_out.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(stop_reason, "end_turn");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected message after live policy update: {other:?}"),
        }
    }
    assert_eq!(perm_out, "perm:selected:allow_once");

    // Reject changing spawn-only sandbox flag mid-session
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-sandbox".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::from([("sandbox".into(), json!(true))]),
            permission_policy: None,
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-sandbox");
            let err = error.expect("expected sandbox change error");
            assert!(
                err.contains("sandbox") && err.contains("starting a session"),
                "unexpected error: {err}"
            );
        }
        other => panic!("expected SessionUpdated error, got {other:?}"),
    }

    // Reject invalid permission_policy and unknown session
    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-bad-pol".into(),
            session_id: "s-upd".into(),
            options: BTreeMap::new(),
            permission_policy: Some("bogus".into()),
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-bad-pol");
            assert!(error.is_some());
        }
        other => panic!("expected SessionUpdated error, got {other:?}"),
    }

    harness
        .send(HostMessage::SessionUpdate {
            request_id: "upd-missing".into(),
            session_id: "no-such-session".into(),
            options: BTreeMap::new(),
            permission_policy: None,
        })
        .await;
    match harness.recv().await {
        PluginMessage::SessionUpdated {
            request_id, error, ..
        } => {
            assert_eq!(request_id, "upd-missing");
            assert!(error.unwrap_or_default().contains("not open"));
        }
        other => panic!("expected SessionUpdated missing-session error, got {other:?}"),
    }

    harness.stop_and_wait().await;

    let trace = read_trace(&trace_file);
    assert!(trace.iter().any(|e| {
        e["method"] == "session/set_config_option"
            && e["params"]["configId"] == "model"
            && e["params"]["value"] == "claude-opus-5-5-high"
    }));
    let prompt_req = trace
        .iter()
        .find(|e| e["method"] == "session/prompt")
        .unwrap();
    assert_eq!(
        prompt_req["params"]["_meta"]["antigravity"]["autoReview"],
        true
    );
}
