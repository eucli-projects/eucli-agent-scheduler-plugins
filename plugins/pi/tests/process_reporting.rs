use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use eucli_plugin_pi::protocol::{
    HostEnvelope, HostMessage, PluginMessage, SessionOpenMode, WireContentBlock, WireEventBody,
    WireManagedProcess, WireManagedProcessKind, decode_plugin_line, encode_host_line,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command as TokioCommand};
use tokio::time::timeout;

struct CompiledMock {
    _dir: TempDir,
    exe_path: PathBuf,
}

static MOCK_BINARY: OnceLock<CompiledMock> = OnceLock::new();

fn mock_pi() -> &'static CompiledMock {
    MOCK_BINARY.get_or_init(|| {
        let dir = TempDir::new().expect("create mock tempdir");
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("support")
            .join("mock_pi.rs");
        let exe_name = if cfg!(windows) {
            "mock-pi.exe"
        } else {
            "mock-pi"
        };
        let exe_path = dir.path().join(exe_name);
        let status = Command::new("rustc")
            .arg("--edition=2024")
            .arg("-D")
            .arg("warnings")
            .arg("-o")
            .arg(&exe_path)
            .arg(&src)
            .status()
            .expect("invoke rustc for mock_pi.rs");
        assert!(status.success(), "compiling mock_pi.rs failed");
        CompiledMock {
            _dir: dir,
            exe_path,
        }
    })
}

fn plugin_bin() -> &'static str {
    env!("CARGO_BIN_EXE_eucli-plugin-pi")
}

struct StrictHarness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    _data_dir: TempDir,
    data_dir_path: PathBuf,
    latest_processes: Vec<WireManagedProcess>,
}

