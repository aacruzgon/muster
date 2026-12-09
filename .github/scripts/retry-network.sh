#!/usr/bin/env bash
# Retry transient network failures through the runners' short DNS outages.
# --connect-only is for writes that could be duplicated after a lost response.
set -euo pipefail

connect_errors="could(n't| not) resolve (host|proxy)|temporary failure in name resolution|dial tcp[^:]*: (lookup |.*: (connect: (connection refused|connection timed out|network is unreachable|no route to host)|i/o timeout))"
transfer_errors="failed to connect to |could(n't| not) connect to server|connection reset by peer|operation timed out|timeout was reached|unexpected EOF|early EOF|empty reply from server|HTTP (502|503|504)|returned error: (502|503|504)"
permanent_errors="authentication failed|could not read (username|password)|permission denied|repository not found|couldn't find remote ref|not our ref|(HTTP |returned error: |got |status code: )(401|403|404)([^0-9]|$)"

retry_errors="$connect_errors|$transfer_errors"
if [[ "${1:-}" == --connect-only ]]; then
  retry_errors="$connect_errors"
  shift
fi
(( $# > 0 )) || { echo "usage: retry-network.sh [--connect-only] COMMAND [ARGS...]" >&2; exit 2; }

errors="$(mktemp)"
trap 'rm -f -- "$errors"' EXIT
for delay in 1 2 4 8 16 0; do
  status=0
  LC_ALL=C "$@" 2>"$errors" || status=$?
  cat "$errors" >&2
  if (( status == 0 || delay == 0 )) ||
    LC_ALL=C grep -Eqi "$permanent_errors" "$errors" ||
    ! LC_ALL=C grep -Eqi "$retry_errors" "$errors"; then
    exit "$status"
  fi
  echo "$1 failed on the network. Retrying in ${delay}s." >&2
  sleep "$delay"
done
