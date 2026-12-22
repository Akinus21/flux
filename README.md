# Flux

An MCP server that lets an AI assistant administer your Linux
desktop on your behalf: run commands, manage services, read the
journal, take screenshots, apply OS upgrades. It runs as a systemd
**user** service and never holds root — anything elevated goes
through polkit, so you approve it on your own desktop every time.

Flux works standalone on any systemd Linux. It also ships by
default in Niello OS.

## Quickstart

Flux is reached over [Tailscale](https://tailscale.com) — your
tailnet, never the public internet — and **Tailscale is a Flux
dependency, managed by Flux**, so there is nothing else to
install or babysit. If the machine already has its own Tailscale,
Flux adopts and manages that install; if not, Flux sets up its
bundled copy on first run. Either way the daemon keeps the
connection up (see "Tailscale: a Flux dependency" below), and
you drive it with `flux tailscale …` or the MCP tools, not by
hand.

1. Install Flux, then run **`flux setup`** — it does everything
   else itself: provisions and logs in Tailscale, creates and
   starts the service, writes the bind/trust configuration, and
   enables linger so the daemon survives logout. Add
   `--trust-peer <ip>` (repeatable, comma-separated;
   `name:<device>` works too) to let specific peers in without
   the bearer token. Setup writes the service environment
   (FLUX_BIND / FLUX_TRUST_PEER) into its own systemd drop-in
   itself — no hand-written unit files. Re-running setup is
   safe: it fills gaps, updates its own drop-in in place, and
   never overwrites configuration you wrote yourself.
   - Homebrew: `brew install akinus21/tap/flux`, then `flux setup`
   - Or download the release tarball (it contains `flux` plus the
     `tailscale`/`tailscaled` binaries — keep them together), put
     `flux` on your PATH, then `flux setup`

   On first start, if no Tailscale install exists, Flux installs
   its bundled daemon as a system service (one polkit prompt) with
   its state in `/var/lib/tailscale`, so a later real Tailscale
   package install adopts the same login. Then Flux runs the
   Tailscale login itself: approve the polkit prompt if one
   appears, then open the login link Flux shows (desktop
   notification, service log, and
   `~/.local/state/flux/tailscale-login.txt`) and authorize the
   machine. Flux waits, then starts serving. Later starts skip
   all of this — the login persists.
3. Point your MCP client at
   `http://<this-machine>.<your-tailnet>.ts.net:8377/mcp` with
   header `Authorization: Bearer <token>`. The token is generated
   on first run into `~/.local/state/flux/token`.

No addresses to copy: Flux resolves this machine's Tailscale IP
itself at startup. If your MCP client cannot present the token
(some connector tunnels cannot), see `FLUX_TRUST_PEER` in the
security model below.

## Windows

Flux also runs on Windows (x86_64), built by the same release
pipeline. Homebrew does not install natively on Windows outside
WSL, so the Windows download is the release asset
**`flux-windows-x86_64.zip`** on the same GitHub release as the
Linux tarballs (WSL2 users can simply use the Linux build from
the tap). The design is documented in
[docs/windows-port.md](docs/windows-port.md); the short version:

1. Install [Tailscale for Windows](https://tailscale.com/download/windows)
   (the MSI) and sign in. Flux adopts that install — there is
   no bundled Windows daemon.
2. Unzip `flux-windows-x86_64.zip` and keep `flux.exe` and
   `flux-agent.exe` together in one folder.
3. From an **elevated** terminal, run `flux setup`. That single
   UAC prompt is the only one in Flux's lifecycle: setup
   registers the **Flux** Windows service (LocalSystem,
   auto-start at boot), writes state to `%ProgramData%\Flux`
   (token, audit log, `flux.conf`), and starts the service.

The service runs as SYSTEM in session 0 and owns the HTTP
listener, token auth, and every non-desktop tool; a small
capture agent (`flux-agent.exe`) is launched into each
interactive session to take screenshots on request, and
re-targets on user switch. Keyboard/mouse control tools are
**not** part of the Windows port — they answer
unsupported-on-Windows. Because the service is already fully
privileged, `run_elevated` executes directly inside it: no UAC
prompt ever occurs after setup. The secure desktop (UAC
consent, Ctrl+Alt+Del, the logon screen) cannot be captured by
design; a screenshot taken then returns the lock/logon state
at best.

## Tailscale: a Flux dependency

The daemon owns the connection. Concretely:

- **Mode.** *Adopt*: a system Tailscale install exists — Flux
  manages the system `tailscaled` service and CLI, and the
  node's identity and addresses are untouched. *Bundled*: no
  system install — Flux manages the binaries it ships and the
  `tailscaled-flux` unit it provisions on first run.
- **Startup.** The daemon ensures the connection is up: it
  starts `tailscaled` if needed (via pkexec) and runs
  `tailscale up` when the backend is stopped. The interactive
  browser login flow only runs at startup when the bind/trust
  configuration actually needs the tailnet; otherwise a backend
  waiting on login is noted in the log and left for an explicit
  `flux tailscale up`.
- **Intent.** `tailscale down` (CLI, MCP, or tray) records
  intent in `~/.local/state/flux/tailscale-intent`. While intent
  is "down", the daemon will not bring the connection back up —
  restarts leave it down until an explicit `up`. No file means
  intent "up".
- **Control paths.** The MCP tools `tailscale_status`,
  `tailscale_up`, `tailscale_down`; the CLI below; and the tray,
  which routes its Tailscale actions through the CLI. One
  control plane, three front doors.

## CLI

Bare `flux` runs the server (that is how the services invoke
it). The subcommands talk to the running daemon over its local
control socket — they work when the tailnet, and therefore
MCP, is down:

```sh
flux status               # daemon + tailscale status
flux tailscale status     # tailscale status
flux tailscale up         # bring it up (records intent up)
flux tailscale down       # take it down (records intent down)
flux tailscale restart    # restart the tailscaled daemon
flux serve                # run the MCP server (explicit form)
```

`flux tailscale up` is the recovery path: if the daemon itself
is not running, the CLI acts directly (starting `tailscaled`
and running `tailscale up` itself, via pkexec where needed),
so the connection can always be restored from a terminal on
the machine. `down` and `restart` need the daemon and say so
when it isn't running. Failures exit non-zero.

## Security model

- **Bearer-token auth** on every MCP request. Token resolution order:
  `FLUX_TOKEN` env var, `~/.config/flux/token`, or one generated on
  first run into `~/.local/state/flux/token` (mode 0600). Treat the
  token like an SSH key.
- **Binds to `127.0.0.1:8377` by default.** `FLUX_BIND=tailscale`
  binds this machine's own Tailscale IPv4, resolved at startup (the
  shipped service units and the Homebrew service use this). In
  tailscale mode Flux also starts the `tailscale up` login flow
  when the machine is not yet on the tailnet — via pkexec when a
  plain run lacks the rights, so the ask happens on the desktop,
  and the login URL is surfaced by notification and in the log. A
  literal address also works. Never bind a public interface.
- **Optional peer trust:** `FLUX_TRUST_PEER` takes a comma-separated
  list of peers accepted in place of the token — literal IPs, or
  `name:<device>` to trust a tailnet device by name, resolved at
  startup. Intended for one approved device (the tailnet
  authenticates it); the token stays required for every other
  peer. Leave it unset unless a client genuinely cannot present
  the token.
- **Elevation is always asked.** `run_elevated` and `bootc_upgrade`
  go through `pkexec`: polkit shows the authentication dialog on the
  user's own desktop and the command runs only if they approve.
- **Audit log:** every tool call is appended to
  `~/.local/state/flux/audit.log`.
- **Local control socket:** `~/.local/state/flux/control.sock`
  (mode 0600, same user only) accepts line-delimited JSON
  commands from the `flux` CLI. It carries no token — the
  filesystem permissions are the boundary, same as the token
  file next to it.
- File tools (`read_file`, `write_file`) are confined to the user's
  home directory.

## Tools

| Tool | What it does |
|---|---|
| `run_command` | Run a shell command as the user (`sh -c`) |
| `run_elevated` | Run a shell command as root via pkexec (user is asked) |
| `bootc_status` | `bootc status` |
| `bootc_upgrade` | `bootc upgrade` via pkexec (user is asked) |
| `read_file` / `write_file` | Files under the home directory |
| `service_status` / `service_restart` | systemd user services |
| `journal` | Recent user journal entries |
| `screenshot` | Desktop screenshot (grim), returned as an image |
| `system_info` | Host, OS, kernel, uptime, bootc summary |
| `pointer_move` / `pointer_move_relative` | Move the mouse pointer (ydotool) |
| `pointer_click` | Click left / right / middle (ydotool) |
| `type_text` / `key_press` | Type text, press keys and combos like `ctrl+c` (ydotool) |
| `tailscale_status` | Managed-Tailscale state: mode, daemon, backend, addresses, intent |
| `tailscale_up` | Bring the connection up (may prompt for login on first run) |
| `tailscale_down` | Take the connection down; acknowledge-first, drops ~1s later |

The input tools need the `ydotool` package and its daemon:
`systemctl enable --now ydotool` (the daemon owns `/dev/uinput`).
Flux pins the client to the daemon socket at
`/tmp/.ydotool_socket` (ydotool's own default follows
`XDG_RUNTIME_DIR`, which differs between the root daemon and a
user session) — run the daemon with
`--socket-path=/tmp/.ydotool_socket --socket-perm=0666`, as the
Niello image does, or set `YDOTOOL_SOCKET` in Flux's environment.
Without the daemon, the tools return its error plus a hint.

## Running

```sh
cargo build --release
FLUX_BIND=127.0.0.1:8377 ./target/release/flux
# MCP endpoint: POST http://127.0.0.1:8377/mcp
# Health check: GET  http://127.0.0.1:8377/health
```

The `flux.service` systemd user unit in this repo (and the
Homebrew service) defaults to `FLUX_BIND=tailscale`. In Niello it
is installed by the OS image.

## Tray companion

`flux-tray` (built alongside `flux`, installed by the same Homebrew
formula) is a StatusNotifierItem tray icon for the desktop session.
It polls every 5 seconds and shows a Niello disc whose center dot
is lime when Flux is running and Tailscale is connected, amber
when only one is up, and gray-red when both are down or tailscaled
is stopped. The menu shows both states and offers start/stop/
restart for Flux (via systemctl — the daemon cannot start
itself), connect/disconnect and restart for Tailscale (routed
through the `flux` CLI, so they follow the daemon's intent
bookkeeping), copying the tailnet address, and opening the Flux
log. Run it from `flux-tray.service` or any session autostart; it
stays up without a tray watcher and registers when one appears.

## Connecting an MCP client

Point the client at `http://<host>:8377/mcp` (streamable HTTP,
stateless) with header `Authorization: Bearer <token>`. The token is
in `~/.local/state/flux/token` on the desktop (or read it with
`systemctl --user status flux`, which prints the path on first run).
