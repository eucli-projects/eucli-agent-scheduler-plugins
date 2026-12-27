//! Standalone zero-dependency mock Claude Code CLI for E2E integration tests.
//! Compiled on demand by integration tests via `rustc -D warnings` into a temp directory.
//! Never linked into or shipped with the production `eucli-plugin-claude-code` binary.

use std::collections::BTreeMap;
use std::env;
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Num,
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn as_obj(&self) -> Option<&BTreeMap<String, Json>> {
        match self {
            Json::Obj(o) => Some(o),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&Json> {
        self.as_obj()?.get(key)
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_obj(),
            Some(b'[') => self.parse_arr(),
            Some(b'"') => self.parse_str().map(Json::Str),
            Some(b't') => self.parse_lit(b"true", Json::Bool(true)),
            Some(b'f') => self.parse_lit(b"false", Json::Bool(false)),
            Some(b'n') => self.parse_lit(b"null", Json::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.parse_num(),
            other => Err(format!("unexpected token at {}: {:?}", self.pos, other)),
        }
    }

    fn parse_lit(&mut self, lit: &[u8], val: Json) -> Result<Json, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at {}", self.pos))
        }
    }

    fn parse_num(&mut self) -> Result<Json, String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let _ = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        Ok(Json::Num)
    }

    fn parse_str(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected quote".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.bytes.get(self.pos).copied().ok_or("eof in escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|e| e.to_string())?;
                            self.pos += 4;
                            let code = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        other => return Err(format!("bad escape: {}", other as char)),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    let ch_len = utf8_char_len(b);
                    let end = start + ch_len;
                    let s =
                        std::str::from_utf8(&self.bytes[start..end]).map_err(|e| e.to_string())?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
        Err("unterminated string".into())
    }

    fn parse_arr(&mut self) -> Result<Json, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                other => return Err(format!("expected ',' or ']' got {:?}", other)),
            }
        }
    }

    fn parse_obj(&mut self) -> Result<Json, String> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Obj(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'".into());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(map));
                }
                other => return Err(format!("expected ',' or '}}' got {:?}", other)),
            }
        }
    }
}

fn utf8_char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn extract_arg_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(item) = iter.next() {
        if item == flag {
            return iter.next().cloned();
        }
    }
    None
}

fn read_next_json(lines: &mut io::Lines<io::StdinLock<'_>>) -> Option<Json> {
    for line in lines.by_ref() {
        let Ok(raw) = line else {
            return None;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parser = Parser::new(trimmed);
        match parser.parse_value() {
            Ok(v) => return Some(v),
            Err(err) => {
                eprintln!("[mock-claude] invalid json input: {err}");
                std::process::exit(2);
            }
        }
    }
    None
}

fn extract_first_text(msg: &Json) -> String {
    let Some(content) = msg.get("message").and_then(|m| m.get("content")) else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(blocks) = content.as_arr() else {
        return String::new();
    };
    let mut texts = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Json::as_str) == Some("text") {
            if let Some(t) = block.get("text").and_then(Json::as_str) {
                texts.push(t.to_string());
            }
        }
    }
    texts.join("\n")
}

struct MockState {
    session_id: String,
    cli_version: String,
    args: Vec<String>,
    model: String,
    permission_mode: String,
    append_system_prompt: String,
    sent_init_system: bool,
}

impl MockState {
    fn emit_system_init_once(&mut self) {
        if self.sent_init_system {
            return;
        }
        self.sent_init_system = true;
        emit(&format!(
            r#"{{"type":"system","subtype":"init","session_id":{},"slash_commands":["/review","/compact"],"model":{},"permissionMode":{},"output_style":"default","cwd":".","tools":["Bash","Read","TodoWrite"],"mcp_servers":[],"skills":[],"plugins":[],"apiKeySource":"oauth","claude_code_version":{},"uuid":"u-init"}}"#,
            json_escape(&self.session_id),
            json_escape(&self.model),
            json_escape(&self.permission_mode),
            json_escape(&self.cli_version),
        ));
    }

