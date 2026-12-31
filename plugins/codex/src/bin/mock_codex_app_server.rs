use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

struct MockState {
    next_thread_seq: u64,
    next_turn_seq: u64,
    next_server_req_id: i64,
    thread_cwds: HashMap<String, String>,
    active_turns: HashMap<String, String>,
    pending_server_requests: HashMap<i64, PendingServerKind>,
}

enum PendingServerKind {
    CommandApproval { thread_id: String, turn_id: String },
    FileApproval { thread_id: String, turn_id: String },
    ToolUserInput { thread_id: String, turn_id: String },
    McpElicitation { thread_id: String, turn_id: String },
}

impl MockState {
    fn new() -> Self {
        Self {
            next_thread_seq: 1,
            next_turn_seq: 1,
            next_server_req_id: 100,
            thread_cwds: HashMap::new(),
            active_turns: HashMap::new(),
            pending_server_requests: HashMap::new(),
        }
    }
}

fn write_json(out: &mut impl Write, val: &Value) {
    let line = serde_json::to_string(val).expect("serialize mock json");
    writeln!(out, "{line}").expect("write stdout");
    out.flush().expect("flush stdout");
}

fn send_response(out: &mut impl Write, id: &Value, result: Value) {
    // Deliberately omit "jsonrpc":"2.0" to mirror real codex v0.172.0 app-server.
    write_json(out, &json!({ "id": id, "result": result }));
}

fn send_error(out: &mut impl Write, id: &Value, code: i64, message: &str) {
    write_json(
        out,
        &json!({ "id": id, "error": { "code": code, "message": message } }),
    );
}

fn send_notification(out: &mut impl Write, method: &str, params: Value) {
    // Deliberately omit "jsonrpc":"2.0" to mirror real codex v0.172.0 app-server.
    write_json(out, &json!({ "method": method, "params": params }));
}

fn send_server_request(out: &mut impl Write, id: i64, method: &str, params: Value) {
    write_json(
        out,
        &json!({ "id": id, "method": method, "params": params }),
    );
}

fn handle_model_list(out: &mut impl Write, id: &Value) {
    // Interleave real-world startup notifications BEFORE returning model/list response.
    send_notification(
        out,
        "configWarning",
        json!({ "summary": "mock config warning", "details": "interleaved before model/list" }),
    );
    send_notification(
        out,
        "remoteControl/status/changed",
        json!({ "enabled": false }),
    );
    send_response(
        out,
        id,
        json!({
            "data": [
                {
                    "id": "hidden-1",
                    "model": "codex-internal-hidden",
                    "displayName": "Hidden",
                    "description": "Internal only",
                    "hidden": true,
                    "isDefault": false,
                    "defaultReasoningEffort": "low",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "ultra", "description": "Hidden effort" }
                    ]
                },
                {
                    "id": "gpt-5.3-codex",
                    "model": "gpt-5.3-codex",
                    "displayName": "GPT-5.3 Codex",
                    "description": "Primary coding model",
                    "hidden": false,
                    "isDefault": true,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "high", "description": "Deep analysis" },
                        { "reasoningEffort": "low", "description": "Quick answers" },
                        { "reasoningEffort": "medium", "description": "Balanced" }
                    ]
                },
                {
                    "id": "gpt-5.3-codex-spark",
                    "model": "gpt-5.3-codex-spark",
                    "displayName": "GPT-5.3 Codex Spark",
                    "description": "Extended reasoning",
                    "hidden": false,
                    "isDefault": false,
                    "defaultReasoningEffort": "xhigh",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "xhigh", "description": "Extra high reasoning" }
                    ]
                }
            ],
            "nextCursor": null
        }),
    );
}

fn handle_thread_start(state: &mut MockState, out: &mut impl Write, id: &Value, params: &Value) {
    let tid = format!("thread-{}", state.next_thread_seq);
    state.next_thread_seq += 1;
    let cwd = params["cwd"].as_str().unwrap_or(".");
    state.thread_cwds.insert(tid.clone(), cwd.to_string());
    let model = params["model"].as_str().unwrap_or("gpt-5.3-codex");
    let approval = params["approvalPolicy"].as_str().unwrap_or("on-request");
    let sandbox = params["sandbox"].as_str().unwrap_or("workspace-write");
    send_response(
        out,
        id,
        json!({
            "thread": { "id": tid, "cwd": cwd },
            "cwd": cwd,
            "model": model,
            "modelProvider": "openai",
            "approvalPolicy": approval,
            "approvalsReviewer": "user",
            "sandbox": { "type": sandbox }
        }),
    );
}

