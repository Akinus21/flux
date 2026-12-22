//! Windows implementations of the platform interface, plus the
//! Windows-only machinery: the SCM service host, `flux setup`
//! service registration, and the per-session capture agent's
//! client side (the agent itself is src/bin/flux-agent.rs).
//!
//! Design (docs/windows-port.md): flux.exe runs as a Windows
//! service ("Flux", LocalSystem, auto-start at boot) so it is up
//! for whoever logs on. Because the service is already fully
//! privileged, NOTHING in this file ever invokes runas or any
//! other elevation prompt — the one UAC in the lifecycle is the
//! user opening an elevated terminal to run `flux setup`.
//! Screenshots are delegated to flux-agent.exe, which the
//! service launches into the active console session; the secure
//! desktop (UAC prompts, logon/lock screens) stays unreachable
//! by design.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

// ── basics ───────────────────────────────────────────────────

pub fn state_dir(_home: &Path) -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Flux")
}

pub fn fill_random(buf: &mut [u8]) {
    // BCryptGenRandom with the system-preferred RNG; best effort
    // like the /dev/urandom read it replaces.
    let _ = unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
}

pub fn notify(_title: &str, _body: &str) {
    // No-op: the service has no desktop to notify on. The event
    // is in the service log; the capture agent is capture-only
    // and deliberately cannot raise UI either.
}

pub fn tailscale_cli_present() -> bool {
    crate::on_path("tailscale.exe").is_some()
        || crate::on_path("tailscale").is_some()
        || tailscale_cli_extra_path().is_some_and(|p| p.is_file())
}

pub fn tailscale_cli_extra_path() -> Option<PathBuf> {
    let pf = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    Some(pf.join("Tailscale").join("tailscale.exe"))
}

// ── tailscaled service (SCM via sc.exe) ─────────────────────

fn sc(args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("sc.exe").args(args).output()
}

pub fn daemon_service_active(unit: &str) -> Option<bool> {
    let out = sc(&["query", unit]).ok()?;
    if !out.status.success() {
        // 1060 = the service does not exist.
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.contains("RUNNING") {
        Some(true)
    } else if text.contains("STATE") {
        Some(false)
    } else {
        None
    }
}

pub fn start_daemon_service(unit: &str) -> Result<(), String> {
    // Direct: the Flux service runs as SYSTEM, so starting
    // another service needs no elevation and shows no prompt.
    let out = sc(&["start", unit]).map_err(|e| format!("cannot run sc.exe: {e}"))?;
    if out.status.success() || String::from_utf8_lossy(&out.stdout).contains("RUNNING") {
        Ok(())
    } else {
        Err(format!(
            "sc.exe start {unit} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn restart_daemon_service(unit: &str) -> Result<(), String> {
    let _ = sc(&["stop", unit]);
    for _ in 0..20 {
        if daemon_service_active(unit) == Some(false) {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    start_daemon_service(unit)
}

pub fn daemon_start_hint(unit: &str) -> String {
    format!("sc.exe start {unit} (an elevated prompt can do it, or the Flux service does it itself)")
}

// ── flux.conf ────────────────────────────────────────────────
// A service's environment is not the user's shell environment,
// so setup records FLUX_BIND / FLUX_TRUST_PEER in a config file
// in the state dir — the Windows equivalent of the systemd
// drop-ins. Environment variables still win when set.

pub fn apply_config_file(state_dir: &Path) {
    let Ok(text) = std::fs::read_to_string(state_dir.join("flux.conf")) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if matches!(key, "FLUX_BIND" | "FLUX_TRUST_PEER" | "FLUX_TOKEN")
                && std::env::var_os(key).is_none()
            {
                std::env::set_var(key, value.trim());
            }
        }
    }
}

// ── service hosting ──────────────────────────────────────────
// `flux serve` under the SCM: main() calls serve_entry(), which
// first offers the process to the service dispatcher. When the
// SCM launched us, service_main runs the server and answers
// Stop/Shutdown; when it did not (a terminal), the dispatcher
// call fails and we run the same loop as a console app.

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

windows_service::define_windows_service!(ffi_service_main, service_main);

pub fn serve_entry() {
    match windows_service::service_dispatcher::start("Flux", ffi_service_main) {
        Ok(()) => {}
        Err(_) => {
            // Not launched by the SCM — console fallback.
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(crate::serve());
        }
    }
}

fn service_main(_args: Vec<OsString>) {
    let _ = run_service();
}

fn run_service() -> windows_service::Result<()> {
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};

    let status_handle = service_control_handler::register("Flux", |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            SHUTDOWN.store(true, Ordering::SeqCst);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;

    let running = ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    };
    status_handle.set_service_status(running)?;

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(crate::serve());

    let stopped = ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    };
    status_handle.set_service_status(stopped)?;
    Ok(())
}

// ── named pipes ──────────────────────────────────────────────
// Shared by the control channel (control.rs) and the capture
// agent channel. Pipes are created with an explicit SDDL so the
// ACL is a decision, not a default.

/// Create one server instance of `\\.\pipe\<name>` with the
/// given SDDL, wait for a client to connect, and return it as a
/// File. Byte-mode, one instance at a time — callers loop.
pub fn create_pipe_server(name: &str, sddl: &str) -> std::io::Result<std::fs::File> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    let full = format!(r"\\.\pipe\{name}");
    let wide: Vec<u16> = full.encode_utf16().chain([0]).collect();
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();

    let handle = unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            1, // SDDL_REVISION_1
            &mut sd,
            None,
        )
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0))?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL(0),
        };
        let h = CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&attrs),
        );
        // The kernel copies the descriptor at creation time.
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(sd.0)));
        if h.is_invalid() {
            return Err(std::io::Error::last_os_error());
        }
        // A client that connected between create and connect
        // makes ConnectNamedPipe report ERROR_PIPE_CONNECTED;
        // the pipe is usable either way, so only a connection
        // that never materialises fails below, on read.
        let _ = ConnectNamedPipe(h, None);
        h
    };
    use std::os::windows::io::FromRawHandle;
    Ok(unsafe { std::fs::File::from_raw_handle(handle.0) })
}