    fn handle_control_request(&mut self, msg: &Json) {
        let req_id = msg.get("request_id").and_then(Json::as_str).unwrap_or("");
        let req = msg.get("request");
        let subtype = req
            .and_then(|r| r.get("subtype"))
            .and_then(Json::as_str)
            .unwrap_or("");

        match subtype {
            "initialize" => {
                if let Some(asp) = req
                    .and_then(|r| r.get("appendSystemPrompt"))
                    .and_then(Json::as_str)
                {
                    self.append_system_prompt = asp.to_string();
                }
                emit(&format!(
                    r#"{{"type":"system","subtype":"hook_started","hook_id":"hook-1","hook_name":"SessionStart:startup","hook_event":"SessionStart","uuid":"u-h1","session_id":{}}}"#,
                    json_escape(&self.session_id),
                ));
                emit(&format!(
                    r#"{{"type":"system","subtype":"hook_response","hook_id":"hook-1","hook_name":"SessionStart:startup","hook_event":"SessionStart","output":"{{}}\r\n","stdout":"{{}}\r\n","stderr":"","exit_code":0,"outcome":"success","uuid":"u-h2","session_id":{}}}"#,
                    json_escape(&self.session_id),
                ));
                emit(&format!(
                    r#"{{"type":"control_response","response":{{"subtype":"success","request_id":{},"response":{{"commands":[{{"name":"review","description":"Review changes","argumentHint":"[target]"}}],"agents":[],"output_style":"default","available_output_styles":["default","Concise","Explanatory"],"models":[{{"value":"claude-sonnet-4-6","displayName":"Claude Sonnet 4.6","description":"Fast balanced model"}},{{"value":"claude-opus-4-6","displayName":"Claude Opus 4.6","description":"Deep reasoning model"}}],"account":{{"apiProvider":"firstParty"}}}}}}}}"#,
                    json_escape(req_id),
                ));
            }
            "set_model" => {
                if let Some(m) = req.and_then(|r| r.get("model")).and_then(Json::as_str) {
                    self.model = m.to_string();
                }
                emit(&format!(
                    r#"{{"type":"control_response","response":{{"subtype":"success","request_id":{},"response":{{}}}}}}"#,
                    json_escape(req_id),
                ));
            }
            "set_permission_mode" => {
                if let Some(m) = req.and_then(|r| r.get("mode")).and_then(Json::as_str) {
                    self.permission_mode = m.to_string();
                }
                emit(&format!(
                    r#"{{"type":"control_response","response":{{"subtype":"success","request_id":{},"response":{{}}}}}}"#,
                    json_escape(req_id),
                ));
            }
            "interrupt" => {
                emit(&format!(
                    r#"{{"type":"control_response","response":{{"subtype":"success","request_id":{},"response":{{}}}}}}"#,
                    json_escape(req_id),
                ));
            }
            other => {
                emit(&format!(
                    r#"{{"type":"control_response","response":{{"subtype":"error","request_id":{},"error":{}}}}}"#,
                    json_escape(req_id),
                    json_escape(&format!("unsupported control subtype: {other}")),
                ));
            }
        }
    }

    fn handle_user_prompt(&mut self, msg: &Json, lines: &mut io::Lines<io::StdinLock<'_>>) {
        self.emit_system_init_once();
        let prompt_text = extract_first_text(msg);

        if prompt_text.contains("scenario:stream") {
            self.run_stream_scenario();
        } else if prompt_text.contains("scenario:image") {
            self.run_image_scenario(msg);
        } else if prompt_text.contains("scenario:permission") {
            self.run_permission_scenario(lines);
        } else if prompt_text.contains("scenario:elicitation") {
            self.run_elicitation_scenario(lines);
        } else if prompt_text.contains("scenario:steer") {
            self.run_steer_scenario(lines);
        } else if prompt_text.contains("scenario:cancel") {
            self.run_cancel_scenario(lines);
        } else if prompt_text.contains("scenario:args") {
            self.run_args_scenario();
        } else if prompt_text.contains("scenario:crash") {
            eprintln!("simulated fatal crash");
            std::process::exit(9);
        } else {
            self.emit_simple_text_and_result(&format!("echo:{prompt_text}"));
        }
    }

