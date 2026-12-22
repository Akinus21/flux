//! `flux setup` — first-run self-provisioning.
//!
//! One command takes a fresh install to a running daemon:
//! Tailscale provisioned and logged in, the service unit
//! installed and enabled, the bind/trust configuration written,
//! linger on so it survives logout. Everything interactive (the
//! sudo password, the Tailscale browser login) happens here, in
//! the user's terminal — the daemon itself never has to prompt.
//!
//! Re-running setup is safe: it fills gaps and never overwrites
//! configuration the user wrote themselves. The one file setup
//! owns — its marked drop-in — it updates in place, so changing
//! the bind or the trusted peers is just another setup run, never
//! a hand edit. That rule is what makes setup safe to run on a
//! working install — including from inside the daemon's own
//! run_command (it restarts the service only when it actually
//! changed the configuration).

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
    /// Defaults to "tailscale" (see cli::parse_setup).
    pub bind: String,
    /// True when --bind was passed explicitly. An explicit bind
    /// may replace the value in setup's own drop-in; a bare
    /// re-run never resets what an earlier run configured.
    pub bind_explicit: bool,
    /// Peers for FLUX_TRUST_PEER (IPs or name:<device>). When
    /// non-empty they replace the peers in setup's own drop-in;
    /// trust configured in the user's own files is left alone.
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

/// First line of every drop-in setup writes. Its presence marks
/// the file as setup-managed: setup may rewrite it in place.
#[cfg(unix)]
const MANAGED_HEADER: &str = "# Managed by `flux setup` — re-run `flux setup` to change these values.";

/// Read one KEY out of the Environment= lines of a unit or
/// drop-in text; the last assignment wins, a bare `Environment=`
/// resets. Comment lines (# or ;) are skipped — the shipped
/// flux.service carries a commented-out FLUX_TRUST_PEER example
/// that must not read as configuration. Only the first
/// assignment of a multi-assignment line is read; flux's own
/// files (and brew's generated unit) use one per line.
#[cfg(unix)]
fn dropin_env_value(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    let mut value: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some(rest) = line.strip_prefix("Environment=") else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            value = None;
            continue;
        }
        let token = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or(""),
            None => rest.split_whitespace().next().unwrap_or(""),
        };
        if let Some(v) = token.strip_prefix(&prefix) {
            value = Some(v.to_string());
        }
    }
    value
}

/// Is this drop-in setup's to manage? Yes when it carries the
/// marker — or when it holds nothing but FLUX_BIND /
/// FLUX_TRUST_PEER lines, which is exactly what setup wrote
/// before the marker existed (and all a hand-written bind.conf
/// following the old instructions contains, so adopting it
/// loses nothing).
#[cfg(unix)]
fn dropin_is_managed(text: &str) -> bool {
    if text.contains("Managed by `flux setup`") {
        return true;
    }
    text.lines().all(|raw| {
        let line = raw.trim();
        line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line == "[Service]"
            || (line.starts_with("Environment=")
                && (dropin_env_value(line, "FLUX_BIND").is_some()
                    || dropin_env_value(line, "FLUX_TRUST_PEER").is_some()))
    })
}

/// Does the text carry any effective setting? (Anything beyond
/// blank lines, comments, and section headers.) A managed
/// drop-in reduced to nothing is removed, not left behind.
#[cfg(unix)]
fn dropin_has_content(text: &str) -> bool {
    text.lines().any(|raw| {
        let line = raw.trim();
        !(line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || (line.starts_with('[') && line.ends_with(']')))
    })
}

