//! Flux — an MCP server that lets an AI assistant administer a Niello OS
//! desktop on behalf of its user.
//!
//! Design rules:
//! - Runs as a systemd *user* service. It never holds root.
//! - Anything elevated goes through polkit (`pkexec`), so the user is
//!   asked on their own desktop, by the OS, every time.
//! - Bearer-token auth on every MCP request. The token lives in
//!   ~/.config/flux/token (or FLUX_TOKEN), and is generated on first
//!   run into ~/.local/state/flux/token if none is configured.
//! - Optional second auth path: FLUX_TRUST_PEER lists peer IPs (in
//!   practice, tailnet addresses of approved devices) that are
//!   accepted in place of the token. The tailnet already
//!   authenticates those devices; the token stays required for
//!   every other peer. Added because Muse's credential exchange
//!   cannot carry the token across its Tailscale tunnel.
//! - Every tool call is appended to an audit log at
//!   ~/.local/state/flux/audit.log.
//! - Binds to 127.0.0.1 by default. FLUX_BIND=tailscale binds this
//!   machine's own Tailscale IPv4 instead, so a standalone install
//!   needs no hand-copied addresses: install Flux, start it, and
//!   click the Tailscale login link it surfaces (it runs the
//!   `tailscale up` flow itself when the machine is not yet on the
//!   tailnet). A literal address still works; never bind a public
//!   interface.
//! - Tailscale is a Flux dependency, not a standalone service:
//!   the daemon manages the connection (tsmanager) — adopting the
//!   machine's own Tailscale install when there is one, using the
//!   bundled copy otherwise — and keeps it up unless the user has
//!   recorded intent "down" (`flux tailscale down`).
//! - Local control: the daemon also listens on a Unix socket at
//!   ~/.local/state/flux/control.sock (0600, same user), and the
//!   `flux` binary doubles as its CLI (`flux status`,
//!   `flux tailscale up|down|restart|status`) — so the tailnet
//!   can be fixed from the machine's own terminal even when the
//!   tailnet itself, and therefore MCP, is down.

mod cli;
mod control;
mod platform;
mod setup;
mod tsmanager;

use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{get, post},
    Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_OUTPUT: usize = 64_000;

#[derive(Clone)]
struct AppState {
    token: String,
    trusted_peers: Vec<IpAddr>,
    // Read on Linux (the operator's home scopes the file
    // tools); on Windows the file scope comes from the
    // session agent / setup-time profile instead.
    #[cfg_attr(windows, allow(dead_code))]
    home: PathBuf,
    state_dir: PathBuf,
}

/// Parse FLUX_TRUST_PEER: a comma-separated list of peers accepted in
/// place of the bearer token. Each entry is either a literal IP or
/// `name:<device>`, resolved against the tailnet at startup (see
/// resolve_peer_by_name). Bad or unresolvable entries are ignored
/// with a warning rather than failing startup.
fn parse_trusted_peers(raw: &str) -> Vec<IpAddr> {
    raw.split(',')
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            if let Some(name) = part.strip_prefix("name:") {
                return match resolve_peer_by_name(name.trim()) {
                    Ok(ip) => Some(ip),
                    Err(e) => {
                        eprintln!("flux: cannot trust peer {part}: {e}");
                        None
                    }
                };
            }
            match part.parse::<IpAddr>() {
                Ok(ip) => Some(ip),
                Err(_) => {
                    eprintln!("flux: ignoring unparseable FLUX_TRUST_PEER entry: {part}");
                    None
                }
            }
        })
        .collect()
}

// ── Tailscale resolution ─────────────────────────────────────
// Flux's standalone setup story: install Flux, join a Tailscale
// network, start Flux. FLUX_BIND=tailscale and FLUX_TRUST_PEER=
// name:<device> remove every hand-copied IP from that flow. Both
// shell out to the user's own `tailscale` CLI (FLUX_TAILSCALE_CLI
// overrides the binary, mainly for tests).

