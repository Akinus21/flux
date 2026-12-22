//! Platform abstraction — the seam between Flux's shared logic
//! and the OS it administers.
//!
//! Everything above this module (the MCP layer, auth, audit log,
//! Tailscale intent bookkeeping, the control protocol, the CLI)
//! is platform-neutral. The functions here are the ones whose
//! implementation is genuinely different per OS: where state
//! lives, how the tailscaled daemon's service is queried and
//! started, desktop notifications, CSPRNG bytes, and — on
//! Windows — the service host, the capture agent, and setup.
//!
//! See docs/windows-port.md for the design. Linux behaviour of
//! every function here is byte-for-byte the behaviour the code
//! had before this module existed.

use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(windows)]
use windows as imp;

/// The daemon's state directory (token, audit log, intent file).
/// Linux: `~/.local/state/flux`. Windows: `%ProgramData%\Flux`
/// (machine-wide — the service runs as SYSTEM for whoever is
/// logged on, so per-user state would be wrong).
pub fn state_dir(home: &std::path::Path) -> PathBuf {
    imp::state_dir(home)
}

/// Fill `buf` with bytes from the OS CSPRNG. Best effort: callers
/// treat an all-zero buffer as failure (see generate_token).
pub fn fill_random(buf: &mut [u8]) {
    imp::fill_random(buf)
}

/// Best-effort desktop notification. Linux: `notify-send`.
/// Windows: no-op — the service has no desktop; the event is
/// already in the log output, and the capture agent is
/// deliberately capture-only.
pub fn notify(title: &str, body: &str) {
    imp::notify(title, body)
}

/// Is the tailscaled daemon's OS service active? `unit` is the
/// platform's daemon unit name from tsmanager::daemon_unit.
pub fn daemon_service_active(unit: &str) -> Option<bool> {
    imp::daemon_service_active(unit)
}

/// Start the tailscaled daemon's OS service, with whatever
/// privilege the platform requires (Linux: the elevation prefix;
/// Windows: direct — the Flux service is SYSTEM).
pub fn start_daemon_service(unit: &str) -> Result<(), String> {
    imp::start_daemon_service(unit)
}

/// Restart the tailscaled daemon's OS service.
pub fn restart_daemon_service(unit: &str) -> Result<(), String> {
    imp::restart_daemon_service(unit)
}

/// The human-readable "start it yourself" hint for a stopped
/// daemon, in the platform's own terms.
pub fn daemon_start_hint(unit: &str) -> String {
    imp::daemon_start_hint(unit)
}

/// Is a usable `tailscale` CLI present (PATH or the platform's
/// standard install location)? (Callers today are Windows-side.)
#[cfg_attr(unix, allow(dead_code))]
pub fn tailscale_cli_present() -> bool {
    imp::tailscale_cli_present()
}

/// Extra well-known CLI location checked after PATH (Windows:
/// the MSI's install dir). None on Linux.
pub fn tailscale_cli_extra_path() -> Option<PathBuf> {
    imp::tailscale_cli_extra_path()
}

/// Windows only: read `flux.conf` from the state dir and apply
/// values the environment does not already set. No-op elsewhere.
pub fn apply_config_file(state_dir: &std::path::Path) {
    #[cfg(windows)]
    windows::apply_config_file(state_dir);
    #[cfg(not(windows))]
    let _ = state_dir;
}

/// Windows only: keep a capture agent alive in the active console
/// session (see windows.rs). No-op elsewhere.
pub fn spawn_agent_watcher(state_dir: PathBuf) {
    #[cfg(windows)]
    windows::spawn_agent_watcher(state_dir);
    #[cfg(not(windows))]
    let _ = state_dir;
}

/// Windows only: has the SCM asked the service to stop?
#[cfg_attr(unix, allow(dead_code))]
pub fn shutdown_requested() -> bool {
    #[cfg(windows)]
    {
        return windows::shutdown_requested();
    }
    #[cfg(not(windows))]
    false
}
