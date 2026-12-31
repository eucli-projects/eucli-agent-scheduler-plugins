use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::time::Duration;

use eucli_plugin_codex::protocol::{
    HostEnvelope, HostMessage, PluginEnvelope, PluginMessage, SessionOpenMode, WireContentBlock,
    WireEventBody, WireManagedProcess, WireManagedProcessKind, decode_plugin_line,
    encode_host_line,
};
use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const PLUGIN_BIN: &str = env!("CARGO_BIN_EXE_eucli-plugin-codex");
const MOCK_CODEX_BIN: &str = env!("CARGO_BIN_EXE_mock-codex-app-server");
const IO_TIMEOUT: Duration = Duration::from_secs(15);

struct StrictHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    latest_processes: Vec<WireManagedProcess>,
}

impl StrictHarness {
    async fn spawn() -> Self {
        let mut child = Command::new(PLUGIN_BIN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn eucli-plugin-codex");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            latest_processes: Vec::new(),
        }
    }

    async fn send(&mut self, msg: HostMessage) {
        let line = encode_host_line(&HostEnvelope::new(msg)).expect("encode host line");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("write stdin");
        self.stdin.flush().await.expect("flush stdin");
    }

    async fn recv_raw(&mut self) -> PluginMessage {
        let mut line = String::new();
        let n = tokio::time::timeout(IO_TIMEOUT, self.stdout.read_line(&mut line))
            .await
            .expect("timeout waiting for plugin output")
            .expect("read plugin stdout");
        assert!(n > 0, "plugin stdout closed unexpectedly");
        let env: PluginEnvelope = decode_plugin_line(&line).expect("decode plugin envelope");
        if let PluginMessage::ProcessesUpdated { processes } = &env.message {
            self.latest_processes = processes.clone();
        }
        env.message
    }

