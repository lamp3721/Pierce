//! Unix control port (NDJSON) — §3.

use std::sync::Arc;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::ServerConfig;
use crate::server::ServerState;

pub async fn run_control_listener(
    listener: UnixListener,
    state: Arc<ServerState>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((stream, _)) => {
                    let st = state.clone();
                    tokio::spawn(async move { handle_conn(stream, st).await; });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "control accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }
}

async fn handle_conn(stream: UnixStream, state: Arc<ServerState>) {
    let (rd, mut wr) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if wr.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if wr.write_all(b"\n").await.is_err() {
                break;
            }
            if wr.flush().await.is_err() {
                break;
            }
        }
    });
    state.register_control_conn(tx.clone());

    let mut reader = BufReader::new(rd);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let (resp, shutdown) = handle_line(&state, trimmed).await;
                if let Some(r) = resp {
                    let _ = tx.send(r);
                }
                if shutdown {
                    // let the writer flush the ack before the process exits
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    state.shutdown.cancel();
                    break;
                }
            }
            Err(_) => break,
        }
    }
    state.unregister_control_conn(&tx);
    drop(tx);
    let _ = writer.await;
}

fn err_resp(op: &str, code: &str, message: impl Into<String>) -> String {
    json!({"ok": false, "op": op, "error": {"code": code, "message": message.into()}}).to_string()
}

/// Returns `(response line, shutdown afterwards)`.
async fn handle_line(state: &Arc<ServerState>, line: &str) -> (Option<String>, bool) {
    let value: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return (
                Some(json!({"ok": false, "error": {"code": "bad_request", "message": format!("invalid json: {e}")}}).to_string()),
                false,
            )
        }
    };
    let op = value.get("op").and_then(|v| v.as_str()).unwrap_or("");
    match op {
        "ping" => (Some(json!({"ok": true, "pong": true}).to_string()), false),
        "stats" => (
            Some(json!({"ok": true, "stats": state.snapshot()}).to_string()),
            false,
        ),
        "apply" => {
            let cfg = match value.get("config") {
                Some(c) => match serde_json::from_value::<ServerConfig>(c.clone()) {
                    Ok(cfg) => cfg,
                    Err(e) => {
                        return (
                            Some(err_resp(
                                "apply",
                                "bad_request",
                                format!("invalid config: {e}"),
                            )),
                            false,
                        )
                    }
                },
                None => {
                    return (
                        Some(err_resp("apply", "bad_request", "missing config")),
                        false,
                    )
                }
            };
            match state.apply(cfg).await {
                Ok(port_errors) => {
                    let resp = if port_errors.is_empty() {
                        json!({"ok": true, "op": "apply"})
                    } else {
                        json!({"ok": true, "op": "apply", "port_errors": port_errors})
                    };
                    (Some(resp.to_string()), false)
                }
                Err(e) => (Some(err_resp("apply", &e.code, e.message)), false),
            }
        }
        "shutdown" => (Some(json!({"ok": true}).to_string()), true),
        other => (
            Some(err_resp(
                other,
                "unknown_op",
                format!("unsupported op {other:?}"),
            )),
            false,
        ),
    }
}
