#!/usr/bin/env bash
# P0.5: claim conflicts under 20 concurrent writers, through the surrealdb
# 4.0.1 SDK's client-side transactions, against a scratch SurrealDB 4.0.1
# server on 127.0.0.1:18005 (SurrealKV under /tmp/muster-p0-5).
#
#   ./run.sh                 everything: latency, auth, isolation, names, race, skew, throughput
#   ./run.sh race            one part (latency, auth, isolation, names, race, skew, throughput)
#   P05_AUTH=password ./run.sh race   workers sign in with the password instead of a token
#
# Sizes: P05_WORKERS (20), P05_RUNS (200), P05_SKEW_RUNS (500), P05_TASKS (100),
# P05_SECS (30), P05_RETRIES (3).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
surreal="${SURREAL:-$HOME/.local/opt/surreal-4.0.1/surreal}"
port=18005
pass='root-p0-5'
scratch=/tmp/muster-p0-5

"$surreal" version
uname -r
cargo --version

[ -e "$scratch" ] && { echo "$scratch exists; remove it first" >&2; exit 1; }
mkdir -p "$scratch"

(cd "$here" && cargo build --release --locked)

"$surreal" start --username root --password "$pass" --bind "127.0.0.1:$port" \
    --log info "surrealkv:$scratch/db" >"$scratch/server.log" 2>&1 &
pid=$!
cleanup() {
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    rm -rf "$scratch"
}
trap cleanup EXIT

for _ in $(seq 100); do
    curl -sf "http://127.0.0.1:$port/health" >/dev/null && break
    sleep 0.1
done
curl -sf "http://127.0.0.1:$port/health" >/dev/null || { cat "$scratch/server.log"; exit 1; }

status=0
if [ $# -eq 0 ]; then
    for part in latency auth isolation names race skew throughput; do
        "$here/target/release/p0-5" "127.0.0.1:$port" "$pass" "$part" || status=1
    done
else
    "$here/target/release/p0-5" "127.0.0.1:$port" "$pass" "$@" || status=1
fi
exit "$status"
