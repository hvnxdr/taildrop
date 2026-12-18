# Contributing to Taildrop

Thanks for helping out. Bug reports, fixes, docs and features are all welcome. For anything bigger than a small fix, open an issue or a discussion first, so we can agree on the approach before you write the code.

By contributing, you agree that your work is released under the [MIT License](LICENSE), and that you'll follow the [Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately, as described in [SECURITY.md](SECURITY.md), not in a public issue.

## Setup

You need:

- a recent stable Rust toolchain (the workspace uses edition 2024)
- [Tailscale](https://tailscale.com), installed and signed in, to try real transfers between devices

On Linux, the GUI also needs some system libraries:

```sh
# Debian / Ubuntu
sudo apt-get install libxkbcommon-dev libwayland-dev libdbus-1-dev pkg-config
```

Build and run:

```sh
cargo build --workspace
cargo run -p taildrop-app          # desktop GUI
cargo run -p taildrop-cli -- --help
```

The [README](README.md) covers the Android build (`scripts/build-android.sh`) and its prerequisites.

## Project layout

| Path | What's there |
| --- | --- |
| `crates/core` | `taildrop-core`: identity, trust store, signed offer protocol, HTTP server and client, Tailscale discovery, and the `TaildropNode` API. Most protocol and transfer changes land here. |
| `crates/cli` | The `taildrop` binary. |
| `crates/app` | The Rune GUI for desktop and Android. |
| `crates/model` | A model-based test host used by [tear](https://github.com/anomalyco/tear). |
| `android/` | Kotlin activity, foreground service and manifest for the Android build. |

## Tests

Run these before you open a pull request. CI runs them too.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`scripts/tear.sh` runs the property tests and the offer-lifecycle model test, which starts two real nodes on loopback. It needs the `tear` CLI from [anomalyco/tear](https://github.com/anomalyco/tear). Run it when you change the offer protocol, transfers, or anything else in `crates/core` that two nodes depend on:

```sh
scripts/tear.sh                              # default run
PBT_PROFILE=nightly scripts/tear.sh --runs 500   # deeper run
```

When tear finds a failure, it prints a replay token. Put the token in your issue or pull request so others can reproduce it.

`.agents/skills/tear/` and `skills-lock.json` hold instructions that help coding agents use tear. You can ignore them if you don't use one.

## Pull requests

- Keep each pull request to one change, and add tests for any behavior you change.
- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit messages and pull request titles, for example `fix(core): reject offers with empty file names` or `feat(cli): add --since to history`.
- Update the README when you change CLI commands, flags, or settings.
- Say which platforms you tested on. Changes to `crates/app` or `android/` are easiest to review with a screenshot.
- Changes to the wire protocol (`crates/core/src/protocol.rs` and the HTTP routes in `server.rs`) need to keep working with older peers, or explain in the pull request why they can't.

## Releases

Maintainers release by pushing a `v*` tag. The release workflow then builds the signed Android APK and the Linux tarball and publishes them to GitHub Releases.