/// A bundled Tailscale binary shipped with this Flux install, if
/// present: next to the flux executable (release tarball layout)
/// or in ../libexec (Homebrew layout).
fn bundled_tailscale(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    for cand in [dir.join(name), dir.join("../libexec").join(name)] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Which tailscale CLI to use: an explicit FLUX_TAILSCALE_CLI
/// wins, then a system install on PATH, then the copy bundled
/// with Flux (release downloads ship one, so a standalone install
/// has Tailscale even on a machine that never had it).
fn tailscale_cli() -> PathBuf {
    if let Ok(p) = std::env::var("FLUX_TAILSCALE_CLI") {
        return PathBuf::from(p);
    }
    if let Some(p) = on_path("tailscale") {
        return p;
    }
    // The platform's standard install location (Windows: the
    // MSI's Program Files dir, which is not on the service's
    // PATH).
    if let Some(p) = platform::tailscale_cli_extra_path() {
        if p.is_file() {
            return p;
        }
    }
    if let Some(p) = bundled_tailscale("tailscale") {
        return p;
    }
    PathBuf::from("tailscale")
}

/// Is there a system Tailscale install (as opposed to only the
/// copy bundled with Flux)? Decides whether first-run daemon
/// provisioning is appropriate: a machine with its own Tailscale
/// keeps it, untouched.
#[cfg(unix)]
fn system_tailscale_installed() -> bool {
    on_path("tailscale").is_some()
        || Path::new("/usr/lib/systemd/system/tailscaled.service").exists()
        || Path::new("/etc/systemd/system/tailscaled.service").exists()
        || Path::new("/usr/sbin/tailscaled").exists()
        || Path::new("/usr/bin/tailscaled").exists()
}

#[cfg(windows)]
#[allow(dead_code)] // parity with the unix probe; Windows mode detection is adopt-only
fn system_tailscale_installed() -> bool {
    platform::tailscale_cli_present()
}

/// The root shell script that installs the bundled-tailscaled
/// unit. After the daemon is enabled it waits for the daemon's
/// socket and grants the invoking user operator rights: without
/// that grant, every later `tailscale up` from the user's own
/// shell fails with "checkprefs access denied" (hit live
/// 2026-12-07 on a headless server, where the grant existed
/// nowhere and the first login needed a hand-run sudo command
/// Flux never mentioned).
#[cfg(unix)]
fn provision_script(tmp_unit: &Path, cli: Option<&Path>, user: Option<&str>) -> String {
    let mut script = format!(
        "set -e; install -m 0644 {} /etc/systemd/system/tailscaled-flux.service; systemctl daemon-reload; systemctl enable --now tailscaled-flux",
        tmp_unit.display()
    );
    if let (Some(cli), Some(user)) = (cli, user) {
        script.push_str(&format!(
            "; for i in $(seq 1 20); do [ -S /var/run/tailscale/tailscaled.sock ] && break; sleep 0.5; done; {} set --operator={user} || true",
            cli.display()
        ));
    }
    script
}

/// First-run setup for the bundled Tailscale: install a systemd
/// unit for the bundled tailscaled and start it, in one elevated
/// step (see elevator()). State lands in the standard
/// /var/lib/tailscale, so a later real Tailscale package install
/// adopts the same login.
#[cfg(windows)]
fn provision_bundled_tailscale() -> Result<(), String> {
    // There is no bundled mode on Windows: Tailscale ships as
    // an MSI with its own service, and Flux only adopts it.
    Err("bundled Tailscale provisioning is not supported on Windows — install Tailscale from its Windows installer and Flux will adopt it".to_string())
}

#[cfg(unix)]
fn provision_bundled_tailscale() -> Result<(), String> {
    let daemon = bundled_tailscale("tailscaled")
        .ok_or_else(|| "no bundled tailscaled in this install".to_string())?;
    let daemon = daemon.canonicalize().unwrap_or(daemon);
    let unit = format!(
        "[Unit]\nDescription=Tailscale daemon (bundled with Flux)\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nExecStart={}\nRestart=on-failure\n\n[Install]\nWantedBy=multi-user.target\n",
        daemon.display()
    );
    let tmp_unit = std::env::temp_dir().join("tailscaled-flux.service");
    std::fs::write(&tmp_unit, &unit)
        .map_err(|e| format!("cannot stage the tailscaled unit: {e}"))?;
    eprintln!("flux: setting up the bundled Tailscale daemon — approve the admin prompt…");
    platform::notify(
        "Tailscale setup",
        "Flux is installing its bundled Tailscale daemon — approve the admin prompt.",
    );
    let cli = bundled_tailscale("tailscale");
    let script = provision_script(
        &tmp_unit,
        cli.as_deref(),
        current_username().as_deref(),
    );
    let prefix = elevator()?;
    let out = std::process::Command::new(&prefix[0])
        .args(&prefix[1..])
        .args(["sh", "-c", &script])
        .output()
        .map_err(|e| format!("cannot run {}: {e}", prefix[0]))?;
    if !out.status.success() {
        return Err(format!(
            "the Tailscale setup step failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    for _ in 0..20 {
        if tailscale_backend_state().is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("tailscaled-flux was installed but the daemon did not come up".to_string())
}

fn run_tailscale(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(tailscale_cli())
        .args(args)
        .output()
        .map_err(|e| format!("cannot run the tailscale CLI: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tailscale {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// This machine's own Tailscale IPv4 address.
fn own_tailscale_ip() -> Result<IpAddr, String> {
    let out = run_tailscale(&["ip", "-4"])?;
    out.lines()
        .next()
        .and_then(|line| line.trim().parse::<IpAddr>().ok())
        .ok_or_else(|| "tailscale ip -4 returned no IPv4 address".to_string())
}

/// The current Tailscale IPv4 address of the tailnet device with the
/// given hostname, from `tailscale status --json`.
fn resolve_peer_by_name(name: &str) -> Result<IpAddr, String> {
    let out = run_tailscale(&["status", "--json"])?;
    let status: Value =
        serde_json::from_str(&out).map_err(|e| format!("cannot parse tailscale status: {e}"))?;
    let first_ip = |node: &Value| -> Option<IpAddr> {
        node.get("TailscaleIPs")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|s| s.parse::<IpAddr>().ok())
            .find(|ip| ip.is_ipv4())
    };
    if let Some(self_node) = status.get("Self") {
        if self_node.get("HostName").and_then(|h| h.as_str()) == Some(name) {
            if let Some(ip) = first_ip(self_node) {
                return Ok(ip);
            }
        }
    }
    if let Some(peers) = status.get("Peer").and_then(|p| p.as_object()) {
        for peer in peers.values() {
            if peer.get("HostName").and_then(|h| h.as_str()) == Some(name) {
                if let Some(ip) = first_ip(peer) {
                    return Ok(ip);
                }
            }
        }
    }
    Err(format!("no tailnet device named {name}"))
}

/// The tailnet backend state from `tailscale status --json`
/// ("Running", "NeedsLogin", "Stopped", ...), if it can be read.
fn tailscale_backend_state() -> Option<String> {
    let out = run_tailscale(&["status", "--json"]).ok()?;
    let status: Value = serde_json::from_str(&out).ok()?;
    status
        .get("BackendState")
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
}

/// Make a Tailscale login URL impossible to miss: log it, drop it
/// in the state dir, and raise a desktop notification (best effort —
/// the user is normally sitting at this machine on first run).
fn surface_login_url(state_dir: &Path, url: &str) {
    eprintln!("flux: Tailscale login required — authorize this machine at: {url}");
    let _ = std::fs::write(state_dir.join("tailscale-login.txt"), format!("{url}\n"));
    platform::notify(
        "Tailscale login",
        &format!("Authorize this machine: {url}"),
    );
}

/// One `tailscale up` attempt. The command blocks until the user
/// completes (or abandons) the browser login; its stderr is streamed
/// to ours, and any login URL in it is surfaced as it appears.
fn tailscale_up_attempt(state_dir: &Path, argv: &[String]) -> Result<(), String> {
    use std::io::{BufRead, BufReader};
    let mut child = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", argv.join(" ")))?;
    let stderr = child.stderr.take().expect("stderr piped");
    let mut seen: Vec<String> = Vec::new();
    for line in BufReader::new(stderr).lines() {
        let line = line.map_err(|e| format!("reading tailscale output: {e}"))?;
        eprintln!("flux: tailscale: {line}");
        if let Some(url) = line.split_whitespace().find(|w| w.starts_with("https://login.tailscale.com")) {
            surface_login_url(state_dir, url);
        }
        seen.push(line);
    }
    let status = child.wait().map_err(|e| format!("tailscale up: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        // The stderr text IS the diagnosis (a checkprefs denial
        // names its own remedy) — carry it in the error instead
        // of reducing the failure to an exit status.
        Err(format!(
            "{} exited with {status}: {}",
            argv.join(" "),
            seen.join("; ")
        ))
    }
}

/// Ensure the tailnet is up, starting the login flow when it is
/// not. On a fresh install this is the one interactive step: Flux
/// runs `tailscale up` (via the elevation prefix when a plain run
/// lacks the rights), surfaces the login URL, and waits for the
/// user to authorize the machine in their browser.
fn ensure_tailscale_up(state_dir: &Path) -> Result<(), String> {
    if tailscale_backend_state().as_deref() == Some("Running") {
        return Ok(());
    }
    eprintln!("flux: Tailscale is not logged in — starting the login flow…");
    let cli = tailscale_cli().to_string_lossy().into_owned();
    let plain = vec![cli.clone(), "up".to_string()];
    if let Err(e) = tailscale_up_attempt(state_dir, &plain) {
        // Windows: the daemon runs as SYSTEM, so a plain attempt
        // already has every right there is — an "elevated" retry
        // could only mean a prompt, and Flux never prompts.
        #[cfg(windows)]
        return Err(e);
        #[cfg(unix)]
        eprintln!("flux: plain `tailscale up` did not complete ({e}); retrying elevated…");
        #[cfg(unix)]
        {
            let mut elevated = elevator()?;
            elevated.push(cli);
            elevated.push("up".to_string());
            if let Err(e2) = tailscale_up_attempt(state_dir, &elevated) {
                if e.contains("checkprefs access denied")
                    || e2.contains("checkprefs access denied")
                {
                    // The daemon only lets its designated operator
                    // change prefs. Name the one command that fixes
                    // it — on the first headless install this exact
                    // wall cost a full manual detour (2026-12-07).
                    let user =
                        current_username().unwrap_or_else(|| "<your-username>".to_string());
                    return Err(format!(
                        "tailscaled will not let this user change its settings (checkprefs access denied). Grant operator rights once, by hand:  sudo {} set --operator={user}  — then run `flux tailscale up` again",
                        tailscale_cli().display()
                    ));
                }
                return Err(e2);
            }
        }
    }
    match tailscale_backend_state().as_deref() {
        Some("Running") => Ok(()),
        other => Err(format!(
            "Tailscale is still not running (state: {})",
            other.unwrap_or("unknown")
        )),
    }
}

/// Resolve the FLUX_BIND value. `tailscale` (or `tailscale:<port>`)
/// binds this machine's own Tailscale IPv4; anything else is used
/// literally.
fn resolve_bind(raw: &str) -> Result<String, String> {
    if raw == "tailscale" || raw.starts_with("tailscale:") {
        let port = raw.strip_prefix("tailscale:").unwrap_or("8377");
        let ip = own_tailscale_ip()?;
        return Ok(format!("{ip}:{port}"));
    }
    Ok(raw.to_string())
}

// ── small helpers ────────────────────────────────────────────

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn generate_token() -> String {
    // 32 bytes from the OS CSPRNG, hex-encoded.
    let mut buf = [0u8; 32];
    platform::fill_random(&mut buf);
    if buf.iter().all(|&b| b == 0) {
        // The CSPRNG read failed outright (never observed in
        // practice): mix in time and pid rather than shipping a
        // predictable all-zero token.
        let seed = now_unix() ^ (std::process::id() as u64) << 32;
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (seed >> ((i % 8) * 8)) as u8 ^ (i as u8).wrapping_mul(31);
        }
    }
    hex(&buf)
}

fn home_dir() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME") {
        return PathBuf::from(h);
    }
    // Windows has no HOME; the profile env var is the analogue.
    if let Some(h) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(h);
    }
    PathBuf::from("/")
}

/// Resolve the bearer token: FLUX_TOKEN env, then ~/.config/flux/token,
/// then generate one into ~/.local/state/flux/token (mode 0600).
fn resolve_token(home: &Path, state_dir: &Path) -> String {
    if let Ok(t) = std::env::var("FLUX_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let config_token = home.join(".config/flux/token");
    if let Ok(t) = std::fs::read_to_string(&config_token) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let state_token = state_dir.join("token");
    if let Ok(t) = std::fs::read_to_string(&state_token) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let t = generate_token();
    let _ = std::fs::create_dir_all(state_dir);
    if std::fs::write(&state_token, format!("{t}\n")).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&state_token, std::fs::Permissions::from_mode(0o600));
        }
        eprintln!("flux: generated a new access token at {}", state_token.display());
    }
    t
}

async fn audit(state: &AppState, tool: &str, args: &Value) {
    let line = json!({
        "ts": now_unix(),
        "tool": tool,
        "args": args,
    })
    .to_string()
        + "\n";
    let path = state.state_dir.join("audit.log");
    if let Ok(mut f) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
    {
        let _ = f.write_all(line.as_bytes()).await;
    }
}

fn truncate(mut s: String, limit: usize) -> String {
    if s.len() > limit {
        s.truncate(limit);
        s.push_str("\n…[truncated]");
    }
    s
}

struct CmdOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

/// Run a program directly (no shell), capturing output with a timeout.
async fn run_prog(prog: &str, args: &[String], timeout_secs: u64) -> CmdOut {
    run_prog_env(prog, args, timeout_secs, &[]).await
}

/// The system pkexec, by absolute path. Resolving "pkexec" through
/// PATH is a trap: a Homebrew-installed polkit puts its own pkexec
/// in the brew prefix, and that binary is not setuid root — when it
/// shadows /usr/bin/pkexec (any Flux started from an interactive
/// shell, where the brew prefix leads PATH), every elevation fails
/// with "pkexec must be setuid root" even though the real pkexec is
/// fine (hit live 2026-12-05). Pin the system paths and verify the
/// setuid-root bit, so a failure says what is actually wrong.
#[cfg(unix)]
fn pkexec_path() -> Result<&'static str, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for cand in ["/usr/bin/pkexec", "/bin/pkexec"] {
        if let Ok(md) = std::fs::metadata(cand) {
            if md.uid() == 0 && md.permissions().mode() & 0o4000 != 0 {
                return Ok(cand);
            }
        }
    }
    Err("no setuid-root pkexec found at /usr/bin/pkexec or /bin/pkexec — elevation unavailable"
        .to_string())
}

