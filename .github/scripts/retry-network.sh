#!/usr/bin/env bash
# Retry transient network failures through the runners' short DNS outages.
# --connect-only is for gh writes that could be duplicated after a lost response.
set -euo pipefail

connect_errors="could(n't| not) resolve (host|proxy)|temporary failure in name resolution"
gh_dial='^(Get|Post|Patch|Put|Delete) "https?://[^"]+": (proxyconnect tcp: )?dial tcp'
# gh prints a failed name lookup as "error connecting to HOST" alone (net.DNSError), and the
# dial errors with the URL. Neither has sent a request.
gh_dial_errors="^error connecting to [^ ]+$
$gh_dial: lookup
$gh_dial( .*)?: (connect: (connection refused|connection timed out|network is unreachable|no route to host)|i/o timeout)"
transfer_errors="failed to connect to |could(n't| not) connect to server|connection reset by peer
operation timed out|timeout was reached|timeout exceeded
unexpected EOF|early EOF|: EOF$|empty reply from server
(HTTP |returned error: |got |status code: )(502|503|504)([^0-9]|$)"
permanent_errors="authentication failed|could not read (username|password)|permission denied
repository not found|couldn't find remote ref|not our ref
(HTTP |returned error: |got |status code: )(401|403|404)([^0-9]|$)"

retry_errors="$connect_errors"$'\n'"$gh_dial_errors"$'\n'"$transfer_errors"
if [[ "${1:-}" == --connect-only ]]; then
  retry_errors="$gh_dial_errors"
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
