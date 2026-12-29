#!/usr/bin/env bash
# Phase 0 spike P0.8: can a non-root process ask the local Tailscale daemon WhoIs?
#
# Read-only. It runs `tailscale status`, `tailscale ip -4`, `tailscale whois --json`
# and GET requests on the LocalAPI socket. It never runs a command that changes
# Tailscale's state (no up, down, set, logout). Keys, login names and profile
# pictures are never printed: every WhoIs answer goes through a jq filter first.
#
#   export MAC_NAME=host-b TAGGED_NAME=host-c   # two peers of your tailnet
#   spikes/p0-8/run.sh               # 100 timed calls per measurement
#   N=20 spikes/p0-8/run.sh          # fewer calls
#   KEEP=1 spikes/p0-8/run.sh        # keep the scratch dir for inspection
#
# Needs bash 5, curl, jq, python3 and the tailscale CLI, run as the non-root user
# that owns the musterd process. It writes only to its scratch dir and deletes it.

set -euo pipefail
export LC_ALL=C   # EPOCHREALTIME prints a decimal point only in the C locale

N="${N:-100}"
MAC_NAME="${MAC_NAME:?set it to the tailnet name of an untagged peer}"
TAGGED_NAME="${TAGGED_NAME:?set it to the tailnet name of a tagged, offline peer}"
SOCK="${SOCK:-/var/run/tailscale/tailscaled.sock}"
SCRATCH="${SCRATCH:-/tmp/muster-p0-8}"
# RFC 5737 documentation address: no host has it.
NOT_ON_TAILNET="${NOT_ON_TAILNET:-203.0.113.7}"
# Inside the tailnet's 100.64.0.0/10 range, but no node holds it.
UNASSIGNED="${UNASSIGNED:-100.64.0.200}"

case "$SCRATCH" in
  *..*) echo "SCRATCH must not contain .." >&2; exit 1 ;;
  /tmp/muster-*) ;;   # the cleanup below empties this directory, so keep it to the spike's own dirs
  *) echo "SCRATCH must be under /tmp/muster-*" >&2; exit 1 ;;
esac
mkdir -p "$SCRATCH"
# The script writes only plain files directly in $SCRATCH, so remove just those and the directory.
cleanup() { [ "${KEEP:-0}" = 1 ] || { find "${SCRATCH:?}" -maxdepth 1 -type f -delete; rmdir "$SCRATCH"; }; }
trap cleanup EXIT

# The WhoIs fields the spike records: the names of every field, and the values the
# design could use. The login name is never printed.
REDACT='{
  node_name: .Node.Name,
  computed_name: .Node.ComputedName,
  hostinfo_hostname: .Node.Hostinfo.Hostname,
  stable_id: .Node.StableID,
  node_user_id: .Node.User,
  tags: .Node.Tags,
  login_name: (if .UserProfile.LoginName then "<redacted>" else null end),
  top_level_fields: keys_unsorted,
  node_fields: (.Node | keys_unsorted),
  user_profile_fields: (.UserProfile | keys_unsorted)
}'

# Reads one microsecond value per line on stdin; prints the median, min and max in ms.
stats_ms() {
  sort -n | awk '
    { v[NR] = $1 / 1000 }
    END {
      if (NR == 0) { print "n/a"; exit }
      m = (NR % 2) ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2
      printf "median %.3f ms  (min %.3f, max %.3f, n=%d)\n", m, v[1], v[NR], NR
    }'
}

# Microseconds from a bash EPOCHREALTIME value (no fork inside the timed region).
us() { local v="${1/./}"; echo "$v"; }

# time_curl ADDR LABEL: N curl calls over the socket, timed one by one.
time_curl() {
  local addr="$1" label="$2" t0 t1 code i
  : > "$SCRATCH/$label.us"
  : > "$SCRATCH/$label.codes"
  for ((i = 0; i < N; i++)); do
    t0="$EPOCHREALTIME"
    code="$(curl -sS -o /dev/null -w '%{http_code}' --unix-socket "$SOCK" \
      "http://local-tailscaled.sock/localapi/v0/whois?addr=${addr}:1")" || true
    t1="$EPOCHREALTIME"
    echo $(( $(us "$t1") - $(us "$t0") )) >> "$SCRATCH/$label.us"
    echo "$code" >> "$SCRATCH/$label.codes"
  done
  printf '%-34s %s\n' "$label" "$(stats_ms < "$SCRATCH/$label.us")"
  printf '%-34s status codes: %s\n' "" "$(sort "$SCRATCH/$label.codes" | uniq -c | tr -s ' ' | paste -sd' ' -)"
}

# time_python ADDR LABEL: N requests over a fresh Unix-socket connection each, timed
# inside one Python process. It stands in for a native client (hyper over a Unix socket,
# which a Rust client would use); the Rust client itself is not built in this spike.
time_python() {
  python3 -I - "$SOCK" "$1" "$N" "$2" <<'PY'
import http.client, socket, sys, time
sock_path, addr, n, label = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]

