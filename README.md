# Taildrop

Pure P2P AirDrop / Quick Share over [Tailscale](https://tailscale.com) for Linux, macOS, Windows, and Android.

No central server, no accounts, no pairing passwords. Every device has a persistent Ed25519 identity, offers are signed end-to-end, and file transfers resume over HTTP Range requests. Built in Rust with the [`anomalyco/rune`](https://github.com/anomalyco/rune) native UI toolkit.

## Workspace layout

| Path | Description |
| --- | --- |
| `crates/core` | `taildrop-core`: device identity and trust store, signed offer protocol, HTTP server/client with Range resume, Tailscale peer discovery, and the `TaildropNode` API. |
| `crates/cli` | `taildrop` binary: `info`, `peers`, `daemon`, and `send` subcommands. |
| `crates/app` | Rune desktop GUI (`taildrop-app`). |
| `packaging/` | Background service templates for Linux and macOS. |

## Quick start

Prerequisites: Tailscale running and signed in on both devices, plus Rust (edition 2024, recent stable toolchain).

```sh
# Rune desktop GUI
cargo run -p taildrop-app

# Start minimized in the system tray
cargo run -p taildrop-app -- --background

# Run the background receiver daemon (CLI)
cargo run -p taildrop-cli -- daemon

# Discover Tailscale peers and see which ones are ready to receive
cargo run -p taildrop-cli -- peers

# Send a file, link, or text snippet to a peer
cargo run -p taildrop-cli -- send <peer> ./photo.jpg
cargo run -p taildrop-cli -- send <peer> https://example.com
cargo run -p taildrop-cli -- send <peer> --text "meet at 3"
```

Once installed (`cargo install --path crates/cli`), the binary is simply `taildrop`.

### CLI reference

- `taildrop info` — print device name, ID, OS, Tailscale status, and download directory.
- `taildrop peers [--port <port>]` — list Tailscale peers and probe which ones are ready (`READY`) on the given port (default `7331`).
- `taildrop daemon [--bind <addr:port>] [--port <port>] [--download-dir <dir>] [--prompt]` — run the receiver daemon. Binds to your Tailscale IPv4 on port `7331` by default, auto-accepts incoming drops unless `--prompt` is passed, and saves files to `~/Downloads/Taildrop`.
- `taildrop send <target> [items...] [--text <message>] [--port <port>]` — send files, a URL, or text to a peer hostname, Tailscale DNS name, or `ip[:port]`.

Identity is stored in `~/.config/taildrop/identity.json` (platform config dir on other OSes).

## Background autostart

### Linux (`systemd --user`)

```sh
mkdir -p ~/.config/systemd/user
cp packaging/systemd/taildrop.service ~/.config/systemd/user/
# Adjust ExecStart if `taildrop` is not in ~/.cargo/bin
systemctl --user daemon-reload
systemctl --user enable --now taildrop.service
systemctl --user status taildrop.service
```

Logs: `journalctl --user -u taildrop -f`.

### macOS (`LaunchAgent`)

```sh
cp packaging/macos/dev.hvnxdr.taildrop.plist ~/Library/LaunchAgents/
# Adjust ProgramArguments if `taildrop` is not at /usr/local/bin/taildrop
launchctl load -w ~/Library/LaunchAgents/dev.hvnxdr.taildrop.plist
```

Logs: `/tmp/taildrop.out.log` and `/tmp/taildrop.err.log`.

## Roadmap

- **M1 — Desktop + CLI + Rune UI (current):** signed P2P offers, resumable transfers, peer discovery, `taildrop` CLI daemon, and Rune desktop app with tray support.
- **M2 — Android:** Rune host, ForegroundService, Share Sheet integration, and Quick Settings Tile.
- **M3 — Sync:** folder streaming, clipboard sync, and offline peer sync.
