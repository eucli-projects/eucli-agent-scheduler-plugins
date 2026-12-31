use std::collections::HashMap;
use std::env;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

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

#[derive(Clone)]
struct MockSession {
    cwd: String,
    model: String,
    effort: String,
    mode: String,
}

impl MockSession {
    fn new(cwd: String) -> Self {
        Self {
            cwd,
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

struct PendingPermissionPrompt {
    session_id: String,
    prompt_id: Value,
}

struct MockState {
    next_session_seq: u64,
    next_perm_id: u64,
    sessions: HashMap<String, MockSession>,
    pending_permissions: HashMap<u64, PendingPermissionPrompt>,
    pending_cancels: HashMap<String, Value>,
}

impl MockState {
    fn new() -> Self {
        Self {
            next_session_seq: 1,
            next_perm_id: 901,
            sessions: HashMap::new(),
            pending_permissions: HashMap::new(),
            pending_cancels: HashMap::new(),
        }
    }

    fn create_session(&mut self, cwd: String) -> String {
        let sid = format!("agy-sess-{}", self.next_session_seq);
        self.next_session_seq += 1;
        self.sessions.insert(sid.clone(), MockSession::new(cwd));
        sid
    }

    fn ensure_session(&mut self, sid: &str, cwd: String) -> &mut MockSession {
        self.sessions
            .entry(sid.to_string())
            .or_insert_with(|| MockSession::new(cwd))
    }

    fn session_or_default(&self, sid: &str) -> MockSession {
        self.sessions
            .get(sid)
            .cloned()
            .unwrap_or_else(|| MockSession::new(String::new()))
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
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let sid = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("agy-sess-1")
        .to_string();
    let opts = state.ensure_session(&sid, cwd).config_options();
    write_result(
        stdout,
        id,
        json!({ "sessionId": sid, "configOptions": opts }),
    )
}

fn handle_set_config_option(
    stdout: &mut io::StdoutLock<'_>,
    state: &mut MockState,
    id: Value,
    params: &Value,
) -> io::Result<()> {
    append_trace(&json!({ "method": "session/set_config_option", "params": params }));
    let sid = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("agy-sess-1");
    let config_id = params.get("configId").and_then(Value::as_str).unwrap_or("");
    let val = params.get("value").and_then(Value::as_str).unwrap_or("");
    let sess = state.ensure_session(sid, String::new());
    match config_id {
        "model" => sess.model = val.to_string(),
        "effort" => sess.effort = val.to_string(),
        "mode" => sess.mode = val.to_string(),
        _ => {}
    }
    let opts = sess.config_options();
    write_result(stdout, id, json!({ "configOptions": opts }))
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

fn emit_all_events(
    stdout: &mut io::StdoutLock<'_>,
    sid: &str,
    session: &MockSession,
) -> io::Result<()> {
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
            "configOptions": session.config_options()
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
    state: &mut MockState,
    id: Value,
    params: &Value,
) -> io::Result<()> {
    append_trace(&json!({ "method": "session/prompt", "params": params }));
    let sid = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("agy-sess-1")
        .to_string();
    let session = state.session_or_default(&sid);
    let text = prompt_text(params);

    if text.contains("TRIGGER_CRASH") {
        eprintln!("mock-agy: simulated fatal crash");
        std::process::exit(9);
    }

    if text.contains("TRIGGER_SESSION_INFO") {
        let info = format!("pid={}|cwd={}|sid={}", std::process::id(), session.cwd, sid);
        send_update(
            stdout,
            &sid,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": info }
            }),
        )?;
        return write_result(stdout, id, json!({ "stopReason": "end_turn" }));
    }

    if text.contains("TRIGGER_ALL_EVENTS") {
        emit_all_events(stdout, &sid, &session)?;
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
        let perm_req_id = state.next_perm_id;
        state.next_perm_id += 1;
        state.pending_permissions.insert(
            perm_req_id,
            PendingPermissionPrompt {
                session_id: sid.clone(),
                prompt_id: id,
            },
        );
        return write_json(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": perm_req_id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": sid,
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
        );
    }

    if text.contains("TRIGGER_CANCEL") {
        state.pending_cancels.insert(sid.clone(), id);
        return send_update(
            stdout,
            &sid,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "waiting_for_cancel" }
            }),
        );
    }