/// Connect to `\\.\pipe\<name>` as a client.
pub fn pipe_connect(name: &str) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!(r"\\.\pipe\{name}"))
}

/// One line-delimited JSON round trip over a pipe File.
pub fn pipe_round_trip(file: std::fs::File, req: &Value) -> Result<Value, String> {
    let mut writer = file
        .try_clone()
        .map_err(|e| format!("pipe clone failed: {e}"))?;
    let mut line = req.to_string();
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .map_err(|e| format!("pipe write failed: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut resp = String::new();
    reader
        .read_line(&mut resp)
        .map_err(|e| format!("pipe read failed: {e}"))?;
    if resp.trim().is_empty() {
        return Err("the pipe closed without answering".to_string());
    }
    serde_json::from_str(resp.trim()).map_err(|e| format!("unparsable pipe response: {e}"))
}

// ── capture agent management ─────────────────────────────────
// The service keeps one flux-agent.exe alive in the active
// console session. The agent owns the interactive desktop; the
// service owns everything else. They speak over
// \\.\pipe\flux-agent-<sessionId>.

pub fn agent_pipe_name(session_id: u32) -> String {
    format!("flux-agent-{session_id}")
}

/// The active console session id, or None when nobody is
/// logged on at the console.
pub fn active_console_session() -> Option<u32> {
    let sid = unsafe { WTSGetActiveConsoleSessionId() };
    if sid == u32::MAX {
        None
    } else {
        Some(sid)
    }
}

fn agent_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flux.exe"));
    exe.with_file_name("flux-agent.exe")
}

/// Launch flux-agent.exe into `session_id`'s interactive
/// desktop, as that session's user. This is the standard
/// remote-support pattern: the SYSTEM service holds
/// SeTcbPrivilege, takes the session's user token, and starts
/// the process on winsta0\default.
fn launch_agent(session_id: u32) -> Result<(), String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ALL_ACCESS,
    };
    use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let exe = agent_exe();
    if !exe.is_file() {
        return Err(format!("{} not found next to flux.exe", exe.display()));
    }
    unsafe {
        let mut user_token = HANDLE::default();
        WTSQueryUserToken(session_id, &mut user_token)
            .map_err(|e| format!("WTSQueryUserToken({session_id}): {e}"))?;
        let mut primary = HANDLE::default();
        let dup = DuplicateTokenEx(
            user_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        );
        let _ = CloseHandle(user_token);
        dup.map_err(|e| format!("DuplicateTokenEx: {e}"))?;

        let exe_wide: Vec<u16> = exe
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        let cmdline_str = format!("\"{}\" --session {session_id}", exe.display());
        let mut cmdline: Vec<u16> = cmdline_str.encode_utf16().chain([0]).collect();
        let mut desktop: Vec<u16> = "winsta0\\default"
            .encode_utf16()
            .chain([0])
            .collect();
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: windows::core::PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let created = CreateProcessAsUserW(
            Some(primary),
            PCWSTR(exe_wide.as_ptr()),
            Some(windows::core::PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            false,
            windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(0x0800_0000),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        );
        let _ = CloseHandle(primary);
        created.map_err(|e| format!("CreateProcessAsUserW: {e}"))?;
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
    }
    Ok(())
}

