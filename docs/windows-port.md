# Flux on Windows — port scope and design

Status: implemented on the `windows-port` branch (v1). This document is
the scope approved on 2026-12-21 and the design the code
follows. Where Windows genuinely cannot do what Linux does, this doc
says so instead of papering over it.

## What Flux is today (Linux baseline)

A single Rust binary (`flux`) plus a tray companion (`flux-tray`):

- MCP server (axum/tokio, streamable HTTP) on `127.0.0.1:8377` or a
  Tailscale address (`FLUX_BIND`), bearer-token auth plus optional
  `FLUX_TRUST_PEER` tailnet peers, audit log per tool call.
- Runs as a systemd **user** service; never holds root. Elevation is
  `pkexec` (polkit dialog on the user's desktop, every time).
- Local control socket (Unix socket, line-delimited JSON) so the
  `flux` CLI works when the tailnet — the MCP transport — is down.
- Tailscale is a managed dependency: adopt a system install, or
  provision the bundled `tailscaled` under a systemd unit.
- `flux setup` takes a fresh install to a running daemon (service
  unit, config drop-ins, linger) and never overwrites existing config.
- Release pipeline: one GitHub Actions job on Ubuntu builds
  `flux-linux-x86_64.tar.gz` and `flux-linux-aarch64.tar.gz`
  (binaries + bundled Tailscale), auto-tags, creates the GitHub
  release, and updates the Homebrew tap formula (`akinus21/tap`).

## Decisions (2026-12-21)

1. **Distribution**: the Windows deliverable is a downloadable
   executable on the same GitHub release (`flux-windows-x86_64.zip`).
   The Homebrew tap remains the Linux channel. No attempt is made to
   make Homebrew install natively on Windows (see "Homebrew" below).
2. **Runtime model**: a two-part design — a core **service running as
   SYSTEM, started at boot, independent of who is logged on**, plus a
   **per-session capture agent** the service launches into the active
   console session. (An earlier single scheduled-task design was
   superseded; a logon scheduled task remains only as a documented
   fallback agent-launch mechanism.)
3. **No keyboard/mouse control on Windows.** The GUI input tools
   return a clear unsupported-on-Windows result. The per-session
   agent is **capture-only** (screenshots), which is the one desktop
   capability required.
4. **No UAC prompts after setup, ever.** The service is already fully
   privileged, so `run_elevated` executes directly inside it. The
   only UAC prompt in the lifecycle is the one at install/setup when
   the service is registered. No code path in the running service
   invokes `runas` or any other elevation prompt.

## Architecture (Windows)

```
                        ┌────────────────────────────────────────┐
  MCP client ──HTTP────▶│ flux.exe — Windows service "Flux"      │
  (tailnet / loopback)  │ LocalSystem, auto-start at boot        │
                        │ · HTTP listener, token auth, audit log │
  flux CLI ──named pipe─▶│ · all non-GUI tools                    │
  (\\.\pipe\            │ · run_elevated = direct execution      │
   flux-control)        │ · session watcher: tracks the active   │
                        │   console session, (re)launches agent  │
                        └──────────────┬─────────────────────────┘
                                       │ named pipe per session
                                       │ \\.\pipe\flux-agent-<sessionId>
                        ┌──────────────▼─────────────────────────┐
                        │ flux-agent.exe — capture agent         │
                        │ runs as the console user, inside that  │
                        │ session's interactive desktop          │
                        │ · screenshot (GDI capture → PNG)       │
                        │ · session info (user name, profile dir)│
                        └────────────────────────────────────────┘
```

- **Service hosting**: the `windows-service` crate. `flux serve`
  first tries the Service Control Manager dispatcher; when the SCM
  did not launch it (a terminal), it runs the same server loop as a
  console app, which is also how it is debugged. Stop/Shutdown
  control events shut the server down gracefully. No third-party
  service-wrapper binary (no NSSM).
- **State directory**: `C:\ProgramData\Flux` (machine-wide, matching
  a SYSTEM service used by whoever is logged on): `token`,
  `audit.log`, `tailscale-intent`, `flux.conf`, `owner-profile.txt`.
  Setup ACLs the directory to SYSTEM + Administrators; the token is
  therefore not readable by ordinary users.
- **Configuration**: environment variables still win; on Windows
  `flux setup` additionally writes `flux.conf` (`FLUX_BIND=…`,
  `FLUX_TRUST_PEER=…`, one per line) in the state dir, which the
  service reads at startup for values the environment does not set.
  (A service's environment is not the user's shell environment;
  a config file is the honest equivalent of the systemd drop-ins.)
- **Control channel**: named pipe `\\.\pipe\flux-control`, same
  line-delimited JSON protocol as the Unix socket, same commands
  (`ping`, `status`, `tailscale.*`). The pipe is created with an
  explicit DACL: SYSTEM and Administrators full access, interactive
  users read/write — the closest Windows analogue of the socket's
  0600, with one honest difference: on a multi-user machine *any*
  locally logged-on user can ask the daemon for status and Tailscale
  operations, where the Linux socket is per-user. The MCP endpoint
  keeps its token/trusted-peer auth unchanged.
- **Capture agent lifecycle**: a watcher thread in the service polls
  the active console session every 2 s (and the service also gets
  session-change notifications). When the active session has no live
  agent, the service obtains the session's user token
  (`WTSQueryUserToken`), duplicates it as a primary token, and
  starts `flux-agent.exe` in that session on the `winsta0\default`
  desktop (`CreateProcessAsUser`). The agent creates its pipe,
  answers requests, and exits when its session is no longer the
  active console session or the service tells it to stop. On logoff /
  user switch the service re-targets the new session's agent.
  Fallback, if token-based launch is unavailable on some machine:
  a logon-triggered scheduled task (user's own account, "Run only
  when user is logged on", "Run with highest privileges", hidden)
  starting `flux-agent.exe`. Setup documents this; v1 implements the
  service-launch path.
- **Secure desktop — hard limit, stated plainly**: the UAC consent
  desktop, Ctrl+Alt+Del, and the logon/lock screens live on the
  secure desktop, which Windows isolates by design. The capture
  agent cannot screenshot or interact with it; a screenshot taken
  while the secure desktop is up returns an error saying so (at
  best, on some configurations, a black frame — never the prompt's
  contents). Nothing in Flux promises around this.

## Tool-by-tool mapping

| Tool | Linux today | Windows |
|---|---|---|
| `run_command` | `sh -c`, as the user | `powershell -NoProfile -NonInteractive -Command`, **as SYSTEM** (the service's identity). Same tool, stronger identity — callers must not assume a user context. |
| `run_elevated` | `pkexec sh -c`, polkit dialog every call | Executes directly inside the SYSTEM service (PowerShell). **No prompt is possible and none is shown** — the service is already fully privileged. |
| `bootc_status` | `bootc status` | **Unsupported** — bootc has no Windows meaning. Returns a clear unsupported-on-Windows error. |
| `bootc_upgrade` | `pkexec bootc upgrade` | **Unsupported**, same as above. |
| `read_file` / `write_file` | Paths under the user's home | Same home-scoping rule, where "home" is the **active console user's profile directory**, reported by the capture agent; fallback is the profile recorded by `flux setup` (`owner-profile.txt`); if neither exists the tool errors rather than guessing. |
| `service_status` | `systemctl --user status` | `sc.exe query` against the machine's Service Control Manager. Semantic shift, documented: Windows has no per-user service manager like `systemctl --user`; the tool addresses machine services. |
| `service_restart` | `systemctl --user restart` | `sc.exe stop` + `sc.exe start` via the service's SYSTEM rights. |
| `journal` | `journalctl --user -n N [-u unit]` | `wevtutil qe <channel> /c:N /rd:true /f:text`; `unit` names the event channel (default `Application`). |
| `screenshot` | `grim` (Wayland) | Capture agent in the active console session: GDI desktop capture → PNG, returned over the session pipe. Errors when no interactive session exists or the secure desktop is active. |
| `system_info` | hostname/uname/uptime/`/etc/os-release`/bootc | Computer name, Windows product + build from the registry, uptime from `GetTickCount64`, console user from WTS; the bootc section reports "not applicable on Windows". |
| `pointer_move`, `pointer_move_relative`, `pointer_click`, `type_text`, `key_press` | ydotool | **Unsupported on Windows** (scope cut, 2026-12-21). Each returns a clear unsupported-on-Windows error. No SendInput code exists in the Windows build. |
| `tailscale_status` | tsmanager (adopt/bundled) | Adopt-only (see below); backend state from the system CLI, daemon state from `sc.exe query Tailscale`. |
| `tailscale_up` / `tailscale_down` | tsmanager | Same intent bookkeeping; up/down via the system `tailscale` CLI, which works from the SYSTEM service. |

### Tailscale on Windows

Tailscale for Windows is a normal MSI install that registers its own
LocalSystem service (`Tailscale`) and CLI at
`C:\Program Files\Tailscale\tailscale.exe`. Flux therefore **only
ever adopts** on Windows:

- No bundled daemon, no provisioning, no systemd unit. If no system
  install is found, status reports the remedy ("install Tailscale
  from its Windows installer") and `tailscale_up` returns that as an
  error instead of provisioning anything.
- The CLI resolution order is unchanged in spirit: `FLUX_TAILSCALE_CLI`,
  then PATH, then the standard install location.
- The bundled-mode code paths (unit file, provisioning script,
  operator grant) are compiled out on Windows.

### `flux setup` on Windows

Mirrors the Linux setup's contract — one command from installed to
running, idempotent, never overwrites existing configuration:

1. Must be run from an **elevated** terminal. This is the single UAC
   prompt in Flux's Windows lifecycle; setup does not self-elevate.
   Without elevation it stops and says so.
2. Creates `C:\ProgramData\Flux` with a SYSTEM+Administrators DACL;
   generates the bearer token there if none exists.
3. Writes `flux.conf` for `--bind` / `--trust` values not already
   configured.
4. Records the invoking user's profile directory in
   `owner-profile.txt` (the file tools' fallback home).
5. Registers the `Flux` service (LocalSystem, auto-start) if absent,
   or reports the existing one; starts it.
6. Reports whether a system Tailscale install was found.
7. Verifies the daemon answers on the control pipe, then prints the
   same style of summary as Linux setup.

### CLI on Windows

Same commands (`status`, `tailscale status|up|down|restart`,
`setup`). The CLI talks to the service over the control pipe; with
the service down, `tailscale status` still reads the system CLI
directly and `tailscale up` reports that the service must be running
(the CLI does not act as SYSTEM by itself — an unprivileged process
cannot, and pretending otherwise would be a UAC prompt by another
name).

### flux-tray

Linux-only (StatusNotifierItem/D-Bus, `wl-copy`, systemd user
units). It is not part of the Windows build; the Windows binary is a
stub that exits immediately, and the Windows zip does not ship it.
A Windows tray is future work, not v1 scope.

## Platform abstraction

- `src/platform/mod.rs` selects `linux.rs` or `windows.rs` with
  `cfg(target_os)`; the rest of the codebase calls the platform
  interface (shell execution, elevated execution, service queries,
  journal, system information, screenshot, state-dir and file-home
  resolution, notifications, daemon-service control for Tailscale).
- Shared protocol and logic stay platform-neutral: the MCP/HTTP
  layer, auth, audit log, Tailscale intent bookkeeping and status
  parsing, the control protocol's dispatch, path-in-home checking,
  and the CLI's rendering.
- Linux-only dependencies (`ksni`) and Windows-only dependencies
  (`windows`, `windows-service`, `png`) are target-gated in
  `Cargo.toml`, so each platform's build compiles only its own.

## Target choice: `x86_64-pc-windows-msvc`

MSVC, not GNU: CI has real `windows-latest` runners with the native
MSVC toolchain, so the Windows binary is built and tested where it
will run, with the CRT Windows itself ships. The GNU target would
need a mingw-w64 linker setup on the Linux runner and produces a
less native binary; nothing in Flux needs it. Locally, this Linux
machine verifies the Windows target with
`cargo check --target x86_64-pc-windows-msvc` (compile only — no
linker, no test execution); the CI Windows runner does the full
build and test run.

## Homebrew — what "downloadable from Homebrew" can and cannot mean

Homebrew does not install natively on Windows. It runs on macOS and
Linux, and on Windows only inside WSL. Therefore, honestly:

- The tap formula stays a **Linux** formula (its `on_intel`/`on_arm`
  blocks point at the Linux tarballs). Extending it with an
  `on_windows` block would be fiction: there is no native Windows
  Homebrew to consume it.
- A Windows user **inside WSL2** can `brew install akinus21/tap/flux`
  today and gets the Linux build, which administers the WSL
  environment — not the Windows host.
- A native Windows user downloads **`flux-windows-x86_64.zip`** from
  the same GitHub release the tap points at, unzips it, and runs
  `flux setup` from an elevated terminal.

That is the settled deliverable (2026-12-21): one release
pipeline publishing both platforms' artifacts; Homebrew remains the
Linux channel.

## CI / release pipeline

The existing workflow is preserved for Linux (build → auto-tag →
release → tap update). Added:

- A `build-windows` job on `windows-latest` that runs `cargo test`
  and `cargo build --release` for `x86_64-pc-windows-msvc` on pull
  requests (compile + unit-test gate, no release), and on main
  pushes additionally packages `flux-windows-x86_64.zip`
  (`flux.exe`, `flux-agent.exe`, README pointer) and uploads it to
  the release the Linux job created (it runs after that job and
  checks out the release tag, so the Windows binary reports the
  release's version).
- Linux behavior is unchanged: same assets, same names, same tap
  update.

Note the repo's existing convention: **every push to `main` is a
release** (the workflow auto-bumps the patch version, tags, and
publishes). This port therefore lands on a branch; merging to `main`
is the release step.

## Effort estimate

| Phase | Work | Estimate |
|---|---|---|
| 1 | This scope | done |
| 2 | Platform scaffolding: target-gated deps, tray stub, token/home/state-dir portability, everything compiles for Windows with honest unsupported stubs | 0.5 day |
| 3 | Windows service hosting, `flux setup` (service registration), named-pipe control channel | 1 day |
| 4 | Tool ports: run_command/run_elevated, services, journal, system_info, Tailscale adopt-only | 0.5–1 day |
| 5 | Capture agent: session launch (WTS/CreateProcessAsUser), session pipe, GDI capture → PNG, screenshot tool wiring | 1–1.5 days |
| 6 | CI Windows job + release zip, docs | 0.5 day |

## Test plan and verification limits

- Unit tests: the existing suite is platform-neutral except where it
  asserts Linux mechanics (provisioning script, systemd remedy
  text); those tests are `cfg(unix)`-gated, and the Windows job runs
  the suite on `windows-latest`.
- CI: Linux job unchanged and green; Windows job compiles the full
  workspace and runs tests on a real Windows runner.
- Local: `cargo build` / `cargo test` for the Linux target;
  `cargo check --target x86_64-pc-windows-msvc` for Windows
  compilation.
- **Unverified until a real Windows machine is available** (none
  exists in this environment): service install/start under the SCM,
  the setup flow's one UAC prompt, agent launch into a live console
  session, screenshot contents from a real desktop, session-change
  re-targeting, and Tailscale up/down from the service. The design
  follows the documented Windows APIs for each, but "compiles and
  unit-tests pass" is the strongest claim this port makes until it
  runs on Windows hardware.
