#!/usr/bin/env bash
# Build Taildrop from this checkout and install it with ../install.sh.
# Usage:
#   scripts/install-linux.sh                 # Build locally and install into ~/.local
#   scripts/install-linux.sh --from-release  # Install the latest GitHub Release instead
# Any other options are passed to install.sh (e.g. --prefix, --uninstall).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FROM_RELEASE=0
PASS=()

for arg in "$@"; do
  case "$arg" in
    --from-release) FROM_RELEASE=1 ;;
    -h|--help) sed -n '2,6p' "$0"; exit 0 ;;
    *) PASS+=("$arg") ;;
  esac
done

if [ "$FROM_RELEASE" -eq 1 ]; then
  exec sh "$ROOT/install.sh" "${PASS[@]}"
fi

LATEST_TAG="$(git -C "$ROOT" describe --tags --abbrev=0 2>/dev/null || echo "v0.1.0")"
VERSION="${TAILDROP_VERSION:-${LATEST_TAG#v}}"
echo "Building Taildrop v${VERSION} (release)..."
TAILDROP_VERSION="$VERSION" cargo build --manifest-path "$ROOT/Cargo.toml" --release -p taildrop-app -p taildrop-cli

STAGE="$(mktemp -d "${TMPDIR:-/var/tmp}/taildrop-install.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
cp "$ROOT/target/release/taildrop-app" "$ROOT/target/release/taildrop" "$ROOT/packaging/linux/taildrop.svg" "$STAGE/"
sh "$ROOT/install.sh" --from-dir "$STAGE" "${PASS[@]}"
