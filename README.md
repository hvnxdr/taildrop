# Taildrop

Pure P2P AirDrop / Quick Share over [Tailscale](https://tailscale.com) for Linux, macOS, Windows, and Android.

No central server, no accounts, no pairing passwords. Every device has a persistent Ed25519 identity, offers are signed end-to-end, and file transfers resume over HTTP Range requests. Built in Rust with the [`anomalyco/rune`](https://github.com/anomalyco/rune) native UI toolkit.

## Install

**Linux (x86_64, glibc 2.35+):**

```sh
curl -fsSL https://github.com/hvnxdr/taildrop/releases/latest/download/install.sh | sh
```

This installs `taildrop-app` and the `taildrop` CLI into `~/.local/bin`, plus a launcher entry. It needs no `sudo`, and the app updates itself in place. Options go after `sh -s --`:

```sh
curl -fsSL https://github.com/hvnxdr/taildrop/releases/latest/download/install.sh | sh -s -- --version v0.1.7
curl -fsSL https://github.com/hvnxdr/taildrop/releases/latest/download/install.sh | sh -s -- --uninstall
```

**Android:** download `taildrop-arm64-v8a.apk` from the [latest release](https://github.com/hvnxdr/taildrop/releases/latest).

**From source:** `scripts/install-linux.sh` builds this checkout and installs it the same way.

## Workspace layout

| Path | Description |
| --- | --- |
| `crates/core` | `taildrop-core`: device identity and trust store, signed offer protocol, HTTP server/client with Range resume, Tailscale peer discovery, and the `TaildropNode` API. |
| `crates/cli` | `taildrop` binary: `info`, `peers`, `daemon`, and `send` subcommands. |
| `crates/app` | Rune GUI (`taildrop-app`) for Linux, macOS, Windows, and Android (`cdylib`). |
| `android/` | Android manifest, `TaildropActivity`, and `TaildropForegroundService`. |
| `scripts/` | Zero-Gradle Android APK builder (`scripts/build-android.sh`). |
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

## Android build & install

Build a signed `arm64-v8a` APK without Gradle (requires JDK 17, `kotlinc`, Android SDK 35 + NDK 27, and `rustup target add aarch64-linux-android`):

```sh
# Build signed release APK -> target/android/taildrop-arm64-v8a.apk
./scripts/build-android.sh --abi arm64-v8a --release

# Build and install directly to a connected phone via adb
./scripts/build-android.sh --abi arm64-v8a --release --install
```

### Pairing Android over Tailscale

1. Run `taildrop-app` or `taildrop daemon` on your desktop (e.g. `100.76.208.78:7331`).
2. Open **Taildrop** on Android (ensure Tailscale is connected). A low-priority foreground notification keeps port `7331` listening in the background.
3. Tap **+** in the top bar and enter your desktop's Tailscale IP or MagicDNS name once. Taildrop saves the peer and automatically pulls the rest of your tailnet peers via peer gossip (`GET /v1/peers`).
4. Share files, photos, or links from any Android app via the native Android Share Sheet → **Taildrop**.

## Roadmap

- **M1 — Desktop + CLI + Rune UI (done):** signed P2P offers, resumable transfers, peer discovery & gossip, `taildrop` CLI daemon, and neutral Split Inspector Rune desktop app with tray & notifications.
- **M2 — Android (done):** Rune Android host (`TaildropActivity`), `TaildropForegroundService` for 24/7 background receiving, Android Share Sheet (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`), responsive mobile UI, and zero-Gradle signed APK build.
- **M3 — Polish:** folder streaming, clipboard sync, QR code pairing, and Quick Settings Tile.
