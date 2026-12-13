# shellcheck shell=bash
# shellcheck disable=SC2034 # the settings are read by the scripts that source this file
# Settings and helpers shared by nightly-macos.sh and build-base.sh. Sourced, not run. Written
# for macOS's /bin/bash 3.2: no associative arrays, mapfile or ${var^}.

REPO="aacruzgon/muster"
# The VM images live on the P7, not the Mac's internal disk (README.md).
export TART_HOME="${TART_HOME:-/Volumes/P7/tart}"
# The mirror of the repository, the source export and the logs.
STATE_DIR="${MUSTER_NIGHTLY_DIR:-/Volumes/P7/muster-macos-nightly}"
# The local VM that build-base.sh makes: the image below, Rust and SurrealDB.
BASE_VM="${MUSTER_BASE_VM:-muster-macos-base}"
# Each night's VM is a clone of BASE_VM with this prefix, deleted when the run ends.
VM_PREFIX="muster-nightly-"
VM_CPUS=4
VM_MEMORY_MB=6144
# The base VM's disk, which every clone inherits (README.md, The disk).
VM_DISK_GB=100
# The share's name: the guest sees it at /Volumes/My Shared Files/src.
SHARE_NAME="src"

export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"

log() { printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*"; }
die() { log "error: $*" >&2; exit 1; }

require_tools() {
  local tool
  for tool in "$@"; do
    command -v "$tool" > /dev/null || die "$tool is not installed (README.md, One-time setup)"
  done
}

# The P7 holds TART_HOME and STATE_DIR. If it isn't mounted, nothing runs, rather than fill the
# internal disk with VM images.
require_p7() {
  [[ -d "$TART_HOME" ]] || die "TART_HOME ($TART_HOME) doesn't exist: is the P7 mounted?"
  # Under launchd, macOS can refuse the disk while the same command works from a terminal.
  if ! mkdir -p "$STATE_DIR/logs" || ! (: > "$STATE_DIR/.write-check") 2> /dev/null; then
    die "can't write to $STATE_DIR (README.md, The disk permission)"
  fi
  rm -f "$STATE_DIR/.write-check"
}

# One run at a time, the nightly's and build-base.sh's together. A lock left by a process that
# is gone is taken over.
take_lock() {
  local lock="$STATE_DIR/lock" holder
  if ! mkdir "$lock" 2> /dev/null; then
    holder="$(cat "$lock/pid" 2> /dev/null || true)"
    if [[ -n "$holder" ]] && kill -0 "$holder" 2> /dev/null; then
      die "another run (pid $holder) holds $lock"
    fi
    log "taking over the lock of pid ${holder:-unknown}, which has exited"
    rm -rf "$lock"
    mkdir "$lock"
  fi
  echo "$$" > "$lock/pid"
}
release_lock() { rm -rf "$STATE_DIR/lock"; }

# Fetches main into a bare mirror and prints its head commit. The mirror is the nightly's own,
# so nothing touches the user's checkouts. gh supplies the credentials (the repository is
# private); they stay on the host.
fetch_main() {
  local mirror="$STATE_DIR/muster.git"
  if [[ ! -d "$mirror" ]]; then
    git init --quiet --bare "$mirror"
  fi
  git --git-dir="$mirror" -c credential.helper= -c 'credential.helper=!gh auth git-credential' \
    fetch --quiet --no-tags --force "https://github.com/$REPO.git" \
    "+refs/heads/main:refs/heads/main"
  git --git-dir="$mirror" rev-parse --verify 'refs/heads/main^{commit}'
}

# Writes the tracked files of COMMIT, and nothing else, to DIR, then makes them read-only: no
# .git, no credentials, no file of the user's. The VM gets DIR as a read-only share.
export_source() {
  local commit="$1" dir="$2"
  remove_export "$dir"
  mkdir -p "$dir"
  git --git-dir="$STATE_DIR/muster.git" archive --format=tar "$commit" | tar -x -f - -C "$dir"
  printf '%s\n' "$commit" > "$dir/.muster-commit"
  chmod -R a-w "$dir"
}
remove_export() {
  if [[ -e "$1" ]]; then
    chmod -R u+w "$1"
    rm -rf "$1"
  fi
}

vm_exists() { tart list --source local -q | grep -qxF "$1"; }

# Starts VM with the export shared read-only, in the background, and waits for its guest agent,
# which `tart exec` talks to over the VM's control socket, not the network. Sets VM_RUN_PID.
VM_RUN_PID=""
start_vm() {
  local vm="$1" export_dir="$2" vm_log="$3" tries=0
  tart run "$vm" --no-graphics "--dir=$SHARE_NAME:$export_dir:ro" > "$vm_log" 2>&1 &
  VM_RUN_PID=$!
  until tart exec "$vm" /usr/bin/true > /dev/null 2>&1; do
    tries=$((tries + 1))
    if ((tries > 60)); then die "$vm's guest agent didn't answer within 5 minutes (see $vm_log)"; fi
    kill -0 "$VM_RUN_PID" 2> /dev/null || die "tart run $vm exited (see $vm_log)"
    sleep 5
  done
}

stop_vm() {
  local vm="$1"
  if [[ -n "$VM_RUN_PID" ]] && kill -0 "$VM_RUN_PID" 2> /dev/null; then
    tart stop "$vm" --timeout 60 > /dev/null 2>&1 || true
    wait "$VM_RUN_PID" 2> /dev/null || true
  fi
  VM_RUN_PID=""
}
