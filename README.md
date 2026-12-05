# Flux

An MCP server that lets an AI assistant administer a Niello OS desktop
on behalf of its user. Ships by default in Niello and runs as a
systemd **user** service — it never holds root.

## Security model

- **Bearer-token auth** on every MCP request. Token resolution order:
  `FLUX_TOKEN` env var, `~/.config/flux/token`, or one generated on
  first run into `~/.local/state/flux/token` (mode 0600). Treat the
  token like an SSH key.
- **Binds to `127.0.0.1:8377` by default.** Set `FLUX_BIND` to a
  Tailscale or LAN address to reach it from another machine. Never
  bind it to a public interface.
- **Optional peer trust:** `FLUX_TRUST_PEER` takes a comma-separated
  list of peer IPs accepted in place of the token. Intended for one
  approved Tailscale device (the tailnet authenticates it); the
  token stays required for every other peer. Leave it unset unless
  a client genuinely cannot present the token.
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

## Running

```sh
cargo build --release
FLUX_BIND=127.0.0.1:8377 ./target/release/flux
# MCP endpoint: POST http://127.0.0.1:8377/mcp
# Health check: GET  http://127.0.0.1:8377/health
```

In Niello it runs via the `flux.service` systemd user unit.

## Connecting an MCP client

Point the client at `http://<host>:8377/mcp` (streamable HTTP,
stateless) with header `Authorization: Bearer <token>`. The token is
in `~/.local/state/flux/token` on the desktop (or read it with
`systemctl --user status flux`, which prints the path on first run).
