#!/bin/bash
# The nightly macOS run (README.md): main's source, at its head, built and tested in a throwaway
# Tart VM, and the result reported from this host.
#
#   nightly-macos.sh [--no-report]
#
# launchd starts it at 02:00 (local.muster.nightly-macos.plist). It
#   1. fetches main into its own mirror and exports the head's tracked files, read-only;
#   2. sets the commit status nightly/macos to pending on that commit;
#   3. clones BASE_VM (6 GB, 4 cores), starts the clone with the export as a read-only share, and
#      runs in-vm.sh inside it: fmt check, clippy, cargo test --workspace --all-features;
#   4. deletes the clone, and reports from the host: the status success or failure, and on a
#      failure an issue opened (or commented on); on a pass, that issue is closed.
#
# Nothing of the host's enters the VM but the export: no environment (tart exec passes none), no
# token, no other file. gh runs on the host only. --no-report runs the same thing and only logs:
# for trying it by hand without touching GitHub.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "$SCRIPT_DIR/lib.sh"

REPORT=1
case "${1:-}" in
  "") ;;
  --no-report) REPORT=0 ;;
  *) echo "usage: nightly-macos.sh [--no-report]" >&2; exit 2 ;;
esac

CONTEXT="nightly/macos"
ISSUE_TITLE="Nightly: macOS tests fail on main"
# The whole run inside the VM, after which the VM is stopped and the run fails. A cold build on
# 4 cores takes most of it.
MAX_MINUTES="${MUSTER_NIGHTLY_MAX_MINUTES:-180}"

require_tools tart git gh
require_p7
take_lock

run_id="$(date '+%Y%m%d-%H%M%S')"
log_file="$STATE_DIR/logs/$run_id.log"
exec > >(tee -a "$log_file") 2>&1

vm="$VM_PREFIX$run_id"
export_dir="$STATE_DIR/export"
watchdog=""
# "pending" once set_status has marked the commit pending, "final" once the result is set.
reported=""
# shellcheck disable=SC2329 # called by the EXIT trap
cleanup() {
  if [[ -n "$watchdog" ]]; then kill "$watchdog" 2> /dev/null || true; fi
  # A run that stops between the pending status and the result (a failed clone, a VM that
  # didn't boot, a delete that failed) would leave main's head pending for good.
  if [[ "$reported" == pending ]]; then set_status error "The macOS run stopped before its result; see the Mac's log"; fi
  stop_vm "$vm"
  if vm_exists "$vm"; then tart delete "$vm" || log "could not delete $vm"; fi
  remove_export "$export_dir"
  release_lock
}
trap cleanup EXIT

# A VM left by a run that crashed or a Mac that slept through the cleanup.
for old in $(tart list --source local -q | grep "^$VM_PREFIX" || true); do
  log "deleting $old, left by an earlier run"
  tart stop "$old" --timeout 10 > /dev/null 2>&1 || true
  tart delete "$old" || true
done
vm_exists "$BASE_VM" || die "no base VM $BASE_VM: run build-base.sh first (README.md)"

log "fetching main"
commit="$(fetch_main)"
log "main is at $commit"

set_status() { # state description
  if ((REPORT)); then
    gh api --silent -X POST "repos/$REPO/statuses/$commit" -f state="$1" -f context="$CONTEXT" \
      -f description="$2" || log "could not set $CONTEXT to $1"
  fi
}
set_status pending "Running on macOS in Tart, started $(date '+%H:%M')"
reported=pending

export_source "$commit" "$export_dir"
log "cloning $BASE_VM to $vm"
tart clone "$BASE_VM" "$vm"
tart set "$vm" --cpu "$VM_CPUS" --memory "$VM_MEMORY_MB"
start_vm "$vm" "$export_dir" "$STATE_DIR/logs/$run_id.vm.log"
log "$vm is up"

(
  sleep $((MAX_MINUTES * 60))
  log "over $MAX_MINUTES minutes: stopping $vm"
  tart stop "$vm" --timeout 10 > /dev/null 2>&1 || true
) &
watchdog=$!

started="$(date +%s)"
status=0
# The script goes in as an argument rather than on stdin (bash -s), so nothing the build runs
# can read the rest of the script as its input.
tart exec "$vm" /bin/bash -c "$(cat "$SCRIPT_DIR/in-vm.sh")" || status=$?
minutes=$((($(date +%s) - started) / 60))
kill "$watchdog" 2> /dev/null || true
watchdog=""
log "in-vm.sh exited with $status after $minutes minutes"

stop_vm "$vm"
tart delete "$vm"

if ((status == 0)); then
  set_status success "fmt, clippy and tests passed on macOS in $minutes min"
else
  set_status failure "Failed on macOS (exit $status) after $minutes min; see the issue"
fi
reported=final

if ((REPORT)); then
  body="$STATE_DIR/logs/$run_id.issue.md"
  if ((status == 0)); then
    printf 'Passed on macOS at %s (%s minutes).\n' "$commit" "$minutes" > "$body"
    action=close
  else
    {
      printf 'The nightly macOS run (Tart, deploy/macos-nightly) **failed** on main at %s, exit %s after %s minutes. This blocks no merge.\n\n' \
        "$commit" "$status" "$minutes"
      # shellcheck disable=SC2016 # the backticks are Markdown
      printf 'The whole log is on the Mac: `%s`. Its last 150 lines:\n\n```text\n' "$log_file"
      tail -n 150 "$log_file"
      printf '```\n'
    } > "$body"
    action=open
  fi
  number="$(TITLE="$ISSUE_TITLE" gh issue list --repo "$REPO" --state open --limit 100 \
    --search "in:title $ISSUE_TITLE" --json number,title \
    --jq '[.[] | select(.title == env.TITLE) | .number] | sort | first // empty' || true)"
  if [[ -n "$number" ]]; then
    gh issue comment "$number" --repo "$REPO" --body-file "$body" || log "could not comment on #$number"
    if [[ "$action" == close ]]; then gh issue close "$number" --repo "$REPO" || true; fi
  elif [[ "$action" == open ]]; then
    gh issue create --repo "$REPO" --title "$ISSUE_TITLE" --body-file "$body" || log "could not open an issue"
  fi
fi

# Logs and issue bodies older than 30 days go.
find "$STATE_DIR/logs" -type f \( -name '*.log' -o -name '*.md' \) -mtime +30 -delete 2> /dev/null || true
exit "$status"