/// Is an agent answering on `session_id`'s pipe?
fn agent_reachable(session_id: u32) -> bool {
    match pipe_connect(&agent_pipe_name(session_id)) {
        Ok(f) => {
            // A bare connect/drop is the probe; the agent
            // treats an empty connection as a no-op.
            drop(f);
            true
        }
        Err(_) => false,
    }
}

/// Send one request to the agent in `session_id`, launching it
/// first (and waiting briefly) when it is not yet up.
pub fn agent_request(session_id: u32, req: &Value) -> Result<Value, String> {
    if !agent_reachable(session_id) {
        launch_agent(session_id)?;
        for _ in 0..20 {
            if agent_reachable(session_id) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    let file = pipe_connect(&agent_pipe_name(session_id))
        .map_err(|e| format!("cannot reach the capture agent: {e}"))?;
    let resp = pipe_round_trip(file, req)?;
    if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("the capture agent reported an unknown error")
            .to_string())
    }
}

/// Watcher: keep an agent alive in whatever console session is
/// active. Polls — session changes are infrequent and a 2 s lag
/// is invisible next to a user physically switching.
pub fn spawn_agent_watcher(_state_dir: PathBuf) {
    std::thread::spawn(|| loop {
        if let Some(sid) = active_console_session() {
            if !agent_reachable(sid) {
                if let Err(e) = launch_agent(sid) {
                    eprintln!("flux: cannot launch the capture agent in session {sid}: {e}");
                }
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    });
}

/// Screenshot of the active console session's desktop, as PNG
/// bytes, via the capture agent.
pub fn screenshot_png() -> Result<Vec<u8>, String> {
    let sid = active_console_session()
        .ok_or_else(|| "no interactive session is active on this machine".to_string())?;
    let result = agent_request(sid, &json!({ "cmd": "screenshot" }))?;
    let b64 = result
        .get("png_b64")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "the capture agent returned no image".to_string())?;
    B64.decode(b64)
        .map_err(|e| format!("cannot decode the agent's image: {e}"))
}

/// The active console user's profile directory, via the agent.
pub fn session_profile() -> Option<PathBuf> {
    let sid = active_console_session()?;
    let result = agent_request(sid, &json!({ "cmd": "session_info" })).ok()?;
    result
        .get("profile")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// The "home" the file tools scope to on Windows: the active
/// console user's profile (via the agent), falling back to the
/// profile setup recorded for the machine's owner, and failing
/// honestly when neither exists — a SYSTEM service has no home
/// of its own worth writing to.
pub fn file_home(state_dir: &Path) -> Result<PathBuf, String> {
    if let Some(p) = session_profile() {
        return Ok(p);
    }
    let owner = state_dir.join("owner-profile.txt");
    if let Ok(text) = std::fs::read_to_string(&owner) {
        let text = text.trim();
        if !text.is_empty() {
            return Ok(PathBuf::from(text));
        }
    }
    Err("no interactive session and no owner profile recorded — run `flux setup` from the owner's account, or log in at the console".to_string())
}

// ── flux setup (Windows) ─────────────────────────────────────
// Mirrors the Linux setup's contract: one command from
// installed to running, idempotent, never overwrites existing
// configuration. Must run elevated — that prompt (the user
// opening an Administrator terminal) is the only UAC in Flux's
// Windows lifecycle; setup does not self-elevate.

fn is_elevated() -> bool {
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut std::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Write flux.conf entries for values not already configured
/// (file or environment). Returns true when the file changed.
fn configure_conf(state_dir: &Path, opts: &crate::setup::Opts, report: &mut Vec<String>) -> bool {
    let path = state_dir.join("flux.conf");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let has = |key: &str| {
        std::env::var_os(key).is_some()
            || existing
                .lines()
                .any(|l| l.trim_start().starts_with(&format!("{key}=")))
    };
    let mut additions = String::new();
    if !has("FLUX_BIND") {
        additions.push_str(&format!("FLUX_BIND={}\n", opts.bind));
    } else {
        report.push("• config: FLUX_BIND already set — leaving it".to_string());
    }
    if !opts.trusts.is_empty() {
        if !has("FLUX_TRUST_PEER") {
            additions.push_str(&format!("FLUX_TRUST_PEER={}\n", opts.trusts.join(",")));
        } else {
            report.push("• config: FLUX_TRUST_PEER already set — leaving it".to_string());
        }
    }
    if additions.is_empty() {
        return false;
    }
    let mut contents = existing;
    if !contents.is_empty() && !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str(&additions);
    match std::fs::write(&path, contents) {
        Ok(()) => {
            report.push(format!("✓ config: wrote {}", path.display()));
            true
        }
        Err(e) => {
            report.push(format!("• config: cannot write {}: {e}", path.display()));
            false
        }
    }
}

pub fn windows_setup(opts: &crate::setup::Opts) -> i32 {
    use windows_service::service::{
        ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState,
        ServiceType,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    println!("flux setup — taking this machine from installed to running.\n");
    if !is_elevated() {
        eprintln!(
            "flux setup: this needs an elevated (Administrator) terminal — registering \
             the Flux service is the one step that requires it. Right-click your \
             terminal, Run as administrator, and re-run `flux setup`."
        );
        return 1;
    }
    let home = crate::home_dir();
    let state_dir = state_dir(&home);
    if let Err(e) = std::fs::create_dir_all(&state_dir) {
        eprintln!("flux setup: cannot create {}: {e}", state_dir.display());
        return 1;
    }
    // Lock the state dir down to SYSTEM + Administrators: the
    // bearer token lives here. Best effort — a failure is a
    // warning, not a stop, and it is reported either way.
    let acl = std::process::Command::new("icacls")
        .arg(&state_dir)
        .args([
            "/inheritance:r",
            "/grant:r",
            "SYSTEM:F",
            "Administrators:F",
        ])
        .output();
    match acl {
        Ok(out) if out.status.success() => {
            println!("✓ state: {} (SYSTEM + Administrators only)", state_dir.display())
        }
        _ => println!(
            "• state: {} — could not tighten its ACL; check it grants access to SYSTEM and Administrators only",
            state_dir.display()
        ),
    }

    let _token = crate::resolve_token(&home, &state_dir);
    println!("✓ auth: bearer token in {}", state_dir.join("token").display());

    // The file tools' fallback home: the profile of whoever ran
    // setup (normally the machine's owner).
    let owner_file = state_dir.join("owner-profile.txt");
    if owner_file.exists() {
        println!("• owner profile: already recorded — leaving it");
    } else if let Some(profile) = std::env::var_os("USERPROFILE") {
        let _ = std::fs::write(&owner_file, format!("{}\n", PathBuf::from(profile).display()));
        println!("✓ owner profile: recorded for the file tools' fallback");
    }

    let mut report: Vec<String> = Vec::new();
    let conf_changed = configure_conf(&state_dir, opts, &mut report);
    for line in &report {
        println!("{line}");
    }

    // Service registration.
    let manager = match ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    ) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("flux setup: cannot reach the Service Control Manager: {e}");
            return 1;
        }
    };
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::CHANGE_CONFIG;
    let service = match manager.open_service("Flux", access) {
        Ok(svc) => {
            println!("• service: Flux already registered — leaving it");
            svc
        }
        Err(_) => {
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("flux setup: cannot locate the flux binary: {e}");
                    return 1;
                }
            };
            let info = ServiceInfo {
                name: OsString::from("Flux"),
                display_name: OsString::from("Flux — MCP server for AI administration"),
                service_type: ServiceType::OWN_PROCESS,
                start_type: ServiceStartType::AutoStart,
                error_control: ServiceErrorControl::Normal,
                executable_path: exe,
                launch_arguments: vec![OsString::from("serve")],
                dependencies: vec![],
                account_name: None, // LocalSystem
                account_password: None,
            };
            match manager.create_service(&info, access) {
                Ok(svc) => {
                    let _ = svc.set_description(
                        "Flux MCP server: AI administration of this machine. Runs as SYSTEM; \
                         screenshots come from the per-session capture agent (flux-agent.exe).",
                    );
                    println!("✓ service: registered (LocalSystem, auto-start)");
                    svc
                }
                Err(e) => {
                    eprintln!("flux setup: cannot register the Flux service: {e}");
                    return 1;
                }
            }
        }
    };
    match service.query_status() {
        Ok(st) if st.current_state == ServiceState::Running => {
            if conf_changed {
                println!(
                    "• service: already running — restart it (`sc.exe stop Flux; sc.exe start Flux`) to pick up the new configuration"
                );
            } else {
                println!("• service: already running on the existing configuration");
            }
        }
        Ok(_) => {
            let args: [&std::ffi::OsStr; 0] = [];
            match service.start(&args) {
                Ok(()) => println!("✓ service: started"),
                Err(e) => {
                    eprintln!("flux setup: the service is registered but did not start: {e}");
                    return 1;
                }
            }
        }
        Err(e) => {
            eprintln!("flux setup: cannot query the Flux service: {e}");
            return 1;
        }
    }

    if tailscale_cli_present() {
        println!("✓ tailscale: system install found (adopt mode)");
    } else {
        println!(
            "• tailscale: no system install found — install Tailscale for Windows (MSI) \
             and Flux will adopt it; Flux does not bundle a Windows daemon"
        );
    }

    // Verify the daemon answers on the control pipe.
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
            "flux setup: the service did not answer on the control pipe within 10s — \
             check it with `sc.exe query Flux` and re-run setup"
        );
        return 1;
    }
    println!("\nflux is up.");
    let st = crate::tsmanager::status(&state_dir);
    print!("{}", crate::cli::format_tailscale(&st));
    0
}

