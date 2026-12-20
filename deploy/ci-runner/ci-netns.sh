#!/usr/bin/env bash
# Runs a command in a network namespace of its own, with internet access
# through slirp4netns. Each CI runner's systemd unit starts the runner with it,
# so each runner, and the job it runs, has a namespace of its own:
#
#   ci-netns.sh COMMAND [ARG...]
#
# Inside, 127.0.0.1 is the namespace's own loopback, so a job can start a
# server on any port and test it, but cannot reach the services that listen on
# this server's own loopback (the live SurrealDB, CUPS, the MQTT broker and
# others). Every other connection leaves through slirp4netns, which opens it
# on the host as the CI user, so the CI user's nftables rule (setup-runner.sh)
# applies to it.
# --disable-host-loopback closes slirp4netns's own way to the host's loopback
# (10.0.2.2). The runner's systemd drop-in hides the host resolver socket and
# gives jobs a resolv.conf with public nameservers. Queries go out through
# slirp4netns under the same egress rule.
#
# The namespace maps only the CI user's own UID, so the command runs as that
# user with no capabilities. slirp4netns brings the loopback interface up.
#
# setup-runner.sh installs a root-owned copy outside the runners' folders.
# After editing this file, run setup-runner.sh again for each runner
# (--instance 1, 2 and 3): it reinstalls the copy and restarts that
# runner onto it once its current job has finished.
set -euo pipefail

(( $# > 0 )) || { echo "usage: ci-netns.sh COMMAND [ARG...]" >&2; exit 2; }

state="$(mktemp -d)"
mkfifo "$state/ready"
inner="" slirp="" command_pid="" stopping="" sent_stop="" started="" stop_status=143
# unshare does not pass signals on to its child, so stop the child itself.
# shellcheck disable=SC2317,SC2329 # called by the EXIT trap
cleanup() {
  [[ -z "$slirp" ]] || kill "$slirp" 2>/dev/null || true
  [[ -z "$command_pid" ]] || kill "$command_pid" 2>/dev/null || true
  [[ -z "$inner" ]] || kill "$inner" 2>/dev/null || true
  rm -rf "$state"
}
trap cleanup EXIT

# systemd stops the unit with SIGTERM to this script. Pass it on to COMMAND and
# keep the network up while COMMAND shuts down. Only the first stop is passed
# on: runsvc.sh traps one TERM, and a second would kill it before the runner's
# listener has shut down. Installed before anything starts so a stop during
# startup still runs cleanup and never leaves COMMAND unsupervised.
deliver_stop() {
  [[ -z "$sent_stop" && -n "$started" && -n "$command_pid" ]] || return 0
  sent_stop=1
  kill -TERM "$command_pid" 2>/dev/null || true
}
# shellcheck disable=SC2317,SC2329 # called by the TERM/INT trap and on slirp exit
stop_command() {
  [[ -z "$stopping" ]] || return 0
  stopping=1
  stop_status="${1:-143}"
  deliver_stop
}
trap 'stop_command 143' TERM
trap 'stop_command 130' INT

[[ -z "$stopping" ]] || exit "$stop_status"

# The inner shell writes its PID (which exec keeps for COMMAND), then waits
# until the network is up, or gives up once cleanup has removed the folder.
# --kill-child stops COMMAND if unshare dies.
# shellcheck disable=SC2016 # the inner bash expands $$, $1 and $@
unshare --user --map-current-user --net --fork --kill-child=SIGTERM -- bash -c '
  echo "$$" > "$1/pid"
  until [[ -e "$1/up" ]]; do [[ -d "$1" ]] || exit 1; sleep 0.1; done
  shift
  exec "$@"' _ "$state" "$@" &
inner=$!

until [[ -s "$state/pid" ]]; do
  [[ -z "$stopping" ]] || exit "$stop_status"
  kill -0 "$inner" 2>/dev/null || { echo "ci-netns: the namespace did not start" >&2; exit 1; }
  sleep 0.05
done
command_pid="$(<"$state/pid")"

[[ -z "$stopping" ]] || exit "$stop_status"

# Its messages go to stderr, so that stdout is COMMAND's alone.
slirp4netns --configure --mtu=65520 --disable-host-loopback \
  --enable-seccomp --ready-fd=3 \
  "$command_pid" tap0 3>"$state/ready" >&2 &
slirp=$!
if ! read -r -n1 _ < "$state/ready"; then
  [[ -z "$stopping" ]] || exit "$stop_status"
  echo "ci-netns: slirp4netns did not start" >&2
  exit 1
fi
[[ -z "$stopping" ]] || exit "$stop_status"
touch "$state/up"
started=1
[[ -z "$stopping" ]] || deliver_stop

# Waits until one of the given processes has exited, and leaves its PID in
# done_pid and its status in status. A signal interrupts wait, which then
# leaves done_pid unset (bash 5.2 unsets it rather than leaving it empty), so
# read it with a default under set -u and wait again.
wait_for_exit() {
  local pid
  while :; do
    done_pid=""
    wait -n -p done_pid "$@" && status=0 || status=$?
    [[ -z "${done_pid:-}" ]] || return 0
    # A signal that lands as a process exits can make wait -n forget it, and
    # answer "no such job" from then on. wait PID still has its status.
    for pid in "$@"; do
      kill -0 "$pid" 2>/dev/null && continue
      done_pid="$pid"
      wait "$pid" && status=0 || status=$?
      return 0
    done
  done
}

wait_for_exit "$inner" "$slirp"

if [[ "$done_pid" == "$slirp" ]]; then
  slirp=""
  echo "ci-netns: slirp4netns exited with status $status; stopping the command" >&2
  # A stop that was asked for before this is still a clean stop. Otherwise the
  # lost network is the failure, even if a stop follows while COMMAND shuts down.
  stop_first="$stopping"
  stop_command
  wait_for_exit "$inner"
  inner=""
  [[ -n "$stop_first" ]] || exit 1
else
  inner=""
fi
exit "$status"
