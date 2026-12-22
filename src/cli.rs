//! The `flux` command line — the local control surface.
//!
//! Bare `flux` (and `flux serve`) runs the MCP server, exactly
//! as the systemd/Homebrew service has always invoked it.
//! Everything else talks to the running daemon through the
//! control socket (see control.rs), so the CLI keeps working
//! when the tailnet — the MCP transport — is the thing that's
//! broken.
//!
//! One exception: `flux tailscale up` with no daemon running
//! falls back to acting directly (via tsmanager, the same code
//! the daemon runs), so the connection can always be recovered
//! from a terminal on the machine itself.

use crate::control;
use crate::tsmanager::{self, TsStatus};
use std::{path::PathBuf, time::Duration};

pub const USAGE: &str = "\
usage:
  flux                      run the MCP server (same as `flux serve`)
  flux serve                run the MCP server
  flux status               daemon + tailscale status
  flux tailscale status     tailscale status
  flux tailscale up         bring tailscale up (daemon, or directly if it's down)
  flux tailscale down       take tailscale down (the daemon will leave it down)
  flux tailscale restart    restart the tailscaled daemon
  flux setup [--bind <value>] [--trust-peer <peer>]...
                            set flux up on this machine — tailscale,
                            service, config, linger. First run does
                            everything; re-running fills gaps and
                            updates setup's own service config.
                            --trust-peer is repeatable and takes a
                            comma-separated list (--trust works too).
";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cli {
    Serve,
    Status,
    TsStatus,
    TsUp,
    TsDown,
    TsRestart,
    Setup,
    Help,
}

pub fn parse(args: &[String]) -> Result<Cli, String> {
    let argv: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match argv.as_slice() {
        [] => Ok(Cli::Serve),
        ["serve"] => Ok(Cli::Serve),
        ["status"] => Ok(Cli::Status),
        ["--help"] | ["-h"] | ["help"] => Ok(Cli::Help),
        ["tailscale", "status"] => Ok(Cli::TsStatus),
        ["tailscale", "up"] => Ok(Cli::TsUp),
        ["tailscale", "down"] => Ok(Cli::TsDown),
        ["tailscale", "restart"] => Ok(Cli::TsRestart),
        ["setup", ..] => Ok(Cli::Setup),
        ["tailscale", ..] => Err("expected: flux tailscale status|up|down|restart".to_string()),
        [other, ..] => Err(format!("unknown command: {other}")),
    }
}

fn state_dir() -> PathBuf {
    crate::platform::state_dir(&crate::home_dir())
}

/// Render the tailscale block of a status report.
pub fn format_tailscale(st: &TsStatus) -> String {
    let mut s = String::new();
    let mode_label = if st.mode == "adopt" {
        "adopted system install"
    } else {
        "bundled with flux"
    };
    s.push_str(&format!("tailscale: {mode_label}\n"));
    let daemon = match st.daemon_active {
        Some(true) => "active",
        Some(false) => "inactive",
        None => "unknown",
    };
    let daemon_label = if cfg!(windows) {
        // SCM service names take no suffix.
        st.daemon_unit.clone()
    } else {
        format!("{}.service", st.daemon_unit)
    };
    s.push_str(&format!("  daemon:    {daemon_label} {daemon}\n"));
    let state = st.backend_state.as_deref().unwrap_or("unknown");
    if st.backend_state.is_some() {
        s.push_str(&format!(
            "  state:     {state} ({})\n",
            if st.online { "online" } else { "offline" }
        ));
    } else {
        s.push_str("  state:     unknown (status unreadable)\n");
    }
    if let Some(name) = &st.dns_name {
        s.push_str(&format!("  name:      {name}\n"));
    }
    if !st.ips.is_empty() {
        s.push_str(&format!("  addresses: {}\n", st.ips.join(", ")));
    }
    if st.intent == "down" {
        s.push_str("  intent:    down (left down until `flux tailscale up`)\n");
    } else {
        s.push_str("  intent:    up\n");
    }
    if let Some(remedy) = &st.remedy {
        s.push_str(&format!("  note:      {remedy}\n"));
    }
    s
}

fn status_from_result(result: &serde_json::Value) -> Option<TsStatus> {
    serde_json::from_value(result.get("tailscale")?.clone()).ok()
}

fn print_ts(st: &TsStatus) {
    print!("{}", format_tailscale(st));
}