fn handle_thread_resume(state: &mut MockState, out: &mut impl Write, id: &Value, params: &Value) {
    let Some(tid) = params["threadId"].as_str().filter(|s| !s.is_empty()) else {
        send_error(out, id, -32602, "missing threadId");
        return;
    };
    let cwd = params["cwd"].as_str().unwrap_or(".");
    state.thread_cwds.insert(tid.to_string(), cwd.to_string());
    let model = params["model"].as_str().unwrap_or("gpt-5.3-codex");
    let approval = params["approvalPolicy"].as_str().unwrap_or("on-request");
    send_response(
        out,
        id,
        json!({
            "thread": { "id": tid, "cwd": cwd },
            "cwd": cwd,
            "model": model,
            "modelProvider": "openai",
            "approvalPolicy": approval,
            "approvalsReviewer": "user",
            "sandbox": { "type": "workspaceWrite" }
        }),
    );
}

fn first_text_input(params: &Value) -> String {
    params["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "text")
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn emit_stream_multimodal(out: &mut impl Write, thread_id: &str, turn_id: &str, params: &Value) {
    let has_image = params["input"].as_array().is_some_and(|arr| {
        arr.iter().any(|item| {
            item["type"] == "image"
                && item["url"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("data:image/png;base64,"))
        })
    });
    send_notification(
        out,
        "item/reasoning/summaryTextDelta",
        json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "r-1", "summaryIndex": 0, "delta": "Checking workspace" }),
    );
    send_notification(
        out,
        "turn/plan/updated",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "plan": [
                { "step": "Inspect inputs", "status": "completed" },
                { "step": "Run check", "status": "inProgress" }
            ]
        }),
    );
    send_notification(
        out,
        "item/started",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "startedAtMs": 1000,
            "item": {
                "type": "commandExecution",
                "id": "cmd-1",
                "command": "echo ok",
                "cwd": ".",
                "status": "inProgress",
                "commandActions": []
            }
        }),
    );
    send_notification(
        out,
        "item/commandExecution/outputDelta",
        json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "cmd-1", "delta": "ok\n" }),
    );
    send_notification(
        out,
        "item/completed",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "completedAtMs": 1100,
            "item": {
                "type": "commandExecution",
                "id": "cmd-1",
                "command": "echo ok",
                "cwd": ".",
                "status": "completed",
                "aggregatedOutput": "ok\n",
                "exitCode": 0,
                "commandActions": []
            }
        }),
    );
    let reply = if has_image {
        "Multimodal image verified."
    } else {
        "Text-only response."
    };
    send_notification(
        out,
        "item/agentMessage/delta",
        json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-1", "delta": reply }),
    );
    send_notification(
        out,
        "thread/tokenUsage/updated",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "tokenUsage": {
                "total": { "inputTokens": 50, "cachedInputTokens": 10, "outputTokens": 25, "reasoningOutputTokens": 5, "totalTokens": 75 },
                "last": { "inputTokens": 50, "cachedInputTokens": 10, "outputTokens": 25, "reasoningOutputTokens": 5, "totalTokens": 75 },
                "modelContextWindow": 128000
            }
        }),
    );
    send_notification(
        out,
        "turn/completed",
        json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
    );
}

