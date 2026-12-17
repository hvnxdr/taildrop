#!/bin/sh
# Install Taildrop (desktop app + CLI) for the current user.
#
#   curl -fsSL https://github.com/hvnxdr/taildrop/releases/latest/download/install.sh | sh
#
# Options (or the matching environment variables, which also work through a pipe):
#   --version <tag>    Release to install, e.g. v0.1.7 (TAILDROP_VERSION; default: latest)
#   --prefix <dir>     Install prefix (TAILDROP_PREFIX; default: ~/.local)
#   --from-dir <dir>   Install binaries from a local directory instead of downloading
#   --uninstall        Remove an installed Taildrop
#
# Installs:
#   <prefix>/bin/taildrop-app, <prefix>/bin/taildrop
#   <prefix>/share/applications/taildrop.desktop
#   <prefix>/share/icons/hicolor/scalable/apps/taildrop.svg
#
# No sudo: the in-app updater replaces the binaries in place, so they must stay user-writable.

set -eu

REPO="hvnxdr/taildrop"
ASSET="taildrop-linux-x86_64.tar.gz"

say() { printf '%s\n' "$*"; }
err() { printf 'taildrop-install: %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

download() {
  # download <url> <dest>
  if has curl; then
    curl -fsSL --proto '=https' --tlsv1.2 --retry 3 -o "$2" "$1"
  elif has wget; then
    wget -q --https-only -O "$2" "$1"
  else
    err "need curl or wget to download Taildrop"
  fi
}

sha256_of() {
  if has sha256sum; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif has shasum; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    err "need sha256sum or shasum to verify the download"
  fi
}

check_platform() {
  os="$(uname -s)"
  arch="$(uname -m)"
  [ "$os" = "Linux" ] || err "unsupported OS: $os (only Linux is supported; Android: download the APK from https://github.com/$REPO/releases/latest)"
  case "$arch" in
    x86_64 | amd64) ;;
    *) err "unsupported architecture: $arch (only x86_64 is published)" ;;
  esac
}

write_desktop_entry() {
  cat > "$1" <<EOF
[Desktop Entry]
Type=Application
Name=Taildrop
Comment=Peer-to-peer file, link, and note sharing over Tailscale
Exec=$BIN_DIR/taildrop-app
Icon=taildrop
Terminal=false
Categories=Network;Utility;
StartupWMClass=dev.taildrop.Taildrop
EOF
}

refresh_desktop_database() {
  if has update-desktop-database && [ -d "$APP_DIR" ]; then
    update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
  fi
}

uninstall() {
  rm -f "$BIN_DIR/taildrop-app" "$BIN_DIR/taildrop" \
    "$APP_DIR/taildrop.desktop" "$ICON_DIR/taildrop.svg"
  refresh_desktop_database
  say "Removed Taildrop from $PREFIX."
  say "Your identity and settings in ~/.config/taildrop were kept."
}

install_from() {
  # install_from <dir containing taildrop-app, taildrop and optionally taildrop.svg>
  src="$1"
  [ -f "$src/taildrop-app" ] || err "$src has no taildrop-app"
  [ -f "$src/taildrop" ] || err "$src has no taildrop"
  mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"
  # Stage then rename, so a running app is replaced atomically.
  for bin in taildrop-app taildrop; do
    cp "$src/$bin" "$BIN_DIR/.$bin.new"
    chmod 755 "$BIN_DIR/.$bin.new"
    mv -f "$BIN_DIR/.$bin.new" "$BIN_DIR/$bin"
  done
  if [ -f "$src/taildrop.svg" ]; then
    cp "$src/taildrop.svg" "$ICON_DIR/taildrop.svg"
    chmod 644 "$ICON_DIR/taildrop.svg"
  fi
  write_desktop_entry "$APP_DIR/taildrop.desktop"
  refresh_desktop_database
}

main() {
  VERSION="${TAILDROP_VERSION:-latest}"
  PREFIX="${TAILDROP_PREFIX:-$HOME/.local}"
  FROM_DIR=""
  UNINSTALL=0

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --version) [ "$#" -ge 2 ] || err "--version needs a value"; VERSION="$2"; shift ;;
      --version=*) VERSION="${1#*=}" ;;
      --prefix) [ "$#" -ge 2 ] || err "--prefix needs a value"; PREFIX="$2"; shift ;;
      --prefix=*) PREFIX="${1#*=}" ;;
      --from-dir) [ "$#" -ge 2 ] || err "--from-dir needs a value"; FROM_DIR="$2"; shift ;;
      --from-dir=*) FROM_DIR="${1#*=}" ;;
      --uninstall) UNINSTALL=1 ;;
      -h | --help) sed -n '2,19p' "$0" 2>/dev/null || say "see https://github.com/$REPO#install"; exit 0 ;;
      *) err "unknown option: $1" ;;
    esac
    shift
  done

  BIN_DIR="$PREFIX/bin"
  APP_DIR="$PREFIX/share/applications"
  ICON_DIR="$PREFIX/share/icons/hicolor/scalable/apps"

  if [ "$UNINSTALL" -eq 1 ]; then
    uninstall
    return
  fi

  if [ -n "$FROM_DIR" ]; then
    install_from "$FROM_DIR"
    label="from $FROM_DIR"
  else
    check_platform
    has tar || err "need tar to unpack Taildrop"
    case "$VERSION" in
      latest) base="https://github.com/$REPO/releases/latest/download" ;;
      v*) base="https://github.com/$REPO/releases/download/$VERSION" ;;
      *) base="https://github.com/$REPO/releases/download/v$VERSION" ;;
    esac

    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT INT TERM

    say "Downloading Taildrop ($VERSION)..."
    download "$base/$ASSET" "$tmp/$ASSET" || err "download failed: $base/$ASSET"
    download "$base/SHA256SUMS" "$tmp/SHA256SUMS" || err "download failed: $base/SHA256SUMS"

    expected="$(awk -v f="$ASSET" '$2 == f || $2 == "*"f { print $1 }' "$tmp/SHA256SUMS")"
    [ -n "$expected" ] || err "SHA256SUMS has no entry for $ASSET"
    actual="$(sha256_of "$tmp/$ASSET")"
    [ "$expected" = "$actual" ] || err "checksum mismatch for $ASSET (expected $expected, got $actual)"

    mkdir "$tmp/x"
    tar -xzf "$tmp/$ASSET" -C "$tmp/x"
    install_from "$tmp/x"
    label="$VERSION"
  fi

  say "Installed Taildrop ($label):"
  say "  $BIN_DIR/taildrop-app"
  say "  $BIN_DIR/taildrop"
  say "  $APP_DIR/taildrop.desktop"
  case ":${PATH:-}:" in
    *":$BIN_DIR:"*) ;;
    *) say ""; say "Note: $BIN_DIR is not on your PATH. Add it to run 'taildrop' from a shell." ;;
  esac
  say ""
  say "Open Taildrop from your app launcher, or run 'taildrop-app'."
}

# Everything runs from here, so a partially downloaded script does nothing.
main "$@"
