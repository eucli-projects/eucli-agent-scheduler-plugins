use std::env;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

const PERMISSION_REQUEST_ID: u64 = 901;

fn append_trace(entry: &Value) {
    let Ok(path) = env::var("MOCK_OPENCODE_TRACE_FILE") else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let mut line = entry.to_string();
        line.push('\n');
        let _ = file.write_all(line.as_bytes());
    }
}

fn write_json(stdout: &mut io::StdoutLock<'_>, value: &Value) -> io::Result<()> {
    writeln!(stdout, "{value}")?;
    stdout.flush()
}

fn write_result(stdout: &mut io::StdoutLock<'_>, id: Value, result: Value) -> io::Result<()> {
    write_json(
        stdout,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
}

fn write_error(
    stdout: &mut io::StdoutLock<'_>,
    id: Value,
    code: i64,
    message: &str,
) -> io::Result<()> {
    write_json(
        stdout,
        &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    )
}

fn send_update(stdout: &mut io::StdoutLock<'_>, session_id: &str, update: Value) -> io::Result<()> {
    write_json(
        stdout,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": session_id, "update": update }
        }),
    )
}

fn run_models(args: &[String]) -> ExitCode {
    append_trace(&json!({ "cmd": "models", "argv": args }));
    if args.iter().any(|a| a == "--standalone") && args.iter().any(|a| a == "--server") {
        eprintln!("Error: --server and --standalone cannot be combined");
        return ExitCode::from(1);
    }
    if env::var("MOCK_OPENCODE_MODELS_FAIL").is_ok() {
        eprintln!("mock-opencode: failed to connect to provider");
        return ExitCode::from(2);
    }
    if env::var("MOCK_OPENCODE_MODELS_EMPTY").is_ok() {
        return ExitCode::SUCCESS;
    }

    let mut stdout = io::stdout().lock();
    let payload = concat!(
        "anthropic/claude-sonnet-4-6\n",
        "anthropic/claude-opus-4-6\n",
        "openai/gpt-5.4\n",
        "commandcode/deepseek/deepseek-v4.1-flash\n"
    );
    let _ = stdout.write_all(payload.as_bytes());
    let _ = stdout.flush();
    ExitCode::SUCCESS
}

struct MockState {
    session_id: String,
    model: String,
    effort: String,
    mode: String,
    custom_option_ids: bool,
    legacy_mode_only: bool,
}

impl MockState {
    fn new() -> Self {
        Self {
            session_id: "ses_opencode_mock_1".into(),
            model: "anthropic/claude-sonnet-4-6".into(),
            effort: "default".into(),
            mode: "build".into(),
            custom_option_ids: env::var("MOCK_OPENCODE_CUSTOM_OPTION_IDS").is_ok(),
            legacy_mode_only: env::var("MOCK_OPENCODE_LEGACY_OPTIONS").is_ok(),
        }
    }

    fn config_options(&self) -> Value {
        let model_id = if self.custom_option_ids {
            "opencode_model"
        } else {
            "model"
        };
        let effort_id = if self.custom_option_ids {
            "reasoning_variant"
        } else {
            "effort"
        };
        let mode_id = if self.custom_option_ids {
            "primary_agent"
        } else {
            "mode"
        };
        json!([
            {
                "id": model_id,
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": self.model,
                "options": [
                    { "value": "anthropic/claude-sonnet-4-6", "name": "anthropic / claude-sonnet-4-6" },
                    { "value": "anthropic/claude-opus-4-6", "name": "anthropic / claude-opus-4-6" },
                    { "value": "openai/gpt-5.4", "name": "openai / gpt-5.4" },
                    { "value": "commandcode/deepseek/deepseek-v4.1-flash", "name": "commandcode / deepseek/deepseek-v4.1-flash" }
                ]
            },
            {
                "id": effort_id,
                "name": "Effort",
                "description": "Available effort levels for this model",
                "category": "thought_level",
                "type": "select",
                "currentValue": self.effort,
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "low", "name": "Low" },
                    { "value": "high", "name": "High" },
                    { "value": "xhigh", "name": "Xhigh" },
                    { "value": "max", "name": "Max" }
                ]
            },
            {
                "id": mode_id,
                "name": "Session Mode",
                "category": "mode",
                "type": "select",
                "currentValue": self.mode,
                "options": [
                    { "value": "build", "name": "Build", "description": "Default build agent" },
                    { "value": "plan", "name": "Plan", "description": "Read-only planning agent" }
                ]
            }
        ])
    }

    fn session_open_payload(&self) -> Value {
        if self.legacy_mode_only {
            json!({
                "sessionId": self.session_id,
                "modes": {
                    "currentModeId": self.mode,
                    "availableModes": [
                        { "id": "build", "name": "Build" },
                        { "id": "plan", "name": "Plan" }
                    ]
                },
                "models": {
                    "currentModelId": self.model,
                    "availableModels": [
                        { "modelId": "anthropic/claude-sonnet-4-6", "name": "Claude Sonnet 4.6" },
                        { "modelId": "openai/gpt-5.4", "name": "GPT 5.4" }
                    ]
                }
            })
        } else {
            json!({
                "sessionId": self.session_id,
                "configOptions": self.config_options()
            })
        }
    }
}