/// Rebuild a setup-managed drop-in: the FLUX_BIND /
/// FLUX_TRUST_PEER lines are set from `bind` / `trust` (None
/// removes the line — the value is then the user's own config
/// to provide, or not wanted). Every other line of `existing`
/// is preserved verbatim and in order, so anything a user added
/// to setup's file survives a re-run.
#[cfg(unix)]
fn merge_dropin(existing: &str, bind: Option<&str>, trust: Option<&str>) -> String {
    let managed_line = |raw: &str| {
        let line = raw.trim();
        line.starts_with("Environment=")
            && (dropin_env_value(line, "FLUX_BIND").is_some()
                || dropin_env_value(line, "FLUX_TRUST_PEER").is_some())
    };
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|raw| {
            !managed_line(raw) && !raw.trim().starts_with("# Managed by `flux setup`")
        })
        .collect();
    let mut managed: Vec<String> = Vec::new();
    if let Some(bind) = bind {
        managed.push(format!("Environment=\"FLUX_BIND={bind}\""));
    }
    if let Some(trust) = trust {
        managed.push(format!("Environment=\"FLUX_TRUST_PEER={trust}\""));
    }
    // Insert the managed lines right after the [Service] header,
    // or append a section when the file has none.
    let mut out: Vec<String> = vec![MANAGED_HEADER.to_string()];
    match kept.iter().position(|l| l.trim() == "[Service]") {
        Some(pos) => {
            out.extend(kept.drain(..=pos).map(|l| l.to_string()));
            out.extend(managed);
            out.extend(kept.into_iter().map(|l| l.to_string()));
        }
        None => {
            out.extend(kept.into_iter().map(|l| l.to_string()));
            if !managed.is_empty() {
                out.push("[Service]".to_string());
                out.extend(managed);
            }
        }
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

/// The values the unit should effectively run with once setup
/// is done — from any source, setup's drop-in or the user's own
/// files. Verification compares systemctl's merged view
/// against these.
#[cfg(unix)]
struct DesiredConfig {
    bind: Option<String>,
    trusts: Vec<String>,
}

/// True when a systemd user manager answers. When it doesn't
/// (no systemd, no user session), setup degrades to printing
/// the configuration instead of dying on a systemctl error.
#[cfg(unix)]
fn systemd_user_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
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

/// Configure the bind/trust drop-in for one unit. Values the
/// user's own files provide (the unit itself — brew's generated
/// unit already sets FLUX_BIND — or a hand-written drop-in) are
/// reported and left alone; everything else lives in the single
/// drop-in setup manages, updated in place. Returns whether a
/// file changed (the caller then reloads + restarts) and the
/// values the unit should effectively run with.
#[cfg(unix)]
fn configure_dropin(
    user_dir: &Path,
    unit: &str,
    opts: &Opts,
    report: &mut Vec<String>,
) -> Result<(bool, DesiredConfig), String> {
    let dir = user_dir.join(format!("{unit}.service.d"));
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let unit_text = read(&user_dir.join(format!("{unit}.service")));

    // Drop-in files in systemd's merge order; setup manages at
    // most one of them.
    let mut dropins: Vec<(PathBuf, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "conf"))
            .collect();
        paths.sort();
        dropins = paths.into_iter().map(|p| {
            let text = read(&p);
            (p, text)
        }).collect();
    }
    let managed = dropins.iter().position(|(_, text)| dropin_is_managed(text));

    // What the user's own files set (unit + unmanaged drop-ins).
    let mut user_bind: Option<String> = dropin_env_value(&unit_text, "FLUX_BIND");
    let mut user_trust: Option<String> = dropin_env_value(&unit_text, "FLUX_TRUST_PEER");
    for (i, (_, text)) in dropins.iter().enumerate() {
        if Some(i) == managed {
            continue;
        }
        if user_bind.is_none() {
            user_bind = dropin_env_value(text, "FLUX_BIND");
        }
        if user_trust.is_none() {
            user_trust = dropin_env_value(text, "FLUX_TRUST_PEER");
        }
    }
    let (managed_text, managed_bind, managed_trust) = match managed {
        Some(i) => {
            let text = &dropins[i].1;
            (
                text.clone(),
                dropin_env_value(text, "FLUX_BIND"),
                dropin_env_value(text, "FLUX_TRUST_PEER"),
            )
        }
        None => (String::new(), None, None),
    };
    let split_peers = |v: &str| -> Vec<String> {
        v.split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect()
    };

    // Resolve FLUX_BIND: the user's own value wins, then an
    // explicit --bind, then what setup configured before, then
    // the default.
    let (file_bind, desired_bind) = if let Some(existing) = &user_bind {
        report.push(format!(
            "• config: FLUX_BIND already set ({existing}) — leaving it"
        ));
        if opts.bind_explicit && opts.bind != *existing {
            report.push(format!(
                "• config: note: --bind {} ignored; your own configuration sets FLUX_BIND",
                opts.bind
            ));
        }
        (None, Some(existing.clone()))
    } else if opts.bind_explicit {
        (Some(opts.bind.clone()), Some(opts.bind.clone()))
    } else if let Some(existing) = &managed_bind {
        (Some(existing.clone()), Some(existing.clone()))
    } else {
        (Some(opts.bind.clone()), Some(opts.bind.clone()))
    };

    // Resolve FLUX_TRUST_PEER the same way.
    let (file_trust, desired_trusts) = if let Some(existing) = &user_trust {
        report.push("• config: FLUX_TRUST_PEER already set — leaving it".to_string());
        if !opts.trusts.is_empty() && split_peers(existing) != opts.trusts {
            report.push(
                "• config: note: --trust-peer ignored; your own configuration sets FLUX_TRUST_PEER"
                    .to_string(),
            );
        }
        (None, split_peers(existing))
    } else if !opts.trusts.is_empty() {
        (Some(opts.trusts.join(",")), opts.trusts.clone())
    } else if let Some(existing) = &managed_trust {
        (Some(existing.clone()), split_peers(existing))
    } else {
        (None, Vec::new())
    };

    let merged = merge_dropin(
        &managed_text,
        file_bind.as_deref(),
        file_trust.as_deref(),
    );
    let mut changed = false;
    match managed {
        Some(i) => {
            let path = &dropins[i].0;
            if !dropin_has_content(&merged) {
                std::fs::remove_file(path)
                    .map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
                report.push(format!(
                    "✓ config: removed {} — nothing left for it to set",
                    path.display()
                ));
                changed = true;
            } else if merged != managed_text {
                std::fs::write(path, &merged)
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                report.push(format!("✓ config: updated {}", path.display()));
                changed = true;
            }
        }
        None => {
            if dropin_has_content(&merged) {
                std::fs::create_dir_all(&dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                // Never clobber an existing bind.conf — it is the
                // user's; setup's file takes the next name.
                let file = if dir.join("bind.conf").exists() {
                    dir.join("setup.conf")
                } else {
                    dir.join("bind.conf")
                };
                std::fs::write(&file, &merged)
                    .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
                report.push(format!("✓ config: wrote {}", file.display()));
                changed = true;
            }
        }
    }
    Ok((
        changed,
        DesiredConfig {
            bind: desired_bind,
            trusts: desired_trusts,
        },
    ))
}