// ── MCP tool helpers (Windows implementations) ───────────────

pub async fn service_status(unit: &str) -> crate::CmdOut {
    crate::run_prog("sc.exe", &["query".into(), unit.into()], 30).await
}

pub async fn service_restart(unit: &str) -> crate::CmdOut {
    let stop = crate::run_prog("sc.exe", &["stop".into(), unit.into()], 60).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let start = crate::run_prog("sc.exe", &["start".into(), unit.into()], 60).await;
    crate::CmdOut {
        code: start.code,
        stdout: format!("{}\n{}", stop.stdout, start.stdout),
        stderr: format!("{}{}", stop.stderr, start.stderr),
        timed_out: start.timed_out,
    }
}

/// `unit` names an Event Log channel (default Application).
pub async fn journal(unit: Option<&str>, lines: u64) -> crate::CmdOut {
    let channel = unit.unwrap_or("Application");
    crate::run_prog(
        "wevtutil",
        &[
            "qe".into(),
            channel.into(),
            format!("/c:{lines}"),
            "/rd:true".into(),
            "/f:text".into(),
        ],
        30,
    )
    .await
}

fn reg_string(value: &str) -> Option<String> {
    use std::ffi::c_void;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
        REG_VALUE_TYPE, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"
        .encode_utf16()
        .chain([0])
        .collect();
    let name: Vec<u16> = value.encode_utf16().chain([0]).collect();
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let rc = RegGetValueW(
            hkey,
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        );
        let _ = RegCloseKey(hkey);
        if rc.is_err() {
            return None;
        }
        let len = buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or((size as usize / 2).min(buf.len()));
        Some(String::from_utf16_lossy(&buf[..len]))
    }
}