fn handle_initialize(stdout: &mut io::StdoutLock<'_>, id: Value, params: &Value) -> io::Result<()> {
    append_trace(&json!({ "method": "initialize", "params": params }));
    let supports_image = env::var("MOCK_OPENCODE_NO_IMAGE").is_err();
    let version = env::var("MOCK_OPENCODE_VERSION").unwrap_or_else(|_| "2.6.7".to_string());
    write_result(
        stdout,
        id,
        json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "OpenCode", "version": version },
            "agentCapabilities": {
                "loadSession": true,
                "mcpCapabilities": { "http": true, "sse": false },
                "promptCapabilities": {
                    "embeddedContext": true,
                    "image": supports_image
                },
                "sessionCapabilities": {
                    "additionalDirectories": {},
                    "close": {},
                    "delete": {},
                    "fork": {},
                    "list": {},
                    "resume": {}
                }
            }
        }),
    )
}

fn handle_session_resume(
    stdout: &mut io::StdoutLock<'_>,
    state: &mut MockState,
    id: Value,
    params: &Value,
) -> io::Result<()> {
    append_trace(&json!({ "method": "session/resume", "params": params }));
    if env::var("MOCK_OPENCODE_RESUME_UNSUPPORTED").is_ok() {
        return write_error(stdout, id, -32601, "method not found: session/resume");
    }
    if env::var("MOCK_OPENCODE_RESUME_FAIL").is_ok() {
        return write_error(stdout, id, -32000, "session expired on server");
    }
    if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
        state.session_id = sid.to_string();
    }
    write_result(stdout, id, state.session_open_payload())
}

fn handle_set_config_option(
    stdout: &mut io::StdoutLock<'_>,
    state: &mut MockState,
    id: Value,
    params: &Value,
) -> io::Result<()> {
    append_trace(&json!({ "method": "session/set_config_option", "params": params }));
    let config_id = params.get("configId").and_then(Value::as_str).unwrap_or("");
    let val = params.get("value").and_then(Value::as_str).unwrap_or("");
    match config_id {
        "model" | "opencode_model" => state.model = val.to_string(),
        "effort" | "reasoning_variant" => state.effort = val.to_string(),
        "mode" | "primary_agent" => state.mode = val.to_string(),
        _ => {}
    }
    write_result(
        stdout,
        id,
        json!({ "configOptions": state.config_options() }),
    )
}

fn prompt_text(params: &Value) -> String {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            (block.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| block.get("text").and_then(Value::as_str))
                .flatten()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn emit_all_events(stdout: &mut io::StdoutLock<'_>, state: &MockState) -> io::Result<()> {
    let sid = &state.session_id;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "init", "description": "Init workspace" },
                { "name": "review", "description": "Review changes" },
                { "name": "compact", "description": "Compact session" }
            ]
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "inspecting repository" }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "plan",
            "entries": [
                { "content": "Read config", "status": "completed", "priority": "high" },
                { "content": "Verify build", "status": "in_progress", "priority": "medium" }
            ]
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-exec",
            "title": "Run cargo test",
            "kind": "execute",
            "rawInput": { "command": "cargo test" }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-exec",
            "_meta": {
                "terminal_output_delta": { "stream": "stdout", "data": "running 6 tests\n" }
            }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-exec",
            "status": "completed",
            "content": [
                { "type": "content", "content": { "type": "text", "text": "test result: ok" } }
            ]
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-raw",
            "title": "Read manifest",
            "kind": "read"
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-raw",
            "status": "completed",
            "rawOutput": "manifest-raw-body"
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-buf",
            "title": "Streamed tool",
            "kind": "execute"
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-buf",
            "_meta": {
                "terminal_output_delta": { "stream": "stdout", "data": "buffered-line-1\n" }
            }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-buf",
            "status": "completed"
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": "plan"
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": state.config_options()
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "usage_update",
            "used": 1024,
            "size": 200000,
            "cost": { "amount": 0.012, "currency": "USD" }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "All OpenCode events streamed!" }
        }),
    )
}

fn handle_prompt(
    stdout: &mut io::StdoutLock<'_>,
    lines: &mut io::Lines<io::StdinLock<'_>>,
    state: &MockState,
    id: Value,
    params: &Value,
) -> io::Result<()> {
    append_trace(&json!({ "method": "session/prompt", "params": params }));
    let text = prompt_text(params);

    if text.contains("TRIGGER_ALL_EVENTS") {
        emit_all_events(stdout, state)?;
        return write_result(
            stdout,
            id,
            json!({
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 240,
                    "outputTokens": 80,
                    "cachedReadTokens": 40,
                    "totalTokens": 320
                }
            }),
        );
    }

    if text.contains("TRIGGER_PERMISSION_READ") {
        return handle_permission_prompt(stdout, lines, state, id, "Read .env", "read");
    }

    if text.contains("TRIGGER_PERMISSION_EDIT") {
        return handle_permission_prompt(stdout, lines, state, id, "Edit Cargo.toml", "edit");
    }

    if text.contains("TRIGGER_CANCEL") {
        return handle_cancel_prompt(stdout, lines, state, id);
    }

    send_update(
        stdout,
        &state.session_id,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": format!("echo:{text}") }
        }),
    )?;
    write_result(stdout, id, json!({ "stopReason": "end_turn" }))
}

