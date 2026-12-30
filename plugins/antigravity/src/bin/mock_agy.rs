use std::env;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

const PERMISSION_REQUEST_ID: u64 = 901;

fn append_trace(entry: &Value) {
    let Ok(path) = env::var("MOCK_AGY_TRACE_FILE") else {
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

fn run_models() -> ExitCode {
    if env::var("MOCK_AGY_MODELS_FAIL").is_ok() {
        eprintln!("mock-agy: authentication required to list models");
        return ExitCode::from(2);
    }
    if env::var("MOCK_AGY_MODELS_EMPTY").is_ok() {
        return ExitCode::SUCCESS;
    }
    eprintln!("Fetching available models...");
    let mut stdout = io::stdout().lock();
    let payload = concat!(
        "# Antigravity mock models\n",
        "\n",
        "Fetching available models...\n",
        "gemini-4-neon-high\tGemini 4 Neon (High)\n",
        "gemini-4-carbon-medium\tGemini 4 Carbon (Medium)\n",
        "claude-opus-5-5-high\tClaude Opus 5.5 (High)\n"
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
}

impl MockState {
    fn new() -> Self {
        Self {
            session_id: "agy-sess-1".into(),
            model: "gemini-4-neon-high".into(),
            effort: "high".into(),
            mode: "accept-edits".into(),
        }
    }

    fn config_options(&self) -> Value {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": self.model,
                "options": [
                    { "value": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" },
                    { "value": "gemini-4-carbon-medium", "name": "Gemini 4 Carbon (Medium)" },
                    { "value": "claude-opus-5-5-high", "name": "Claude Opus 5.5 (High)" }
                ]
            },
            {
                "id": "effort",
                "name": "Effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": self.effort,
                "options": [
                    { "value": "none", "name": "None" },
                    { "value": "low", "name": "Low" },
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" },
                    { "value": "xhigh", "name": "XHigh" },
                    { "value": "max", "name": "Max" }
                ]
            },
            {
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": self.mode,
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "accept-edits", "name": "Accept Edits" },
                    { "value": "auto", "name": "Auto" },
                    { "value": "plan", "name": "Plan" }
                ]
            }
        ])
    }
}

fn handle_initialize(stdout: &mut io::StdoutLock<'_>, id: Value, params: &Value) -> io::Result<()> {
    append_trace(&json!({ "method": "initialize", "params": params }));
    let supports_image = env::var("MOCK_AGY_NO_IMAGE").is_err();
    let version = env::var("MOCK_AGY_VERSION").unwrap_or_else(|_| "1.6.4".to_string());
    write_result(
        stdout,
        id,
        json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "Antigravity ACP Server", "version": version },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {
                    "image": supports_image,
                    "audio": true,
                    "embeddedContext": true
                },
                "sessionCapabilities": {
                    "resume": {},
                    "close": {},
                    "load": {},
                    "list": {},
                    "additionalDirectories": {},
                    "fork": {}
                },
                "mcpCapabilities": { "http": true },
                "_meta": {
                    "antigravity": {
                        "tier": true,
                        "systemPrompt": { "append": true },
                        "autoReview": true,
                        "turnUsage": true
                    }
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
    if env::var("MOCK_AGY_RESUME_UNSUPPORTED").is_ok() {
        return write_error(stdout, id, -32601, "method not found: session/resume");
    }
    if env::var("MOCK_AGY_RESUME_FAIL").is_ok() {
        return write_error(stdout, id, -32000, "session expired on server");
    }
    if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
        state.session_id = sid.to_string();
    }
    write_result(
        stdout,
        id,
        json!({
            "sessionId": state.session_id,
            "configOptions": state.config_options()
        }),
    )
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
        "model" => state.model = val.to_string(),
        "effort" => state.effort = val.to_string(),
        "mode" => state.mode = val.to_string(),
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
            "availableCommands": [{ "name": "review" }, { "name": "plan" }]
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "analyzing workspace" }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "plan",
            "entries": [
                { "content": "Inspect code", "status": "completed", "priority": "high" },
                { "content": "Run tests", "status": "in_progress", "priority": "medium" }
            ]
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-1",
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
            "toolCallId": "tc-1",
            "_meta": {
                "terminal_output_delta": { "stream": "stdout", "data": "running 4 tests\n" }
            }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-1",
            "status": "completed",
            "rawOutput": "test result: ok"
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
            "used": 512,
            "size": 128000,
            "cost": { "amount": 0.005, "currency": "USD" }
        }),
    )?;
    send_update(
        stdout,
        sid,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "All events streamed!" }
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
                "_meta": {
                    "antigravity": {
                        "turnUsage": {
                            "inputTokens": 120,
                            "outputTokens": 45,
                            "cachedInputTokens": 20,
                            "totalTokens": 165,
                            "costUsd": 0.005
                        }
                    }
                }
            }),
        );
    }

    if text.contains("TRIGGER_PERMISSION") {
        return handle_permission_prompt(stdout, lines, state, id);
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
                    "toolCallId": "tc-perm",
                    "title": "Edit Cargo.toml",
                    "kind": "edit",
                    "rawInput": { "path": "Cargo.toml" }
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
            let kind = outcome
                .and_then(|o| o.get("outcome"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let opt_id = outcome
                .and_then(|o| o.get("optionId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            summary = if opt_id.is_empty() {
                format!("perm:{kind}")
            } else {
                format!("perm:{kind}:{opt_id}")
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
    append_trace(&json!({ "argv": args }));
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
                write_result(
                    &mut out,
                    id,
                    json!({
                        "sessionId": state.session_id,
                        "configOptions": state.config_options()
                    }),
                )
            }
            "session/resume" => handle_session_resume(&mut out, &mut state, id, &params),
            "session/load" => {
                append_trace(&json!({ "method": "session/load", "params": params }));
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    state.session_id = sid.to_string();
                }
                write_result(
                    &mut out,
                    id,
                    json!({
                        "sessionId": state.session_id,
                        "configOptions": state.config_options()
                    }),
                )
            }
            "session/set_config_option" => {
                handle_set_config_option(&mut out, &mut state, id, &params)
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
        Some("models") => run_models(),
        Some("acp") => run_acp(&args),
        _ => {
            eprintln!("mock-agy: unsupported args: {args:?}");
            ExitCode::from(2)
        }
    }
}
