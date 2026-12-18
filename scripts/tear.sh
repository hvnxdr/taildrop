#!/usr/bin/env sh
# Runs every tear test: the property tests under cargo test, then the offer-lifecycle model test
# (two real nodes on loopback). Extra arguments go to `tear test`, e.g. `--runs 200 --masks run`.
#
#   PBT_PROFILE=nightly scripts/tear.sh --runs 500   # deep run
#   PBT_REPLAY=tpbt2_… cargo test -p taildrop-core <test> -- --exact   # replay a property failure
#   tear test --host target/debug/taildrop-model --replay tpbt1_…      # replay a model failure
set -eu
cd "$(dirname "$0")/.."

cargo test -p taildrop-core -p taildrop-app --lib props
cargo build -q -p taildrop-model
# `tear test crates/model/Cargo.toml` doesn't see a workspace-inherited tear-host, so pass the binary.
tear test --host target/debug/taildrop-model --runs 60 "$@"