fn handle_permission_prompt(
    stdout: &mut io::StdoutLock<'_>,
    lines: &mut io::Lines<io::StdinLock<'_>>,
    state: &MockState,
    prompt_id: Value,
    title: &str,
    kind: &str,
) -> io::Result<()> {
    write_json(
        stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": PERMISSION_REQUEST_ID,
            "method": "session/request_permission",
            "params": {
                "sessionId": state.session_id,
                "toolCall": {
                    "toolCallId": format!("tc-perm-{kind}"),
                    "title": title,
                    "kind": kind,
                    "rawInput": { "target": title }
                },
                "options": [
                    { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject_once", "name": "Reject once", "kind": "reject_once" }
                ]
            }
        }),
    )?;

    let mut summary = "perm:eof".to_string();
    for line_res in lines.by_ref() {
        let line = line_res?;
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(PERMISSION_REQUEST_ID) {
            let outcome = msg.get("result").and_then(|r| r.get("outcome"));
            let outcome_kind = outcome
                .and_then(|o| o.get("outcome"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let opt_id = outcome
                .and_then(|o| o.get("optionId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            summary = if opt_id.is_empty() {
                format!("perm:{outcome_kind}")
            } else {
                format!("perm:{outcome_kind}:{opt_id}")
            };
            break;
        }
    }

    send_update(
        stdout,
        &state.session_id,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": summary }
        }),
    )?;
    write_result(stdout, prompt_id, json!({ "stopReason": "end_turn" }))
}

fn handle_cancel_prompt(
    stdout: &mut io::StdoutLock<'_>,
    lines: &mut io::Lines<io::StdinLock<'_>>,
    state: &MockState,
    prompt_id: Value,
) -> io::Result<()> {
    send_update(
        stdout,
        &state.session_id,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "waiting_for_cancel" }
        }),
    )?;
    for line_res in lines.by_ref() {
        let line = line_res?;
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg.get("method").and_then(Value::as_str) == Some("session/cancel") {
            append_trace(&json!({ "method": "session/cancel", "params": msg.get("params") }));
            return write_result(stdout, prompt_id, json!({ "stopReason": "cancelled" }));
        }
    }
    write_result(stdout, prompt_id, json!({ "stopReason": "cancelled" }))
}

fn run_acp(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--standalone" || a == "--server") {
        eprintln!("ERROR\n  Unrecognized flag in command opencode acp: {args:?}");
        return ExitCode::from(1);
    }
    append_trace(&json!({ "cmd": "acp", "argv": args }));
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut lines = stdin.lock().lines();
    let mut state = MockState::new();

    while let Some(line_res) = lines.next() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };

        let result = match method {
            "initialize" => handle_initialize(&mut out, id, &params),
            "session/new" => {
                append_trace(&json!({ "method": "session/new", "params": params }));
                let r = write_result(&mut out, id, state.session_open_payload());
                let _ = send_update(
                    &mut out,
                    &state.session_id,
                    json!({
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [{ "name": "init" }, { "name": "review" }]
                    }),
                );
                r
            }
            "session/resume" => handle_session_resume(&mut out, &mut state, id, &params),
            "session/load" => {
                append_trace(&json!({ "method": "session/load", "params": params }));
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    state.session_id = sid.to_string();
                }
                write_result(&mut out, id, state.session_open_payload())
            }
            "session/set_config_option" => {
                handle_set_config_option(&mut out, &mut state, id, &params)
            }
            "session/set_mode" => {
                append_trace(&json!({ "method": "session/set_mode", "params": params }));
                if let Some(mode_id) = params.get("modeId").and_then(Value::as_str) {
                    state.mode = mode_id.to_string();
                }
                write_result(&mut out, id, json!({}))
            }
            "session/set_model" => {
                append_trace(&json!({ "method": "session/set_model", "params": params }));
                if let Some(model_id) = params.get("modelId").and_then(Value::as_str) {
                    state.model = model_id.to_string();
                }
                write_result(&mut out, id, json!({}))
            }
            "session/prompt" => handle_prompt(&mut out, &mut lines, &state, id, &params),
            "session/close" => {
                append_trace(&json!({ "method": "session/close", "params": params }));
                let _ = write_result(&mut out, id, json!({}));
                break;
            }
            other => write_error(&mut out, id, -32601, &format!("unknown method {other}")),
        };
        if result.is_err() {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("models") => run_models(&args),
        Some("acp") => run_acp(&args),
        _ => {
            eprintln!("mock-opencode: unsupported args: {args:?}");
            ExitCode::from(2)
        }
    }
}