/// The elevation command prefix for synchronous setup work: the
/// system pkexec when it exists (polkit asks on the desktop), else
/// sudo — the only elevation a headless box has. The first Flux
/// install on a headless server (2026-12-07) had no pkexec at all
/// and bundled-Tailscale provisioning died there even though sudo
/// was right there. sudo runs interactively when stdin is a
/// terminal (the CLI case: the user types their password) and with
/// -n otherwise (the daemon case: fail fast with a clear error
/// instead of hanging on a prompt nobody can answer). The MCP
/// run_elevated tool deliberately does NOT use this: remote
/// elevation stays polkit-only.
#[cfg(unix)]
fn elevator() -> Result<Vec<String>, String> {
    use std::io::IsTerminal;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if let Ok(pk) = pkexec_path() {
        return Ok(vec![pk.to_string()]);
    }
    for cand in ["/usr/bin/sudo", "/bin/sudo"] {
        if let Ok(md) = std::fs::metadata(cand) {
            if md.uid() == 0 && md.permissions().mode() & 0o4000 != 0 {
                let mut v = vec![cand.to_string()];
                if !std::io::stdin().is_terminal() {
                    v.push("-n".to_string());
                }
                return Ok(v);
            }
        }
    }
    Err("no elevation available: neither a setuid-root pkexec nor sudo was found — install polkit or sudo, or run the step as root".to_string())
}

/// Run something as root, synchronously, through the elevation
/// prefix (see elevator()). Shared by the Tailscale setup paths
/// in main and tsmanager.
#[cfg(unix)]
fn elevator_run(args: &[&str]) -> Result<(), String> {
    let prefix = elevator()?;
    let out = std::process::Command::new(&prefix[0])
        .args(&prefix[1..])
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {}: {e}", prefix[0]))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The login name of the user running this process, from
/// /proc/self/status's uid matched against /etc/passwd — no $USER
/// trust (daemons inherit odd environments). None when it cannot
/// be determined.
#[cfg(windows)]
#[allow(dead_code)] // its callers are unix-only today; kept for parity
fn current_username() -> Option<String> {
    // The daemon runs as SYSTEM, so this is the service account,
    // not the console user — it is only used for diagnostics on
    // Windows (operator grants and linger are Linux concepts).
    std::env::var("USERNAME").ok().filter(|s| !s.is_empty())
}

#[cfg(unix)]
fn current_username() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let uid: u32 = status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })?;
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    username_for_uid(&passwd, uid)
}