    async fn hello(&mut self, data_dir: &str) {
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "codex".into(),
            host_version: "0.2.0".into(),
            data_directory: data_dir.into(),
            plugin_config: BTreeMap::from([("command".into(), json!(MOCK_CODEX_BIN))]),
        })
        .await;
        match self.recv_raw().await {
            PluginMessage::Ready { .. } => {}
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    async fn open_session(
        &mut self,
        req_id: &str,
        session_id: &str,
        cwd: &str,
        env: BTreeMap<String, String>,
    ) -> String {
        self.send(HostMessage::SessionOpen {
            request_id: req_id.into(),
            session_id: session_id.into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: cwd.into(),
            options: BTreeMap::new(),
            env,
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
        loop {
            match self.recv_raw().await {
                PluginMessage::ProcessesUpdated { .. } => {}
                PluginMessage::SessionOpened {
                    request_id,
                    session_id: sid,
                    external_session_id,
                    error,
                    ..
                } if request_id == req_id => {
                    assert_eq!(sid, session_id);
                    assert_eq!(error, None);
                    return external_session_id.expect("thread id");
                }
                other => panic!("unexpected during open_session({session_id}): {other:?}"),
            }
        }
    }

    async fn stop_and_wait(mut self) {
        self.send(HostMessage::Stop {
            request_id: "stop-1".into(),
        })
        .await;
        loop {
            match self.recv_raw().await {
                PluginMessage::Stopped { request_id } if request_id == "stop-1" => break,
                PluginMessage::ProcessesUpdated { .. }
                | PluginMessage::Event { .. }
                | PluginMessage::SessionClosed { .. } => {}
                other => panic!("unexpected during stop: {other:?}"),
            }
        }
        let status = tokio::time::timeout(IO_TIMEOUT, self.child.wait())
            .await
            .expect("timeout waiting plugin exit")
            .expect("wait plugin");
        assert!(status.success(), "plugin exited non-zero: {status}");
    }
}

#[tokio::test]
async fn shared_pool_multiplexes_threads_approvals_detach_and_process_stop() {
    let data_dir = tempdir().expect("data dir");
    let cwd_a = tempdir().expect("cwd a");
    let cwd_b = tempdir().expect("cwd b");
    let cwd_c = tempdir().expect("cwd c");
    let cwd_a_str = cwd_a.path().display().to_string();
    let cwd_b_str = cwd_b.path().display().to_string();
    let cwd_c_str = cwd_c.path().display().to_string();

    let mut h = StrictHarness::spawn().await;
    h.hello(&data_dir.path().to_string_lossy()).await;

    // 1. Open 3 concurrent sessions with distinct cwds -> EXACTLY ONE shared codex app-server.
    for (req, sid, cwd) in [
        ("open-a", "sess-a", &cwd_a_str),
        ("open-b", "sess-b", &cwd_b_str),
        ("open-c", "sess-c", &cwd_c_str),
    ] {
        h.send(HostMessage::SessionOpen {
            request_id: req.into(),
            session_id: sid.into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: cwd.clone(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
    }

    let mut opened = HashMap::new();
    while opened.len() < 3 {
        match h.recv_raw().await {
            PluginMessage::ProcessesUpdated { .. } => {}
            PluginMessage::SessionOpened {
                session_id,
                external_session_id,
                error,
                ..
            } => {
                assert_eq!(error, None);
                opened.insert(session_id, external_session_id.expect("thread id"));
            }
            other => panic!("unexpected during concurrent open: {other:?}"),
        }
    }
    assert_eq!(opened.len(), 3);
    assert_ne!(opened["sess-a"], opened["sess-b"]);
    assert_ne!(opened["sess-b"], opened["sess-c"]);

    assert_eq!(h.latest_processes.len(), 1);
    let shared = &h.latest_processes[0];
    assert_eq!(shared.process_id, "shared:default");
    assert_eq!(shared.kind, WireManagedProcessKind::Shared);
    let shared_pid = shared.pid.expect("shared codex PID");
    assert!(shared_pid > 0);
    assert!(
        shared.command.contains("app-server"),
        "command={}",
        shared.command
    );
    assert!(shared.started_at.ends_with('Z'));
    assert_eq!(
        shared.session_ids,
        vec![
            "sess-a".to_string(),
            "sess-b".to_string(),
            "sess-c".to_string(),
        ]
    );

    // Multiplex overlapping approval request on sess-a while sess-b and sess-c run info turns!
    h.send(HostMessage::Prompt {
        request_id: "p-a".into(),
        session_id: "sess-a".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:APPROVAL_CMD".into(),
        }],
    })
    .await;
    let perm_id = match h.recv_raw().await {
        PluginMessage::PermissionRequest {
            request_id,
            session_id,
            ..
        } => {
            assert_eq!(session_id, "sess-a");
            request_id
        }
        other => panic!("expected PermissionRequest for sess-a, got {other:?}"),
    };

    h.send(HostMessage::Prompt {
        request_id: "p-b".into(),
        session_id: "sess-b".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:SESSION_INFO".into(),
        }],
    })
    .await;
    h.send(HostMessage::Prompt {
        request_id: "p-c".into(),
        session_id: "sess-c".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:SESSION_INFO".into(),
        }],
    })
    .await;

    let mut texts: HashMap<String, String> = HashMap::new();
    let mut done = 0usize;
    while done < 2 {
        match h.recv_raw().await {
            PluginMessage::Event {
                session_id,
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                texts.entry(session_id).or_default().push_str(&text);
            }
            PluginMessage::TurnCompleted {
                stop_reason, error, ..
            } => {
                assert_eq!(error, None);
                assert_eq!(stop_reason, "end_turn");
                done += 1;
            }
            other => panic!("unexpected during concurrent info turns: {other:?}"),
        }
    }
    assert!(texts["sess-b"].contains(&format!("pid={shared_pid}|")));
    assert!(texts["sess-b"].contains(&format!("cwd={cwd_b_str}")));
    assert!(texts["sess-c"].contains(&format!("pid={shared_pid}|")));
    assert!(texts["sess-c"].contains(&format!("cwd={cwd_c_str}")));

    // Approve sess-a -> completes cleanly without affecting sess-b/sess-c!
    h.send(HostMessage::PermissionResponse {
        request_id: perm_id,
        session_id: "sess-a".into(),
        allow: true,
        option_id: Some("accept".into()),
        reason: None,
    })
    .await;
    loop {
        match h.recv_raw().await {
            PluginMessage::Event {
                session_id,
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                assert_eq!(session_id, "sess-a");
                texts.entry(session_id).or_default().push_str(&text);
            }
            PluginMessage::TurnCompleted {
                session_id, error, ..
            } => {
                assert_eq!(session_id, "sess-a");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected finishing sess-a: {other:?}"),
        }
    }
    assert_eq!(texts["sess-a"], "cmd_decision=accept");

    // 2. Close sess-b -> detaches thread while keeping shared:default alive with same PID!
    h.send(HostMessage::SessionClose {
        request_id: "close-b".into(),
        session_id: "sess-b".into(),
        reason: "done".into(),
    })
    .await;
    loop {
        match h.recv_raw().await {
            PluginMessage::ProcessesUpdated { .. } => {}
            PluginMessage::SessionClosed {
                request_id,
                session_id,
                error,
            } if request_id == "close-b" => {
                assert_eq!(session_id, "sess-b");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected on close-b: {other:?}"),
        }
    }
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].pid, Some(shared_pid));
    assert_eq!(
        h.latest_processes[0].session_ids,
        vec!["sess-a".to_string(), "sess-c".to_string()]
    );

    // 3. ProcessStop kills shared:default, closes remaining sessions, clears processes_updated.
    h.send(HostMessage::ProcessStop {
        request_id: "pstop-1".into(),
        process_id: "shared:default".into(),
        reason: Some("restart".into()),
    })
    .await;
    let mut closed = Vec::new();
    loop {
        match h.recv_raw().await {
            PluginMessage::SessionClosed {
                session_id, error, ..
            } => {
                assert_eq!(error, None);
                closed.push(session_id);
            }
            PluginMessage::ProcessesUpdated { .. } => {}
            PluginMessage::ProcessStopped {
                request_id,
                process_id,
                stopped,
                error,
            } => {
                assert_eq!(request_id, "pstop-1");
                assert_eq!(process_id, "shared:default");
                assert!(stopped);
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during process_stop: {other:?}"),
        }
    }
    closed.sort();
    assert_eq!(closed, vec!["sess-a".to_string(), "sess-c".to_string()]);
    assert!(h.latest_processes.is_empty());

    // Idempotent second stop
    h.send(HostMessage::ProcessStop {
        request_id: "pstop-2".into(),
        process_id: "shared:default".into(),
        reason: None,
    })
    .await;
    assert_eq!(
        h.recv_raw().await,
        PluginMessage::ProcessStopped {
            request_id: "pstop-2".into(),
            process_id: "shared:default".into(),
            stopped: false,
            error: None,
        }
    );

    // Subsequent open spawns fresh shared:default with a NEW PID!
    let _ = h
        .open_session("open-fresh", "sess-fresh", &cwd_a_str, BTreeMap::new())
        .await;
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "shared:default");
    assert_ne!(h.latest_processes[0].pid, Some(shared_pid));

    h.stop_and_wait().await;
}

