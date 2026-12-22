//! flux-agent — the per-session capture agent (Windows only).
//!
//! The Flux service runs as SYSTEM in session 0, where there is
//! no interactive desktop to capture. So the service launches
//! this small helper into the active console session (as that
//! session's user), and the agent does the one thing that must
//! happen inside the session: screenshot capture. It is
//! capture-only by design — no input injection exists here.
//!
//! Protocol: the agent serves `\\.\pipe\flux-agent-<sessionId>`
//! (line-delimited JSON, one request per connection):
//!   {"cmd": "screenshot"}   → {"ok": true, "result": {"png_b64": "…"}}
//!   {"cmd": "session_info"} → {"ok": true, "result": {"username": "…", "profile": "…"}}
//!   {"cmd": "shutdown"}     → {"ok": true, "result": {}} and exit
//!
//! The secure desktop (UAC consent, Ctrl+Alt+Del, logon/lock
//! screens) is isolated by Windows and cannot be captured; a
//! screenshot attempted then returns an error saying so.
//!
//! On non-Windows platforms this binary is an inert stub.

#[cfg(not(windows))]
fn main() {
    eprintln!("flux-agent is only available on Windows");
}

#[cfg(windows)]
mod imp {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Write};
    use std::time::Duration;

    /// SYSTEM + interactive users: the service (SYSTEM) is the
    /// only intended client; interactive users are admitted so
    /// the pipe DACL matches the control channel's shape.
    const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;IU)";

    pub fn pipe_name(session_id: u32) -> String {
        format!("flux-agent-{session_id}")
    }

    fn create_pipe_server(name: &str) -> std::io::Result<std::fs::File> {
        use windows::core::{BOOL, PCWSTR};
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE,
            PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        };

        let full = format!(r"\\.\pipe\{name}");
        let wide: Vec<u16> = full.encode_utf16().chain([0]).collect();
        let sddl_wide: Vec<u16> = PIPE_SDDL.encode_utf16().chain([0]).collect();
        let handle = unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                1,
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
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            if h.is_invalid() {
                return Err(std::io::Error::last_os_error());
            }
            let _ = ConnectNamedPipe(h, None);
            h
        };
        use std::os::windows::io::FromRawHandle;
        Ok(unsafe { std::fs::File::from_raw_handle(handle.0) })
    }

    fn capture_png() -> Result<Vec<u8>, String> {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Gdi::{
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
            GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, CAPTUREBLT,
            DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if w <= 0 || h <= 0 {
                return Err("no display in this session".to_string());
            }
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err(
                    "cannot get the desktop device context (secure desktop active?)"
                        .to_string(),
                );
            }
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(mem, HGDIOBJ(bmp.0));
            let blit = BitBlt(
                mem,
                0,
                0,
                w,
                h,
                Some(screen),
                x,
                y,
                windows::Win32::Graphics::Gdi::ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
            );
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down rows
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: 0, // BI_RGB
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut px = vec![0u8; (w as usize) * (h as usize) * 4];
            let lines = if blit.is_ok() {
                GetDIBits(
                    mem,
                    bmp,
                    0,
                    h as u32,
                    Some(px.as_mut_ptr() as *mut c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            let _ = SelectObject(mem, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
            if blit.is_err() || lines == 0 {
                return Err(
                    "desktop capture failed — the secure desktop (UAC prompt, lock or logon \
                     screen) cannot be captured, by Windows design"
                        .to_string(),
                );
            }
            // BGRA → RGBA.
            for chunk in px.chunks_exact_mut(4) {
                chunk.swap(0, 2);
            }
            let mut out: Vec<u8> = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                let mut writer = enc
                    .write_header()
                    .map_err(|e| format!("png encode: {e}"))?;
                writer
                    .write_image_data(&px)
                    .map_err(|e| format!("png encode: {e}"))?;
            }
            Ok(out)
        }
    }

    fn session_info() -> Value {
        use windows::core::PWSTR;
        use windows::Win32::System::WindowsProgramming::GetUserNameW;
        use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Profile};

        let username = unsafe {
            let mut buf = vec![0u16; 256];
            let mut len = buf.len() as u32;
            match GetUserNameW(Some(PWSTR(buf.as_mut_ptr())), &mut len) {
                Ok(()) => {
                    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    String::from_utf16_lossy(&buf[..n])
                }
                Err(_) => String::new(),
            }
        };
        let profile = unsafe {
            match SHGetKnownFolderPath(
                &FOLDERID_Profile,
                windows::Win32::UI::Shell::KNOWN_FOLDER_FLAG(0),
                None,
            ) {
                Ok(path) if !path.is_null() => {
                    let s = path.to_string().unwrap_or_default();
                    windows::Win32::System::Com::CoTaskMemFree(Some(
                        path.0 as *const std::ffi::c_void,
                    ));
                    s
                }
                _ => std::env::var("USERPROFILE").unwrap_or_default(),
            }
        };
        json!({ "username": username, "profile": profile })
    }

    fn dispatch(req: &Value) -> Value {
        match req.get("cmd").and_then(|v| v.as_str()).unwrap_or("") {
            "screenshot" => match capture_png() {
                Ok(png) => json!({ "ok": true, "result": { "png_b64": B64.encode(png) } }),
                Err(e) => json!({ "ok": false, "error": e }),
            },
            "session_info" => json!({ "ok": true, "result": session_info() }),
            "shutdown" => {
                // Answer first, then exit.
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(200));
                    std::process::exit(0);
                });
                json!({ "ok": true, "result": {} })
            }
            other => json!({ "ok": false, "error": format!("unknown command: {other:?}") }),
        }
    }

    fn handle_conn(file: std::fs::File) {
        let Ok(mut writer) = file.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return, // probe connection / dropped
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            return;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => dispatch(&req),
            Err(e) => json!({ "ok": false, "error": format!("bad request: {e}") }),
        };
        let mut out = resp.to_string();
        out.push('\n');
        let _ = writer.write_all(out.as_bytes());
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        let session = args
            .windows(2)
            .find(|w| w[0] == "--session")
            .and_then(|w| w[1].parse::<u32>().ok())
            .unwrap_or_else(|| unsafe {
                windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId()
            });
        // Watchdog: when this session stops being the active
        // console session (logoff, user switch), the service
        // will launch a fresh agent there; this one exits.
        let watched = session;
        std::thread::spawn(move || {
            let mut stale = 0;
            loop {
                let active = unsafe {
                    windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId()
                };
                if active != watched {
                    stale += 1;
                    if stale >= 8 {
                        std::process::exit(0);
                    }
                } else {
                    stale = 0;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        let name = pipe_name(session);
        loop {
            match create_pipe_server(&name) {
                Ok(file) => handle_conn(file),
                Err(e) => {
                    eprintln!("flux-agent: pipe error: {e}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }
}

#[cfg(windows)]
fn main() {
    imp::run();
}
