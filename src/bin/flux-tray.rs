//! flux-tray — a StatusNotifierItem (system tray) companion for Flux.
//!
//! Shows at a glance whether the Flux MCP service and Tailscale are
//! up, and offers the handful of controls Akinus21 reaches for:
//! start/stop/restart Flux, connect/disconnect Tailscale, restart
//! tailscaled, copy the tailnet address, open the Flux log.
//!
//! It runs unprivileged in the graphical user session and polls every
//! 5 seconds:
//!   * Flux:       `systemctl --user is-active <flux unit>`
//!   * Tailscale:  `tailscale status --json` + `systemctl is-active tailscaled`
//!
//! Tailscale actions go through the `flux` CLI (`flux tailscale
//! up|down|restart`): the daemon owns the connection — it records
//! intent, starts the daemon service, and elevates via the system
//! pkexec itself — and the CLI still works when the daemon is
//! down. The tray only reads status directly; it never drives
//! tailscale behind the daemon's back. Flux start/stop stays with
//! systemctl: the daemon cannot start itself.
//!
//! The icon is drawn in code (no image assets): a Niello disc —
//! #6B3FA0 ring, #0C070D body — with a status dot: lime when Flux is
//! running and Tailscale is connected, amber when only one is up,
//! gray-red when both are down or tailscaled is stopped.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use ksni::menu::{MenuItem, StandardItem};
use ksni::{Icon, ToolTip, Tray, TrayMethods};

// ---------------------------------------------------------------------------
// Status polling
// ---------------------------------------------------------------------------

/// Flux unit candidates, most-preferred first. On Akinus21's machine
/// Flux runs as the Homebrew service; the baked image unit is the
/// fallback for standalone installs.
const FLUX_UNITS: [&str; 2] = ["sh.brew.flux.service", "flux.service"];

const FLUX_LOG: &str = "/home/linuxbrew/.linuxbrew/var/log/flux.log";
const POLL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default)]
struct Status {
    /// Resolved Flux unit name, if any unit is loaded.
    flux_unit: Option<&'static str>,
    /// `systemctl --user is-active` output: "active", "inactive", ...
    flux: Option<String>,
    /// `systemctl is-active tailscaled` output.
    tailscaled: Option<String>,
    /// Tailscale BackendState from `tailscale status --json`
    /// ("Running", "Stopped", "NeedsLogin", ...), None when the CLI
    /// failed or produced nothing parseable.
    backend: Option<String>,
    online: bool,
    dns_name: Option<String>,
    ip: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Health {
    /// Flux running AND Tailscale connected.
    Good,
    /// Exactly one of them up (or Tailscale up but not connected).
    Degraded,
    /// Both down, or the tailscaled daemon is stopped.
    Down,
}

impl Status {
    fn flux_up(&self) -> bool {
        self.flux.as_deref() == Some("active")
    }
    fn daemon_up(&self) -> bool {
        self.tailscaled.as_deref() == Some("active")
    }
    fn connected(&self) -> bool {
        self.backend.as_deref() == Some("Running") && self.online
    }
    fn health(&self) -> Health {
        if self.flux_up() && self.connected() {
            Health::Good
        } else if !self.daemon_up() {
            // Spec: tailscaled stopped reads as fully down even if
            // Flux itself happens to be up.
            Health::Down
        } else if !self.flux_up() && !self.connected() {
            Health::Down
        } else {
            Health::Degraded
        }
    }

    fn flux_line(&self) -> String {
        match (self.flux_unit, self.flux.as_deref()) {
            (Some(_), Some("active")) => "Flux: running".to_string(),
            (Some(_), Some(state)) => format!("Flux: {state}"),
            (Some(_), None) => "Flux: state unknown".to_string(),
            (None, _) => "Flux: service not found".to_string(),
        }
    }

    fn tailscale_line(&self) -> String {
        if self.connected() {
            match (self.dns_name.as_deref(), self.ip.as_deref()) {
                (Some(dns), Some(ip)) => {
                    format!("Tailscale: connected as {dns} ({ip})")
                }
                (Some(dns), None) => format!("Tailscale: connected as {dns}"),
                _ => "Tailscale: connected".to_string(),
            }
        } else if !self.daemon_up() {
            "Tailscale: daemon stopped".to_string()
        } else {
            match self.backend.as_deref() {
                Some(state) => format!("Tailscale: {state}"),
                None => "Tailscale: state unknown".to_string(),
            }
        }
    }

