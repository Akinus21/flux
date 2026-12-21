//! `flux setup` — first-run self-provisioning.
//!
//! One command takes a fresh install to a running daemon:
//! Tailscale provisioned and logged in, the service unit
//! installed and enabled, the bind/trust configuration written,
//! linger on so it survives logout. Everything interactive (the
//! sudo password, the Tailscale browser login) happens here, in
//! the user's terminal — the daemon itself never has to prompt.
//!
//! Re-running setup is safe: it fills gaps and NEVER overwrites
//! configuration that already exists. A hand-tuned machine keeps
//! its settings; setup only reports them. That rule is what makes
//! setup safe to run on a working install — including from inside
//! the daemon's own run_command (it restarts the service only
//! when it actually changed the configuration).

#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use crate::tsmanager;

pub struct Opts {
    /// FLUX_BIND value to configure when none is set yet.
    pub bind: String,
    /// Peers for FLUX_TRUST_PEER (IPs or name:<device>), written
    /// only when no trust configuration exists yet.
    pub trusts: Vec<String>,
}

#[cfg(unix)]
fn systemctl_user(args: &[&str]) -> Result<String, String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|e| format!("cannot run systemctl: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(unix)]
fn run_ok(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The unit's merged Environment line, "" when unreadable.
#[cfg(unix)]
fn unit_environment(unit: &str) -> String {
    systemctl_user(&["show", unit, "-p", "Environment", "--value"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Does a `systemctl show -p Environment` value set KEY?
/// (Flux's values never contain spaces, so tokenizing is safe.)
#[cfg(unix)]
fn env_has(env: &str, key: &str) -> bool {
    env.split_whitespace()
        .any(|tok| tok.starts_with(&format!("{key}=")))
}

#[cfg(unix)]
fn env_value<'a>(env: &'a str, key: &str) -> Option<&'a str> {
    env.split_whitespace()
        .find_map(|tok| tok.strip_prefix(&format!("{key}=")))
}

/// The drop-in body carrying only what's missing; None when
/// there is nothing to write.
#[cfg(unix)]
fn dropin_contents(bind: Option<&str>, trusts: &[String]) -> Option<String> {
    if bind.is_none() && trusts.is_empty() {
        return None;
    }
    let mut s = String::from("[Service]\n");
    if let Some(bind) = bind {
        s.push_str(&format!("Environment=\"FLUX_BIND={bind}\"\n"));
    }
    if !trusts.is_empty() {
        s.push_str(&format!(
            "Environment=\"FLUX_TRUST_PEER={}\"\n",
            trusts.join(",")
        ));
    }
    Some(s)
}

/// The standalone unit for non-Homebrew installs.
#[cfg(unix)]
fn unit_contents(exe: &Path, bind: &str, trusts: &[String]) -> String {
    let mut s = format!(
        "[Unit]\n\
         Description=Flux — MCP server for AI administration\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={}\n\
         Restart=on-failure\n\
         Environment=\"FLUX_BIND={bind}\"\n",
        exe.display()
    );
    if !trusts.is_empty() {
        s.push_str(&format!(
            "Environment=\"FLUX_TRUST_PEER={}\"\n",
            trusts.join(",")
        ));
    }
    s.push_str("\n[Install]\nWantedBy=default.target\n");
    s
}

/// True when the binary lives in a Homebrew Cellar — the sign of
/// a brew install, whose service brew itself should generate.
#[cfg(unix)]
fn is_brew_exe(exe: &Path) -> bool {
    exe.to_string_lossy().contains("/Cellar/flux/")
}

/// Write the bind/trust drop-in for the brew unit, filling only
/// the values that are not already set. Returns true when a file
/// was written (the caller then reloads + restarts).
#[cfg(unix)]
fn configure_brew_dropin(
    user_dir: &Path,
    opts: &Opts,
    report: &mut Vec<String>,
) -> Result<bool, String> {
    let env = unit_environment("sh.brew.flux");
    let need_bind = if env_has(&env, "FLUX_BIND") {
        report.push(format!(
            "• config: FLUX_BIND already set ({}) — leaving it",
            env_value(&env, "FLUX_BIND").unwrap_or("?")
        ));
        false
    } else {
        true
    };
    let need_trust = if opts.trusts.is_empty() {
        false
    } else if env_has(&env, "FLUX_TRUST_PEER") {
        report.push("• config: FLUX_TRUST_PEER already set — leaving it".to_string());
        false
    } else {
        true
    };
    let trusts: &[String] = if need_trust { &opts.trusts } else { &[] };
    match dropin_contents(need_bind.then_some(opts.bind.as_str()), trusts) {
        None => Ok(false),
        Some(contents) => {
            let dir = user_dir.join("sh.brew.flux.service.d");
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            // Never clobber an existing bind.conf — systemd merges
            // drop-ins, so a second file carries our values fine.
            let file = if dir.join("bind.conf").exists() {
                dir.join("setup.conf")
            } else {
                dir.join("bind.conf")
            };
            std::fs::write(&file, contents)
                .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
            report.push(format!("✓ config: wrote {}", file.display()));
            Ok(true)
        }
    }
}

/// Install + configure the service; returns the report lines.
/// Restarts the unit only when the configuration changed.
#[cfg(unix)]
fn setup_service(home: &Path, opts: &Opts) -> Result<Vec<String>, String> {
    let mut report: Vec<String> = Vec::new();
    let user_dir = home.join(".config/systemd/user");
    let brew_unit_path = user_dir.join("sh.brew.flux.service");
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate the flux binary: {e}"))?;

    let (unit, wrote): (&str, bool) = if brew_unit_path.exists() {
        let w = configure_brew_dropin(&user_dir, opts, &mut report)?;
        ("sh.brew.flux", w)
    } else if is_brew_exe(&exe) {
        // Homebrew install whose services were never started:
        // let brew generate its unit, then configure it.
        if !run_ok("brew", &["services", "start", "akinus21/tap/flux"])
            && !run_ok("brew", &["services", "start", "flux"])
        {
            return Err("brew services start failed — run it manually and re-run setup".into());
        }
        report.push("✓ service: created via brew services".to_string());
        let w = configure_brew_dropin(&user_dir, opts, &mut report)?;
        ("sh.brew.flux", w)
    } else {
        // Standalone install: flux writes its own unit.
        let unit_path = user_dir.join("flux.service");
        if unit_path.exists() {
            report.push("• service: flux.service already exists — leaving it".to_string());
            ("flux", false)
        } else {
            std::fs::create_dir_all(&user_dir)
                .map_err(|e| format!("cannot create {}: {e}", user_dir.display()))?;
            std::fs::write(&unit_path, unit_contents(&exe, &opts.bind, &opts.trusts))
                .map_err(|e| format!("cannot write {}: {e}", unit_path.display()))?;
            report.push(format!("✓ service: wrote {}", unit_path.display()));
            ("flux", true)
        }
    };

    systemctl_user(&["daemon-reload"])?;
    systemctl_user(&["enable", unit])?;
    let active = systemctl_user(&["is-active", unit])
        .map(|s| s.trim() == "active")
        .unwrap_or(false);
    if wrote {
        systemctl_user(&["restart", unit])?;
        report.push(format!("✓ service: {unit} restarted on the new configuration"));
    } else if !active {
        systemctl_user(&["start", unit])?;
        report.push(format!("✓ service: {unit} started"));
    } else {
        report.push(format!(
            "• service: {unit} already running on the existing configuration"
        ));
    }
    Ok(report)
}

/// Linger keeps the user manager (and flux) alive after logout —
/// essential on a headless server, invisible on a desktop.
#[cfg(unix)]
fn linger_step() {
    let Some(user) = crate::current_username() else {
        return;
    };
    let linger = Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger", "--value"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if linger == "yes" {
        println!("• linger: already enabled");
        return;
    }
    if run_ok("loginctl", &["enable-linger", &user]) {
        println!("✓ linger: enabled — flux survives logout");
        return;
    }
    if let Ok(prefix) = crate::elevator() {
        let mut argv: Vec<&str> = prefix.iter().map(|s| s.as_str()).collect();
        argv.extend(["loginctl", "enable-linger", user.as_str()]);
        if !argv.is_empty() && run_ok(argv[0], &argv[1..]) {
            println!("✓ linger: enabled — flux survives logout");
            return;
        }
    }
    println!(
        "• linger: could not enable it — run `sudo loginctl enable-linger {user}` \
         so flux survives logout"
    );
}

/// Windows setup lives in the platform module (service
/// registration instead of systemd units and linger).
#[cfg(windows)]
pub fn run(opts: Opts) -> i32 {
    crate::platform::windows::windows_setup(&opts)
}

#[cfg(unix)]
pub fn run(opts: Opts) -> i32 {
    let home = crate::home_dir();
    let state_dir: PathBuf = home.join(".local/state/flux");
    let _ = std::fs::create_dir_all(&state_dir);
    println!("flux setup — taking this machine from installed to running.\n");

    // 1. Tailscale: provision (bundled, elevated here in the
    // terminal), log in, operator grant — all inside tsmanager.
    let tailscale_bind = opts.bind == "tailscale" || opts.bind.starts_with("tailscale:");
    match tsmanager::up(&state_dir) {
        Ok(_) => println!("✓ tailscale: up"),
        Err(e) => {
            if tailscale_bind {
                eprintln!(
                    "flux setup: FLUX_BIND={} needs tailscale, which did not come up: {e}",
                    opts.bind
                );
                return 1;
            }
            eprintln!(
                "flux setup: warning: tailscale did not come up ({e}); \
                 continuing — the bind does not need it"
            );
        }
    }

    // 2. Service unit + configuration.
    match setup_service(&home, &opts) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
        }
        Err(e) => {
            eprintln!("flux setup: {e}");
            return 1;
        }
    }

    // 3. Linger.
    linger_step();

    // 4. Verify the daemon answers, then summarize.
    let mut up = false;
    for _ in 0..20 {
        if crate::control::daemon_reachable(&state_dir) {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if !up {
        eprintln!(
            "flux setup: the service did not answer on the control socket within 10s — \
             check the unit with systemctl --user and re-run setup"
        );
        return 1;
    }
    println!("\nflux is up.");
    let st = tsmanager::status(&state_dir);
    print!("{}", crate::cli::format_tailscale(&st));
    if opts.trusts.is_empty() && !env_has(&unit_environment("sh.brew.flux"), "FLUX_TRUST_PEER") {
        println!(
            "\nauth: an MCP client needs the bearer token in ~/.local/state/flux/token,\n\
             or re-run `flux setup --trust <ip>` (repeatable; name:<device> works too)\n\
             to let specific peers in without it."
        );
    }
    0
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dropin_renders_only_what_is_missing() {
        assert_eq!(dropin_contents(None, &[]), None);
        let d = dropin_contents(Some("tailscale"), &[]).unwrap();
        assert!(d.contains("FLUX_BIND=tailscale"));
        assert!(!d.contains("FLUX_TRUST_PEER"));
        let d = dropin_contents(None, &["100.87.135.100".to_string()]).unwrap();
        assert!(d.contains("FLUX_TRUST_PEER=100.87.135.100"));
        assert!(!d.contains("FLUX_BIND"));
        let d = dropin_contents(
            Some("tailscale"),
            &["100.1.1.1".to_string(), "name:other".to_string()],
        )
        .unwrap();
        assert!(d.contains("FLUX_TRUST_PEER=100.1.1.1,name:other"));
    }

    #[test]
    fn unit_carries_exe_bind_and_trust() {
        let u = unit_contents(
            Path::new("/home/x/.linuxbrew/bin/flux"),
            "tailscale",
            &["100.87.135.100".to_string()],
        );
        assert!(u.contains("ExecStart=/home/x/.linuxbrew/bin/flux"));
        assert!(u.contains("FLUX_BIND=tailscale"));
        assert!(u.contains("FLUX_TRUST_PEER=100.87.135.100"));
        assert!(u.contains("WantedBy=default.target"));
        let bare = unit_contents(Path::new("/usr/local/bin/flux"), "127.0.0.1:8377", &[]);
        assert!(!bare.contains("FLUX_TRUST_PEER"));
    }

    #[test]
    fn env_detection_reads_the_merged_line() {
        let env = "FLUX_BIND=tailscale FLUX_TRUST_PEER=100.87.135.100";
        assert!(env_has(env, "FLUX_BIND"));
        assert!(env_has(env, "FLUX_TRUST_PEER"));
        assert!(!env_has(env, "FLUX_TOKEN"));
        assert_eq!(env_value(env, "FLUX_BIND"), Some("tailscale"));
        assert_eq!(env_value(env, "FLUX_TRUST_PEER"), Some("100.87.135.100"));
        assert!(!env_has("", "FLUX_BIND"));
    }

    #[test]
    fn brew_detection_matches_cellar_paths() {
        assert!(is_brew_exe(Path::new(
            "/home/linuxbrew/.linuxbrew/Cellar/flux/0.1.15/bin/flux"
        )));
        assert!(is_brew_exe(Path::new(
            "/home/x/.linuxbrew/Cellar/flux/0.1.15/bin/flux"
        )));
        assert!(!is_brew_exe(Path::new("/usr/local/bin/flux")));
        assert!(!is_brew_exe(Path::new("/home/x/bin/flux")));
    }
}
