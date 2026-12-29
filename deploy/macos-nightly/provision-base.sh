#!/bin/bash
# Runs inside the VM that build-base.sh is turning into the base image, passed as the argument of
# `tart exec VM /bin/bash -c`, with main's source as the read-only share and the disk's size in GB
# as its one argument. Checks that the system has that disk, then installs, for the VM's
# user: rustup, the toolchain that rust-toolchain.toml pins, SurrealDB 4.0.1 (the pin, ADR 0001)
# in ~/bin, and the crates of main's Cargo.lock in ~/.cargo, so a nightly run downloads only what
# changed since. Every download is checked against a SHA-256 recorded here.
set -euo pipefail

# rustup-init for aarch64-apple-darwin: the SHA-256 that static.rust-lang.org publishes next to
# it (rustup-init.sha256).
RUSTUP_VERSION="1.29.3"
RUSTUP_SHA256="63752a1919a3a4793173ec70f8f212621a7ce38ba6a246095984482f4de20f9f"
# surreal-v4.0.1.darwin-arm64.tgz: GitHub's asset digest of the release. A new pin changes this
# with .github/scripts/install-tools.sh's version and muster-testkit's PINNED_VERSION.
SURREAL_VERSION="4.0.1"
SURREAL_SHA256="82ef9da958ccccbf13a7d8574208dbeec2ebf4f8732a510246c8d73ef6e3947d"

export PATH="$HOME/.cargo/bin:$HOME/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
share="/Volumes/My Shared Files/src"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

step() { printf '\n==> %s\n' "$*"; }

step "Disk"
# build-base.sh grows the VM's disk; the APFS container is already grown when the guest has
# booted, with no diskutil step here. The rest of the disk, about 6 GB, is the recovery and
# boot partitions.
disk_gb="$1"
container_gb=$(($(df -k / | awk 'NR==2 {print $2}') * 1024 / 1000000000))
if ((container_gb < disk_gb - 10)); then
  echo "the APFS container is $container_gb GB of a $disk_gb GB disk: it did not grow (README.md)" >&2
  exit 1
fi
echo "APFS container: $container_gb GB"

step "Command Line Tools"
# The linker and the C compiler that some crates' build scripts run. The cirruslabs base images
# get them with Homebrew; an image without them can't build Muster.
if ! xcrun --find clang > /dev/null 2>&1; then
  echo "no Command Line Tools in this image: use a cirruslabs -base or -xcode image (README.md)" >&2
  exit 1
fi
clang --version | head -n 1

step "rustup $RUSTUP_VERSION"
if [[ ! -x "$HOME/.cargo/bin/rustup" ]]; then
  curl -fsSL -o "$tmp/rustup-init" \
    "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/aarch64-apple-darwin/rustup-init"
  echo "$RUSTUP_SHA256  $tmp/rustup-init" | shasum -a 256 -c
  chmod 0755 "$tmp/rustup-init"
  "$tmp/rustup-init" -y --no-modify-path --profile minimal --default-toolchain none
fi
rustup --version

step "SurrealDB $SURREAL_VERSION"
mkdir -p "$HOME/bin"
curl -fsSL -o "$tmp/surreal.tgz" \
  "https://github.com/surrealdb/surrealdb/releases/download/v$SURREAL_VERSION/surreal-v$SURREAL_VERSION.darwin-arm64.tgz"
echo "$SURREAL_SHA256  $tmp/surreal.tgz" | shasum -a 256 -c
tar -xzf "$tmp/surreal.tgz" -C "$tmp" surreal
install -m 0755 "$tmp/surreal" "$HOME/bin/surreal"
"$HOME/bin/surreal" version

step "Toolchain and crates of main at $(cat "$share/.muster-commit")"
cp -R "$share/." "$tmp/src"
chmod -R u+w "$tmp/src" # read-only copies of the share, which the EXIT trap could not delete
cd "$tmp/src"
rustup toolchain install # rust-toolchain.toml's channel and components
cargo fetch --locked
rustc --version

step "Done"