#[tokio::test]
async fn isolated_env_session_and_shared_crash_fanout_and_respawn() {
    let data_dir = tempdir().expect("data dir");
    let cwd = tempdir().expect("cwd");
    let cwd_str = cwd.path().display().to_string();

    let mut h = StrictHarness::spawn().await;
    h.hello(&data_dir.path().to_string_lossy()).await;

    let _ = h
        .open_session("o-s1", "s1", &cwd_str, BTreeMap::new())
        .await;
    let _ = h
        .open_session("o-s2", "s2", &cwd_str, BTreeMap::new())
        .await;
    let _ = h
        .open_session(
            "o-iso",
            "s-iso",
            &cwd_str,
            BTreeMap::from([("CUSTOM_ISOLATED_ENV".into(), "1".into())]),
        )
        .await;

    assert_eq!(h.latest_processes.len(), 2);
    let shared_pid = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "shared:default")
        .expect("shared:default")
        .pid
        .expect("shared pid");
    let iso = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "session:s-iso")
        .expect("session:s-iso");
    assert_eq!(iso.kind, WireManagedProcessKind::Session);
    assert_ne!(iso.pid, Some(shared_pid));

    // Crash shared:default -> fans out SessionClosed(error) to s1 and s2, leaves s-iso alive!
    h.send(HostMessage::Prompt {
        request_id: "p-crash".into(),
        session_id: "s1".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "SCENARIO:CRASH".into(),
        }],
    })
    .await;
    let mut crash_closed = HashMap::new();
    while crash_closed.len() < 2
        || h.latest_processes
            .iter()
            .any(|p| p.process_id == "shared:default")
    {
        match h.recv_raw().await {
            PluginMessage::SessionClosed {
                session_id, error, ..
            } => {
                assert!(error.is_some());
                crash_closed.insert(session_id, error);
            }
            PluginMessage::ProcessesUpdated { .. }
            | PluginMessage::TurnCompleted { .. }
            | PluginMessage::Event { .. } => {}
            other => panic!("unexpected during crash fanout: {other:?}"),
        }
    }
    assert!(crash_closed.contains_key("s1"));
    assert!(crash_closed.contains_key("s2"));
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "session:s-iso");

    // Reopening spawns a fresh shared:default with a new PID!
    let _ = h
        .open_session("o-reopen", "s3", &cwd_str, BTreeMap::new())
        .await;
    let fresh_shared = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "shared:default")
        .expect("respawned shared:default");
    assert_ne!(fresh_shared.pid, Some(shared_pid));

    h.stop_and_wait().await;
}