#[cfg(unix)]
fn username_for_uid(passwd: &str, uid: u32) -> Option<String> {
    passwd.lines().find_map(|line| {
        let mut parts = line.split(':');
        let name = parts.next()?;
        let _password = parts.next()?;
        let puid: u32 = parts.next()?.parse().ok()?;
        (puid == uid).then(|| name.to_string())
    })
}

/// Run a command as root via the system pkexec (polkit asks the
/// user on their desktop). Shared by run_elevated and bootc_upgrade.
#[cfg(unix)]
async fn run_pkexec(args: &[String], timeout_secs: u64) -> CmdOut {
    match pkexec_path() {
        Ok(pk) => run_prog(pk, args, timeout_secs).await,
        Err(e) => CmdOut {
            code: None,
            stdout: String::new(),
            stderr: e,
            timed_out: false,
        },
    }
}

/// run_prog with extra environment variables for the child.
async fn run_prog_env(
    prog: &str,
    args: &[String],
    timeout_secs: u64,
    env: &[(&str, &str)],
) -> CmdOut {
    let child = Command::new(prog)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return CmdOut {
                code: None,
                stdout: String::new(),
                stderr: format!("failed to spawn {prog}: {e}"),
                timed_out: false,
            }
        }
    };
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf).await;
        }
        buf
    });
    let (status, timed_out) =
        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
            Ok(Ok(s)) => (Some(s), false),
            Ok(Err(e)) => {
                return CmdOut {
                    code: None,
                    stdout: String::new(),
                    stderr: format!("wait failed: {e}"),
                    timed_out: false,
                }
            }
            Err(_) => {
                let _ = child.kill().await;
                (None, true)
            }
        };
    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();
    CmdOut {
        code: status.and_then(|s| s.code()),
        stdout: truncate(String::from_utf8_lossy(&stdout).into_owned(), MAX_OUTPUT),
        stderr: truncate(String::from_utf8_lossy(&stderr).into_owned(), MAX_OUTPUT),
        timed_out,
    }
}

/// Run a shell command line via `sh -c`.
#[cfg(unix)]
async fn run_shell(command: &str, timeout_secs: u64) -> CmdOut {
    run_prog("sh", &["-c".into(), command.into()], timeout_secs).await
}

/// Run a command line in the platform shell (Windows:
/// PowerShell, in the service's SYSTEM context).
#[cfg(windows)]
async fn run_shell(command: &str, timeout_secs: u64) -> CmdOut {
    run_prog(
        "powershell",
        &[
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            command.into(),
        ],
        timeout_secs,
    )
    .await
}

/// Run a command line with root privileges. Linux: via pkexec,
/// so the user approves on their desktop. Windows: the service
/// already runs as SYSTEM, so elevated execution is just
/// execution — no prompt exists on this path, ever, by design
/// (see docs/windows-port.md).
#[cfg(unix)]
async fn run_elevated_shell(command: &str, timeout_secs: u64) -> CmdOut {
    run_pkexec(
        &["sh".into(), "-c".into(), command.into()],
        timeout_secs,
    )
    .await
}

#[cfg(windows)]
async fn run_elevated_shell(command: &str, timeout_secs: u64) -> CmdOut {
    run_shell(command, timeout_secs).await
}

// ── GUI input (ydotool) ─────────────────────────────────────
// Pointer and keyboard injection go through ydotool, which talks
// to the ydotoold daemon (a system service owning /dev/uinput).
// When the daemon is not running, ydotool's own error says so;
// run_ydotool appends the fix so the failure is actionable.

async fn run_ydotool(args: &[&str]) -> Value {
    let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    // Pin the daemon socket: ydotool's default path follows
    // XDG_RUNTIME_DIR, which differs between the root daemon and
    // the user session, so an unpinned client looks in the wrong
    // place. /tmp/.ydotool_socket is where the Niello image runs
    // the daemon; an explicit YDOTOOL_SOCKET in Flux's own
    // environment wins when set.
    let socket = std::env::var("YDOTOOL_SOCKET")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp/.ydotool_socket".to_string());
    // Resolve by absolute path first, like pkexec: a Flux instance
    // whose PATH lacks /usr/bin (service contexts vary) otherwise
    // fails every GUI tool with a bare ENOENT even though ydotool
    // is installed (hit live 2026-12-05).
    let bin = ["/usr/bin/ydotool", "/usr/local/bin/ydotool"]
        .iter()
        .find(|p| std::path::Path::new(p).exists())
        .copied()
        .unwrap_or("ydotool");
    let out = run_prog_env(bin, &argv, 30, &[("YDOTOOL_SOCKET", &socket)]).await;
    if out.code == Some(0) {
        return text_result("ok".to_string(), false);
    }
    // ydotool prints its errors to stdout, not stderr — surface
    // whichever stream has content.
    let mut msg = if !out.stderr.trim().is_empty() {
        out.stderr.trim().to_string()
    } else if !out.stdout.trim().is_empty() {
        out.stdout.trim().to_string()
    } else {
        format!("ydotool failed (exit {:?})", out.code)
    };
    if msg.contains("socket") || msg.contains("failed to spawn") {
        msg.push_str(
            "\nHint: GUI input needs the ydotool package installed and its service running: systemctl enable --now ydotool",
        );
    }
    text_result(msg, true)
}

fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| v.as_i64())
}

/// evdev keycode for a key name — ydotool's `key` takes raw
/// keycodes only, so Flux maps the common names. Letters, digits,
/// function keys, navigation, and modifiers.
fn keycode(name: &str) -> Option<u32> {
    let code = match name.to_ascii_lowercase().as_str() {
        "esc" | "escape" => 1,
        "backspace" => 14,
        "tab" => 15,
        "enter" | "return" => 28,
        "ctrl" | "control" => 29,
        "shift" => 42,
        "alt" => 56,
        "space" => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "meta" | "super" | "win" => 125,
        "a" => 30,
        "b" => 48,
        "c" => 46,
        "d" => 32,
        "e" => 18,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "i" => 23,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        "m" => 50,
        "n" => 49,
        "o" => 24,
        "p" => 25,
        "q" => 16,
        "r" => 19,
        "s" => 31,
        "t" => 20,
        "u" => 22,
        "v" => 47,
        "w" => 17,
        "x" => 45,
        "y" => 21,
        "z" => 44,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "-" => 12,
        "=" => 13,
        "[" => 26,
        "]" => 27,
        ";" => 39,
        "'" => 40,
        "`" => 41,
        "\\" => 43,
        "," => 51,
        "." => 52,
        "/" => 53,
        _ => return None,
    };
    Some(code)
}

/// Build the ydotool `key` argument list for a combo like
/// "ctrl+c" or a single key like "enter": keys down in order,
/// then up in reverse order.
fn key_sequence(combo: &str) -> Result<Vec<String>, String> {
    let parts: Vec<&str> = combo.split('+').map(|p| p.trim()).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!("bad key combo: {combo:?}"));
    }
    let mut codes = Vec::new();
    for part in &parts {
        match keycode(part) {
            Some(c) => codes.push(c),
            None => {
                return Err(format!(
                    "unknown key {part:?} — use enter, esc, tab, space, backspace, delete, home/end, pageup/pagedown, up/down/left/right, f1-f12, a-z, 0-9, or combos like ctrl+c"
                ))
            }
        }
    }
    let mut seq: Vec<String> = codes.iter().map(|c| format!("{c}:1")).collect();
    seq.extend(codes.iter().rev().map(|c| format!("{c}:0")));
    Ok(seq)
}

