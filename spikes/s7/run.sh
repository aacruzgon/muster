#!/usr/bin/env bash
# S7's whole sequence for one corpus, or one step of it. Each measurement runs on a server with
# production's settings (server.sh without S7_LOAD), after the full-text indexes have caught up.
#
#   run.sh fetch                 the GitHub issues (fetch_issues.py), cached under $S7_DATA/gh
#   run.sh corpus syn|real       the corpus file and its query set
#   run.sh load syn|real         a new data directory: setup, then the bulk load (S7_LOAD=1)
#   run.sh bench syn|real        every approach: a cold pass after a restart, then a warm pass
#   run.sh checks syn|real       the research's checks
#   run.sh writes                write cost, compaction lag and the memory run (synthetic)
#   run.sh cache                 the full-text cache sizes (synthetic)
#   run.sh summary syn|real      results/<corpus>-latency.csv and -quality.csv
#   run.sh retime syn|real       every approach's timing again, cold and warm, for a quiet window
#                                (no CI jobs, no other agents): passes `qcold` and `qwarm`, the slow
#                                approaches capped at a few queries a cell; about 3 hours a corpus
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
export S7_DATA=${S7_DATA:-$HOME/muster-scratch/s7}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$S7_DATA/target}
export MUSTER_SURREAL_BIN=${MUSTER_SURREAL_BIN:-$HOME/.local/opt/surreal-4.0.1/surreal}
s7=$CARGO_TARGET_DIR/release/s7
log=$S7_DATA/run.log

say() { echo "$(date -Is) $*" | tee -a "$log"; }

restart() { # restart NAME [ENV=VALUE...]
  local name=$1
  shift
  if [[ -f $S7_DATA/server.pid ]] && kill -0 "$(cat "$S7_DATA/server.pid")" 2>/dev/null; then
    "$here/server.sh" stop | tee -a "$log"
  fi
  "$here/server.sh" start "$name" "$@" | tee -a "$log"
  # The WebSocket can answer 503 for a while after /health is up: retry.
  until "$s7" compaction >/dev/null 2>>"$log"; do sleep 5; done
  nohup "$here/sample_rss.sh" "$S7_DATA/rss-$name.txt" 10 >/dev/null 2>&1 &
}

# approach and which passes it gets: "cold warm" or "warm"
SYN_APPROACHES=(
  "A75:cold warm" "A30:cold warm" "At2:cold warm" "Af:cold:12"
  "R:warm"
  "BR75-20:warm" "BR75-40:warm" "BR75-200:warm" "BR75-1000:warm" "BR30-200:warm" "BRt2-200:warm"
  "B75-20:warm:6" "B75-200:warm:6" "B75-1000:warm:18"
  "C200:warm:3" "C1000:warm:3"
  "0:cold" "0:warm:3" "0r:warm:3"
  "D1:warm:3" "D13:warm:3" "D12:warm:6" "D123:warm:3"
)

# The realistic corpus: the same, less the variants the synthetic one already settled (B's and
# C's server time, D's parts, A within a project by a filter).
REAL_APPROACHES=(
  "A75:cold warm" "A30:cold warm" "At2:cold warm"
  "R:warm"
  "BR75-40:warm" "BR75-200:warm" "BR75-1000:warm" "BR30-200:warm" "BRt2-200:warm"
  "0:cold" "0:warm:3" "D123:warm:3"
)

# retime: approach:per-cell cap ("all" for the whole set). Quality doesn't change with load, so
# BR (B's answer for quality) isn't timed again.
RETIME=(
  "A75:all" "A30:all" "At2:all" "R:all" "Af:4"
  "0:10" "0r:6" "D1:5" "D13:5" "D12:5" "D123:5"
  "B75-20:3" "B75-200:3" "B75-1000:3"
  "C200:5" "C1000:5"
)

retime() {
  local corpus=$1
  for entry in "${RETIME[@]}"; do
    local approach=${entry%%:*} cap=${entry#*:}
    [[ $corpus == real && $approach =~ ^(Af|0r|D1|D13|D12)$|^B75|^C ]] && continue
    [[ $cap == all ]] && cap=1000
    for pass in qcold qwarm; do
      if grep -q "$corpus-$approach-$pass: done" "$log" 2>/dev/null; then
        say "skip $corpus $approach $pass: done"
        continue
      fi
      [[ $pass == qcold ]] && restart "$corpus"
      say "retime $corpus $approach $pass (cap $cap a cell)"
      S7_PER_CELL=$cap "$s7" bench "$corpus" "$approach" "$pass" 2>>"$log"
    done
  done
}

bench() {
  local corpus=$1
  local -a list
  if [[ $corpus == syn ]]; then list=("${SYN_APPROACHES[@]}"); else list=("${REAL_APPROACHES[@]}"); fi
  for entry in "${list[@]}"; do
    # approach:passes[:n], n running every n-th query only (a variant too slow for all)
    local approach=${entry%%:*} rest=${entry#*:}
    local passes=${rest%%:*} every=1
    [[ $rest == *:* ]] && every=${rest#*:}
    local last=${passes##* }
    if [[ -f $here/results/raw/$corpus-$approach-$last.csv ]] && ! grep -q "$corpus-$approach-$last: done" "$log"; then
      :
    elif [[ -f $here/results/raw/$corpus-$approach-$last.csv ]]; then
      say "skip $corpus $approach: done"
      continue
    fi
    for pass in $passes; do
      if [[ $pass == cold ]]; then
        restart "$corpus"
      fi
      say "bench $corpus $approach $pass"
      S7_LIMIT=$every "$s7" bench "$corpus" "$approach" "$pass" 2>>"$log"
    done
  done
}

case ${1:?a step} in
fetch) python3 -I "$here/fetch_issues.py" "$S7_DATA/gh" ;;
corpus)
  if [[ $2 == syn ]]; then "$s7" gen-syn; else "$s7" gen-real; fi
  "$s7" queries "$2"
  ;;
load)
  S7_LOAD=1 "$here/server.sh" start "$2"
  "$s7" setup
  "$s7" load "$2" 4
  "$s7" compaction >/dev/null
  "$here/server.sh" stop
  du -sb "$S7_DATA/$2/db" | tee -a "$log"
  ;;
bench) bench "$2" ;;
retime) retime "$2" ;;
checks)
  restart "$2"
  "$s7" checks "$2"
  ;;
writes)
  restart syn
  "$s7" writes 200 2>>"$log"
  "$s7" compaction >/dev/null
  "$s7" lag 2000 2>>"$log"
  rm -f "$S7_DATA/rss-syn.txt"
  restart syn
  say "memory run"
  "$s7" memory 35 2>>"$log"
  cp "$S7_DATA/rss-syn.txt" "$here/results/raw/syn-memory-rss.txt"
  ;;
cache)
  for size in 134217728 33554432 0; do
    rm -f "$S7_DATA/rss-syn.txt"
    restart syn "SURREAL_FULLTEXT_CACHE_SIZE=$size"
    for approach in A75 At2; do
      say "cache $size $approach"
      "$s7" bench syn "$approach" "cache$size" 2>>"$log"
    done
    "$s7" bench syn 0 "cache$size" project 2>>"$log"
    cp "$S7_DATA/rss-syn.txt" "$here/results/raw/syn-cache$size-rss.txt"
  done
  ;;
summary) python3 -I "$here/summarize.py" "$2" ;;
*) echo "unknown step $1" >&2; exit 2 ;;
esac
