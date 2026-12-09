#!/bin/bash
# Runs inside the nightly's VM, as its user, passed by nightly-macos.sh as the argument of
# `tart exec VM /bin/bash -c`. The source is the host's read-only share; it is copied to the VM's
# own disk and built there, so nothing the build writes reaches the host. The toolchain,
# the crates of main's Cargo.lock as of the image's build, and SurrealDB 4.0.1 come from the base
# image (provision-base.sh); a toolchain or crate that changed since is downloaded.
#
# The checks are ci.yml's check job, on macOS: fmt, clippy with -D warnings, and the workspace's
# tests with the server tests required. It stops at the first that fails.
set -euo pipefail

export PATH="$HOME/.cargo/bin:$HOME/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
share="/Volumes/My Shared Files/src"
work="$HOME/nightly"

step() { printf '\n==> %s (%s)\n' "$*" "$(date '+%H:%M:%S')"; }

step "Source"
tries=0
until [[ -f "$share/Cargo.toml" ]]; do
  tries=$((tries + 1))
  if ((tries > 30)); then echo "the share isn't mounted at $share" >&2; exit 1; fi
  sleep 2
done
rm -rf "$work"
mkdir -p "$work"
cp -R "$share/." "$work/src"
chmod -R u+w "$work/src" # the share is read-only, and so are the copies of its files
cd "$work/src"
echo "commit $(cat .muster-commit)"
sw_vers

# As in ci.yml, with 2 build jobs instead of 8: the VM has 4 cores and 6 GB, and one rustc of
# surrealdb_core alone takes over 6 GB on Linux (deploy/ci-runner/HOST-CI-BUDGET.md); with fewer
# at once, macOS swaps less.
export CARGO_TERM_COLOR=never
export CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS=2
export CARGO_PROFILE_DEV_DEBUG=line-tables-only
export CARGO_TARGET_DIR="$work/target"
# The base image's SurrealDB, the pin, so the tests that need a server run (and fail if it is
# missing) rather than skip, as in CI.
export MUSTER_SURREAL_BIN="$HOME/bin/surreal"
export MUSTER_REQUIRE_SURREAL=1

step "Toolchain"
rustup toolchain install # reads rust-toolchain.toml; already in the image unless the pin moved
rustc --version
"$MUSTER_SURREAL_BIN" version

step "Format"
cargo fmt --all --check

step "Clippy"
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

step "Test"
cargo test --workspace --all-features --locked

step "Passed"