    fn summary(&self) -> String {
        format!("{} · {}", self.flux_line(), self.tailscale_line())
    }
}

/// Run a command and return its trimmed stdout (even on nonzero exit —
/// `systemctl is-active` reports state on stdout while exiting 3/4).
/// Returns None only when the command can't be spawned or prints
/// nothing.
fn capture(prog: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(prog).args(args).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn resolve_flux_unit() -> Option<&'static str> {
    for unit in FLUX_UNITS {
        if capture("systemctl", &["--user", "show", unit, "-p", "LoadState", "--value"])
            .as_deref()
            == Some("loaded")
        {
            return Some(unit);
        }
    }
    None
}

fn poll_status() -> Status {
    let mut st = Status::default();

    st.flux_unit = resolve_flux_unit();
    if let Some(unit) = st.flux_unit {
        st.flux = capture("systemctl", &["--user", "is-active", unit]);
    }
    st.tailscaled = capture("systemctl", &["is-active", "tailscaled"]);

    // Parse whatever JSON the CLI prints, regardless of exit code:
    // `tailscale status` exits nonzero in several not-running states
    // while still emitting the status document.
    if let Ok(out) = Command::new("tailscale").args(["status", "--json"]).output() {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            st.backend = v
                .get("BackendState")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            if let Some(self_node) = v.get("Self") {
                st.online = self_node
                    .get("Online")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                st.dns_name = self_node
                    .get("DNSName")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim_end_matches('.').to_string())
                    .filter(|s| !s.is_empty());
                st.ip = self_node
                    .get("TailscaleIPs")
                    .and_then(|x| x.as_array())
                    .and_then(|ips| {
                        ips.iter()
                            .filter_map(|ip| ip.as_str())
                            // First IPv4 (skip the v6 ULA).
                            .find(|ip| !ip.contains(':'))
                            .map(str::to_string)
                    });
            }
        }
    }
    st
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

/// Run a command on a detached thread, logging failures to stderr
/// (the journal, under systemd). Never blocks the tray's event loop.
fn spawn_cmd(desc: &str, prog: &str, args: &[&str]) {
    let desc = desc.to_string();
    let prog = prog.to_string();
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    std::thread::spawn(move || {
        match Command::new(&prog).args(&args).output() {
            Ok(out) if !out.status.success() => {
                let err = String::from_utf8_lossy(&out.stderr);
                eprintln!("flux-tray: {desc} failed: {}", err.trim());
            }
            Err(e) => eprintln!("flux-tray: {desc}: could not run {prog}: {e}"),
            _ => {}
        }
    });
}

/// The `flux` CLI: the binary installed next to this one (the
/// Homebrew formula and the release tarball keep flux and
/// flux-tray side by side), else `flux` on PATH.
fn flux_cli() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = flux_cli_in(dir);
            if sibling != std::path::PathBuf::from("flux") {
                return sibling;
            }
        }
    }
    std::path::PathBuf::from("flux")
}

/// Pure part of flux_cli(): the sibling path when a `flux` binary
/// sits in `dir`, else the bare PATH name.
fn flux_cli_in(dir: &std::path::Path) -> std::path::PathBuf {
    let sibling = dir.join("flux");
    if sibling.is_file() {
        sibling
    } else {
        std::path::PathBuf::from("flux")
    }
}

/// Run a `flux` CLI subcommand (detached, like spawn_cmd).
fn spawn_flux_cli(desc: &str, args: &[&str]) {
    let prog = flux_cli().to_string_lossy().into_owned();
    spawn_cmd(desc, &prog, args);
}

fn copy_to_clipboard(text: &str) {
    let text = text.to_string();
    std::thread::spawn(move || {
        // wl-copy daemonizes to hold the selection; don't wait on it.
        match Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
            }
            Err(e) => eprintln!("flux-tray: wl-copy unavailable: {e}"),
        }
    });
}

// ---------------------------------------------------------------------------
// Icon rasterizer — filled circles only, with 1px anti-aliased edges
// ---------------------------------------------------------------------------

const RING: [f32; 3] = [0x6B as f32 / 255.0, 0x3F as f32 / 255.0, 0xA0 as f32 / 255.0]; // #6B3FA0
const BODY: [f32; 3] = [0x0C as f32 / 255.0, 0x07 as f32 / 255.0, 0x0D as f32 / 255.0]; // #0C070D
const DOT_GOOD: [f32; 3] = [0xA8 as f32 / 255.0, 0xE0 as f32 / 255.0, 0.0]; // #A8E000
const DOT_DEGRADED: [f32; 3] = [1.0, 0x9F as f32 / 255.0, 0x0A as f32 / 255.0]; // #FF9F0A
const DOT_DOWN: [f32; 3] = [0xA6 as f32 / 255.0, 0x5A as f32 / 255.0, 0x5A as f32 / 255.0]; // gray-red

