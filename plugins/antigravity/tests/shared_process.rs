use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use eucli_plugin_antigravity::protocol::{
    HostEnvelope, HostMessage, PluginEnvelope, PluginMessage, SessionOpenMode, WireContentBlock,
    WireEventBody, WireManagedProcess, WireManagedProcessKind, decode_plugin_line,
    encode_host_line,
};

const IO_TIMEOUT: Duration = Duration::from_secs(15);

fn plugin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_eucli-plugin-antigravity"))
}

fn mock_agy_bin() -> String {
    env!("CARGO_BIN_EXE_mock-agy").to_string()
}

struct StrictHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    latest_processes: Vec<WireManagedProcess>,
    process_snapshots: Vec<Vec<WireManagedProcess>>,
}

impl StrictHarness {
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
            latest_processes: Vec::new(),
            process_snapshots: Vec::new(),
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

    async fn recv_raw(&mut self) -> PluginMessage {
        let mut buf = String::new();
        let n = tokio::time::timeout(IO_TIMEOUT, self.stdout.read_line(&mut buf))
            .await
            .expect("timed out waiting for plugin message")
            .expect("read plugin stdout");
        assert!(n > 0, "plugin stdout reached EOF unexpectedly");
        let env: PluginEnvelope = decode_plugin_line(&buf).expect("decode plugin envelope");
        if let PluginMessage::ProcessesUpdated { processes } = &env.message {
            self.latest_processes = processes.clone();
            self.process_snapshots.push(processes.clone());
        }
        env.message
    }

    async fn handshake(&mut self, extra: BTreeMap<String, Value>) {
        let mut cfg = extra;
        cfg.insert("command".into(), json!(mock_agy_bin()));
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "antigravity".into(),
            host_version: "0.2.0".into(),
            data_directory: tempdir().unwrap().path().display().to_string(),
            plugin_config: cfg,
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
        options: BTreeMap<String, Value>,
        env: BTreeMap<String, String>,
    ) -> String {
        self.send(HostMessage::SessionOpen {
            request_id: req_id.into(),
            session_id: session_id.into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: cwd.into(),
            options,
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
                    assert_eq!(error, None, "session_open failed unexpectedly");
                    return external_session_id.expect("external_session_id");
                }
                other => panic!("unexpected msg while opening {session_id}: {other:?}"),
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
                other => panic!("unexpected message during stop: {other:?}"),
            }
        }
        let status = tokio::time::timeout(IO_TIMEOUT, self.child.wait())
            .await
            .expect("plugin exit timeout")
            .expect("wait plugin");
        assert!(status.success(), "plugin exited non-zero: {status}");
    }
}

