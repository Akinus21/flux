//! Tailscale management — the daemon owns the connection.
//!
//! Tailscale is a Flux *dependency*, not a standalone thing the
//! user manages by hand. This module is the single control plane:
//! the daemon's startup path, the MCP tools, the control socket,
//! and the CLI all go through here.
//!
//! Two modes:
//! - **Adopt**: the machine has its own Tailscale install (the
//!   Niello image bakes one in). Flux manages the system
//!   `tailscaled` service and the system CLI — the node identity
//!   and address are the machine's own and stay untouched.
//! - **Bundled**: no system install. Flux uses the Tailscale
//!   binaries shipped with it and the `tailscaled-flux` unit the
//!   provisioning path installs.
//!
//! Intent: `tailscale down` (by any route) records intent "down"
//! in the state dir, and the daemon will not fight it — restarts
//! leave the connection down until an explicit `up`. No file (or
//! anything unreadable) means intent "up": a Flux that owns the
//! connection defaults to keeping it connected.

use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intent {
    Up,
    Down,
}

impl Intent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Intent::Up => "up",
            Intent::Down => "down",
        }
    }
}

/// Parse the intent file's content. Anything that is not clearly
/// "down" is "up" — the file is written only by Flux itself, and
/// the safe default for a connection manager is to connect.
pub fn parse_intent(raw: &str) -> Intent {
    if raw.trim().eq_ignore_ascii_case("down") {
        Intent::Down
    } else {
        Intent::Up
    }
}

fn intent_path(state_dir: &Path) -> PathBuf {
    state_dir.join("tailscale-intent")
}

pub fn read_intent(state_dir: &Path) -> Intent {
    match std::fs::read_to_string(intent_path(state_dir)) {
        Ok(raw) => parse_intent(&raw),
        Err(_) => Intent::Up,
    }
}

pub fn write_intent(state_dir: &Path, intent: Intent) -> Result<(), String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create {}: {e}", state_dir.display()))?;
    std::fs::write(intent_path(state_dir), format!("{}\n", intent.as_str()))
        .map_err(|e| format!("cannot write the tailscale intent file: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TsMode {
    /// Manage the machine's own Tailscale install.
    Adopt,
    /// Manage the copy bundled with Flux.
    Bundled,
}

impl TsMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            TsMode::Adopt => "adopt",
            TsMode::Bundled => "bundled",
        }
    }
}

/// On Windows the runtime path is adopt-only; this stays for
/// the shared tests.
#[cfg_attr(windows, allow(dead_code))]
pub fn mode_for(system_installed: bool) -> TsMode {
    if system_installed {
        TsMode::Adopt
    } else {
        TsMode::Bundled
    }
}

pub fn detect_mode() -> TsMode {
    #[cfg(windows)]
    {
        // Windows is adopt-only: there is no bundled daemon to
        // manage, whether or not Tailscale is installed yet.
        TsMode::Adopt
    }
    #[cfg(not(windows))]
    mode_for(crate::system_tailscale_installed())
}