    send_update(
        stdout,
        &sid,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": format!("echo:{text}") }
        }),
    )?;
    write_result(stdout, id, json!({ "stopReason": "end_turn" }))
}

fn handle_permission_response(
    stdout: &mut io::StdoutLock<'_>,
    state: &mut MockState,
    resp_id: u64,
    msg: &Value,
) -> io::Result<()> {
    let Some(pending) = state.pending_permissions.remove(&resp_id) else {
        return Ok(());
    };
    let outcome = msg.get("result").and_then(|r| r.get("outcome"));
    let kind = outcome
        .and_then(|o| o.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let opt_id = outcome
        .and_then(|o| o.get("optionId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let summary = if opt_id.is_empty() {
        format!("perm:{kind}")
    } else {
        format!("perm:{kind}:{opt_id}")
    };
    send_update(
        stdout,
        &pending.session_id,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": summary }
        }),
    )?;
    write_result(
        stdout,
        pending.prompt_id,
        json!({ "stopReason": "end_turn" }),
    )
}

fn handle_cancel_notification(
    stdout: &mut io::StdoutLock<'_>,
    state: &mut MockState,
    params: &Value,
) -> io::Result<()> {
    append_trace(&json!({ "method": "session/cancel", "params": params }));
    let sid = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(prompt_id) = state.pending_cancels.remove(sid) {
        return write_result(stdout, prompt_id, json!({ "stopReason": "cancelled" }));
    }
    Ok(())
}

fn dispatch_request(
    stdout: &mut io::StdoutLock<'_>,
    state: &mut MockState,
    id: Value,
    method: &str,
    params: &Value,
) -> io::Result<()> {
    match method {
        "initialize" => handle_initialize(stdout, id, params),
        "session/new" => {
            append_trace(&json!({ "method": "session/new", "params": params }));
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sid = state.create_session(cwd);
            let opts = state.session_or_default(&sid).config_options();
            write_result(
                stdout,
                id,
                json!({ "sessionId": sid, "configOptions": opts }),
            )
        }
        "session/resume" => handle_session_resume(stdout, state, id, params),
        "session/load" => {
            append_trace(&json!({ "method": "session/load", "params": params }));
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sid = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("agy-sess-1")
                .to_string();
            let opts = state.ensure_session(&sid, cwd).config_options();
            write_result(
                stdout,
                id,
                json!({ "sessionId": sid, "configOptions": opts }),
            )
        }
        "session/set_config_option" => handle_set_config_option(stdout, state, id, params),
        "session/prompt" => handle_prompt(stdout, state, id, params),
        "session/close" => {
            append_trace(&json!({ "method": "session/close", "params": params }));
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                state.sessions.remove(sid);
                state.pending_cancels.remove(sid);
            }
            write_result(stdout, id, json!({}))
        }
        other => write_error(stdout, id, -32601, &format!("unknown method {other}")),
    }
}

fn run_acp(args: &[String]) -> ExitCode {
    append_trace(&json!({ "argv": args }));
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut state = MockState::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();

        let result = match (method, id) {
            (Some(method_name), Some(req_id)) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                dispatch_request(&mut out, &mut state, req_id, method_name, &params)
            }
            (Some("session/cancel"), None) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                handle_cancel_notification(&mut out, &mut state, &params)
            }
            (None, Some(resp_id)) => {
                if let Some(num) = resp_id.as_u64() {
                    handle_permission_response(&mut out, &mut state, num, &msg)
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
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
