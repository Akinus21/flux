//! flux-tray — Linux-only tray companion (StatusNotifierItem).
//!
//! The real implementation lives in flux-tray.inc (included below
//! on Linux). On other platforms — Windows, where there is no
//! StatusNotifierItem — this binary is an inert stub: the Windows
//! port deliberately ships no tray (see docs/windows-port.md).

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("flux-tray is only available on Linux");
}

#[cfg(target_os = "linux")]
include!("flux-tray.inc");