fn dot_color(health: Health) -> [f32; 3] {
    match health {
        Health::Good => DOT_GOOD,
        Health::Degraded => DOT_DEGRADED,
        Health::Down => DOT_DOWN,
    }
}

/// Coverage of a filled circle of radius `r` at distance `d` from its
/// center, with a 1px smooth edge.
fn coverage(d: f32, r: f32) -> f32 {
    (r - d + 0.5).clamp(0.0, 1.0)
}

/// Composite an opaque color at the given coverage over an RGBA
/// accumulator (straight alpha).
fn over(acc: &mut [f32; 4], rgb: [f32; 3], cov: f32) {
    if cov <= 0.0 {
        return;
    }
    let a = cov + acc[3] * (1.0 - cov);
    if a > 0.0 {
        for i in 0..3 {
            acc[i] = (rgb[i] * cov + acc[i] * acc[3] * (1.0 - cov)) / a;
        }
    }
    acc[3] = a;
}

fn render_icon(size: i32, health: Health) -> Icon {
    let s = size as f32;
    let center = s / 2.0;
    let dot = dot_color(health);
    let mut data = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - center;
            let dy = y as f32 + 0.5 - center;
            let d = (dx * dx + dy * dy).sqrt();
            let mut px = [0.0f32; 4];
            over(&mut px, RING, coverage(d, s * 0.48));
            over(&mut px, BODY, coverage(d, s * 0.365));
            over(&mut px, dot, coverage(d, s * 0.20));
            let idx = ((y * size + x) * 4) as usize;
            // ARGB32, network byte order.
            data[idx] = (px[3] * 255.0).round() as u8;
            data[idx + 1] = (px[0] * 255.0).round() as u8;
            data[idx + 2] = (px[1] * 255.0).round() as u8;
            data[idx + 3] = (px[2] * 255.0).round() as u8;
        }
    }
    Icon {
        width: size,
        height: size,
        data,
    }
}

// ---------------------------------------------------------------------------
// Tray
// ---------------------------------------------------------------------------

struct FluxTray {
    status: Status,
}

fn info_item(label: String) -> MenuItem<FluxTray> {
    StandardItem {
        label,
        enabled: false,
        ..Default::default()
    }
    .into()
}

fn action_item(
    label: &str,
    action: impl Fn(&mut FluxTray) + Send + Sync + 'static,
) -> MenuItem<FluxTray> {
    StandardItem {
        label: label.to_string(),
        activate: Box::new(action),
        ..Default::default()
    }
    .into()
}

impl Tray for FluxTray {
    fn id(&self) -> String {
        "flux-tray".to_string()
    }

