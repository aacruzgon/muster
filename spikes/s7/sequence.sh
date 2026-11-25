#!/usr/bin/env bash
# The rest of S7 after the synthetic query passes, in order, unattended:
#   1. synthetic: write cost, compaction lag, the 35-minute memory run, the cache sizes;
#   2. index sizes: 5 projects (50,000 tasks) loaded twice, production's schema alone and with
#      `st`, the disk compared;
#   3. the semantics test (its own scratch server, so no S7 server runs);
#   4. the realistic corpus: load, checks, query passes, the hand-judged queries.
# Each step logs to $S7_DATA/run.log; a step that is done (its marker file exists) is skipped.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
export S7_DATA=${S7_DATA:-$HOME/muster-scratch/s7}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$S7_DATA/target}
export MUSTER_SURREAL_BIN=${MUSTER_SURREAL_BIN:-$HOME/.local/opt/surreal-4.0.1/surreal}
s7=$CARGO_TARGET_DIR/release/s7
log=$S7_DATA/run.log
say() { echo "$(date -Is) $*" | tee -a "$log"; }
step() { # step NAME COMMAND...
  local name=$1
  shift
  if [[ -f $S7_DATA/done-$name ]]; then
    say "skip $name"
    return
  fi
  say "step $name"
  "$@"
  touch "$S7_DATA/done-$name"
}
stop_server() {
  if [[ -f $S7_DATA/server.pid ]] && kill -0 "$(cat "$S7_DATA/server.pid")" 2>/dev/null; then
    "$here/server.sh" stop | tee -a "$log"
  fi
}

index_sizes() {
  local out=$here/results/index-size.csv
  echo "schema,projects,tasks,load_s,compaction_s,bytes" >"$out"
  for mode in base st; do
    stop_server
    rm -rf "$S7_DATA/size-$mode"
    S7_LOAD=1 "$here/server.sh" start "size-$mode" | tee -a "$log"
    until "$s7" setup >>"$log" 2>&1; do sleep 5; done
    local t0=$SECONDS
    S7_SCHEMA=$mode S7_PROJECTS=5 "$s7" load syn 4 2>>"$log"
    local t1=$SECONDS
    "$s7" compaction >/dev/null 2>>"$log"
    local t2=$SECONDS
    stop_server
    echo "$mode,5,50000,$((t1 - t0)),$((t2 - t1)),$(du -sb "$S7_DATA/size-$mode/db" | cut -f1)" >>"$out"
  done
  cat "$out" | tee -a "$log"
}

real_load() {
  stop_server
  S7_LOAD=1 "$here/server.sh" start real | tee -a "$log"
  until "$s7" setup >>"$log" 2>&1; do sleep 5; done
  "$s7" load real 4 2>>"$S7_DATA/load-real.log"
  "$s7" compaction >/dev/null 2>>"$log"
  stop_server
  du -sb "$S7_DATA/real/db" | tee -a "$log"
}

step syn-writes "$here/run.sh" writes
step syn-cache "$here/run.sh" cache
semantics() {
  stop_server
  (cd "$here" && MUSTER_REQUIRE_SURREAL=1 CARGO_BUILD_JOBS=4 cargo test --release --test semantics -- --nocapture) 2>&1 | tail -20 | tee "$here/results/semantics-test.txt" | tee -a "$log"
  grep -q "test result: ok" "$here/results/semantics-test.txt"
}

step index-sizes index_sizes
step semantics semantics
step real-load real_load
step real-checks "$here/run.sh" checks real
step real-bench "$here/run.sh" bench real
for a in 0 A75 A30 At2 B75-200; do
  step "realhand-$a" "$s7" bench real:hand "$a" warm
done
stop_server
say "sequence done"
