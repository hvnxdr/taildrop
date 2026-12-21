# Taildrop

[![CI](https://github.com/hvnxdr/taildrop/actions/workflows/ci.yml/badge.svg)](https://github.com/hvnxdr/taildrop/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/hvnxdr/taildrop)](https://github.com/hvnxdr/taildrop/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Pure P2P AirDrop / Quick Share over [Tailscale](https://tailscale.com) for Linux and Android.

No central server, no accounts, no pairing passwords. Every device has a persistent Ed25519 identity, offers are signed end-to-end, and file transfers resume over HTTP Range requests. Built in Rust with the [`anomalyco/rune`](https://github.com/anomalyco/rune) native UI toolkit.

> [!NOTE]
> This is an independent open-source project. It isn't affiliated with or endorsed by Tailscale Inc., and it's separate from Tailscale's built-in Taildrop feature.

| Platform | Status |
| --- | --- |
| Linux (x86_64) | Prebuilt release, installer, self-updating |
| Android (arm64) | Prebuilt signed APK, self-updating |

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

Taildrop supports only Linux and Android, so the app can build on Linux-specific pieces such as systemd, XDG and Unix sockets. macOS and Windows aren't supported. The wire protocol doesn't depend on the OS, though, so either could come back later without breaking existing devices.

## How it works

```text
 Sender                                        Receiver (port 7331)
   │  1. POST /v1/offer    signed offer ──────────▶│  check signature + device ID
   │                                               │  apply trust policy: auto-accept / prompt / block
   │◀──────────────── 2. accepted (or pending) ────│
   │◀─ 3. GET /v1/transfers/<offer>/<file> ────────│  pull each file, resuming with Range
   │◀─ 4. POST /v1/transfers/<offer>/complete ─────│  check SHA-256, move into ~/Downloads/Taildrop
```

- **Discovery:** peers come from `tailscale status`, plus peers you add by hand. Devices also share the peers they know about (`GET /v1/peers`), so adding one device is usually enough.
- **Transport:** plain HTTP inside your tailnet. Tailscale's WireGuard tunnel encrypts it, and your tailnet ACLs decide who can connect.
- **Trust:** each device has its own policy. See [SECURITY.md](SECURITY.md) for the threat model and known limitations. Auto-accept is on by default; run `taildrop config set auto_accept false` to approve new senders by hand.

## Workspace layout

| Path | Description |
| --- | --- |
| `crates/core` | `taildrop-core`: device identity and trust store, signed offer protocol, HTTP server/client with Range resume, Tailscale peer discovery, and the `TaildropNode` API. |
| `crates/cli` | `taildrop` binary: `status`, `peers`, `trust`, `config`, `send`, `daemon`, and `completions` subcommands with JSON/NDJSON/plain output, `--dry-run`, and stdin piping. |
| `crates/app` | Rune GUI (`taildrop-app`) for Linux and Android (`cdylib`). |
| `crates/model` | Model-based test host for the offer lifecycle, run by `scripts/tear.sh`. |
| `android/` | Android manifest, `TaildropActivity`, and `TaildropForegroundService`. |
| `scripts/` | Zero-Gradle Android APK builder (`build-android.sh`), source installer (`install-linux.sh`), and test runner (`tear.sh`). |
| `packaging/` | Desktop icon and the `systemd --user` service template. |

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

- `taildrop status` — show device name, ID, OS, Tailscale status, effective settings, peer counts, and download directory.
- `taildrop peers [list] [--port <port>] [--ready] [--online]` — list discovered and saved peers and probe which ones are ready (`READY`). `taildrop peers add <target>`, `taildrop peers remove <target>`, and `taildrop peers probe <target>` manage and probe saved peer endpoints.
- `taildrop trust [list|set <peer> <auto-accept|prompt|block>|remove <device-id>]` — list or manage per-device trust policies. Changes apply to a running daemon or app right away.
- `taildrop config [list|get <key>|set <key> <value>|unset <key>|path]` — inspect or change persistent settings such as `port`, `download_dir`, `auto_accept`, `default_peer`, `cli.format`, and `cli.color`. `auto_accept` applies to a running daemon or app right away, unless the daemon was started with `--prompt` or `--auto-accept`; `port` and `download_dir` need a restart.
- `taildrop send [target] [items...] [--text <message>] [--url <url>] [--title <title>] [--filename <name>] [--port <port>] [--no-wait] [--timeout <secs>]` — send files, a link, text, or piped stdin to a peer hostname, Tailscale DNS name, or `ip[:port]`. The target falls back to your configured `default_peer`; a single `http(s)://` item or `--url` sends a link, and stdin can be piped as text (or as a file named with `--filename`, also used automatically for non-UTF-8 data). `--no-wait` returns without waiting for the receiver to finish downloading; for files it needs a running daemon, which serves them after the command exits, and it can't be used with a file from stdin. One offer (its text, link or file list, a few thousand files) is limited to 512 KiB as JSON; send longer text as a file.
- `taildrop daemon [--bind <addr:port>] [--port <port>] [--download-dir <dir>] [--prompt|--auto-accept]` — run the receiver daemon (alias `serve`). Binds to your Tailscale IPv4 on port `7331` by default, follows the configured auto-accept setting unless overridden, and saves files to `~/Downloads/Taildrop`.
- `taildrop service [install [--port <port>] [--download-dir <dir>] [--prompt] [--no-tray]|uninstall|start|stop|restart|status|logs [-f] [-n <lines>]]` — manage the user-level background daemon service (`systemd --user`). `install` also starts the tray icon (`taildrop-app --background`) at login and right away, unless you pass `--no-tray`. `uninstall` removes both.
- `taildrop doctor [--fix]` — run local diagnostics (identity, config, Tailscale, and service) and optionally repair issues.
- `taildrop update [--check] [--version <tag>]` — check for or install Taildrop updates from GitHub Releases, replacing the installed binaries in place.
- `taildrop uninstall [--purge]` — remove installed binaries, desktop entry, icon, and background service. `--purge` also removes your identity and configuration directory.
- `taildrop pair [--port <port>] [--no-qr]` — print pairing details and a scannable Unicode QR code for this device. Plain output prints just `ip:port`, so `addr=$(taildrop pair)` works in scripts.
- `taildrop completions <shell>` — print shell completion scripts for bash, zsh, fish, PowerShell, or Elvish.
- `taildrop inbox [list|accept [<offer-id>] [--all]|reject [<offer-id>] [--all]|watch]` — inspect and act on pending incoming drops from the running daemon.
- `taildrop receive [--bind <addr:port>] [--port <port>] [--output <dir>] [--stdout] [--timeout <secs>]` — receive a single drop headlessly and exit, either saving files to `--output` or printing text/link payloads with `--stdout`.
- `taildrop history [-n <limit>]` — show recent sent and received drops from the running daemon (default 20 entries). A reply is limited to 1 MiB, so entries with very large text can be left out.
- `taildrop app [--background]` — launch the Taildrop desktop GUI (`taildrop-app`), optionally starting minimized in the system tray.
- `taildrop cli search <query...> [-n <limit>]` — discover CLI commands by intent, scoring command paths, descriptions, and flags; returns the top matches (default 5).
- `taildrop schema [command...]` — print a machine-readable JSON schema for the CLI or for a specific command path (for example `taildrop schema peers add`).

Global options include `--json` / `--format table|json|ndjson|plain` for machine-readable output, `--dry-run` to resolve the target and validate inputs without sending, `--config-dir <dir>`, `--standalone` to bypass any running local daemon, `--socket <path>` (or `TAILDROP_SOCKET`) to override the daemon control socket path, `--quiet`, `--verbose`, `--no-color`, and `--non-interactive` (alias `--yes`). `taildrop send` in plain format prints only the offer ID, so it can be captured in scripts (`id=$(taildrop send phone photo.jpg)`); `taildrop daemon --format ndjson` emits one JSON event per line on stdout.

Identity is stored in `~/.config/taildrop/identity.json`.

## Background autostart

The simplest setup is `taildrop service install`. It installs the daemon as a user service and adds a login autostart entry for the tray icon.

The desktop app connects to a running daemon through its control socket. It doesn't start a second receiver. When the service is installed, the app only ever acts as a front end. If the daemon is down, the app waits for it instead of taking port 7331. Without the service, the app runs its own receiver as before.

### Manual `systemd --user` setup

```sh
mkdir -p ~/.config/systemd/user
cp packaging/systemd/taildrop.service ~/.config/systemd/user/
# Adjust ExecStart if `taildrop` is not in ~/.cargo/bin
systemctl --user daemon-reload
systemctl --user enable --now taildrop.service
systemctl --user status taildrop.service
```

Logs: `journalctl --user -u taildrop -f`.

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

## FAQ

**How is this different from Tailscale's Taildrop?**
Tailscale's Taildrop sends files through the Tailscale client, between devices owned by the same user. This project is a separate app that runs its own service on top of your tailnet. It adds links and text, a trust policy for each device, resumable transfers, a CLI made for scripts, and an Android share target. It also works between devices owned by different users, as long as your ACLs let them reach each other.

**Do I need Tailscale's file sharing turned on?**
No. Taildrop only needs the devices to reach each other over the tailnet on TCP port 7331, or the port you set.

**Does it work without Tailscale?**
It runs on any network where the devices can reach each other, but transfers are plain HTTP. Without Tailscale's encryption, anyone on the network can read them. Use it on a tailnet.

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, tests, and pull request guidelines, and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Use [Discussions](https://github.com/hvnxdr/taildrop/discussions) for questions and ideas.

Report security vulnerabilities privately, as described in [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)