fn handle_turn_start(state: &mut MockState, out: &mut impl Write, id: &Value, params: &Value) {
    let thread_id = params["threadId"]
        .as_str()
        .unwrap_or("thread-1")
        .to_string();
    let turn_id = format!("turn-{}", state.next_turn_seq);
    state.next_turn_seq += 1;
    state
        .active_turns
        .insert(thread_id.clone(), turn_id.clone());

    send_response(
        out,
        id,
        json!({ "turn": { "id": turn_id, "status": "inProgress", "items": [] } }),
    );
    send_notification(
        out,
        "turn/started",
        json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "inProgress", "items": [] } }),
    );

    let text = first_text_input(params);
    if text.contains("SCENARIO:CRASH") {
        eprintln!("mock-codex-app-server: simulated fatal crash");
        std::process::exit(9);
    }
    if text.contains("SCENARIO:SESSION_INFO") {
        let cwd = params["cwd"]
            .as_str()
            .or_else(|| state.thread_cwds.get(&thread_id).map(String::as_str))
            .unwrap_or("");
        send_notification(
            out,
            "item/agentMessage/delta",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "itemId": "msg-info",
                "delta": format!("pid={}|thread={}|cwd={}", std::process::id(), thread_id, cwd)
            }),
        );
        send_notification(
            out,
            "turn/completed",
            json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
        );
        state.active_turns.remove(&thread_id);
        return;
    }
    if text.contains("SCENARIO:ECHO_TURN_PARAMS") {
        let model = params["model"].as_str().unwrap_or("");
        let effort = params["effort"].as_str().unwrap_or("");
        let approval = params["approvalPolicy"].as_str().unwrap_or("");
        let sandbox = params
            .pointer("/sandboxPolicy/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        send_notification(
            out,
            "item/agentMessage/delta",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "itemId": "msg-params",
                "delta": format!("model={model}|effort={effort}|approval={approval}|sandbox={sandbox}")
            }),
        );
        send_notification(
            out,
            "turn/completed",
            json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
        );
        state.active_turns.remove(&thread_id);
        return;
    }
    if text.contains("SCENARIO:STEER") {
        send_notification(
            out,
            "item/agentMessage/delta",
            json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-s", "delta": "ready-for-steer" }),
        );
        return;
    }
    if text.contains("SCENARIO:CANCEL") {
        send_notification(
            out,
            "item/agentMessage/delta",
            json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-c", "delta": "ready-for-cancel" }),
        );
        return;
    }
    if text.contains("SCENARIO:APPROVAL_CMD") {
        let req_id = state.next_server_req_id;
        state.next_server_req_id += 1;
        state.pending_server_requests.insert(
            req_id,
            PendingServerKind::CommandApproval {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
            },
        );
        send_server_request(
            out,
            req_id,
            "item/commandExecution/requestApproval",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "itemId": "cmd-approve-1",
                "command": "git status",
                "cwd": ".",
                "reason": "Inspect git working tree",
                "startedAtMs": 1000
            }),
        );
        return;
    }
    if text.contains("SCENARIO:APPROVAL_FILE") {
        let req_id = state.next_server_req_id;
        state.next_server_req_id += 1;
        state.pending_server_requests.insert(
            req_id,
            PendingServerKind::FileApproval {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
            },
        );
        send_server_request(
            out,
            req_id,
            "item/fileChange/requestApproval",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "itemId": "file-approve-1",
                "reason": "Apply patch to README.md",
                "startedAtMs": 1000
            }),
        );
        return;
    }
    if text.contains("SCENARIO:ELICIT_USER_INPUT") {
        let req_id = state.next_server_req_id;
        state.next_server_req_id += 1;
        state.pending_server_requests.insert(
            req_id,
            PendingServerKind::ToolUserInput {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
            },
        );
        send_server_request(
            out,
            req_id,
            "item/tool/requestUserInput",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "itemId": "ui-1",
                "isBlocking": true,
                "questions": [{
                    "id": "target",
                    "header": "Target",
                    "question": "Select deployment target",
                    "options": [
                        { "label": "staging", "description": "Staging cluster" },
                        { "label": "prod", "description": "Production cluster" }
                    ]
                }]
            }),
        );
        return;
    }
    if text.contains("SCENARIO:ELICIT_MCP") {
        let req_id = state.next_server_req_id;
        state.next_server_req_id += 1;
        state.pending_server_requests.insert(
            req_id,
            PendingServerKind::McpElicitation {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
            },
        );
        send_server_request(
            out,
            req_id,
            "mcpServer/elicitation/request",
            json!({
                "serverName": "deploy-mcp",
                "threadId": thread_id,
                "turnId": turn_id,
                "mode": "form",
                "message": "Confirm release tag",
                "requestedSchema": {
                    "type": "object",
                    "required": ["tag"],
                    "properties": {
                        "tag": { "type": "string", "title": "Release Tag" }
                    }
                }
            }),
        );
        return;
    }
    if text.contains("SCENARIO:TURN_FAILED") {
        send_notification(
            out,
            "error",
            json!({
                "threadId": thread_id,
                "turnId": turn_id,
                "willRetry": false,
                "error": { "message": "upstream model error" }
            }),
        );
        send_notification(
            out,
            "turn/completed",
            json!({
                "threadId": thread_id,
                "turn": {
                    "id": turn_id,
                    "status": "failed",
                    "items": [],
                    "error": { "message": "upstream model error" }
                }
            }),
        );
        state.active_turns.remove(&thread_id);
        return;
    }

    emit_stream_multimodal(out, &thread_id, &turn_id, params);
    state.active_turns.remove(&thread_id);
}

fn handle_turn_steer(state: &mut MockState, out: &mut impl Write, id: &Value, params: &Value) {
    let thread_id = params["threadId"].as_str().unwrap_or("thread-1");
    let expected = params["expectedTurnId"].as_str().unwrap_or("");
    let Some(active) = state.active_turns.get(thread_id).cloned() else {
        send_error(out, id, -32000, "no active turn");
        return;
    };
    if expected != active {
        send_error(out, id, -32001, "expectedTurnId mismatch");
        return;
    }
    send_response(out, id, json!({ "turnId": active }));
    let steered = first_text_input(params);
    send_notification(
        out,
        "item/agentMessage/delta",
        json!({ "threadId": thread_id, "turnId": active, "itemId": "msg-steered", "delta": format!("steered:{steered}") }),
    );
    send_notification(
        out,
        "turn/completed",
        json!({ "threadId": thread_id, "turn": { "id": active, "status": "completed", "items": [] } }),
    );
    state.active_turns.remove(thread_id);
}