/// `flux status`: daemon facts from the socket, tailscale from
/// the same response — or, with the daemon down, tailscale read
/// directly (and a non-zero exit, since the daemon is down).
fn cmd_status() -> i32 {
    let sd = state_dir();
    match control::call(&sd, "status", Some(Duration::from_secs(15))) {
        Ok(result) => {
            let version = result
                .get("daemon")
                .and_then(|d| d.get("version"))
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let pid = result
                .get("daemon")
                .and_then(|d| d.get("pid"))
                .and_then(|v| v.as_u64());
            match pid {
                Some(pid) => println!("flux {version} — daemon running (pid {pid})"),
                None => println!("flux {version} — daemon running"),
            }
            match status_from_result(&result) {
                Some(st) => print_ts(&st),
                None => println!("tailscale: status unparsable"),
            }
            0
        }
        Err(_) => {
            println!("flux daemon: not running (control socket unreachable)");
            print_ts(&tsmanager::status(&sd));
            1
        }
    }
}

fn cmd_ts_status() -> i32 {
    let sd = state_dir();
    if control::daemon_reachable(&sd) {
        if let Ok(result) = control::call(&sd, "tailscale.status", Some(Duration::from_secs(15))) {
            if let Some(st) = status_from_result(&result) {
                print_ts(&st);
                return 0;
            }
        }
    }
    // Daemon down (or unhelpful): status is read-only, so read
    // it directly rather than failing.
    print_ts(&tsmanager::status(&sd));
    0
}

/// Shared tail for up/down/restart when the daemon answers:
/// print the resulting status, map failure to exit 1.
fn report(op: &str, result: Result<serde_json::Value, String>) -> i32 {
    match result {
        Ok(result) => {
            if let Some(st) = status_from_result(&result) {
                print_ts(&st);
            }
            0
        }
        Err(e) => {
            eprintln!("flux: tailscale {op} failed: {e}");
            1
        }
    }
}

fn cmd_ts_up() -> i32 {
    let sd = state_dir();
    if control::daemon_reachable(&sd) {
        // No read timeout: an up that needs the browser login
        // flow takes as long as the user takes.
        return report("up", control::call(&sd, "tailscale.up", None));
    }
    // The daemon is down — act directly. This is the recovery
    // path: the connection can always be brought back from the
    // machine's own terminal.
    eprintln!("flux: daemon not running — bringing tailscale up directly");
    match tsmanager::up(&sd) {
        Ok(st) => {
            print_ts(&st);
            0
        }
        Err(e) => {
            eprintln!("flux: tailscale up failed: {e}");
            1
        }
    }
}

fn cmd_ts_via_daemon(op: &str, cmd: &str) -> i32 {
    let sd = state_dir();
    if !control::daemon_reachable(&sd) {
        let hint = if cfg!(windows) {
            "Start the Flux service first (sc.exe start Flux)."
        } else {
            "Start it first (systemctl --user start flux, or brew services start flux)."
        };
        eprintln!(
            "flux: the flux daemon is not running, so it cannot {op} tailscale. {hint}"
        );
        return 1;
    }
    report(
        op,
        control::call(&sd, cmd, Some(Duration::from_secs(300))),
    )
}

/// Parse `flux setup` flags (args include the leading "setup").
fn parse_setup(args: &[String]) -> Result<crate::setup::Opts, String> {
    let mut opts = crate::setup::Opts {
        bind: "tailscale".to_string(),
        bind_explicit: false,
        trusts: Vec::new(),
    };
    let mut it = args.iter().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bind" => {
                opts.bind = it
                    .next()
                    .ok_or("--bind needs a value (e.g. tailscale, 127.0.0.1:8377)")?
                    .clone();
                opts.bind_explicit = true;
            }
            // --trust-peer is the documented name; --trust is
            // the original spelling, kept working. The value is
            // the FLUX_TRUST_PEER list itself: comma-separated,
            // exactly as main.rs parses it.
            "--trust-peer" | "--trust" => {
                let value = it
                    .next()
                    .ok_or("--trust-peer needs a value (an IP, or name:<device>)")?;
                opts.trusts.extend(
                    value
                        .split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty()),
                );
            }
            other => return Err(format!("unknown setup option: {other}")),
        }
    }
    Ok(opts)
}

