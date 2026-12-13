#!/bin/bash
# Builds the base VM that every nightly run clones (README.md, One-time setup):
#
#   build-base.sh [IMAGE]
#
# IMAGE is a cirruslabs macOS image, by default ghcr.io/cirruslabs/macos-golden-gate-base:latest
# (macOS 27, the Mac's own version, with Homebrew and the Tart Guest Agent; Homebrew's installer
# brings the Command Line Tools, which provision-base.sh checks for). The script pulls it
# into TART_HOME, clones it, runs provision-base.sh inside the clone with main's source as a
# read-only share, and once that succeeds, replaces BASE_VM with the clone. Run it again to
# move to a newer image, or after a change to rust-toolchain.toml or the SurrealDB pin; until
# then a nightly run downloads what changed.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "$SCRIPT_DIR/lib.sh"

(($# <= 1)) || { echo "usage: build-base.sh [IMAGE]" >&2; exit 2; }
IMAGE="${1:-ghcr.io/cirruslabs/macos-golden-gate-base:latest}"

require_tools tart git gh
require_p7
take_lock

vm="$BASE_VM-new"
export_dir="$STATE_DIR/export-base"
cleanup() {
  stop_vm "$vm"
  if vm_exists "$vm"; then tart delete "$vm" || true; fi
  remove_export "$export_dir"
  release_lock
}
trap cleanup EXIT

log "pulling $IMAGE into $TART_HOME (about 25 GB the first time)"
tart pull "$IMAGE"
if vm_exists "$vm"; then tart delete "$vm"; fi
tart clone "$IMAGE" "$vm"
tart set "$vm" --cpu "$VM_CPUS" --memory "$VM_MEMORY_MB"
# The image's 50 GB disk can't hold the workspace's test build (README.md, The disk). tart only
# grows a disk, so an image that already has a larger one keeps it.
disk_gb="$(tart get "$vm" --format json | plutil -extract Disk raw -o - -)"
if ((disk_gb < VM_DISK_GB)); then tart set "$vm" --disk-size "$VM_DISK_GB"; fi

commit="$(fetch_main)"
export_source "$commit" "$export_dir"
start_vm "$vm" "$export_dir" "$STATE_DIR/logs/build-base.vm.log"
log "provisioning $vm with main at $commit"
tart exec "$vm" /bin/bash -c "$(cat "$SCRIPT_DIR/provision-base.sh")" provision-base "$VM_DISK_GB"
stop_vm "$vm"

if vm_exists "$BASE_VM"; then tart delete "$BASE_VM"; fi
tart rename "$vm" "$BASE_VM"
log "$BASE_VM is ready: $IMAGE, provisioned at $commit"
