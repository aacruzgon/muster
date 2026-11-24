#!/usr/bin/env bash
# Reproduces Phase 0 spike P0.1 (docs/spikes/p0-1.md) against a scratch SurrealDB
# 4.0.1 on 127.0.0.1. It starts the server on $PORT (default 18001) with its data
# under /tmp/muster-p0-1, runs the SurrealQL checks, seeds 50,000 tasks, runs the
# timing program, writes the transcript to results.txt beside this script, then
# stops its own server and deletes its scratch directory.
set -euo pipefail

ID=p0-1
PORT=${PORT:-18001}
SURREAL=${SURREAL:-$HOME/.local/opt/surreal-4.0.1/surreal}
PASS="root-$ID"
SCRATCH=${SCRATCH:-/tmp/muster-$ID}
HERE=$(cd "$(dirname "$0")" && pwd)
RESULTS=${RESULTS:-$HERE/results.txt}
SQL="$SURREAL sql --endpoint ws://127.0.0.1:$PORT --username root --password $PASS --hide-welcome --json"
SERVER_PID=

cleanup() {
  if [ -n "$SERVER_PID" ]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$SCRATCH"
}
trap cleanup EXIT

rm -rf "$SCRATCH"
mkdir -p "$SCRATCH"
# The surreal CLI writes its history file into the working directory: keep it in scratch.
cd "$SCRATCH"

"$SURREAL" start --user root --pass "$PASS" --bind "127.0.0.1:$PORT" "surrealkv:$SCRATCH/db" \
  >"$SCRATCH/server.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1 && break
  sleep 0.2
done
curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null

{
  echo "== surreal version"
  "$SURREAL" version
  echo "== uname -r"
  uname -r
  echo "== cargo --version"
  cargo --version
  echo "== rustc --version"
  rustc --version
  echo

  echo "== SurrealQL checks: sql/checks.surql (database checks)"
  # The checks include statements that fail on purpose (duplicate ids), so the
  # CLI's exit status is 1 here; the output is the evidence.
  $SQL < "$HERE/sql/checks.surql" || true
  echo

  echo "== seed: sql/seed.surql (database scale, 50,000 tasks)"
  seed_start=$(date +%s.%N)
  $SQL < "$HERE/sql/seed.surql"
  seed_end=$(date +%s.%N)
  echo "seed took $(echo "$seed_end - $seed_start" | bc) s"
  echo

  echo "== timing and transaction checks: cargo run --release"
  (cd "$HERE" && cargo run --release --locked --quiet -- "127.0.0.1:$PORT")
  echo "exit status $?"
} 2>&1 | tee "$RESULTS"