fn cmd_result(out: CmdOut) -> Value {
    let mut text = String::new();
    if out.timed_out {
        text.push_str("[timed out]\n");
    }
    text.push_str(&out.stdout);
    if !out.stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&out.stderr);
    }
    if text.is_empty() {
        text = format!("(no output, exit code {:?})", out.code);
    }
    let is_error = out.timed_out || out.code != Some(0);
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

/// Canonicalise `path` and require it to live under the user's home.
/// Handles not-yet-created files/dirs (write_file creates parents
/// afterwards): canonicalise the nearest existing ancestor, then
/// re-attach the remaining components, resolving `.`/`..` lexically
/// so a `..` in the new tail can't climb out of home.
fn path_in_home(home: &Path, path: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(path);
    let abs = if p.is_absolute() {
        p
    } else {
        home.join(p)
    };
    let home_canon = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());

    // Existing path: canonicalise resolves everything, symlinks too.
    if let Ok(c) = abs.canonicalize() {
        return if c.starts_with(&home_canon) {
            Ok(c)
        } else {
            Err(format!(
                "refused: {} is outside the home directory",
                c.display()
            ))
        };
    }

    // Walk up to the nearest existing ancestor.
    let mut ancestor = abs.as_path();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let canon_ancestor = loop {
        match ancestor.canonicalize() {
            Ok(c) => break c,
            Err(_) => match ancestor.file_name() {
                Some(name) => {
                    rest.push(name.to_os_string());
                    ancestor = ancestor.parent().ok_or("cannot resolve path")?;
                }
                None => return Err(format!("cannot resolve path {}", abs.display())),
            },
        }
    };
    if !canon_ancestor.starts_with(&home_canon) {
        return Err(format!(
            "refused: {} is outside the home directory",
            canon_ancestor.display()
        ));
    }
    let mut out = canon_ancestor;
    for part in rest.iter().rev() {
        let s = part.to_string_lossy();
        if s == "." {
            continue;
        } else if s == ".." {
            if out == home_canon || !out.pop() {
                return Err("refused: path climbs out of the home directory".into());
            }
        } else {
            out.push(part);
        }
    }
    if out.starts_with(&home_canon) {
        Ok(out)
    } else {
        Err(format!(
            "refused: {} is outside the home directory",
            out.display()
        ))
    }
}

fn arg_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("missing required string argument: {key}"))
}

fn arg_u64(args: &Value, key: &str, default: u64) -> u64 {
    args.get(key).and_then(|v| v.as_u64()).unwrap_or(default)
}

// ── per-platform tool helpers ────────────────────────────────

/// The home directory the file tools scope to. Linux: the
/// daemon user's home. Windows: the service is SYSTEM and has
/// no meaningful home, so this resolves to the active console
/// user's profile (via the capture agent) or the owner profile
/// setup recorded.
#[cfg(unix)]
async fn file_home(state: &AppState) -> Result<PathBuf, String> {
    Ok(state.home.clone())
}

#[cfg(windows)]
async fn file_home(state: &AppState) -> Result<PathBuf, String> {
    let sd = state.state_dir.clone();
    tokio::task::spawn_blocking(move || platform::windows::file_home(&sd))
        .await
        .map_err(|e| format!("file-home task failed: {e}"))?
}

#[cfg(unix)]
async fn svc_status(unit: &str) -> CmdOut {
    run_prog(
        "systemctl",
        &[
            "--user".into(),
            "status".into(),
            "--no-pager".into(),
            unit.to_string(),
        ],
        30,
    )
    .await
}

#[cfg(windows)]
async fn svc_status(unit: &str) -> CmdOut {
    platform::windows::service_status(unit).await
}

#[cfg(unix)]
async fn svc_restart(unit: &str) -> CmdOut {
    run_prog(
        "systemctl",
        &["--user".into(), "restart".into(), unit.to_string()],
        60,
    )
    .await
}

#[cfg(windows)]
async fn svc_restart(unit: &str) -> CmdOut {
    platform::windows::service_restart(unit).await
}

#[cfg(unix)]
async fn journal_read(unit: Option<&str>, lines: u64) -> CmdOut {
    let lines_s = lines.to_string();
    let mut a: Vec<String> = vec!["--user".into(), "--no-pager".into(), "-n".into(), lines_s];
    if let Some(u) = unit {
        a.push("-u".into());
        a.push(u.to_string());
    }
    run_prog("journalctl", &a, 30).await
}

#[cfg(windows)]
async fn journal_read(unit: Option<&str>, lines: u64) -> CmdOut {
    platform::windows::journal(unit, lines).await
}

#[cfg(unix)]
async fn system_info_text(_state: &AppState) -> String {
    let hostname = run_prog("hostname", &[], 10).await.stdout.trim().to_string();
    let kernel = run_prog("uname", &["-r".into()], 10)
        .await
        .stdout
        .trim()
        .to_string();
    let uptime = run_prog("uptime", &["-p".into()], 10)
        .await
        .stdout
        .trim()
        .to_string();
    let user = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
    let os = std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("PRETTY_NAME="))
        .map(|l| {
            l.trim_start_matches("PRETTY_NAME=")
                .trim_matches('"')
                .to_string()
        })
        .unwrap_or_else(|| "unknown".into());
    let bootc = run_prog("bootc", &["status".into()], 30).await;
    let bootc_text = if bootc.code == Some(0) {
        truncate(bootc.stdout, 4_000)
    } else {
        "(bootc status unavailable)".into()
    };
    format!(
        "host: {hostname}\nuser: {user}\nos: {os}\nkernel: {kernel}\nuptime: {uptime}\n\nbootc status:\n{bootc_text}"
    )
}

#[cfg(windows)]
async fn system_info_text(_state: &AppState) -> String {
    platform::windows::system_info_text().await
}

/// The unsupported-on-this-platform tool result.
/// Used by the Windows tool arms; Linux implements every tool.
#[cfg_attr(unix, allow(dead_code))]
fn unsupported(tool: &str, platform_name: &str, why: &str) -> Value {
    text_result(
        format!("{tool} is not supported on {platform_name}: {why}"),
        true,
    )
}

// ── tools ────────────────────────────────────────────────────