/// The OS service that runs the tailscaled daemon in each
/// mode: a systemd unit on Linux, an SCM service on Windows
/// (adopt-only there — the MSI registers "Tailscale").
pub fn daemon_unit(mode: TsMode) -> &'static str {
    match mode {
        TsMode::Adopt => {
            if cfg!(windows) {
                "Tailscale"
            } else {
                "tailscaled"
            }
        }
        TsMode::Bundled => "tailscaled-flux",
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TsStatus {
    /// "adopt" or "bundled".
    pub mode: String,
    /// "up" or "down" — the recorded user intent.
    pub intent: String,
    pub daemon_unit: String,
    /// None when the daemon's service state cannot be determined.
    pub daemon_active: Option<bool>,
    /// BackendState from `tailscale status --json`
    /// ("Running", "Stopped", "NeedsLogin", ...); None when the
    /// status cannot be read at all (daemon down, CLI missing).
    pub backend_state: Option<String>,
    pub online: bool,
    pub dns_name: Option<String>,
    pub ips: Vec<String>,
    /// The one next step that would fix the most broken part of
    /// this status, when there is one — so a status report never
    /// just describes a corpse. None when the state is healthy
    /// or deliberate (intent down).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
}

/// Full `tailscale status --json`, parsed. Reads stdout regardless
/// of exit code — the CLI exits nonzero in several not-running
/// states while still printing the document.
fn status_json() -> Option<serde_json::Value> {
    let out = std::process::Command::new(crate::tailscale_cli())
        .args(["status", "--json"])
        .output()
        .ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// Is the daemon's OS service active? None when the answer
/// cannot be determined.
fn service_active(unit: &str) -> Option<bool> {
    crate::platform::daemon_service_active(unit)
}

/// Gather the full status. Never fails: anything unreadable is
/// reported as None/unknown in the struct.
pub fn status(state_dir: &Path) -> TsStatus {
    let mode = detect_mode();
    let unit = daemon_unit(mode);
    let mut st = TsStatus {
        mode: mode.as_str().to_string(),
        intent: read_intent(state_dir).as_str().to_string(),
        daemon_unit: unit.to_string(),
        daemon_active: service_active(unit),
        ..Default::default()
    };
    if let Some(doc) = status_json() {
        st.backend_state = doc
            .get("BackendState")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if let Some(self_node) = doc.get("Self") {
            st.online = self_node
                .get("Online")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            st.dns_name = self_node
                .get("DNSName")
                .and_then(|v| v.as_str())
                .map(|s| s.trim_end_matches('.').to_string())
                .filter(|s| !s.is_empty());
            if let Some(ips) = self_node.get("TailscaleIPs").and_then(|v| v.as_array()) {
                st.ips = ips
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }
    }
    st.remedy = remedy_for(&st);
    st
}

/// The remedy for a status: the first thing that is broken, in
/// the order a user would have to fix them (install before start,
/// start before login). Pure over the status fields, so it is
/// testable without a machine in any of these states.
fn remedy_for(st: &TsStatus) -> Option<String> {
    if st.intent == "down" {
        return None;
    }
    #[cfg(windows)]
    if !crate::platform::tailscale_cli_present() {
        return Some(
            "Tailscale is not installed on this machine — install Tailscale for Windows (the MSI from tailscale.com) and Flux will adopt it; Flux does not bundle a Windows daemon"
                .to_string(),
        );
    }
    #[cfg(unix)]
    if st.mode == TsMode::Bundled.as_str()
        && !Path::new("/etc/systemd/system/tailscaled-flux.service").exists()
    {
        return Some(
            "the bundled tailscaled is not installed yet — run `flux tailscale up` and Flux will set it up"
                .to_string(),
        );
    }
    if st.daemon_active == Some(false) {
        // `mut` is used by the unix-only elevation note below.
        #[allow(unused_mut)]
        let mut s = format!(
            "the {} daemon is not running — run `flux tailscale up`, or start it with: {}",
            st.daemon_unit,
            crate::platform::daemon_start_hint(&st.daemon_unit)
        );
        #[cfg(unix)]
        if crate::elevator().is_err() {
            s.push_str(" (no pkexec or sudo on this machine, so Flux cannot start it for you)");
        }
        return Some(s);
    }
    if st.backend_state.as_deref() == Some("NeedsLogin") {
        return Some(
            "this machine is not logged in to Tailscale — run `flux tailscale up` and authorize it in the browser"
                .to_string(),
        );
    }
    None
}

/// Poll until `tailscale status` answers (any backend state), or
/// the timeout passes. Returns the state seen, if any.
fn wait_backend(timeout: Duration) -> Option<String> {
    let start = Instant::now();
    loop {
        if let Some(s) = crate::tailscale_backend_state() {
            return Some(s);
        }
        if start.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Make sure the tailscaled daemon process is running (the CLI
/// has something to talk to). No-op when the status already
/// answers. Starting a system service goes through pkexec.
fn ensure_daemon_running() -> Result<(), String> {
    if crate::tailscale_backend_state().is_some() {
        return Ok(());
    }
    match detect_mode() {
        TsMode::Adopt => {
            eprintln!("flux: tailscaled is not running — starting it…");
            crate::platform::start_daemon_service(daemon_unit(TsMode::Adopt))?;
        }
        TsMode::Bundled => {
            if !Path::new("/etc/systemd/system/tailscaled-flux.service").exists() {
                if crate::bundled_tailscale("tailscaled").is_some() {
                    // First run: install + start the bundled daemon.
                    return crate::provision_bundled_tailscale();
                }
                return Err(
                    "no system Tailscale install and no bundled tailscaled in this Flux install"
                        .to_string(),
                );
            }
            eprintln!(
                "flux: bundled tailscaled is not running — starting it (approve the admin prompt)…"
            );
            crate::platform::start_daemon_service("tailscaled-flux")?;
        }
    }
    match wait_backend(Duration::from_secs(15)) {
        Some(_) => Ok(()),
        None => Err("tailscaled was started but `tailscale status` still does not answer"
            .to_string()),
    }
}

/// Ensure the connection is up, respecting intent. With
/// `allow_interactive_login` false, a backend that needs the
/// browser login flow is reported and left alone rather than
/// blocking the caller on it (daemon startup in localhost mode);
/// a merely-stopped backend is still brought up, since that
/// needs no interaction.
pub fn ensure_up(state_dir: &Path, allow_interactive_login: bool) -> Result<TsStatus, String> {
    if read_intent(state_dir) == Intent::Down {
        eprintln!("flux: tailscale intent is down — leaving the connection as it is");
        return Ok(status(state_dir));
    }
    ensure_daemon_running()?;
    match crate::tailscale_backend_state().as_deref() {
        Some("Running") => {}
        Some("Stopped") | Some("Starting") | Some("NoState") => {
            crate::ensure_tailscale_up(state_dir)?;
        }
        Some(other) => {
            if allow_interactive_login {
                crate::ensure_tailscale_up(state_dir)?;
            } else {
                eprintln!(
                    "flux: tailscale state is {other} — run `flux tailscale up` to connect; continuing without it"
                );
            }
        }
        None => {
            if allow_interactive_login {
                crate::ensure_tailscale_up(state_dir)?;
            }
        }
    }
    Ok(status(state_dir))
}

/// `tailscale up`: record intent, then ensure the connection.
/// May prompt (polkit) and, on a machine that has never logged
/// in, block on the browser login flow.
pub fn up(state_dir: &Path) -> Result<TsStatus, String> {
    write_intent(state_dir, Intent::Up)?;
    ensure_up(state_dir, true)
}

/// Run `tailscale down` itself (no intent bookkeeping): plain
/// first, then via pkexec, like the up flow.
fn exec_down() -> Result<(), String> {
    if crate::run_tailscale(&["down"]).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let cli = crate::tailscale_cli().to_string_lossy().into_owned();
        crate::elevator_run(&[&cli, "down"])
    }
    #[cfg(windows)]
    {
        // No elevation fallback: the service is SYSTEM, so if
        // the plain call failed, a prompt could not fix it (and
        // Flux never prompts).
        Err("tailscale down failed".to_string())
    }
}

/// `tailscale down`: record intent FIRST (a daemon restart must
/// not fight it), then take the connection down.
pub fn down(state_dir: &Path) -> Result<TsStatus, String> {
    write_intent(state_dir, Intent::Down)?;
    if crate::tailscale_backend_state().is_some() {
        exec_down()?;
    }
    Ok(status(state_dir))
}

/// Restart the tailscaled daemon service, then restore the
/// connection state the recorded intent asks for.
pub fn restart(state_dir: &Path) -> Result<TsStatus, String> {
    let mode = detect_mode();
    if mode == TsMode::Bundled
        && !Path::new("/etc/systemd/system/tailscaled-flux.service").exists()
    {
        // Nothing installed to restart yet.
        if read_intent(state_dir) == Intent::Up {
            return up(state_dir);
        }
        return Err(
            "the bundled tailscaled is not installed yet — run `flux tailscale up`".to_string(),
        );
    }
    crate::platform::restart_daemon_service(daemon_unit(mode))?;
    let _ = wait_backend(Duration::from_secs(15));
    match read_intent(state_dir) {
        Intent::Up => {
            if crate::tailscale_backend_state().as_deref() != Some("Running") {
                crate::ensure_tailscale_up(state_dir)?;
            }
        }
        Intent::Down => {
            // tailscaled persists the down state itself, so this
            // is normally a no-op — enforce the intent if the
            // daemon came back up anyway.
            if crate::tailscale_backend_state().as_deref() == Some("Running") {
                exec_down()?;
            }
        }
    }
    Ok(status(state_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_parsing() {
        assert_eq!(parse_intent("down"), Intent::Down);
        assert_eq!(parse_intent("down\n"), Intent::Down);
        assert_eq!(parse_intent("  DOWN "), Intent::Down);
        assert_eq!(parse_intent("up"), Intent::Up);
        assert_eq!(parse_intent(""), Intent::Up);
        assert_eq!(parse_intent("garbage"), Intent::Up);
    }

    #[test]
    fn intent_round_trip_and_default() {
        let dir = std::env::temp_dir().join(format!("flux-intent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Missing file → default up.
        assert_eq!(read_intent(&dir), Intent::Up);
        write_intent(&dir, Intent::Down).unwrap();
        assert_eq!(read_intent(&dir), Intent::Down);
        assert_eq!(
            std::fs::read_to_string(dir.join("tailscale-intent")).unwrap(),
            "down\n"
        );
        write_intent(&dir, Intent::Up).unwrap();
        assert_eq!(read_intent(&dir), Intent::Up);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mode_and_unit_mapping() {
        assert_eq!(mode_for(true), TsMode::Adopt);
        assert_eq!(mode_for(false), TsMode::Bundled);
        assert_eq!(TsMode::Adopt.as_str(), "adopt");
        assert_eq!(TsMode::Bundled.as_str(), "bundled");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_units_are_systemd() {
        assert_eq!(daemon_unit(TsMode::Adopt), "tailscaled");
        assert_eq!(daemon_unit(TsMode::Bundled), "tailscaled-flux");
    }

    #[cfg(windows)]
    #[test]
    fn daemon_units_are_scm_services() {
        assert_eq!(daemon_unit(TsMode::Adopt), "Tailscale");
        assert_eq!(detect_mode(), TsMode::Adopt);
        assert!(crate::platform::daemon_start_hint("Tailscale").contains("sc.exe start"));
    }

    #[test]
    fn status_serialises_with_expected_fields() {
        let st = TsStatus {
            mode: "adopt".into(),
            intent: "up".into(),
            daemon_unit: "tailscaled".into(),
            daemon_active: Some(true),
            backend_state: Some("Running".into()),
            online: true,
            dns_name: Some("fedora.tail1e0cf4.ts.net".into()),
            ips: vec!["100.109.167.13".into()],
            remedy: None,
        };
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["mode"], "adopt");
        assert_eq!(v["backend_state"], "Running");
        assert_eq!(v["ips"][0], "100.109.167.13");
        let back: TsStatus = serde_json::from_value(v).unwrap();
        assert_eq!(back.dns_name.as_deref(), Some("fedora.tail1e0cf4.ts.net"));
    }

    // The remedy strings are platform-shaped (systemd vs sc.exe,
    // and Windows checks for a Tailscale install first), so the
    // detailed walk is asserted on Linux where it is stable.
    #[cfg(unix)]
    #[test]
    fn remedy_points_at_the_broken_step() {
        let base = TsStatus {
            mode: "adopt".into(),
            intent: "up".into(),
            daemon_unit: "tailscaled".into(),
            daemon_active: Some(true),
            backend_state: Some("Running".into()),
            online: true,
            dns_name: None,
            ips: vec![],
            remedy: None,
        };
        assert!(remedy_for(&base).is_none());
        let mut daemon_down = base.clone();
        daemon_down.daemon_active = Some(false);
        daemon_down.backend_state = None;
        assert!(remedy_for(&daemon_down)
            .unwrap()
            .contains("systemctl start tailscaled"));
        let mut needs_login = base.clone();
        needs_login.backend_state = Some("NeedsLogin".into());
        assert!(remedy_for(&needs_login)
            .unwrap()
            .contains("flux tailscale up"));
        let mut intent_down = daemon_down.clone();
        intent_down.intent = "down".into();
        assert!(remedy_for(&intent_down).is_none());
    }
}