/// Install + configure the service; returns the report lines
/// and whether a systemd user service is in play. Restarts the
/// unit only when the configuration changed, then verifies the
/// result against the unit's effective Environment.
#[cfg(unix)]
fn setup_service(home: &Path, opts: &Opts) -> Result<(Vec<String>, bool), String> {
    let mut report: Vec<String> = Vec::new();
    let user_dir = home.join(".config/systemd/user");
    let brew_unit_path = user_dir.join("sh.brew.flux.service");
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate the flux binary: {e}"))?;

    if !systemd_user_available() {
        // No systemd user session: nothing to install into.
        // Print the exact configuration setup would have written
        // so the user can apply it by hand, and let run() finish
        // gracefully instead of dying on a systemctl error.
        let unit = if brew_unit_path.exists() || is_brew_exe(&exe) {
            "sh.brew.flux"
        } else {
            "flux"
        };
        let trust_joined = opts.trusts.join(",");
        let dropin = merge_dropin(
            "",
            Some(opts.bind.as_str()),
            (!trust_joined.is_empty()).then_some(trust_joined.as_str()),
        );
        report.push("• service: no systemd user session available — nothing was installed or started".to_string());
        report.push(format!(
            "  setup would write {} with:\n{}",
            user_dir
                .join(format!("{unit}.service.d"))
                .join("bind.conf")
                .display(),
            dropin.trim_end()
        ));
        report.push(format!(
            "  or run the daemon directly: FLUX_BIND={}{} flux serve",
            opts.bind,
            if opts.trusts.is_empty() {
                String::new()
            } else {
                format!(" FLUX_TRUST_PEER={}", opts.trusts.join(","))
            }
        ));
        return Ok((report, false));
    }

    let (unit, wrote, desired): (&str, bool, DesiredConfig) = if brew_unit_path.exists() {
        let (w, d) = configure_dropin(&user_dir, "sh.brew.flux", opts, &mut report)?;
        ("sh.brew.flux", w, d)
    } else if is_brew_exe(&exe) {
        // Homebrew install whose services were never started:
        // let brew generate its unit, then configure it.
        if !run_ok("brew", &["services", "start", "akinus21/tap/flux"])
            && !run_ok("brew", &["services", "start", "flux"])
        {
            return Err("brew services start failed — run it manually and re-run setup".into());
        }
        report.push("✓ service: created via brew services".to_string());
        let (w, d) = configure_dropin(&user_dir, "sh.brew.flux", opts, &mut report)?;
        ("sh.brew.flux", w, d)
    } else {
        // Standalone install: flux writes its own unit when
        // there is none; an existing unit gets the same drop-in
        // treatment as the brew one.
        let unit_path = user_dir.join("flux.service");
        if unit_path.exists() {
            report.push("• service: flux.service already exists — leaving it".to_string());
            let (w, d) = configure_dropin(&user_dir, "flux", opts, &mut report)?;
            ("flux", w, d)
        } else {
            std::fs::create_dir_all(&user_dir)
                .map_err(|e| format!("cannot create {}: {e}", user_dir.display()))?;
            std::fs::write(&unit_path, unit_contents(&exe, &opts.bind, &opts.trusts))
                .map_err(|e| format!("cannot write {}: {e}", unit_path.display()))?;
            report.push(format!("✓ service: wrote {}", unit_path.display()));
            let desired = DesiredConfig {
                bind: Some(opts.bind.clone()),
                trusts: opts.trusts.clone(),
            };
            ("flux", true, desired)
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

    // Verify: read back the unit's effective Environment and
    // compare it with what the unit should be running with.
    let env = unit_environment(unit);
    let mut problems: Vec<String> = Vec::new();
    if let Some(bind) = &desired.bind {
        if env_value(&env, "FLUX_BIND") != Some(bind.as_str()) {
            problems.push(format!(
                "FLUX_BIND is {}, expected {bind}",
                env_value(&env, "FLUX_BIND").unwrap_or("<unset>")
            ));
        }
    }
    if !desired.trusts.is_empty() {
        let actual: Vec<&str> = env_value(&env, "FLUX_TRUST_PEER")
            .unwrap_or("")
            .split(',')
            .map(|p| p.trim())
            .collect();
        for peer in &desired.trusts {
            if !actual.contains(&peer.as_str()) {
                problems.push(format!(
                    "FLUX_TRUST_PEER is {}, missing {peer}",
                    env_value(&env, "FLUX_TRUST_PEER").unwrap_or("<unset>")
                ));
            }
        }
    }
    if !problems.is_empty() {
        return Err(format!(
            "the service does not show the configured environment: {} — \
             inspect the unit and its drop-ins with `systemctl --user cat {unit}`",
            problems.join("; ")
        ));
    }
    let mut verified = String::from("✓ verify: systemctl shows");
    if let Some(bind) = &desired.bind {
        verified.push_str(&format!(" FLUX_BIND={bind}"));
    }
    if !desired.trusts.is_empty() {
        verified.push_str(&format!(
            " FLUX_TRUST_PEER={}",
            desired.trusts.join(",")
        ));
    }
    report.push(verified);
    Ok((report, true))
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

/// Interactive installs get one question setup cannot answer
/// itself: which peer to trust in place of the token. Asked
/// only when no trust is configured yet and stdin is a real
/// terminal — a scripted run, or setup driven through the
/// daemon's own run_command, is never blocked on a prompt.
#[cfg(unix)]
fn prompt_for_trusts(opts: &mut Opts) {
    use std::io::{IsTerminal, Write};
    if !opts.trusts.is_empty() || !std::io::stdin().is_terminal() {
        return;
    }
    let configured = env_has(&unit_environment("sh.brew.flux"), "FLUX_TRUST_PEER")
        || env_has(&unit_environment("flux"), "FLUX_TRUST_PEER");
    if configured {
        return;
    }
    println!(
        "Trust a peer in place of the bearer <redacted> Enter its IP or name:<device>\n\
         (comma-separated for several), or press Enter to skip:"
    );
    print!("> ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_ok() {
        opts.trusts = line
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
    }
    println!();
}

#[cfg(unix)]
pub fn run(mut opts: Opts) -> i32 {
    let home = crate::home_dir();
    let state_dir: PathBuf = home.join(".local/state/flux");
    let _ = std::fs::create_dir_all(&state_dir);
    println!("flux setup — taking this machine from installed to running.\n");
    prompt_for_trusts(&mut opts);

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
    let service_managed = match setup_service(&home, &opts) {
        Ok((lines, managed)) => {
            for line in lines {
                println!("{line}");
            }
            managed
        }
        Err(e) => {
            eprintln!("flux setup: {e}");
            return 1;
        }
    };
    if !service_managed {
        // No systemd user session: the configuration setup would
        // have written is printed above; nothing is running.
        eprintln!(
            "flux setup: no service was installed — apply the configuration above \
             once systemd is available, or run the daemon with those values directly"
        );
        return 1;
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
    if opts.trusts.is_empty()
        && !env_has(&unit_environment("sh.brew.flux"), "FLUX_TRUST_PEER")
        && !env_has(&unit_environment("flux"), "FLUX_TRUST_PEER")
    {
        println!(
            "\nauth: an MCP client needs the bearer token in ~/.local/state/flux/token,\n\
             or re-run `flux setup --trust-peer <ip>` (repeatable, comma-separated;\n\
             name:<device> works too) to let specific peers in without it."
        );
    }
    0
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dropin_env_value_reads_quoted_and_bare() {
        let text = "[Service]\n\
                    Environment=\"FLUX_BIND=tailscale\"\n\
                    Environment=FLUX_TRUST_PEER=100.1.1.1,name:other\n";
        assert_eq!(dropin_env_value(text, "FLUX_BIND").as_deref(), Some("tailscale"));
        assert_eq!(
            dropin_env_value(text, "FLUX_TRUST_PEER").as_deref(),
            Some("100.1.1.1,name:other")
        );
        assert_eq!(dropin_env_value(text, "FLUX_TOKEN"), None);
        assert_eq!(dropin_env_value("", "FLUX_BIND"), None);
    }

    #[test]
    fn dropin_env_value_skips_comments_and_resets() {
        // The shipped flux.service comments its example trust
        // line out — that is not configuration.
        let text = "#Environment=FLUX_TRUST_PEER=name:muse\n\
                    ;Environment=FLUX_BIND=tailscale\n";
        assert_eq!(dropin_env_value(text, "FLUX_TRUST_PEER"), None);
        assert_eq!(dropin_env_value(text, "FLUX_BIND"), None);
        // Last assignment wins; a bare Environment= resets.
        let text = "Environment=\"FLUX_BIND=a\"\nEnvironment=\"FLUX_BIND=b\"\n";
        assert_eq!(dropin_env_value(text, "FLUX_BIND").as_deref(), Some("b"));
        let text = "Environment=\"FLUX_BIND=a\"\nEnvironment=\n";
        assert_eq!(dropin_env_value(text, "FLUX_BIND"), None);
    }

    #[test]
    fn managed_detection_covers_marker_legacy_and_user_files() {
        let marked = format!("{MANAGED_HEADER}\n[Service]\nEnvironment=\"X=1\"\n");
        assert!(dropin_is_managed(&marked));
        // What setup wrote before the marker existed — and what
        // the old hand-written instructions produced.
        let legacy = "[Service]\nEnvironment=\"FLUX_BIND=tailscale\"\n";
        assert!(dropin_is_managed(legacy));
        let legacy_pair = "[Service]\n\
                           Environment=\"FLUX_BIND=tailscale\"\n\
                           Environment=\"FLUX_TRUST_PEER=100.1.1.1\"\n";
        assert!(dropin_is_managed(legacy_pair));
        // A file carrying anything else is the user's.
        let users = "[Service]\n\
                     Environment=\"FLUX_BIND=tailscale\"\n\
                     Environment=\"OTHER=1\"\n";
        assert!(!dropin_is_managed(users));
        let users = "[Service]\nNice=-5\nEnvironment=\"FLUX_BIND=tailscale\"\n";
        assert!(!dropin_is_managed(users));
    }

    #[test]
    fn merge_dropin_into_empty_renders_both_keys() {
        let d = merge_dropin("", Some("tailscale"), Some("100.1.1.1,name:other"));
        assert!(d.starts_with(MANAGED_HEADER));
        assert!(d.contains("[Service]"));
        assert!(d.contains("Environment=\"FLUX_BIND=tailscale\""));
        assert!(d.contains("Environment=\"FLUX_TRUST_PEER=100.1.1.1,name:other\""));
        assert!(dropin_has_content(&d));
        let d = merge_dropin("", None, None);
        assert!(!dropin_has_content(&d));
    }

    #[test]
    fn merge_dropin_updates_in_place_and_removes() {
        let existing = merge_dropin("", Some("tailscale"), Some("100.1.1.1"));
        // A new peer replaces the old one — no duplicates.
        let updated = merge_dropin(&existing, Some("tailscale"), Some("100.2.2.2"));
        assert_eq!(updated.matches("FLUX_TRUST_PEER").count(), 1);
        assert!(updated.contains("100.2.2.2"));
        assert!(!updated.contains("100.1.1.1"));
        // Merging the same values again changes nothing.
        assert_eq!(merge_dropin(&updated, Some("tailscale"), Some("100.2.2.2")), updated);
        // None drops the line.
        let dropped = merge_dropin(&updated, Some("tailscale"), None);
        assert!(!dropped.contains("FLUX_TRUST_PEER"));
        assert!(dropped.contains("FLUX_BIND=tailscale"));
        let empty = merge_dropin(&dropped, None, None);
        assert!(!dropin_has_content(&empty));
    }

    #[test]
    fn merge_dropin_preserves_unrelated_lines() {
        let existing = "# my note\n\
                        [Service]\n\
                        Environment=\"FLUX_BIND=tailscale\"\n\
                        Environment=\"RUST_LOG=debug\"\n\
                        \n\
                        [Install]\n\
                        WantedBy=default.target\n";
        let merged = merge_dropin(existing, Some("tailscale"), Some("100.1.1.1"));
        assert!(merged.contains("# my note"));
        assert!(merged.contains("Environment=\"RUST_LOG=debug\""));
        assert!(merged.contains("[Install]"));
        assert!(merged.contains("WantedBy=default.target"));
        assert!(merged.contains("Environment=\"FLUX_TRUST_PEER=100.1.1.1\""));
        // The managed lines sit inside [Service], before [Install].
        let svc = merged.find("[Service]").unwrap();
        let trust = merged.find("FLUX_TRUST_PEER").unwrap();
        let inst = merged.find("[Install]").unwrap();
        assert!(svc < trust && trust < inst);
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