#[tokio::test]
async fn shared_pool_multiplexes_concurrent_sessions_detach_and_process_stop() {
    let cwd_a = tempdir().unwrap();
    let cwd_b = tempdir().unwrap();
    let cwd_c = tempdir().unwrap();
    let cwd_a_str = cwd_a.path().display().to_string();
    let cwd_b_str = cwd_b.path().display().to_string();
    let cwd_c_str = cwd_c.path().display().to_string();

    let mut h = StrictHarness::spawn().await;
    h.handshake(BTreeMap::new()).await;

    // 1. Open 3 concurrent sessions (in parallel requests!) with distinct cwds.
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
                opened.insert(session_id, external_session_id.expect("acp session id"));
            }
            other => panic!("unexpected msg during concurrent open: {other:?}"),
        }
    }
    assert_eq!(opened.len(), 3);
    assert_ne!(opened["sess-a"], opened["sess-b"]);
    assert_ne!(opened["sess-b"], opened["sess-c"]);

    // Verify EXACTLY ONE shared managed process hosts all 3 sessions.
    assert_eq!(
        h.latest_processes.len(),
        1,
        "expected exactly one shared process, got: {:?}",
        h.latest_processes
    );
    let shared = &h.latest_processes[0];
    assert_eq!(shared.process_id, "shared:default");
    assert_eq!(shared.kind, WireManagedProcessKind::Shared);
    let shared_pid = shared.pid.expect("shared process must report real PID");
    assert!(shared_pid > 0);
    assert!(shared.command.contains("acp"), "command={}", shared.command);
    assert!(shared.started_at.ends_with('Z'));
    assert_eq!(
        shared.session_ids,
        vec![
            "sess-a".to_string(),
            "sess-b".to_string(),
            "sess-c".to_string()
        ]
    );

    // Run overlapping turns across sess-a (waiting on permission) and sess-b/sess-c (info echo)
    // to prove zero cross-talk and identical underlying OS PID + distinct cwds!
    h.send(HostMessage::Prompt {
        request_id: "p-a".into(),
        session_id: "sess-a".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "TRIGGER_PERMISSION".into(),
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

    // While sess-a is blocked on permission, prompt sess-b and sess-c concurrently!
    h.send(HostMessage::Prompt {
        request_id: "p-b".into(),
        session_id: "sess-b".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "TRIGGER_SESSION_INFO".into(),
        }],
    })
    .await;
    h.send(HostMessage::Prompt {
        request_id: "p-c".into(),
        session_id: "sess-c".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "TRIGGER_SESSION_INFO".into(),
        }],
    })
    .await;

    let mut texts: HashMap<String, String> = HashMap::new();
    let mut completed = HashMap::new();
    while completed.len() < 2 {
        match h.recv_raw().await {
            PluginMessage::Event {
                session_id,
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                texts.entry(session_id).or_default().push_str(&text);
            }
            PluginMessage::TurnCompleted {
                session_id,
                stop_reason,
                error,
                ..
            } => {
                assert_eq!(error, None);
                assert_eq!(stop_reason, "end_turn");
                completed.insert(session_id, true);
            }
            other => panic!("unexpected during concurrent info turns: {other:?}"),
        }
    }
    assert!(
        texts["sess-b"].contains(&format!("pid={shared_pid}|")),
        "sess-b output should match shared PID {shared_pid}: {}",
        texts["sess-b"]
    );
    assert!(
        texts["sess-b"].contains(&format!("cwd={cwd_b_str}")),
        "sess-b cwd mismatch: {}",
        texts["sess-b"]
    );
    assert!(
        texts["sess-c"].contains(&format!("pid={shared_pid}|")),
        "sess-c output should match shared PID {shared_pid}: {}",
        texts["sess-c"]
    );
    assert!(
        texts["sess-c"].contains(&format!("cwd={cwd_c_str}")),
        "sess-c cwd mismatch: {}",
        texts["sess-c"]
    );

    // Now answer sess-a's permission and confirm it completes cleanly!
    h.send(HostMessage::PermissionResponse {
        request_id: perm_id,
        session_id: "sess-a".into(),
        allow: true,
        option_id: Some("allow_once".into()),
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
                session_id,
                stop_reason,
                error,
                ..
            } => {
                assert_eq!(session_id, "sess-a");
                assert_eq!(error, None);
                assert_eq!(stop_reason, "end_turn");
                break;
            }
            other => panic!("unexpected while finishing sess-a: {other:?}"),
        }
    }
    assert_eq!(texts["sess-a"], "perm:selected:allow_once");

    // 2. Close sess-b -> detaches from sessionIds while keeping shared:default alive!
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
    assert_eq!(h.latest_processes[0].process_id, "shared:default");
    assert_eq!(h.latest_processes[0].pid, Some(shared_pid));
    assert_eq!(
        h.latest_processes[0].session_ids,
        vec!["sess-a".to_string(), "sess-c".to_string()]
    );

    // Remaining session sess-c MUST still work on the exact same PID!
    h.send(HostMessage::Prompt {
        request_id: "p-c2".into(),
        session_id: "sess-c".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "TRIGGER_SESSION_INFO".into(),
        }],
    })
    .await;
    let mut c2_out = String::new();
    loop {
        match h.recv_raw().await {
            PluginMessage::Event {
                session_id,
                body: WireEventBody::MessageDelta { text },
                ..
            } => {
                assert_eq!(session_id, "sess-c");
                c2_out.push_str(&text);
            }
            PluginMessage::TurnCompleted {
                session_id, error, ..
            } => {
                assert_eq!(session_id, "sess-c");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected on sess-c turn 2: {other:?}"),
        }
    }
    assert!(c2_out.contains(&format!("pid={shared_pid}|")), "{c2_out}");

    // 3. ProcessStop for "shared:default" kills the child, closes remaining sessions,
    //    clears processes_updated, and replies ProcessStopped { stopped: true }.
    h.send(HostMessage::ProcessStop {
        request_id: "pstop-1".into(),
        process_id: "shared:default".into(),
        reason: Some("manual_restart".into()),
    })
    .await;
    let mut closed_sessions = Vec::new();
    loop {
        match h.recv_raw().await {
            PluginMessage::SessionClosed {
                session_id, error, ..
            } => {
                assert_eq!(error, None);
                closed_sessions.push(session_id);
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
    closed_sessions.sort();
    assert_eq!(
        closed_sessions,
        vec!["sess-a".to_string(), "sess-c".to_string()]
    );
    assert!(
        h.latest_processes.is_empty(),
        "processes_updated must be empty after stopping shared:default, got: {:?}",
        h.latest_processes
    );

    // Idempotent second process_stop returns stopped: false, error: None.
    h.send(HostMessage::ProcessStop {
        request_id: "pstop-2".into(),
        process_id: "shared:default".into(),
        reason: None,
    })
    .await;
    match h.recv_raw().await {
        PluginMessage::ProcessStopped {
            request_id,
            process_id,
            stopped,
            error,
        } => {
            assert_eq!(request_id, "pstop-2");
            assert_eq!(process_id, "shared:default");
            assert!(!stopped);
            assert_eq!(error, None);
        }
        other => panic!("expected idempotent ProcessStopped, got {other:?}"),
    }

    // Subsequent SessionOpen lazily spawns a FRESH shared process with a new PID!
    let _ = h
        .open_session(
            "open-fresh",
            "sess-fresh",
            &cwd_a_str,
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await;
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "shared:default");
    assert_eq!(h.latest_processes[0].kind, WireManagedProcessKind::Shared);
    assert_eq!(
        h.latest_processes[0].session_ids,
        vec!["sess-fresh".to_string()]
    );
    let fresh_pid = h.latest_processes[0].pid.expect("fresh PID");
    assert_ne!(
        fresh_pid, shared_pid,
        "fresh shared process after process_stop must have a new PID"
    );

    h.stop_and_wait().await;
}

#[tokio::test]
async fn isolated_session_override_and_shared_crash_fanout_and_respawn() {
    let cwd = tempdir().unwrap();
    let cwd_str = cwd.path().display().to_string();

    let mut h = StrictHarness::spawn().await;
    h.handshake(BTreeMap::new()).await;

    // Open two sessions on shared:default and one isolated session (sandbox override = true)
    let _ = h
        .open_session("o-s1", "s1", &cwd_str, BTreeMap::new(), BTreeMap::new())
        .await;
    let _ = h
        .open_session("o-s2", "s2", &cwd_str, BTreeMap::new(), BTreeMap::new())
        .await;
    let _ = h
        .open_session(
            "o-iso",
            "s-iso",
            &cwd_str,
            BTreeMap::from([("sandbox".into(), json!(true))]),
            BTreeMap::new(),
        )
        .await;

    assert_eq!(h.latest_processes.len(), 2);
    let shared = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "shared:default")
        .expect("shared:default present");
    let iso = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "session:s-iso")
        .expect("isolated session:s-iso present");
    assert_eq!(shared.kind, WireManagedProcessKind::Shared);
    assert_eq!(iso.kind, WireManagedProcessKind::Session);
    assert_ne!(shared.pid, iso.pid);
    assert_eq!(iso.session_ids, vec!["s-iso".to_string()]);

    // Stopping isolated process does NOT affect shared:default!
    h.send(HostMessage::ProcessStop {
        request_id: "stop-iso".into(),
        process_id: "session:s-iso".into(),
        reason: Some("kill_isolated".into()),
    })
    .await;
    let mut saw_iso_closed = false;
    loop {
        match h.recv_raw().await {
            PluginMessage::SessionClosed { session_id, .. } if session_id == "s-iso" => {
                saw_iso_closed = true;
            }
            PluginMessage::ProcessesUpdated { .. } => {}
            PluginMessage::ProcessStopped {
                request_id,
                stopped,
                ..
            } if request_id == "stop-iso" => {
                assert!(stopped);
                break;
            }
            other => panic!("unexpected during isolated stop: {other:?}"),
        }
    }
    assert!(saw_iso_closed);
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "shared:default");
    let shared_pid_before_crash = h.latest_processes[0].pid.expect("shared pid");

    // Crash shared:default unexpectedly -> fans out SessionClosed(error) to BOTH s1 & s2
    // and clears shared:default from processes_updated!
    h.send(HostMessage::Prompt {
        request_id: "p-crash".into(),
        session_id: "s1".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "TRIGGER_CRASH".into(),
        }],
    })
    .await;
    let mut crash_closed = HashMap::new();
    while crash_closed.len() < 2 || !h.latest_processes.is_empty() {
        match h.recv_raw().await {
            PluginMessage::SessionClosed {
                session_id, error, ..
            } => {
                assert!(
                    error.is_some(),
                    "unexpected crash must include error reason on SessionClosed"
                );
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
    assert!(h.latest_processes.is_empty());

    // Subsequent SessionOpen lazily spawns a brand new shared:default!
    let _ = h
        .open_session(
            "o-after",
            "s-after",
            &cwd_str,
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .await;
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "shared:default");
    assert_ne!(h.latest_processes[0].pid, Some(shared_pid_before_crash));

    h.stop_and_wait().await;
}