pub async fn system_info_text() -> String {
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
    let product = reg_string("ProductName").unwrap_or_else(|| "Windows".into());
    let display = reg_string("DisplayVersion").unwrap_or_default();
    let build = reg_string("CurrentBuildNumber").unwrap_or_else(|| "?".into());
    let os = if display.is_empty() {
        format!("{product} (build {build})")
    } else {
        format!("{product} {display} (build {build})")
    };
    let ticks_ms = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    let secs = ticks_ms / 1000;
    let uptime = format!("{}h {}m", secs / 3600, (secs % 3600) / 60);
    // Console user + profile come from the capture agent when a
    // session is live; the service's own identity (SYSTEM) is
    // not the user anyone means.
    let (user, profile) = tokio::task::spawn_blocking(|| {
        let sid = active_console_session()?;
        let result = agent_request(sid, &json!({ "cmd": "session_info" })).ok()?;
        let user = result
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let profile = result
            .get("profile")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Some((user, profile))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| ("(no interactive session)".into(), String::new()));
    let mut out = format!("host: {hostname}\nuser: {user}\nos: {os}\nuptime: {uptime}\n");
    if !profile.is_empty() {
        out.push_str(&format!("profile: {profile}\n"));
    }
    out.push_str("\nbootc status:\n(not applicable on Windows)");
    out
}