fn tool_list() -> Value {
    json!([
        {
            "name": "run_command",
            "description": "Run a shell command as the user (sh -c) and return its output. This is the general-purpose tool: anything the user can do from their own terminal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The shell command line to run" },
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 60)" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "run_elevated",
            "description": "Run a shell command as root via pkexec. The user is ALWAYS asked: polkit shows an authentication dialog on their desktop and the command runs only if they approve. A denial or dismissed dialog comes back as an error.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The shell command line to run as root" },
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 300 — includes the time the user takes to answer the dialog)" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "bootc_status",
            "description": "Show bootc status for this system (current image, staged updates, rollback availability).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "bootc_upgrade",
            "description": "Run `bootc upgrade` as root via pkexec (the user is asked on their desktop first). Downloads and stages the newest OS image; it takes effect on the next reboot. Long-running: default timeout 1200s.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 1200)" }
                }
            }
        },
        {
            "name": "read_file",
            "description": "Read a text file from the user's home directory.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        },
        {
            "name": "write_file",
            "description": "Write a text file in the user's home directory (creating parent directories). Overwrites existing files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }
        },
        {
            "name": "service_status",
            "description": "Status of a systemd user service (systemctl --user status).",
            "inputSchema": {
                "type": "object",
                "properties": { "unit": { "type": "string", "description": "Unit name, e.g. noctalia.service" } },
                "required": ["unit"]
            }
        },
        {
            "name": "service_restart",
            "description": "Restart a systemd user service (systemctl --user restart).",
            "inputSchema": {
                "type": "object",
                "properties": { "unit": { "type": "string" } },
                "required": ["unit"]
            }
        },
        {
            "name": "journal",
            "description": "Read recent systemd user journal entries, optionally for one unit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "unit": { "type": "string", "description": "Optional unit name to filter by" },
                    "lines": { "type": "integer", "description": "Number of lines (default 100)" }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "Take a screenshot of the user's desktop (grim) and return it as an image, so you can see the current state of the screen.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "pointer_move",
            "description": "Move the mouse pointer to absolute screen coordinates (ydotool). (0,0) is the top-left of the display layout. Pair with screenshot to aim at GUI elements.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "pointer_move_relative",
            "description": "Move the mouse pointer by a relative offset in pixels (ydotool). Negative values move left/up.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dx": { "type": "integer" },
                    "dy": { "type": "integer" }
                },
                "required": ["dx", "dy"]
            }
        },
        {
            "name": "pointer_click",
            "description": "Click a mouse button at the current pointer position (ydotool). Button is left (default), right, or middle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "button": { "type": "string", "enum": ["left", "right", "middle"] }
                }
            }
        },
        {
            "name": "type_text",
            "description": "Type a string of text as keyboard input (ydotool), into whatever window currently has focus.",
            "inputSchema": {
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }
        },
        {
            "name": "key_press",
            "description": "Press a key or key combination (ydotool): a name like enter, esc, tab, space, backspace, delete, up, f5, or a combo like ctrl+c, alt+f4, ctrl+shift+t.",
            "inputSchema": {
                "type": "object",
                "properties": { "key": { "type": "string" } },
                "required": ["key"]
            }
        },
        {
            "name": "system_info",
            "description": "Basic facts about this machine: hostname, OS, kernel, uptime, user, and bootc image summary.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "tailscale_status",
            "description": "Status of the Tailscale connection Flux manages: mode (adopted system install or bundled), daemon service state, backend state, online, DNS name, addresses, and the recorded intent (up/down).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "tailscale_up",
            "description": "Bring the Tailscale connection up (records intent up). Starts tailscaled if needed; on a machine that has never logged in this runs the login flow — the user may need to approve a polkit dialog and open the login link on their desktop, so it can take a while.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "tailscale_down",
            "description": "Take the Tailscale connection down and record intent down (the daemon will not bring it back up until tailscale_up). Acknowledge-first: this returns immediately and the connection drops about a second later — the caller usually arrives over the tailnet being severed. Bring it back with tailscale_up, or `flux tailscale up` on the machine.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

async fn call_tool(state: &AppState, name: &str, args: &Value) -> Value {
    audit(state, name, args).await;
    // Windows scope cut (2026-12-21): no keyboard/mouse control.
    // The tools stay in the list (one tool surface across
    // platforms) and answer honestly instead of pretending.
    #[cfg(windows)]
    if matches!(
        name,
        "pointer_move"
            | "pointer_move_relative"
            | "pointer_click"
            | "type_text"
            | "key_press"
    ) {
        return unsupported(
            name,
            "Windows",
            "GUI input is not part of the Windows port — the capture agent is capture-only (screenshots). Use the Linux desktop for pointer and keyboard control.",
        );
    }
    match name {
        "run_command" => match arg_str(args, "command") {
            Ok(cmd) => cmd_result(run_shell(&cmd, arg_u64(args, "timeout_secs", 60)).await),
            Err(e) => text_result(e, true),
        },
        "run_elevated" => match arg_str(args, "command") {
            Ok(cmd) => {
                let out = run_elevated_shell(&cmd, arg_u64(args, "timeout_secs", 300)).await;
                cmd_result(out)
            }
            Err(e) => text_result(e, true),
        },
        "bootc_status" => {
            #[cfg(windows)]
            {
                unsupported(
                    "bootc_status",
                    "Windows",
                    "bootc is the Linux/Niello image manager and has no Windows equivalent.",
                )
            }
            #[cfg(unix)]
            {
                let out = run_prog("bootc", &["status".into()], 60).await;
                cmd_result(out)
            }
        }
        "bootc_upgrade" => {
            #[cfg(windows)]
            {
                unsupported(
                    "bootc_upgrade",
                    "Windows",
                    "bootc is the Linux/Niello image manager and has no Windows equivalent.",
                )
            }
            #[cfg(unix)]
            {
                let out = run_pkexec(
                    &["bootc".into(), "upgrade".into()],
                    arg_u64(args, "timeout_secs", 1200),
                )
                .await;
                cmd_result(out)
            }
        }
        "read_file" => {
            let res = async {
                let p = arg_str(args, "path")?;
                let home = file_home(state).await?;
                path_in_home(&home, &p)
            }
            .await;
            match res {
                Ok(path) => match tokio::fs::read_to_string(&path).await {
                    Ok(content) => text_result(truncate(content, MAX_OUTPUT), false),
                    Err(e) => text_result(format!("read failed: {e}"), true),
                },
                Err(e) => text_result(e, true),
            }
        }
        "write_file" => {
            let res = async {
                let p = arg_str(args, "path")?;
                let content = arg_str(args, "content")?;
                let home = file_home(state).await?;
                let path = path_in_home(&home, &p)?;
                Ok::<(PathBuf, String), String>((path, content))
            }
            .await;
            match res {
                Ok((path, content)) => {
                    if let Some(parent) = path.parent() {
                        let _ = tokio::fs::create_dir_all(parent).await;
                    }
                    match tokio::fs::write(&path, content).await {
                        Ok(()) => text_result(format!("wrote {}", path.display()), false),
                        Err(e) => text_result(format!("write failed: {e}"), true),
                    }
                }
                Err(e) => text_result(e, true),
            }
        }
        "service_status" => match arg_str(args, "unit") {
            Ok(unit) => {
                let out = svc_status(&unit).await;
                // Status exits non-zero for inactive units on
                // both platforms; the output is still the
                // answer, so don't flag it.
                let mut r = cmd_result(out);
                r["isError"] = json!(false);
                r
            }
            Err(e) => text_result(e, true),
        },
        "service_restart" => match arg_str(args, "unit") {
            Ok(unit) => {
                let out = svc_restart(&unit).await;
                cmd_result(out)
            }
            Err(e) => text_result(e, true),
        },
        "journal" => {
            let lines = arg_u64(args, "lines", 100);
            let unit = args.get("unit").and_then(|v| v.as_str());
            let out = journal_read(unit, lines).await;
            cmd_result(out)
        }
        "screenshot" => {
            // Windows: the capture agent in the active console
            // session grabs the desktop (the service itself sits
            // in session 0 with no desktop to capture).
            #[cfg(windows)]
            {
                match tokio::task::spawn_blocking(platform::windows::screenshot_png).await {
                    Ok(Ok(buf)) => json!({
                        "content": [{
                            "type": "image",
                            "data": B64.encode(&buf),
                            "mimeType": "image/png"
                        }],
                        "isError": false
                    }),
                    Ok(Err(e)) => text_result(format!("screenshot failed: {e}"), true),
                    Err(e) => text_result(format!("screenshot task failed: {e}"), true),
                }
            }
            #[cfg(unix)]
            {
            // grim writes the PNG to stdout when the output is "-".
            let child = Command::new("grim")
                .args(["-t", "png", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            match child {
                Ok(mut child) => {
                    let mut buf = Vec::new();
                    let mut ok = false;
                    if let Some(mut so) = child.stdout.take() {
                        let read = tokio::time::timeout(
                            Duration::from_secs(30),
                            so.read_to_end(&mut buf),
                        )
                        .await;
                        ok = matches!(read, Ok(Ok(_)));
                    }
                    let _ = child.wait().await;
                    if ok && !buf.is_empty() {
                        json!({
                            "content": [{
                                "type": "image",
                                "data": B64.encode(&buf),
                                "mimeType": "image/png"
                            }],
                            "isError": false
                        })
                    } else {
                        text_result(
                            "screenshot failed: grim produced no image (is a Wayland session running?)"
                                .into(),
                            true,
                        )
                    }
                }
                Err(e) => text_result(format!("screenshot failed: cannot run grim: {e}"), true),
            }
            }
        }
        "system_info" => text_result(system_info_text(state).await, false),
        "pointer_move" => match (arg_i64(args, "x"), arg_i64(args, "y")) {
            (Some(x), Some(y)) => {
                run_ydotool(&[
                    "mousemove",
                    "--absolute",
                    "-x",
                    &x.to_string(),
                    "-y",
                    &y.to_string(),
                ])
                .await
            }
            _ => text_result("pointer_move needs integer x and y".to_string(), true),
        },
        "pointer_move_relative" => match (arg_i64(args, "dx"), arg_i64(args, "dy")) {
            (Some(dx), Some(dy)) => {
                run_ydotool(&["mousemove", "-x", &dx.to_string(), "-y", &dy.to_string()]).await
            }
            _ => text_result(
                "pointer_move_relative needs integer dx and dy".to_string(),
                true,
            ),
        },
        "pointer_click" => {
            let button = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left");
            match button {
                "left" | "right" | "middle" => {
                    let code = match button {
                        "left" => "0xC0",
                        "right" => "0xC1",
                        _ => "0xC2",
                    };
                    run_ydotool(&["click", code]).await
                }
                other => text_result(
                    format!("unknown button {other:?} — use left, right, or middle"),
                    true,
                ),
            }
        }
        "type_text" => match arg_str(args, "text") {
            Ok(text) => run_ydotool(&["type", "--", &text]).await,
            Err(e) => text_result(e, true),
        },
        "key_press" => match arg_str(args, "key") {
            Ok(key) => match key_sequence(&key) {
                Ok(seq) => {
                    let mut argv: Vec<&str> = vec!["key"];
                    argv.extend(seq.iter().map(|s| s.as_str()));
                    run_ydotool(&argv).await
                }
                Err(e) => text_result(e, true),
            },
            Err(e) => text_result(e, true),
        },
        "tailscale_status" => {
            let sd = state.state_dir.clone();
            let st = tokio::task::spawn_blocking(move || tsmanager::status(&sd))
                .await
                .unwrap_or_default();
            text_result(
                serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string()),
                false,
            )
        }
        "tailscale_up" => {
            let sd = state.state_dir.clone();
            match tokio::task::spawn_blocking(move || tsmanager::up(&sd)).await {
                Ok(Ok(st)) => text_result(
                    format!(
                        "tailscale is up\n{}",
                        serde_json::to_string_pretty(&st).unwrap_or_default()
                    ),
                    false,
                ),
                Ok(Err(e)) => text_result(format!("tailscale up failed: {e}"), true),
                Err(e) => text_result(format!("tailscale up task failed: {e}"), true),
            }
        }
        "tailscale_down" => {
            // Acknowledge first, act a breath later: the caller
            // almost certainly arrived over the connection this
            // severs, so the response must get out before the
            // drop. The down itself runs detached.
            let sd = state.state_dir.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = tokio::task::spawn_blocking(move || tsmanager::down(&sd)).await;
            });
            text_result(
                "tailscale is going down (intent recorded: down — the daemon will not bring it back up). This connection will drop. Bring it back with the tailscale_up tool once the tailnet is reachable again, or `flux tailscale up` on the machine itself."
                    .to_string(),
                false,
            )
        }
        _ => text_result(format!("unknown tool: {name}"), true),
    }
}

