//! Standalone zero-dependency mock Pi CLI for E2E integration tests.
//! Compiled on demand by integration tests via `rustc -D warnings` into a temp directory.
//! Never linked into or shipped with the production `eucli-plugin-pi` binary.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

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

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(o) => o.get(key),
            _ => None,
        }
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
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit(line: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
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

fn read_lf_json(reader: &mut impl BufRead) -> Option<Json> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            return None;
        }
        if buf.ends_with(b"\n") {
            buf.pop();
        }
        if buf.ends_with(b"\r") {
            buf.pop();
        }
        let line = String::from_utf8(buf.clone()).ok()?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parser = Parser::new(trimmed);
        match parser.parse_value() {
            Ok(v) => return Some(v),
            Err(err) => {
                emit(&format!(
                    r#"{{"type":"response","command":"parse","success":false,"error":{}}}"#,
                    json_escape(&format!("Failed to parse command: {err}")),
                ));
            }
        }
    }
}

#[derive(Clone)]
struct MockModel {
    provider: &'static str,
    id: &'static str,
    name: &'static str,
    reasoning: bool,
    images: bool,
    context_window: u64,
    max_tokens: u64,
}

const MODELS: &[MockModel] = &[
    MockModel {
        provider: "huggingface",
        id: "moonshotai/Kimi-K2.7-Code",
        name: "Kimi K2.7 Code",
        reasoning: true,
        images: true,
        context_window: 262_144,
        max_tokens: 65_536,
    },
    MockModel {
        provider: "anthropic",
        id: "claude-sonnet-4-6",
        name: "Claude Sonnet 4.6",
        reasoning: true,
        images: true,
        context_window: 200_000,
        max_tokens: 16_384,
    },
    MockModel {
        provider: "openai",
        id: "gpt-4o-mini",
        name: "GPT-4o Mini",
        reasoning: false,
        images: true,
        context_window: 128_000,
        max_tokens: 16_384,
    },
];

fn model_json(m: &MockModel) -> String {
    let inputs = if m.images {
        r#"["text","image"]"#
    } else {
        r#"["text"]"#
    };
    format!(
        r#"{{"id":{},"name":{},"api":"openai-completions","provider":{},"reasoning":{},"input":{inputs},"contextWindow":{},"maxTokens":{}}}"#,
        json_escape(m.id),
        json_escape(m.name),
        json_escape(m.provider),
        m.reasoning,
        m.context_window,
        m.max_tokens,
    )
}

fn find_model(provider: Option<&str>, model_spec: &str) -> Option<&'static MockModel> {
    if let Some((prov, id)) = model_spec.split_once('/')
        && let Some(found) = MODELS.iter().find(|m| m.provider == prov && m.id == id)
    {
        return Some(found);
    }
    if let Some(prov) = provider
        && let Some(found) = MODELS
            .iter()
            .find(|m| m.provider == prov && m.id == model_spec)
    {
        return Some(found);
    }
    MODELS.iter().find(|m| m.id == model_spec)
}

struct MockPiState {
    args: Vec<String>,
    session_file: Option<PathBuf>,
    session_id: String,
    model: &'static MockModel,
    thinking_level: String,
    steering_mode: String,
    history_messages: Vec<String>,
    emitted_startup_noise: bool,
}

