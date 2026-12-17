#!/usr/bin/env bash
# Install Taildrop desktop app + CLI into ~/.local/bin with a .desktop launcher entry.
# Usage:
#   scripts/install-linux.sh                # Build locally from this repo and install
#   scripts/install-linux.sh --from-release # Download latest GitHub Release and install
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
FROM_RELEASE=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --from-release) FROM_RELEASE=1 ;;
    -h|--help)
      sed -n '2,5p' "$0"
      exit 0
      ;;
    *)
      echo "unknown option: $1" >&2
      exit 2
      ;;
  esac
  shift
done

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

if [ "$FROM_RELEASE" -eq 1 ]; then
  URL="https://github.com/hvnxdr/taildrop/releases/latest/download/taildrop-linux-x86_64.tar.gz"
  TMP="$(mktemp -d)"
  trap 'rm -rf "$TMP"' EXIT
  echo "Downloading latest Linux release from GitHub..."
  curl -fsSL "$URL" -o "$TMP/taildrop.tar.gz"
  tar -xzf "$TMP/taildrop.tar.gz" -C "$TMP"
  install -m 755 "$TMP/taildrop-app" "$BIN_DIR/taildrop-app"
  install -m 755 "$TMP/taildrop" "$BIN_DIR/taildrop"
else
  LATEST_TAG="$(git -C "$ROOT" describe --tags --abbrev=0 2>/dev/null || echo "v0.1.0")"
  VERSION="${TAILDROP_VERSION:-${LATEST_TAG#v}}"
  echo "Building Taildrop v${VERSION} (release)..."
  TAILDROP_VERSION="$VERSION" cargo build --manifest-path "$ROOT/Cargo.toml" --release -p taildrop-app -p taildrop-cli
  install -m 755 "$ROOT/target/release/taildrop-app" "$BIN_DIR/taildrop-app"
  install -m 755 "$ROOT/target/release/taildrop" "$BIN_DIR/taildrop"
fi

install -m 644 "$ROOT/packaging/linux/taildrop.svg" "$ICON_DIR/taildrop.svg"

cat > "$APP_DIR/taildrop.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Taildrop
Comment=Peer-to-peer file, link, and note sharing over Tailscale
Exec=${BIN_DIR}/taildrop-app
Icon=taildrop
Terminal=false
Categories=Network;Utility;
StartupWMClass=dev.taildrop.Taildrop
EOF

echo "Installed:"
echo "  - $BIN_DIR/taildrop-app"
echo "  - $BIN_DIR/taildrop"
echo "  - $APP_DIR/taildrop.desktop"
echo "  - $ICON_DIR/taildrop.svg"
echo ""
echo "Launch with 'taildrop-app' or from your app launcher."
echo "Future updates will appear via the in-app pill and update in-place."