    fn title(&self) -> String {
        "Flux".to_string()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let health = self.status.health();
        [24, 32, 48]
            .into_iter()
            .map(|size| render_icon(size, health))
            .collect()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "Flux".to_string(),
            description: self.status.summary(),
            ..Default::default()
        }
    }

    fn watcher_online(&self) {
        eprintln!("flux-tray: StatusNotifierWatcher online");
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        eprintln!("flux-tray: no StatusNotifierWatcher; staying up and retrying");
        // Keep running — ksni re-registers when a watcher appears.
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let st = &self.status;
        let mut items: Vec<MenuItem<Self>> = Vec::new();

        items.push(info_item(st.flux_line()));
        items.push(info_item(st.tailscale_line()));
        items.push(MenuItem::Separator);

        // Flux controls (state-aware).
        if let Some(unit) = st.flux_unit {
            if st.flux_up() {
                items.push(action_item("Stop Flux", move |_| {
                    spawn_cmd("stop flux", "systemctl", &["--user", "stop", unit]);
                }));
                items.push(action_item("Restart Flux", move |_| {
                    spawn_cmd("restart flux", "systemctl", &["--user", "restart", unit]);
                }));
            } else {
                items.push(action_item("Start Flux", move |_| {
                    spawn_cmd("start flux", "systemctl", &["--user", "start", unit]);
                }));
            }
        }

        // Tailscale controls — all through the flux CLI, which
        // talks to the daemon (the connection's owner) over its
        // control socket and falls back to acting directly when
        // the daemon is down.
        if st.connected() || st.backend.as_deref() == Some("Running") {
            items.push(action_item("Disconnect Tailscale", |_| {
                spawn_flux_cli("tailscale down", &["tailscale", "down"]);
            }));
        } else {
            items.push(action_item("Connect Tailscale", |_| {
                spawn_flux_cli("tailscale up", &["tailscale", "up"]);
            }));
        }
        items.push(action_item("Restart Tailscale", |_| {
            spawn_flux_cli("restart tailscale", &["tailscale", "restart"]);
        }));
        items.push(MenuItem::Separator);

        let mut copy = StandardItem {
            label: "Copy tailnet address".to_string(),
            enabled: st.dns_name.is_some(),
            ..Default::default()
        };
        copy.activate = Box::new(|this: &mut FluxTray| {
            if let Some(dns) = this.status.dns_name.clone() {
                copy_to_clipboard(&dns);
            }
        });
        items.push(copy.into());

        items.push(action_item("Open Flux log", |_| {
            spawn_cmd("open flux log", "xdg-open", &[FLUX_LOG]);
        }));
        items.push(MenuItem::Separator);

        items.push(action_item("Quit", |_| std::process::exit(0)));
        items
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Outer loop: if the tray service dies (session bus went away,
    // etc.) or fails to start, wait and try again rather than exiting.
    loop {
        let initial = tokio::task::spawn_blocking(poll_status)
            .await
            .unwrap_or_default();
        let tray = FluxTray { status: initial };
        // assume_sni_available: run even with no StatusNotifierWatcher
        // yet (early session start); ksni registers when one appears.
        match tray.assume_sni_available(true).spawn().await {
            Ok(handle) => {
                eprintln!("flux-tray: running");
                while !handle.is_closed() {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    if handle.is_closed() {
                        break;
                    }
                    let st = tokio::task::spawn_blocking(poll_status)
                        .await
                        .unwrap_or_default();
                    let _ = handle
                        .update(|t: &mut FluxTray| t.status = st)
                        .await;
                }
                eprintln!("flux-tray: tray service closed; restarting in 5s");
            }
            Err(e) => {
                eprintln!("flux-tray: could not start tray service: {e}; retrying in 10s");
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(flux: Option<&str>, daemon: Option<&str>, backend: Option<&str>, online: bool) -> Status {
        Status {
            flux_unit: Some("sh.brew.flux.service"),
            flux: flux.map(str::to_string),
            tailscaled: daemon.map(str::to_string),
            backend: backend.map(str::to_string),
            online,
            dns_name: Some("fedora.tail1e0cf4.ts.net".to_string()),
            ip: Some("100.109.167.13".to_string()),
        }
    }

    #[test]
    fn health_good_requires_both() {
        let st = status(Some("active"), Some("active"), Some("Running"), true);
        assert_eq!(st.health(), Health::Good);
    }

    #[test]
    fn health_degraded_when_one_down() {
        let st = status(Some("inactive"), Some("active"), Some("Running"), true);
        assert_eq!(st.health(), Health::Degraded);
        let st = status(Some("active"), Some("active"), Some("Stopped"), false);
        assert_eq!(st.health(), Health::Degraded);
    }

    #[test]
    fn health_down_when_daemon_stopped_even_if_flux_up() {
        let st = status(Some("active"), Some("inactive"), None, false);
        assert_eq!(st.health(), Health::Down);
    }

    #[test]
    fn health_down_when_both_down() {
        let st = status(Some("inactive"), Some("active"), Some("Stopped"), false);
        assert_eq!(st.health(), Health::Down);
    }

    #[test]
    fn icon_has_expected_size_and_center_dot() {
        let icon = render_icon(32, Health::Good);
        assert_eq!(icon.data.len(), 32 * 32 * 4);
        // Center pixel: the lime status dot, fully opaque.
        let idx = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(icon.data[idx], 255, "alpha");
        assert_eq!(icon.data[idx + 1], 0xA8, "red");
        assert_eq!(icon.data[idx + 2], 0xE0, "green");
        // Corner pixel: outside the disc, fully transparent.
        assert_eq!(icon.data[0], 0, "corner alpha");
    }

    #[test]
    fn flux_cli_prefers_the_sibling_binary() {
        let dir = std::env::temp_dir().join(format!("flux-tray-cli-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No sibling yet → bare PATH name.
        assert_eq!(flux_cli_in(&dir), std::path::PathBuf::from("flux"));
        // Sibling installed → that exact path.
        std::fs::write(dir.join("flux"), b"#!/bin/sh\n").unwrap();
        assert_eq!(flux_cli_in(&dir), dir.join("flux"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailscale_line_includes_dns_and_ip_when_connected() {
        let st = status(Some("active"), Some("active"), Some("Running"), true);
        assert_eq!(
            st.tailscale_line(),
            "Tailscale: connected as fedora.tail1e0cf4.ts.net (100.109.167.13)"
        );
    }
}