    fn run_stream_scenario(&self) {
        let sid = json_escape(&self.session_id);
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"msg_1"}}}},"parent_tool_use_id":null,"uuid":"se-1","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"thinking","thinking":""}}}},"parent_tool_use_id":null,"uuid":"se-2","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"thinking_delta","thinking":"Planning steps..."}}}},"parent_tool_use_id":null,"uuid":"se-3","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_stop","index":0}},"parent_tool_use_id":null,"uuid":"se-4","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_start","index":1,"content_block":{{"type":"text","text":""}}}},"parent_tool_use_id":null,"uuid":"se-5","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":1,"delta":{{"type":"text_delta","text":"Hello "}}}},"parent_tool_use_id":null,"uuid":"se-6","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":1,"delta":{{"type":"text_delta","text":"world!"}}}},"parent_tool_use_id":null,"uuid":"se-7","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_stop","index":1}},"parent_tool_use_id":null,"uuid":"se-8","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_start","index":2,"content_block":{{"type":"tool_use","id":"toolu_todo_1","name":"TodoWrite","input":{{}}}}}},"parent_tool_use_id":null,"uuid":"se-9","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":2,"delta":{{"type":"input_json_delta","partial_json":"{{\"todos\":[]}}"}}}},"parent_tool_use_id":null,"uuid":"se-10","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_stop","index":2}},"parent_tool_use_id":null,"uuid":"se-11","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"thinking","thinking":"Planning steps..."}},{{"type":"text","text":"Hello world!"}},{{"type":"tool_use","id":"toolu_todo_1","name":"TodoWrite","input":{{"todos":[{{"content":"Write tests","status":"completed","priority":"high"}},{{"content":"Implement plugin","status":"in_progress","priority":"medium"}}]}}}}]}},"parent_tool_use_id":null,"uuid":"asst-1","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_todo_1","content":"Todos updated","is_error":false}}]}},"parent_tool_use_id":null,"uuid":"usr-tr-1","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"result","subtype":"success","duration_ms":250,"duration_api_ms":200,"is_error":false,"num_turns":1,"result":"Hello world!","stop_reason":"end_turn","total_cost_usd":0.0125,"usage":{{"input_tokens":120,"output_tokens":45,"cache_read_input_tokens":30}},"modelUsage":{{"claude-sonnet-4-6":{{"inputTokens":120,"outputTokens":45,"cacheReadInputTokens":30,"cacheCreationInputTokens":0,"webSearchRequests":0,"costUSD":0.0125,"contextWindow":200000,"maxOutputTokens":8192}}}},"permission_denials":[],"uuid":"res-1","session_id":{sid}}}"#
        ));
    }

    fn run_image_scenario(&self, msg: &Json) {
        let blocks = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Json::as_arr)
            .unwrap_or(&[]);
        let mut summary = String::from("no-image");
        for block in blocks {
            if block.get("type").and_then(Json::as_str) == Some("image") {
                let src = block.get("source");
                let stype = src
                    .and_then(|s| s.get("type"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let media = src
                    .and_then(|s| s.get("media_type"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let data = src
                    .and_then(|s| s.get("data"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                summary = format!("image:{stype}:{media}:{data}");
            }
        }
        let sid = json_escape(&self.session_id);
        emit(&format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":{}}}]}},"parent_tool_use_id":null,"uuid":"asst-img","session_id":{sid}}}"#,
            json_escape(&summary),
        ));
        emit(&format!(
            r#"{{"type":"result","subtype":"success","duration_ms":50,"duration_api_ms":40,"is_error":false,"num_turns":1,"result":{},"stop_reason":"end_turn","total_cost_usd":0.001,"usage":{{"input_tokens":10,"output_tokens":5}},"modelUsage":{{}},"permission_denials":[],"uuid":"res-img","session_id":{sid}}}"#,
            json_escape(&summary),
        ));
    }

    fn run_permission_scenario(&self, lines: &mut io::Lines<io::StdinLock<'_>>) {
        emit(
            r#"{"type":"control_request","request_id":"cli-perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hi"},"tool_use_id":"toolu_perm_1","title":"Run shell command"}}"#,
        );
        let Some(reply) = read_next_json(lines) else {
            return;
        };
        let resp = reply.get("response").and_then(|r| r.get("response"));
        let behavior = resp
            .and_then(|r| r.get("behavior"))
            .and_then(Json::as_str)
            .unwrap_or("missing");
        let cls = resp
            .and_then(|r| r.get("decisionClassification"))
            .and_then(Json::as_str)
            .unwrap_or("none");
        let text = if behavior == "allow" {
            let cmd = resp
                .and_then(|r| r.get("updatedInput"))
                .and_then(|u| u.get("command"))
                .and_then(Json::as_str)
                .unwrap_or("missing-input");
            format!("ALLOWED:{cmd}:{cls}")
        } else {
            let msg = resp
                .and_then(|r| r.get("message"))
                .and_then(Json::as_str)
                .unwrap_or("");
            let interrupt = resp
                .and_then(|r| r.get("interrupt"))
                .and_then(Json::as_bool)
                .unwrap_or(false);
            format!("DENIED:{msg}:interrupt={interrupt}:{cls}")
        };
        self.emit_simple_text_and_result(&text);
    }

    fn run_elicitation_scenario(&self, lines: &mut io::Lines<io::StdinLock<'_>>) {
        emit(
            r#"{"type":"control_request","request_id":"cli-elicit-1","request":{"subtype":"elicitation","mcp_server_name":"deploy-mcp","message":"Choose target environment","mode":"form","requested_schema":{"type":"object","required":["env"],"properties":{"env":{"type":"string","title":"Environment","enum":["staging","prod"],"default":"staging"},"dryRun":{"type":"boolean","title":"Dry Run"}}}}}"#,
        );
        let Some(reply) = read_next_json(lines) else {
            return;
        };
        let resp = reply.get("response").and_then(|r| r.get("response"));
        let action = resp
            .and_then(|r| r.get("action"))
            .and_then(Json::as_str)
            .unwrap_or("missing");
        let env_val = resp
            .and_then(|r| r.get("content"))
            .and_then(|c| c.get("env"))
            .and_then(Json::as_str)
            .unwrap_or("none");
        self.emit_simple_text_and_result(&format!("ELICIT:{action}:{env_val}"));
    }

    fn run_steer_scenario(&self, lines: &mut io::Lines<io::StdinLock<'_>>) {
        let sid = json_escape(&self.session_id);
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"waiting-for-steer"}}}} ,"parent_tool_use_id":null,"uuid":"se-st-1","session_id":{sid}}}"#
        ));
        let Some(next) = read_next_json(lines) else {
            return;
        };
        let priority = next.get("priority").and_then(Json::as_str).unwrap_or("none");
        let text = extract_first_text(&next);
        self.emit_simple_text_and_result(&format!("STEERED:{priority}:{text}"));
    }

    fn run_cancel_scenario(&mut self, lines: &mut io::Lines<io::StdinLock<'_>>) {
        let sid = json_escape(&self.session_id);
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"working-until-cancel"}}}},"parent_tool_use_id":null,"uuid":"se-cn-1","session_id":{sid}}}"#
        ));
        while let Some(next) = read_next_json(lines) {
            if next.get("type").and_then(Json::as_str) == Some("control_request") {
                let subtype = next
                    .get("request")
                    .and_then(|r| r.get("subtype"))
                    .and_then(Json::as_str);
                self.handle_control_request(&next);
                if subtype == Some("interrupt") {
                    emit(&format!(
                        r#"{{"type":"result","subtype":"error_during_execution","duration_ms":30,"duration_api_ms":10,"is_error":true,"num_turns":1,"stop_reason":"interrupted","total_cost_usd":0.0,"usage":{{"input_tokens":5,"output_tokens":2}},"modelUsage":{{}},"permission_denials":[],"errors":["Interrupted by user"],"uuid":"res-cn","session_id":{sid}}}"#
                    ));
                    return;
                }
            }
        }
    }

    fn run_args_scenario(&self) {
        let custom_env = env::var("MOCK_CUSTOM_ENV").unwrap_or_default();
        let summary = format!(
            "args={}|model={}|mode={}|append={}|env={}",
            self.args.join(" "),
            self.model,
            self.permission_mode,
            self.append_system_prompt,
            custom_env,
        );
        self.emit_simple_text_and_result(&summary);
    }

    fn emit_simple_text_and_result(&self, text: &str) {
        let sid = json_escape(&self.session_id);
        let escaped = json_escape(text);
        emit(&format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{escaped}}}}},"parent_tool_use_id":null,"uuid":"se-out","session_id":{sid}}}"#
        ));
        emit(&format!(
            r#"{{"type":"result","subtype":"success","duration_ms":20,"duration_api_ms":15,"is_error":false,"num_turns":1,"result":{escaped},"stop_reason":"end_turn","total_cost_usd":0.002,"usage":{{"input_tokens":15,"output_tokens":8}},"modelUsage":{{}},"permission_denials":[],"uuid":"res-out","session_id":{sid}}}"#
        ));
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let resume_id = extract_arg_value(&args, "--resume");
    let model = extract_arg_value(&args, "--model").unwrap_or_else(|| "claude-sonnet-4-6".into());
    let permission_mode =
        extract_arg_value(&args, "--permission-mode").unwrap_or_else(|| "default".into());
    let session_id = resume_id.unwrap_or_else(|| "claude-sess-001".into());
    let cli_version = env::var("MOCK_CLAUDE_VERSION").unwrap_or_else(|_| "2.1.332".into());

    let mut state = MockState {
        session_id,
        cli_version,
        args,
        model,
        permission_mode,
        append_system_prompt: String::new(),
        sent_init_system: false,
    };

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(msg) = read_next_json(&mut lines) {
        match msg.get("type").and_then(Json::as_str) {
            Some("control_request") => state.handle_control_request(&msg),
            Some("user") => state.handle_user_prompt(&msg, &mut lines),
            Some("keep_alive") => {}
            _ => {}
        }
    }
}