class UnixHTTP(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(sock_path)

times, codes = [], {}
for _ in range(n):
    t0 = time.perf_counter()
    conn = UnixHTTP("local-tailscaled.sock")
    conn.request("GET", f"/localapi/v0/whois?addr={addr}:1")
    resp = conn.getresponse()
    resp.read()
    conn.close()
    times.append((time.perf_counter() - t0) * 1000)
    codes[resp.status] = codes.get(resp.status, 0) + 1
times.sort()
mid = n // 2
median = times[mid] if n % 2 else (times[mid - 1] + times[mid]) / 2
print(f"{label:34s} median {median:.3f} ms  (min {times[0]:.3f}, max {times[-1]:.3f}, n={n})")
print(f"{'':34s} status codes: {codes}")
PY
}

echo "## Environment"
echo "user: $(id -un) (uid $(id -u))"
echo "kernel: $(uname -r)"
echo "tailscale: $(tailscale version | sed -n 1p)"
echo "LocalAPI socket: $(stat -c '%n mode=%A owner=%U:%G type=%F' "$SOCK")"
echo

SELF_IP="$(tailscale ip -4 | sed -n 1p)"
MAC_IP="$(tailscale status --json | jq -r --arg n "$MAC_NAME" \
  '.Peer[]? | select(.DNSName | startswith($n + ".")) | .TailscaleIPs[0]' | sed -n 1p)"
TAGGED_IP="$(tailscale status --json | jq -r --arg n "$TAGGED_NAME" \
  '.Peer[]? | select(.DNSName | startswith($n + ".")) | .TailscaleIPs[0]' | sed -n 1p)"
if [ -z "$MAC_IP" ] || [ -z "$TAGGED_IP" ]; then
  echo "no tailnet peer named $MAC_NAME or $TAGGED_NAME; set MAC_NAME and TAGGED_NAME" >&2
  exit 1
fi
echo "## Addresses"
echo "this PC (tailscale ip -4): $SELF_IP"
echo "Mac ($MAC_NAME): $MAC_IP"
echo "tagged, offline ($TAGGED_NAME): $TAGGED_IP"
echo

echo "## tailscale whois --json (CLI, as $(id -un))"
for ip in "$MAC_IP" "$SELF_IP" "$TAGGED_IP"; do
  echo "whois $ip:"
  tailscale whois --json "$ip" | jq "$REDACT"
done
echo

echo "## LocalAPI over the socket, as $(id -un)"
echo "GET /localapi/v0/whois?addr=$MAC_IP:1 (curl --unix-socket, no extra headers):"
curl -sS --unix-socket "$SOCK" -D "$SCRATCH/mac.headers" -o "$SCRATCH/mac.body" \
  "http://local-tailscaled.sock/localapi/v0/whois?addr=${MAC_IP}:1"
head -1 "$SCRATCH/mac.headers" | tr -d '\r'
grep -i -E '^(content-type|tailscale-version):' "$SCRATCH/mac.headers" | tr -d '\r'
jq "$REDACT" "$SCRATCH/mac.body"
echo
echo "The same call for the other addresses (status, then the node or the body):"
for a in "$SELF_IP:1" "$MAC_IP" "$TAGGED_IP:1" "$NOT_ON_TAILNET:1" "$UNASSIGNED:1"; do
  code="$(curl -sS -o "$SCRATCH/body" -w '%{http_code}' --unix-socket "$SOCK" \
    "http://local-tailscaled.sock/localapi/v0/whois?addr=$a")"
  if [ "$code" = 200 ]; then
    detail="node $(jq -r '.Node.ComputedName' "$SCRATCH/body")"
  else
    detail="body: $(tr -d '\n' < "$SCRATCH/body")"
  fi
  printf '%-22s HTTP %s  %s\n' "$a" "$code" "$detail"
done
echo "Host header other than local-tailscaled.sock, for the Mac:"
curl -sS -o /dev/null -w 'HTTP %{http_code}\n' -H 'Host: localhost' --unix-socket "$SOCK" \
  "http://localhost/localapi/v0/whois?addr=${MAC_IP}:1"
echo

echo "## Timing: $N sequential calls each, on $MAC_IP unless stated"
time_curl "$MAC_IP" "curl, socket, Mac"
time_python "$MAC_IP" "python http.client, socket, Mac"
: > "$SCRATCH/cli.us"
for ((i = 0; i < N; i++)); do
  t0="$EPOCHREALTIME"
  tailscale whois --json "$MAC_IP" > /dev/null
  t1="$EPOCHREALTIME"
  echo $(( $(us "$t1") - $(us "$t0") )) >> "$SCRATCH/cli.us"
done
printf '%-34s %s\n' "tailscale whois --json, Mac" "$(stats_ms < "$SCRATCH/cli.us")"
time_python "$NOT_ON_TAILNET" "python http.client, socket, not on tailnet"
time_curl "$NOT_ON_TAILNET" "curl, socket, not on tailnet"
# Process start-up alone, for reading the curl and CLI numbers: a curl that fails to
# connect to a missing socket, so it makes no daemon call.
: > "$SCRATCH/startup.us"
for ((i = 0; i < N; i++)); do
  t0="$EPOCHREALTIME"
  curl -sS -o /dev/null --unix-socket "$SCRATCH/missing.sock" \
    "http://local-tailscaled.sock/" 2> /dev/null || true
  t1="$EPOCHREALTIME"
  echo $(( $(us "$t1") - $(us "$t0") )) >> "$SCRATCH/startup.us"
done
printf '%-34s %s\n' "baseline: curl, no daemon call" "$(stats_ms < "$SCRATCH/startup.us")"
