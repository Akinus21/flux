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
tailnet, never the public internet — and **Tailscale is bundled
with Flux**, so there is nothing else to install. If the machine
already has its own Tailscale, Flux uses that and leaves it
alone; if not, Flux sets up its bundled copy on first run.

1. Install Flux:
   - Homebrew: `brew install akinus21/tap/flux`, then
     `brew services start flux`
   - Or download the release tarball (it contains `flux` plus the
     `tailscale`/`tailscaled` binaries — keep them together), put
     `flux` on your PATH, copy `flux.service` to
     `~/.config/systemd/user/`, adjust `ExecStart` to the binary's
     path, and `systemctl --user enable --now flux`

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
restart for Flux, connect/disconnect and daemon restart for
Tailscale (via the system pkexec), copying the tailnet address,
and opening the Flux log. Run it from `flux-tray.service` or any
session autostart; it stays up without a tray watcher and
registers when one appears.

## Connecting an MCP client

Point the client at `http://<host>:8377/mcp` (streamable HTTP,
stateless) with header `Authorization: Bearer <token>`. The token is
in `~/.local/state/flux/token` on the desktop (or read it with
`systemctl --user status flux`, which prints the path on first run).