impl StrictHarness {
    fn spawn() -> Self {
        let data_dir = TempDir::new().expect("data tempdir");
        let data_dir_path = data_dir.path().to_path_buf();
        let mut child = TokioCommand::new(plugin_bin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn plugin binary");
        let stdin = child.stdin.take().expect("plugin stdin");
        let stdout = BufReader::new(child.stdout.take().expect("plugin stdout"));
        Self {
            child,
            stdin,
            stdout,
            _data_dir: data_dir,
            data_dir_path,
            latest_processes: Vec::new(),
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
        let mut line = String::new();
        let n = timeout(Duration::from_secs(15), self.stdout.read_line(&mut line))
            .await
            .expect("timed out waiting for plugin message")
            .expect("read plugin stdout");
        assert!(n > 0, "plugin stdout reached unexpected EOF");
        let msg = decode_plugin_line(&line)
            .expect("decode plugin envelope")
            .message;
        if let PluginMessage::ProcessesUpdated { processes } = &msg {
            self.latest_processes = processes.clone();
        }
        msg
    }

    async fn hello(&mut self, command: &Path) {
        let mut plugin_config: BTreeMap<String, Value> = BTreeMap::new();
        plugin_config.insert("command".into(), json!(command.to_string_lossy()));
        self.send(HostMessage::Hello {
            request_id: "hello-1".into(),
            plugin_id: "pi".into(),
            host_version: "0.2.0".into(),
            data_directory: self.data_dir_path.to_string_lossy().into_owned(),
            plugin_config,
        })
        .await;
        match self.recv_raw().await {
            PluginMessage::Ready { .. } => {}
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    async fn open_session(&mut self, req_id: &str, session_id: &str, cwd: &Path) {
        self.send(HostMessage::SessionOpen {
            request_id: req_id.into(),
            session_id: session_id.into(),
            mode: SessionOpenMode::New,
            external_session_id: None,
            cwd: cwd.to_string_lossy().into_owned(),
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            permission_policy: "manual".into(),
            plugin_config: BTreeMap::new(),
        })
        .await;
        loop {
            match self.recv_raw().await {
                PluginMessage::ProcessesUpdated { .. } | PluginMessage::Event { .. } => {}
                PluginMessage::SessionOpened {
                    request_id,
                    session_id: sid,
                    error,
                    ..
                } if request_id == req_id => {
                    assert_eq!(sid, session_id);
                    assert_eq!(error, None);
                    return;
                }
                other => panic!("unexpected during open_session: {other:?}"),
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
        let status = timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("plugin exit timeout")
            .expect("wait plugin exit");
        assert!(status.success(), "plugin exited non-zero: {status}");
    }
}

#[tokio::test]
async fn reports_session_processes_and_handles_process_stop_and_crash() {
    let mock = mock_pi();
    let cwd_1 = TempDir::new().expect("cwd 1");
    let cwd_2 = TempDir::new().expect("cwd 2");
    let mut h = StrictHarness::spawn();
    h.hello(&mock.exe_path).await;

    // 1. Open two sessions -> processes_updated lists both with distinct real PIDs & kind=session.
    h.open_session("open-1", "s1", cwd_1.path()).await;
    h.open_session("open-2", "s2", cwd_2.path()).await;

    assert_eq!(h.latest_processes.len(), 2);
    let p1 = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "session:s1")
        .expect("session:s1 reported");
    let p2 = h
        .latest_processes
        .iter()
        .find(|p| p.process_id == "session:s2")
        .expect("session:s2 reported");
    assert_eq!(p1.kind, WireManagedProcessKind::Session);
    assert_eq!(p2.kind, WireManagedProcessKind::Session);
    let pid1 = p1.pid.expect("real pid for s1");
    let pid2 = p2.pid.expect("real pid for s2");
    assert!(pid1 > 0 && pid2 > 0 && pid1 != pid2);
    assert_eq!(p1.session_ids, vec!["s1".to_string()]);
    assert_eq!(p2.session_ids, vec!["s2".to_string()]);
    assert_eq!(
        p1.cwd.as_deref(),
        Some(cwd_1.path().to_string_lossy().as_ref())
    );
    assert!(p1.started_at.ends_with('Z'));

    // 2. ProcessStop for session:s1 kills child, emits SessionClosed + ProcessesUpdated + ProcessStopped.
    h.send(HostMessage::ProcessStop {
        request_id: "pstop-1".into(),
        process_id: "session:s1".into(),
        reason: Some("user_stop".into()),
    })
    .await;
    let mut saw_closed_s1 = false;
    loop {
        match h.recv_raw().await {
            PluginMessage::SessionClosed {
                session_id, error, ..
            } if session_id == "s1" => {
                assert_eq!(error, None);
                saw_closed_s1 = true;
            }
            PluginMessage::ProcessesUpdated { .. } | PluginMessage::Event { .. } => {}
            PluginMessage::ProcessStopped {
                request_id,
                process_id,
                stopped,
                error,
            } => {
                assert_eq!(request_id, "pstop-1");
                assert_eq!(process_id, "session:s1");
                assert!(stopped);
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during process_stop: {other:?}"),
        }
    }
    assert!(saw_closed_s1);
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "session:s2");

    // Idempotent second ProcessStop returns stopped: false.
    h.send(HostMessage::ProcessStop {
        request_id: "pstop-2".into(),
        process_id: "session:s1".into(),
        reason: None,
    })
    .await;
    assert_eq!(
        h.recv_raw().await,
        PluginMessage::ProcessStopped {
            request_id: "pstop-2".into(),
            process_id: "session:s1".into(),
            stopped: false,
            error: None,
        }
    );

    // s2 MUST still respond cleanly!
    h.send(HostMessage::Prompt {
        request_id: "p-s2".into(),
        session_id: "s2".into(),
        turn: 1,
        blocks: vec![WireContentBlock::Text {
            text: "hello-still-alive".into(),
        }],
    })
    .await;
    let mut text_s2 = String::new();
    loop {
        match h.recv_raw().await {
            PluginMessage::Event {
                body: WireEventBody::MessageDelta { text },
                ..
            } => text_s2.push_str(&text),
            PluginMessage::Event { .. } => {}
            PluginMessage::TurnCompleted { error, .. } => {
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during s2 turn: {other:?}"),
        }
    }
    assert_eq!(text_s2, "echo:hello-still-alive");

    // 3. Unexpected crash of s2 clears it from processes_updated and emits SessionClosed(error).
    h.send(HostMessage::Prompt {
        request_id: "p-crash".into(),
        session_id: "s2".into(),
        turn: 2,
        blocks: vec![WireContentBlock::Text {
            text: "scenario:crash".into(),
        }],
    })
    .await;
    let mut saw_crash_closed = false;
    while !saw_crash_closed || !h.latest_processes.is_empty() {
        match h.recv_raw().await {
            PluginMessage::SessionClosed {
                session_id, error, ..
            } if session_id == "s2" => {
                assert!(error.is_some());
                saw_crash_closed = true;
            }
            PluginMessage::ProcessesUpdated { .. }
            | PluginMessage::TurnCompleted { .. }
            | PluginMessage::Event { .. } => {}
            other => panic!("unexpected during s2 crash: {other:?}"),
        }
    }
    assert!(h.latest_processes.is_empty());

    // 4. Normal SessionClose also clears the session's process from processes_updated.
    h.open_session("open-3", "s3", cwd_1.path()).await;
    assert_eq!(h.latest_processes.len(), 1);
    assert_eq!(h.latest_processes[0].process_id, "session:s3");
    h.send(HostMessage::SessionClose {
        request_id: "close-3".into(),
        session_id: "s3".into(),
        reason: "done".into(),
    })
    .await;
    loop {
        match h.recv_raw().await {
            PluginMessage::ProcessesUpdated { .. } | PluginMessage::Event { .. } => {}
            PluginMessage::SessionClosed {
                request_id,
                session_id,
                error,
            } if request_id == "close-3" => {
                assert_eq!(session_id, "s3");
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected during close-3: {other:?}"),
        }
    }
    assert!(h.latest_processes.is_empty());

    h.stop_and_wait().await;
}