// ── HTTP / JSON-RPC ──────────────────────────────────────────

fn json_response(status: StatusCode, value: &Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

async fn handle_mcp(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: String,
) -> Response {
    // Auth: the bearer token, or a peer listed in FLUX_TRUST_PEER
    // (an approved tailnet device, authenticated by the tailnet
    // itself). The token stays required for every other peer.
    let peer_trusted = state.trusted_peers.contains(&peer.ip());
    let auth_ok = peer_trusted
        || headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|t| constant_time_eq(t.trim(), &state.token))
            .unwrap_or(false);
    if !auth_ok {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        );
    }

    let req: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                }),
            );
        }
    };

    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = req.get("id").cloned().unwrap_or(Value::Null);

    // Notifications have no id and expect no response body.
    if id.is_null() || method.starts_with("notifications/") {
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap();
    }

    let result = match method {
        "initialize" => {
            let requested = req
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str())
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion": requested,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "flux",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tool_list() }),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(json!({}));
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            call_tool(&state, name, &args).await
        }
        _ => {
            return json_response(
                StatusCode::OK,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("method not found: {method}") }
                }),
            );
        }
    };

    json_response(
        StatusCode::OK,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
}

async fn health() -> Response {
    json_response(
        StatusCode::OK,
        &json!({ "status": "ok", "server": "flux", "version": env!("CARGO_PKG_VERSION") }),
    )
}

/// Entry point. Bare `flux` (and `flux serve`) runs the server —
/// the systemd/Homebrew services invoke it with no arguments and
/// must see exactly the historical behavior. Anything else is a
/// CLI command handled by the cli module.
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match cli::parse(&argv) {
        Ok(cli::Cli::Serve) => serve_entry(),
        Ok(cmd) => std::process::exit(cli::run(cmd, &argv)),
        Err(e) => {
            eprintln!("flux: {e}\n\n{}", cli::USAGE);
            std::process::exit(2);
        }
    }
}

/// Platform entry for the server: on Linux a plain runtime;
/// on Windows the SCM dispatcher gets first claim (see
/// platform::windows::serve_entry) with a console fallback.
#[cfg(unix)]
fn serve_entry() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(serve());
}

