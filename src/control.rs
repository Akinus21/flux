//! Local control socket: the daemon's second front door.
//!
//! The MCP endpoint rides the tailnet — which is awkward when
//! the thing you need to fix *is* the tailnet. So the daemon
//! also listens on a Unix socket at
//! `~/.local/state/flux/control.sock` (mode 0600, same user
//! only) speaking line-delimited JSON:
//!
//!   request:  {"cmd": "status"}
//!   response: {"ok": true, "result": { ... }}
//!             {"ok": false, "error": "..."}
//!
//! Commands: `ping`, `status`, `tailscale.status`,
//! `tailscale.up`, `tailscale.down`, `tailscale.restart`.
//! One request per line; a connection may send several. The
//! `flux` CLI is the intended client, but anything local can
//! speak this (it's also how a future tray/widget can ask the
//! daemon instead of shelling out).
//!
//! Every command funnels into tsmanager — the same code the
//! MCP tools and the daemon startup path use.

use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("control.sock")
}

fn ok(result: Value) -> Value {
    json!({ "ok": true, "result": result })
}

fn err(message: impl Into<String>) -> Value {
    json!({ "ok": false, "error": message.into() })
}

fn daemon_info() -> Value {
    json!({
        "name": "flux",
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
    })
}

/// Run a blocking tsmanager operation off the async runtime and
/// shape its outcome as a protocol response carrying the
/// post-operation status.
async fn ts_op(
    state_dir: &Path,
    op: fn(&Path) -> Result<crate::tsmanager::TsStatus, String>,
) -> Value {
    let sd = state_dir.to_path_buf();
    match tokio::task::spawn_blocking(move || op(&sd)).await {
        Ok(Ok(st)) => ok(json!({ "tailscale": st })),
        Ok(Err(e)) => err(e),
        Err(e) => err(format!("tailscale operation task failed: {e}")),
    }
}

async fn dispatch(state_dir: &Path, req: &Value) -> Value {
    match req.get("cmd").and_then(|v| v.as_str()).unwrap_or("") {
        "ping" => ok(json!({
            "pong": true,
            "version": env!("CARGO_PKG_VERSION"),
        })),
        "status" => {
            let sd = state_dir.to_path_buf();
            let st = tokio::task::spawn_blocking(move || crate::tsmanager::status(&sd))
                .await
                .unwrap_or_default();
            ok(json!({ "daemon": daemon_info(), "tailscale": st }))
        }
        "tailscale.status" => {
            let sd = state_dir.to_path_buf();
            let st = tokio::task::spawn_blocking(move || crate::tsmanager::status(&sd))
                .await
                .unwrap_or_default();
            ok(json!({ "tailscale": st }))
        }
        "tailscale.up" => ts_op(state_dir, crate::tsmanager::up).await,
        "tailscale.down" => ts_op(state_dir, crate::tsmanager::down).await,
        "tailscale.restart" => ts_op(state_dir, crate::tsmanager::restart).await,
        other => err(format!("unknown command: {other:?}")),
    }
}

async fn handle_conn(stream: tokio::net::UnixStream, state_dir: PathBuf) {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            _ => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(req) => dispatch(&state_dir, &req).await,
            Err(e) => err(format!("bad request: {e}")),
        };
        let mut out = response.to_string();
        out.push('\n');
        if write_half.write_all(out.as_bytes()).await.is_err() {
            break;
        }
    }
}

/// Serve the control socket until the process exits. A failure
/// to set it up is logged, not fatal — the MCP server is the
/// primary interface; this is the local recovery path.
pub async fn serve(state_dir: PathBuf) {
    let sock = socket_path(&state_dir);
    if sock.exists() {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            eprintln!(
                "flux: another flux daemon already owns {} — local CLI control unavailable",
                sock.display()
            );
            return;
        }
        // Stale socket from a dead daemon.
        let _ = std::fs::remove_file(&sock);
    }
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("flux: cannot bind the control socket {}: {e}", sock.display());
            return;
        }
    };
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    eprintln!("flux: control socket at {}", sock.display());
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let sd = state_dir.clone();
                tokio::spawn(async move { handle_conn(stream, sd).await });
            }
            Err(e) => {
                eprintln!("flux: control socket accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

// ── client (used by the CLI) ────────────────────────────────

/// Send one command to the daemon and return its `result`.
/// `read_timeout` of None waits indefinitely — right for
/// `tailscale.up`, which can block on a polkit prompt and the
/// browser login flow.
pub fn call(state_dir: &Path, cmd: &str, read_timeout: Option<Duration>) -> Result<Value, String> {
    use std::io::{BufRead, BufReader, Write};
    let sock = socket_path(state_dir);
    let mut stream = std::os::unix::net::UnixStream::connect(&sock).map_err(|e| {
        format!(
            "cannot reach the flux daemon at {}: {e}",
            sock.display()
        )
    })?;
    if read_timeout.is_some() {
        let _ = stream.set_read_timeout(read_timeout);
    }
    let req = json!({ "cmd": cmd }).to_string() + "\n";
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("cannot send to the flux daemon: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("no answer from the flux daemon: {e}"))?;
    if line.trim().is_empty() {
        return Err("the flux daemon closed the connection without answering".to_string());
    }
    let resp: Value =
        serde_json::from_str(&line).map_err(|e| format!("unparsable daemon response: {e}"))?;
    if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("the daemon reported an unknown error")
            .to_string())
    }
}

/// Cheap reachability probe for the daemon.
pub fn daemon_reachable(state_dir: &Path) -> bool {
    call(state_dir, "ping", Some(Duration::from_secs(5))).is_ok()
}
