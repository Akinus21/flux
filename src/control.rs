//! Local control channel: the daemon's second front door.
//!
//! The MCP endpoint rides the tailnet — which is awkward when
//! the thing you need to fix *is* the tailnet. So the daemon
//! also listens locally, speaking line-delimited JSON:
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
//! Transport: a Unix socket at `~/.local/state/flux/control.sock`
//! (mode 0600, same user only) on Linux; a named pipe
//! `\\.\pipe\flux-control` on Windows, created with a DACL of
//! SYSTEM + Administrators + interactive users (see
//! docs/windows-port.md for why that is the closest analogue).
//!
//! Every command funnels into tsmanager — the same code the
//! MCP tools and the daemon startup path use. The dispatch is
//! synchronous (the tsmanager operations are blocking); the
//! Unix transport wraps it in spawn_blocking, the Windows
//! transport serves it from a plain thread.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

#[cfg(unix)]
pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("control.sock")
}

#[cfg(windows)]
pub const PIPE_NAME: &str = "flux-control";
#[cfg(windows)]
const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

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

/// The protocol dispatch. Blocking: callers on async transports
/// run it via spawn_blocking.
pub fn dispatch_blocking(state_dir: &Path, req: &Value) -> Value {
    match req.get("cmd").and_then(|v| v.as_str()).unwrap_or("") {
        "ping" => ok(json!({
            "pong": true,
            "version": env!("CARGO_PKG_VERSION"),
        })),
        "status" => {
            let st = crate::tsmanager::status(state_dir);
            ok(json!({ "daemon": daemon_info(), "tailscale": st }))
        }
        "tailscale.status" => {
            let st = crate::tsmanager::status(state_dir);
            ok(json!({ "tailscale": st }))
        }
        "tailscale.up" => ts_result(crate::tsmanager::up(state_dir)),
        "tailscale.down" => ts_result(crate::tsmanager::down(state_dir)),
        "tailscale.restart" => ts_result(crate::tsmanager::restart(state_dir)),
        other => err(format!("unknown command: {other:?}")),
    }
}

fn ts_result(r: Result<crate::tsmanager::TsStatus, String>) -> Value {
    match r {
        Ok(st) => ok(json!({ "tailscale": st })),
        Err(e) => err(e),
    }
}

// ── Unix transport ───────────────────────────────────────────

#[cfg(unix)]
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
            Ok(req) => {
                let sd = state_dir.clone();
                tokio::task::spawn_blocking(move || dispatch_blocking(&sd, &req))
                    .await
                    .unwrap_or_else(|e| err(format!("control task failed: {e}")))
            }
            Err(e) => err(format!("bad request: {e}")),
        };
        let mut out = response.to_string();
        out.push('\n');
        if write_half.write_all(out.as_bytes()).await.is_err() {
            break;
        }
    }
}

/// Start serving the control channel. A failure to set it up is
/// logged, not fatal — the MCP server is the primary interface;
/// this is the local recovery path.
#[cfg(unix)]
pub fn start(state_dir: PathBuf) {
    tokio::spawn(serve_unix(state_dir));
}

#[cfg(unix)]
async fn serve_unix(state_dir: PathBuf) {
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
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

// ── Windows transport (named pipe, std thread) ───────────────

#[cfg(windows)]
pub fn start(state_dir: PathBuf) {
    std::thread::spawn(move || loop {
        match crate::platform::windows::create_pipe_server(PIPE_NAME, PIPE_SDDL) {
            Ok(file) => handle_pipe_conn(file, &state_dir),
            Err(e) => {
                eprintln!("flux: control pipe error: {e}");
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    });
}

#[cfg(windows)]
fn handle_pipe_conn(file: std::fs::File, state_dir: &Path) {
    use std::io::{BufRead, BufReader, Write};
    let Ok(mut writer) = file.try_clone() else {
        return;
    };
    let mut lines = BufReader::new(file).lines();
    loop {
        let line = match lines.next() {
            Some(Ok(line)) => line,
            _ => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(req) => dispatch_blocking(state_dir, &req),
            Err(e) => err(format!("bad request: {e}")),
        };
        let mut out = response.to_string();
        out.push('\n');
        if writer.write_all(out.as_bytes()).is_err() {
            break;
        }
    }
}

// ── client (used by the CLI) ────────────────────────────────

/// Send one command to the daemon and return its `result`.
/// `read_timeout` of None waits indefinitely — right for
/// `tailscale.up`, which can block on a polkit prompt and the
/// browser login flow. (On Windows the timeout is not applied:
/// the named-pipe client is a plain File. The daemon is local
/// and its operations are bounded, so this is a v1 note, not a
/// behaviour difference anyone can observe in practice.)
#[cfg(unix)]
pub fn call(state_dir: &Path, cmd: &str, read_timeout: Option<std::time::Duration>) -> Result<Value, String> {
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
    unwrap_response(&line)
}

#[cfg(windows)]
pub fn call(
    _state_dir: &Path,
    cmd: &str,
    _read_timeout: Option<std::time::Duration>,
) -> Result<Value, String> {
    let file = crate::platform::windows::pipe_connect(PIPE_NAME)
        .map_err(|e| format!("cannot reach the flux daemon at \\\\.\\pipe\\{PIPE_NAME}: {e}"))?;
    let resp = crate::platform::windows::pipe_round_trip(file, &json!({ "cmd": cmd }))?;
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

#[cfg(unix)]
fn unwrap_response(line: &str) -> Result<Value, String> {
    if line.trim().is_empty() {
        return Err("the flux daemon closed the connection without answering".to_string());
    }
    let resp: Value =
        serde_json::from_str(line).map_err(|e| format!("unparsable daemon response: {e}"))?;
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
    call(state_dir, "ping", Some(std::time::Duration::from_secs(5))).is_ok()
}
