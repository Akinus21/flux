//! Linux implementations of the platform interface.
//!
//! These are the exact behaviours the code had before the
//! platform split: state under ~/.local/state/flux, systemctl for
//! the daemon service, notify-send for notifications.

use std::io::Read;
use std::path::{Path, PathBuf};

pub fn state_dir(home: &Path) -> PathBuf {
    home.join(".local/state/flux")
}

pub fn fill_random(buf: &mut [u8]) {
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(buf);
    }
}

pub fn notify(title: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args(["-a", "Flux", title, body])
        .status();
}

/// `systemctl is-active <unit>` for a system unit, from an
/// unprivileged process (querying needs no root). None when the
/// answer is not a recognised state.
pub fn daemon_service_active(unit: &str) -> Option<bool> {
    let out = std::process::Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .ok()?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "active" => Some(true),
        "inactive" | "failed" => Some(false),
        _ => None,
    }
}

pub fn start_daemon_service(unit: &str) -> Result<(), String> {
    crate::elevator_run(&["systemctl", "start", unit])
}

pub fn restart_daemon_service(unit: &str) -> Result<(), String> {
    crate::elevator_run(&["systemctl", "restart", unit])
}

pub fn daemon_start_hint(unit: &str) -> String {
    format!("sudo systemctl start {unit}")
}

#[cfg_attr(unix, allow(dead_code))] // callers today are Windows-side
pub fn tailscale_cli_present() -> bool {
    crate::on_path("tailscale").is_some() || crate::bundled_tailscale("tailscale").is_some()
}

pub fn tailscale_cli_extra_path() -> Option<PathBuf> {
    None
}
