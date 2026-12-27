pub mod box_client;
pub mod box_types;
pub mod catalog;
pub mod compat;
pub mod config;
pub mod mapper;
pub mod protocol;
pub mod runtime;
pub mod turn_runner;

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::protocol::{PluginEnvelope, PluginMessage, decode_host_line, encode_plugin_line};
use crate::runtime::PluginRuntime;

pub async fn run_io_loop<R, W>(reader: R, mut writer: W) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<PluginEnvelope>();
    let writer_handle = tokio::spawn(async move {
        while let Some(envelope) = rx.recv().await {
            if let Ok(line) = encode_plugin_line(&envelope) {
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        }
    });

    let mut runtime = PluginRuntime::new(tx.clone());
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match decode_host_line(&line) {
            Ok(envelope) => {
                if runtime.handle_envelope(envelope).await {
                    break;
                }
            }
            Err(err) => {
                let _ = tx.send(PluginEnvelope::new(PluginMessage::Error {
                    request_id: None,
                    session_id: None,
                    code: "protocol_error".into(),
                    message: err.to_string(),
                }));
            }
        }
    }

    runtime.shutdown().await;
    drop(runtime);
    drop(tx);
    let _ = writer_handle.await;
    Ok(())
}