impl MockPiState {
    fn from_args(args: Vec<String>) -> Self {
        let no_session = args.iter().any(|a| a == "--no-session");
        let session_arg = extract_arg_value(&args, "--session");
        let session_dir = extract_arg_value(&args, "--session-dir");
        let session_file = if no_session {
            None
        } else if let Some(path) = session_arg {
            Some(PathBuf::from(path))
        } else if let Some(dir) = session_dir {
            Some(PathBuf::from(dir).join("default-mock-session.jsonl"))
        } else {
            None
        };

        let mut history_messages = Vec::new();
        let mut session_id = "pi-sess-001".to_string();
        if let Some(path) = &session_file
            && path.is_file()
            && let Ok(raw) = fs::read_to_string(path)
        {
            for line in raw.lines() {
                if let Ok(val) = Parser::new(line).parse_value() {
                    match val.get("type").and_then(Json::as_str) {
                        Some("session") => {
                            if let Some(id) = val.get("id").and_then(Json::as_str) {
                                session_id = id.to_string();
                            }
                        }
                        Some("message") => {
                            if let Some(msg) = val.get("message")
                                && msg.get("role").and_then(Json::as_str) == Some("user")
                                && let Some(text) = msg.get("content").and_then(Json::as_str)
                            {
                                history_messages.push(text.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let provider_arg = extract_arg_value(&args, "--provider");
        let model_arg = extract_arg_value(&args, "--model");
        let model = model_arg
            .as_deref()
            .and_then(|spec| find_model(provider_arg.as_deref(), spec))
            .unwrap_or(&MODELS[0]);
        let thinking_level =
            extract_arg_value(&args, "--thinking").unwrap_or_else(|| "medium".into());

        Self {
            args,
            session_file,
            session_id,
            model,
            thinking_level,
            steering_mode: "one-at-a-time".into(),
            history_messages,
            emitted_startup_noise: false,
        }
    }

    fn persist_user_message(&mut self, text: &str) {
        self.history_messages.push(text.to_string());
        let Some(path) = &self.session_file else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let needs_header = !path.exists();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            if needs_header {
                let _ = writeln!(
                    f,
                    r#"{{"type":"session","version":3,"id":{},"timestamp":"2026-01-01T00:00:00.000Z","cwd":"."}}"#,
                    json_escape(&self.session_id),
                );
            }
            let _ = writeln!(
                f,
                r#"{{"type":"message","id":"m{}","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{{"role":"user","content":{},"timestamp":1767225601000}}}}"#,
                self.history_messages.len(),
                json_escape(text),
            );
        }
    }

    fn emit_startup_noise_once(&mut self) {
        if self.emitted_startup_noise {
            return;
        }
        self.emitted_startup_noise = true;
        if !self.args.iter().any(|a| a == "--no-extensions") {
            emit(
                r#"{"type":"extension_ui_request","id":"noise-1","method":"setStatus","statusKey":"pi-roles","statusText":"ready"}"#,
            );
            emit(
                r#"{"type":"extension_ui_request","id":"noise-2","method":"setWidget","widgetKey":"powerline-top","widgetLines":["bar"]}"#,
            );
        }
    }

    fn handle_command(&mut self, cmd: &Json, stdin: &mut impl BufRead) {
        let id = cmd.get("id").and_then(Json::as_str);
        let cmd_type = cmd.get("type").and_then(Json::as_str).unwrap_or("");
        self.emit_startup_noise_once();

        match cmd_type {
            "get_state" => self.handle_get_state(id),
            "get_available_models" => self.handle_get_available_models(id),
            "get_available_thinking_levels" => self.handle_get_thinking_levels(id),
            "get_commands" => self.handle_get_commands(id),
            "set_model" => self.handle_set_model(id, cmd),
            "set_thinking_level" => self.handle_set_thinking_level(id, cmd),
            "set_steering_mode" => self.handle_set_steering_mode(id, cmd),
            "prompt" => self.handle_prompt(id, cmd, stdin),
            "abort" => emit_ok(id, "abort", None),
            "steer" | "follow_up" => emit_ok(id, cmd_type, Some(r#"{"disposition":"queued"}"#)),
            other => emit_err(id, other, &format!("unsupported command: {other}")),
        }
    }

    fn handle_get_state(&self, id: Option<&str>) {
        let sf = self
            .session_file
            .as_ref()
            .map(|p| format!(r#","sessionFile":{}"#, json_escape(&p.to_string_lossy())))
            .unwrap_or_default();
        let data = format!(
            r#"{{"model":{},"thinkingLevel":{},"isStreaming":false,"isCompacting":false,"steeringMode":{},"followUpMode":"one-at-a-time"{sf},"sessionId":{},"autoCompactionEnabled":true,"messageCount":{},"pendingMessageCount":0}}"#,
            model_json(self.model),
            json_escape(&self.thinking_level),
            json_escape(&self.steering_mode),
            json_escape(&self.session_id),
            self.history_messages.len(),
        );
        emit_ok(id, "get_state", Some(&data));
    }

    fn handle_get_available_models(&self, id: Option<&str>) {
        let items: Vec<String> = MODELS.iter().map(model_json).collect();
        emit_ok(
            id,
            "get_available_models",
            Some(&format!(r#"{{"models":[{}]}}"#, items.join(","))),
        );
    }

    fn handle_get_thinking_levels(&self, id: Option<&str>) {
        let levels = if self.model.reasoning {
            r#"["off","minimal","low","medium","high","xhigh","max"]"#
        } else {
            r#"["off"]"#
        };
        emit_ok(
            id,
            "get_available_thinking_levels",
            Some(&format!(r#"{{"levels":{levels}}}"#)),
        );
    }

    fn handle_get_commands(&self, id: Option<&str>) {
        emit_ok(
            id,
            "get_commands",
            Some(
                r#"{"commands":[{"name":"review","description":"Review changes","source":"extension"}]}"#,
            ),
        );
    }

    fn handle_set_model(&mut self, id: Option<&str>, cmd: &Json) {
        let provider = cmd.get("provider").and_then(Json::as_str).unwrap_or("");
        let model_id = cmd.get("modelId").and_then(Json::as_str).unwrap_or("");
        if let Some(found) = MODELS
            .iter()
            .find(|m| m.provider == provider && m.id == model_id)
        {
            self.model = found;
            emit_ok(id, "set_model", Some(&model_json(found)));
        } else {
            emit_err(
                id,
                "set_model",
                &format!("Model not found: {provider}/{model_id}"),
            );
        }
    }

    fn handle_set_thinking_level(&mut self, id: Option<&str>, cmd: &Json) {
        let level = cmd.get("level").and_then(Json::as_str).unwrap_or("");
        if matches!(
            level,
            "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            self.thinking_level = level.to_string();
            emit(&format!(
                r#"{{"type":"thinking_level_changed","level":{}}}"#,
                json_escape(level)
            ));
            emit_ok(id, "set_thinking_level", None);
        } else {
            emit_err(
                id,
                "set_thinking_level",
                &format!("Invalid thinking level: {level}"),
            );
        }
    }

    fn handle_set_steering_mode(&mut self, id: Option<&str>, cmd: &Json) {
        let mode = cmd.get("mode").and_then(Json::as_str).unwrap_or("");
        if matches!(mode, "one-at-a-time" | "all") {
            self.steering_mode = mode.to_string();
            emit_ok(id, "set_steering_mode", None);
        } else {
            emit_err(
                id,
                "set_steering_mode",
                &format!("Invalid steering mode: {mode}"),
            );
        }
    }

    fn handle_prompt(&mut self, id: Option<&str>, cmd: &Json, stdin: &mut impl BufRead) {
        let message = cmd.get("message").and_then(Json::as_str).unwrap_or("");
        if message.contains("scenario:handled") {
            emit_ok(id, "prompt", Some(r#"{"disposition":"handled"}"#));
            return;
        }
        emit_ok(id, "prompt", Some(r#"{"disposition":"started"}"#));

        if message.contains("scenario:stream") {
            self.run_stream_scenario();
        } else if message.contains("scenario:image") {
            self.run_image_scenario(cmd);
        } else if message.contains("scenario:confirm") {
            self.run_confirm_scenario(stdin);
        } else if message.contains("scenario:select") {
            self.run_select_scenario(stdin);
        } else if message.contains("scenario:input") {
            self.run_input_scenario(stdin);
        } else if message.contains("scenario:editor") {
            self.run_editor_scenario(stdin);
        } else if message.contains("scenario:notify") {
            self.run_notify_scenario();
        } else if message.contains("scenario:steer") {
            self.run_steer_scenario(stdin);
        } else if message.contains("scenario:cancel") {
            self.run_cancel_scenario(stdin);
        } else if message.contains("scenario:args") {
            self.run_args_scenario();
        } else if message.contains("scenario:history") {
            let summary = format!(
                "history_count={}|items={}",
                self.history_messages.len(),
                self.history_messages.join(",")
            );
            self.emit_simple_turn(&summary);
        } else if message.contains("scenario:crash") {
            eprintln!("simulated pi fatal crash");
            std::process::exit(9);
        } else {
            self.persist_user_message(message);
            self.emit_simple_turn(&format!("echo:{message}"));
        }
    }

    fn run_stream_scenario(&self) {
        emit(r#"{"type":"agent_start"}"#);
        emit(r#"{"type":"turn_start"}"#);
        emit(r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#);
        emit(
            r#"{"type":"message_update","usage":{"input":100,"output":5,"cacheRead":20,"cacheWrite":0,"totalTokens":125},"assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"Thinking carefully..."}}"#,
        );
        emit(
            "{\"type\":\"message_update\",\"usage\":{\"input\":100,\"output\":10,\"cacheRead\":20,\"cacheWrite\":0,\"totalTokens\":130},\"assistantMessageEvent\":{\"type\":\"text_delta\",\"contentIndex\":1,\"delta\":\"Hello \u{2028}world\u{2029}!\"}}",
        );
        emit(
            r#"{"type":"tool_execution_start","toolCallId":"call_1","toolName":"bash","args":{"command":"echo hi"}}"#,
        );
        emit(
            r#"{"type":"tool_execution_update","toolCallId":"call_1","toolName":"bash","args":{"command":"echo hi"},"partialResult":{"content":[{"type":"text","text":"line1\n"}]}}"#,
        );
        emit(
            r#"{"type":"tool_execution_update","toolCallId":"call_1","toolName":"bash","args":{"command":"echo hi"},"partialResult":{"content":[{"type":"text","text":"line1\nline2\n"}]}}"#,
        );
        emit(
            r#"{"type":"tool_execution_end","toolCallId":"call_1","toolName":"bash","result":{"content":[{"type":"text","text":"line1\nline2\n"}]},"isError":false,"durationMs":42}"#,
        );
        emit(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hello \u2028world\u2029!"}],"stopReason":"stop","usage":{"input":120,"output":45,"cacheRead":30,"cacheWrite":5,"totalTokens":200,"cost":{"input":0.01,"output":0.02,"cacheRead":0.002,"cacheWrite":0.001,"total":0.033}}}}"#,
        );
        emit(
            r#"{"type":"turn_end","message":{"role":"assistant","content":[]},"toolResults":[]}"#,
        );
        emit(r#"{"type":"agent_end","messages":[],"willRetry":false}"#);
        emit(r#"{"type":"agent_settled","aborted":false}"#);
    }

    fn run_image_scenario(&self, cmd: &Json) {
        let mut summary = String::from("no-image");
        if let Some(images) = cmd.get("images").and_then(Json::as_arr)
            && let Some(first) = images.first()
        {
            let kind = first.get("type").and_then(Json::as_str).unwrap_or("");
            let mime = first.get("mimeType").and_then(Json::as_str).unwrap_or("");
            let data = first.get("data").and_then(Json::as_str).unwrap_or("");
            summary = format!("image:{kind}:{mime}:{data}");
        }
        self.emit_simple_turn(&summary);
    }

    fn run_confirm_scenario(&self, stdin: &mut impl BufRead) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"extension_ui_request","id":"ui-confirm-1","method":"confirm","title":"Delete file?","message":"Remove temp.txt","timeout":5000}"#,
        );
        let Some(reply) = read_lf_json(stdin) else {
            return;
        };
        let status = if reply.get("cancelled").and_then(Json::as_bool) == Some(true) {
            "cancelled"
        } else if reply.get("confirmed").and_then(Json::as_bool) == Some(true) {
            "true"
        } else {
            "false"
        };
        self.emit_simple_turn(&format!("CONFIRMED:{status}"));
    }

    fn run_select_scenario(&self, stdin: &mut impl BufRead) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"extension_ui_request","id":"ui-select-1","method":"select","title":"Pick target","options":["staging","prod"]}"#,
        );
        let Some(reply) = read_lf_json(stdin) else {
            return;
        };
        let out = if reply.get("cancelled").and_then(Json::as_bool) == Some(true) {
            "cancelled".to_string()
        } else {
            reply
                .get("value")
                .and_then(Json::as_str)
                .unwrap_or("missing")
                .to_string()
        };
        self.emit_simple_turn(&format!("SELECTED:{out}"));
    }

    fn run_input_scenario(&self, stdin: &mut impl BufRead) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"extension_ui_request","id":"ui-input-1","method":"input","title":"Release tag","placeholder":"v1.0.0"}"#,
        );
        let Some(reply) = read_lf_json(stdin) else {
            return;
        };
        let out = if reply.get("cancelled").and_then(Json::as_bool) == Some(true) {
            "cancelled".to_string()
        } else {
            reply
                .get("value")
                .and_then(Json::as_str)
                .unwrap_or("missing")
                .to_string()
        };
        self.emit_simple_turn(&format!("INPUT:{out}"));
    }

    fn run_editor_scenario(&self, stdin: &mut impl BufRead) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"extension_ui_request","id":"ui-editor-1","method":"editor","title":"Commit message","prefill":"feat: initial"}"#,
        );
        let Some(reply) = read_lf_json(stdin) else {
            return;
        };
        let out = if reply.get("cancelled").and_then(Json::as_bool) == Some(true) {
            "cancelled".to_string()
        } else {
            reply
                .get("value")
                .and_then(Json::as_str)
                .unwrap_or("missing")
                .to_string()
        };
        self.emit_simple_turn(&format!("EDITOR:{out}"));
    }

    fn run_notify_scenario(&self) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"extension_ui_request","id":"ui-notify-1","method":"notify","message":"Watch out","notifyType":"warning"}"#,
        );
        self.emit_simple_turn("NOTIFIED");
    }

    fn run_steer_scenario(&self, stdin: &mut impl BufRead) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"message_update","usage":{"input":10,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":12},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"waiting-for-steer"}}"#,
        );
        let Some(next) = read_lf_json(stdin) else {
            return;
        };
        let req_id = next.get("id").and_then(Json::as_str);
        let kind = next.get("type").and_then(Json::as_str).unwrap_or("");
        let msg = next.get("message").and_then(Json::as_str).unwrap_or("");
        emit_ok(req_id, kind, Some(r#"{"disposition":"queued"}"#));
        self.emit_simple_turn(&format!("STEERED:{kind}:{msg}"));
    }

    fn run_cancel_scenario(&self, stdin: &mut impl BufRead) {
        emit(r#"{"type":"agent_start"}"#);
        emit(
            r#"{"type":"message_update","usage":{"input":10,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":12},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"working-until-cancel"}}"#,
        );
        while let Some(next) = read_lf_json(stdin) {
            let req_id = next.get("id").and_then(Json::as_str);
            if next.get("type").and_then(Json::as_str) == Some("abort") {
                emit_ok(req_id, "abort", None);
                emit(r#"{"type":"agent_end","messages":[],"willRetry":false}"#);
                emit(r#"{"type":"agent_settled","aborted":true}"#);
                return;
            }
        }
    }

    fn run_args_scenario(&self) {
        let custom_env = env::var("MOCK_CUSTOM_ENV").unwrap_or_default();
        let summary = format!(
            "args={}|model={}/{}|thinking={}|steering={}|env={}",
            self.args.join(" "),
            self.model.provider,
            self.model.id,
            self.thinking_level,
            self.steering_mode,
            custom_env,
        );
        self.emit_simple_turn(&summary);
    }

    fn emit_simple_turn(&self, text: &str) {
        emit(r#"{"type":"turn_start"}"#);
        emit(&format!(
            r#"{{"type":"message_update","usage":{{"input":15,"output":8,"cacheRead":0,"cacheWrite":0,"totalTokens":23}},"assistantMessageEvent":{{"type":"text_delta","contentIndex":0,"delta":{}}}}}"#,
            json_escape(text),
        ));
        emit(&format!(
            r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":{}}}],"stopReason":"stop","usage":{{"input":15,"output":8,"cacheRead":0,"cacheWrite":0,"totalTokens":23,"cost":{{"total":0.002}}}}}}}}"#,
            json_escape(text),
        ));
        emit(r#"{"type":"agent_end","messages":[],"willRetry":false}"#);
        emit(r#"{"type":"agent_settled","aborted":false}"#);
    }
}

fn emit_ok(id: Option<&str>, command: &str, data_json: Option<&str>) {
    let id_field = id
        .map(|v| format!(r#""id":{},"#, json_escape(v)))
        .unwrap_or_default();
    let data_field = data_json
        .map(|d| format!(r#","data":{d}"#))
        .unwrap_or_default();
    emit(&format!(
        r#"{{{id_field}"type":"response","command":{},"success":true{data_field}}}"#,
        json_escape(command),
    ));
}

fn emit_err(id: Option<&str>, command: &str, error: &str) {
    let id_field = id
        .map(|v| format!(r#""id":{},"#, json_escape(v)))
        .unwrap_or_default();
    emit(&format!(
        r#"{{{id_field}"type":"response","command":{},"success":false,"error":{}}}"#,
        json_escape(command),
        json_escape(error),
    ));
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-v") {
        let ver = env::var("MOCK_PI_VERSION").unwrap_or_else(|_| "1.12.0".into());
        println!("{ver}");
        return;
    }
    if args.iter().any(|a| a == "--list-models") {
        println!(
            "provider     model                                   context  max-out  thinking  images"
        );
        for m in MODELS {
            println!(
                "{:<12} {:<39} {:<8} {:<8} {:<9} {}",
                m.provider,
                m.id,
                "200K",
                "16K",
                if m.reasoning { "yes" } else { "no" },
                if m.images { "yes" } else { "no" }
            );
        }
        return;
    }
    if env::var("MOCK_PI_RPC_FAIL").ok().as_deref() == Some("1") {
        eprintln!("mock rpc disabled");
        std::process::exit(3);
    }

    let mut state = MockPiState::from_args(args);
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    while let Some(cmd) = read_lf_json(&mut reader) {
        state.handle_command(&cmd, &mut reader);
    }
}