fn handle_turn_interrupt(state: &mut MockState, out: &mut impl Write, id: &Value, params: &Value) {
    let turn_id = params["turnId"].as_str().unwrap_or("");
    let thread_id = params["threadId"].as_str().unwrap_or("thread-1");
    send_response(out, id, json!({}));
    if state.active_turns.get(thread_id).map(String::as_str) == Some(turn_id) {
        send_notification(
            out,
            "turn/completed",
            json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "interrupted", "items": [] } }),
        );
        state.active_turns.remove(thread_id);
    }
}

fn handle_client_response(state: &mut MockState, out: &mut impl Write, id_num: i64, msg: &Value) {
    let Some(kind) = state.pending_server_requests.remove(&id_num) else {
        return;
    };
    let result = &msg["result"];
    match kind {
        PendingServerKind::CommandApproval { thread_id, turn_id } => {
            let decision = result["decision"].as_str().unwrap_or("unknown");
            send_notification(
                out,
                "item/agentMessage/delta",
                json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-a", "delta": format!("cmd_decision={decision}") }),
            );
            send_notification(
                out,
                "turn/completed",
                json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
            );
            state.active_turns.remove(&thread_id);
        }
        PendingServerKind::FileApproval { thread_id, turn_id } => {
            let decision = result["decision"].as_str().unwrap_or("unknown");
            send_notification(
                out,
                "item/agentMessage/delta",
                json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-f", "delta": format!("file_decision={decision}") }),
            );
            send_notification(
                out,
                "turn/completed",
                json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
            );
            state.active_turns.remove(&thread_id);
        }
        PendingServerKind::ToolUserInput { thread_id, turn_id } => {
            let ans = result["answers"]["target"]["answers"][0]
                .as_str()
                .unwrap_or("none");
            send_notification(
                out,
                "item/agentMessage/delta",
                json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-u", "delta": format!("user_input={ans}") }),
            );
            send_notification(
                out,
                "turn/completed",
                json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
            );
            state.active_turns.remove(&thread_id);
        }
        PendingServerKind::McpElicitation { thread_id, turn_id } => {
            let action = result["action"].as_str().unwrap_or("none");
            let tag = result["content"]["tag"].as_str().unwrap_or("none");
            send_notification(
                out,
                "item/agentMessage/delta",
                json!({ "threadId": thread_id, "turnId": turn_id, "itemId": "msg-m", "delta": format!("mcp={action}:{tag}") }),
            );
            send_notification(
                out,
                "turn/completed",
                json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": "completed", "items": [] } }),
            );
            state.active_turns.remove(&thread_id);
        }
    }
}

fn dispatch_request(
    state: &mut MockState,
    out: &mut impl Write,
    id: &Value,
    method: &str,
    params: &Value,
) {
    match method {
        "initialize" => {
            let ua = std::env::var("MOCK_CODEX_USER_AGENT")
                .unwrap_or_else(|_| "eucli-plugin-codex/0.172.0 (Windows; x86_64)".to_string());
            send_response(
                out,
                id,
                json!({
                    "userAgent": ua,
                    "codexHome": "/tmp/codex-mock",
                    "platformFamily": "unix",
                    "platformOs": "linux"
                }),
            )
        }
        "model/list" => handle_model_list(out, id),
        "thread/start" => handle_thread_start(state, out, id, params),
        "thread/resume" => handle_thread_resume(state, out, id, params),
        "thread/unsubscribe" => send_response(out, id, json!({ "status": "unsubscribed" })),
        "turn/start" => handle_turn_start(state, out, id, params),
        "turn/steer" => handle_turn_steer(state, out, id, params),
        "turn/interrupt" => handle_turn_interrupt(state, out, id, params),
        other => send_error(out, id, -32601, &format!("unsupported method: {other}")),
    }
}

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut state = MockState::new();

    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let method = msg.get("method").and_then(Value::as_str);
        if has_id {
            if let Some(m) = method {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                dispatch_request(&mut state, &mut stdout, &msg["id"], m, &params);
            } else if let Some(id_num) = msg["id"].as_i64() {
                handle_client_response(&mut state, &mut stdout, id_num, &msg);
            }
        }
    }
}