/// Run a non-serve command; returns the process exit code.
pub fn run(cmd: Cli, args: &[String]) -> i32 {
    match cmd {
        Cli::Serve => unreachable!("serve is handled by main"),
        Cli::Help => {
            print!("{USAGE}");
            0
        }
        Cli::Status => cmd_status(),
        Cli::TsStatus => cmd_ts_status(),
        Cli::TsUp => cmd_ts_up(),
        Cli::TsDown => cmd_ts_via_daemon("take down", "tailscale.down"),
        Cli::TsRestart => cmd_ts_via_daemon("restart", "tailscale.restart"),
        Cli::Setup => match parse_setup(args) {
            Ok(opts) => crate::setup::run(opts),
            Err(e) => {
                eprintln!("flux: {e}\n\n{USAGE}");
                2
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_serve_forms() {
        assert_eq!(parse(&argv(&[])).unwrap(), Cli::Serve);
        assert_eq!(parse(&argv(&["serve"])).unwrap(), Cli::Serve);
    }

    #[test]
    fn parse_status_and_tailscale() {
        assert_eq!(parse(&argv(&["status"])).unwrap(), Cli::Status);
        assert_eq!(parse(&argv(&["tailscale", "status"])).unwrap(), Cli::TsStatus);
        assert_eq!(parse(&argv(&["tailscale", "up"])).unwrap(), Cli::TsUp);
        assert_eq!(parse(&argv(&["tailscale", "down"])).unwrap(), Cli::TsDown);
        assert_eq!(
            parse(&argv(&["tailscale", "restart"])).unwrap(),
            Cli::TsRestart
        );
        assert_eq!(parse(&argv(&["--help"])).unwrap(), Cli::Help);
    }

    #[test]
    fn parse_errors() {
        assert!(parse(&argv(&["bogus"])).is_err());
        assert!(parse(&argv(&["tailscale"])).is_err());
        assert!(parse(&argv(&["tailscale", "bogus"])).is_err());
        assert!(parse(&argv(&["status", "extra"])).is_err());
    }

    #[test]
    fn parse_setup_defaults_and_flags() {
        let opts = parse_setup(&argv(&["setup"])).unwrap();
        assert_eq!(opts.bind, "tailscale");
        assert!(!opts.bind_explicit);
        assert!(opts.trusts.is_empty());

        let opts = parse_setup(&argv(&["setup", "--bind", "127.0.0.1:8377"])).unwrap();
        assert_eq!(opts.bind, "127.0.0.1:8377");
        assert!(opts.bind_explicit);
    }

    #[test]
    fn parse_setup_trust_peer_forms() {
        // Repeatable flag.
        let opts = parse_setup(&argv(&[
            "setup",
            "--trust-peer",
            "100.1.1.1",
            "--trust-peer",
            "name:other",
        ]))
        .unwrap();
        assert_eq!(opts.trusts, vec!["100.1.1.1", "name:other"]);
        // Comma-separated list in one value — the same shape
        // FLUX_TRUST_PEER itself takes.
        let opts = parse_setup(&argv(&["setup", "--trust-peer", "100.1.1.1, name:other"])).unwrap();
        assert_eq!(opts.trusts, vec!["100.1.1.1", "name:other"]);
        // The original --trust spelling still works.
        let opts = parse_setup(&argv(&["setup", "--trust", "100.1.1.1"])).unwrap();
        assert_eq!(opts.trusts, vec!["100.1.1.1"]);
        // Missing values and unknown options are errors.
        assert!(parse_setup(&argv(&["setup", "--trust-peer"])).is_err());
        assert!(parse_setup(&argv(&["setup", "--bind"])).is_err());
        assert!(parse_setup(&argv(&["setup", "--bogus"])).is_err());
    }

    // The rendered daemon label is platform-shaped
    // ("tailscaled.service" vs "Tailscale"); these assertions
    // pin the Linux rendering.
    #[cfg(unix)]
    #[test]
    fn format_tailscale_shows_the_facts() {
        let st = TsStatus {
            mode: "adopt".into(),
            intent: "up".into(),
            daemon_unit: "tailscaled".into(),
            daemon_active: Some(true),
            backend_state: Some("Running".into()),
            online: true,
            dns_name: Some("fedora.tail1e0cf4.ts.net".into()),
            ips: vec!["100.109.167.13".into(), "fd7a:115c:a1e0::1".into()],
            remedy: Some("the tailscaled daemon is not running".into()),
        };
        let out = format_tailscale(&st);
        assert!(out.contains("adopted system install"), "{out}");
        assert!(out.contains("tailscaled.service active"), "{out}");
        assert!(out.contains("Running (online)"), "{out}");
        assert!(out.contains("fedora.tail1e0cf4.ts.net"), "{out}");
        assert!(out.contains("100.109.167.13"), "{out}");
        assert!(out.contains("intent:    up"), "{out}");
        assert!(out.contains("note:      the tailscaled daemon is not running"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn format_tailscale_down_intent() {
        let st = TsStatus {
            mode: "bundled".into(),
            intent: "down".into(),
            daemon_unit: "tailscaled-flux".into(),
            daemon_active: Some(false),
            backend_state: None,
            online: false,
            dns_name: None,
            ips: vec![],
            remedy: None,
        };
        let out = format_tailscale(&st);
        assert!(out.contains("bundled with flux"), "{out}");
        assert!(out.contains("unknown (status unreadable)"), "{out}");
        assert!(out.contains("left down until"), "{out}");
    }
}