#[cfg(windows)]
fn serve_entry() {
    platform::windows::serve_entry();
}

async fn serve() {
    let home = home_dir();
    let state_dir = platform::state_dir(&home);
    let _ = std::fs::create_dir_all(&state_dir);
    // Windows services do not inherit a user environment; setup
    // records configuration in flux.conf there. No-op on Linux.
    platform::apply_config_file(&state_dir);
    let token = resolve_token(&home, &state_dir);
    let bind_raw = std::env::var("FLUX_BIND").unwrap_or_else(|_| "127.0.0.1:8377".to_string());
    let trust_raw = std::env::var("FLUX_TRUST_PEER").unwrap_or_default();
    // Flux owns the Tailscale connection (tsmanager): make sure
    // it is up before anything resolves through the tailnet. A
    // recorded intent of "down" wins — the user put it down on
    // purpose, and the daemon does not fight them.
    let tailscale_bind = bind_raw == "tailscale" || bind_raw.starts_with("tailscale:");
    let needs_tailscale = tailscale_bind || trust_raw.contains("name:");
    if tsmanager::read_intent(&state_dir) == tsmanager::Intent::Down {
        eprintln!(
            "flux: tailscale intent is down (`flux tailscale down`) — leaving the connection alone"
        );
        if needs_tailscale {
            eprintln!(
                "flux: FLUX_BIND/FLUX_TRUST_PEER still reference the tailnet; run `flux tailscale up` to restore it"
            );
        }
    } else {
        // Interactive login at startup only when the bind/trust
        // config actually needs the tailnet (the historical first
        // -run flow); otherwise the ensure is best-effort and a
        // backend waiting on login is noted, not blocking.
        match tsmanager::ensure_up(&state_dir, needs_tailscale) {
            Ok(_) => {}
            Err(e) => {
                // Never exit over this. The daemon is the thing
                // that reports what is wrong (control socket +
                // `flux tailscale status`), and for a tailscale
                // bind the retry loop below keeps working at it
                // while the user fixes the cause. Exiting here
                // stranded fresh installs with no daemon running
                // and nothing left to ask (2026-12-07).
                eprintln!("flux: warning: tailscale is not up: {e}");
                if needs_tailscale {
                    eprintln!(
                        "flux: run `flux tailscale up` to bring it up; Flux keeps retrying in the meantime"
                    );
                }
            }
        }
    }
    // The bind address is resolved in the bind step below: for a
    // tailscale bind, resolution is part of the retry loop (the
    // address does not exist until the tailnet login completes).
    let trusted_peers = parse_trusted_peers(&trust_raw);
    if !trusted_peers.is_empty() {
        let list: Vec<String> = trusted_peers.iter().map(|ip| ip.to_string()).collect();
        eprintln!(
            "flux: trusting peer(s) {} in place of the bearer token",
            list.join(", ")
        );
    }

    let state = Arc::new(AppState {
        token,
        trusted_peers,
        home,
        state_dir,
    });

    // Local control channel — the CLI's path to the daemon, which
    // keeps working when the tailnet (the MCP transport) is down.
    // (Unix socket on Linux, named pipe on Windows.)
    control::start(state.state_dir.clone());

    // Windows only: keep the capture agent alive in the active
    // console session. No-op on Linux.
    platform::spawn_agent_watcher(state.state_dir.clone());

    let app = Router::new()
        .route("/mcp", post(handle_mcp))
        .route("/health", get(health))
        .with_state(state);

    let (listener, bind) = if tailscale_bind {
        // A tailscale bind names an address that exists only once
        // the tailnet login completes — minutes on a first run
        // (browser authorization), and longer when the user first
        // has to fix something (install the daemon, grant operator
        // rights). Giving up or dying here strands the install
        // with no daemon left to ask what is wrong. Instead:
        // resolve-and-retry forever, with backoff. The control
        // socket spawned above is already serving, so
        // `flux tailscale status` explains the wait and
        // `flux tailscale up` ends it.
        let mut delay = 2u64;
        let mut tries = 0u64;
        loop {
            tries += 1;
            match resolve_bind(&bind_raw) {
                Ok(addr) => match tokio::net::TcpListener::bind(&addr).await {
                    Ok(listener) => break (listener, addr),
                    Err(e) => {
                        if tries == 1 || tries % 15 == 0 {
                            eprintln!("flux: cannot bind {addr} yet ({e}); retrying");
                        }
                    }
                },
                Err(e) => {
                    if tries == 1 || tries % 15 == 0 {
                        eprintln!("flux: waiting for the tailnet before binding ({e})");
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(30);
        }
    } else {
        let bind = match resolve_bind(&bind_raw) {
            Ok(bind) => bind,
            Err(e) => {
                eprintln!("flux: cannot resolve FLUX_BIND={bind_raw}: {e}");
                std::process::exit(1);
            }
        };
        // Bind with patience, but bounded: a literal address that
        // never appears is a configuration error, not a wait.
        // Panicking after the retries crash-loops the service
        // until systemd's start limit kills it (seen 2026-12-05),
        // which is still the honest end for a bad literal — the
        // journal says exactly which address failed.
        let listener = {
            let mut attempts = 0;
            loop {
                match tokio::net::TcpListener::bind(&bind).await {
                    Ok(listener) => break listener,
                    Err(e) => {
                        attempts += 1;
                        if attempts >= 90 {
                            panic!("flux: cannot bind {bind} after {attempts} attempts: {e}");
                        }
                        if attempts == 1 {
                            eprintln!("flux: cannot bind {bind} yet ({e}); retrying every 2s");
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        };
        (listener, bind)
    };
    eprintln!("flux: listening on {bind} (MCP at /mcp)");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .expect("server error");
}

/// Resolves when the platform asks the daemon to stop. Linux:
/// never (systemd stops the process). Windows: the SCM's
/// Stop/Shutdown control, relayed by the service host.
async fn shutdown_signal() {
    #[cfg(windows)]
    {
        loop {
            if platform::shutdown_requested() {
                eprintln!("flux: service stop requested — shutting down");
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    #[cfg(unix)]
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn username_lookup_matches_the_uid() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                      akinus:x:1000:1000::/home/akinus:/bin/zsh\n";
        assert_eq!(username_for_uid(passwd, 1000).as_deref(), Some("akinus"));
        assert_eq!(username_for_uid(passwd, 0).as_deref(), Some("root"));
        assert_eq!(username_for_uid(passwd, 999), None);
    }

    #[cfg(unix)]
    #[test]
    fn provision_script_grants_the_operator() {
        let script = provision_script(
            Path::new("/tmp/tailscaled-flux.service"),
            Some(Path::new("/home/linuxbrew/.linuxbrew/libexec/tailscale")),
            Some("akinus"),
        );
        assert!(
            script.contains("systemctl enable --now tailscaled-flux"),
            "{script}"
        );
        assert!(script.contains("set --operator=akinus"), "{script}");
        let bare = provision_script(Path::new("/tmp/u.service"), None, None);
        assert!(!bare.contains("--operator"), "{bare}");
    }
}
