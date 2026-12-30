#!/usr/bin/env bash
# One job of the weekly mutation run (.github/workflows/nightly.yml, job mutants): all of
# muster-core's mutants, or one shard of muster-store's, under a wall-clock cap. Writes a Markdown
# report to the job summary and to RUNNER_TEMP/mutants-report.md, which the next job joins with the
# others' and posts on the issue.
#
# Environment: PART (core, or store-N, the Nth of the week's store shards from 0), STORE_SHARDS,
# STORE_SHARDS_A_WEEK, CAP_MINUTES; SHARD_WEEK, the week number (weeks since 1970-01-01, UTC) that
# picks the store's shards, the same for every job of a run; MEMORY_MAX, the most memory that all
# this starts may take together, as cgroup v2's memory.max takes it (no limit without it);
# RUNNER_TEMP and GITHUB_STEP_SUMMARY from the runner.
#
# Exits non-zero only when a crate couldn't be tested: a failing baseline (cargo-mutants exit 4),
# a usage or internal error. Missed mutants (2), timeouts (3) and the wall-clock cap (124) are
# results, and are reported.
set -euo pipefail

week="${SHARD_WEEK:?}"
out_root="${RUNNER_TEMP:?}/mutants"
report="$RUNNER_TEMP/mutants-report.md"
mkdir -p "$out_root"
: > "$report"
# The checkout's own build folder, where rust-cache put the dependencies. The mutated crates are
# built from cargo-mutants' copy of the tree, at another path, so cargo keeps them apart.
export CARGO_TARGET_DIR="$PWD/target"

failed=0

# A mutant can make a loop endless, and one that allocates on each turn fills the runner long
# before its test times out: two did on 2026-12-29, one at 4 GB a second, and the runners shut down
# with their reports. So this shell moves into a cgroup with a limit, which everything it starts
# inherits. At the limit the kernel kills the largest process in it, the test: the mutant is
# caught, and the run goes on. The runner's own processes are outside. Without swap, or the test
# would slow the machine down for minutes first.
cgroup=/sys/fs/cgroup/mutants
if [[ -n "${MEMORY_MAX:-}" ]]; then
  sudo mkdir -p "$cgroup"
  echo "$MEMORY_MAX" | sudo tee "$cgroup/memory.max" > /dev/null
  echo 0 | sudo tee "$cgroup/memory.swap.max" > /dev/null
  echo "$$" | sudo tee "$cgroup/cgroup.procs" > /dev/null
fi

count_lines() { if [[ -f "$1" ]]; then grep -c . "$1" || true; else echo 0; fi; }

run_crate() {
  local crate="$1" shard="$2" shards="$3" minutes="${CAP_MINUTES:?}"
  local dir="$out_root/$crate" status=0 started elapsed
  local -a cargo_args=(--cargo-arg=--locked)
  if [[ "$crate" == "muster-store" ]]; then
    # The concurrency suite includes a fixed 60-second race. Skip building and running that
    # target for every mutant. Discover the other integration targets so new tests are included.
    local test_targets target
    test_targets="$(cargo metadata --locked --no-deps --format-version=1 | jq -r '
      .packages[] | select(.name == "muster-store") | .targets[]
      | select(.kind == ["test"] and .name != "concurrency") | .name')"
    cargo_args+=(--cargo-arg=--lib)
    while IFS= read -r target; do
      if [[ -n "$target" ]]; then
        cargo_args+=("--cargo-arg=--test=$target")
      fi
    done <<< "$test_targets"
  fi
  started="$(date +%s)"
  echo "::group::cargo mutants --package $crate --shard $shard/$shards (cap $minutes min)"
  # SIGINT is how cargo-mutants is interrupted: it stops the current mutant and keeps the
  # outcomes it has written so far.
  timeout --signal=INT --kill-after=5m "${minutes}m" \
    cargo mutants --package "$crate" --all-features "${cargo_args[@]}" \
      --shard "$shard/$shards" --sharding round-robin --jobs 1 \
      --timeout-multiplier 2 --build-timeout-multiplier 3 \
      --output "$dir" || status=$?
  echo "::endgroup::"
  elapsed=$(( $(date +%s) - started ))

  local m="$dir/mutants.out" verdict
  case "$status" in
    0) verdict="every mutant tested was caught" ;;
    2) verdict="mutants survived" ;;
    3) verdict="some mutants timed out" ;;
    124 | 130) verdict="stopped at the $minutes-minute cap; the rest of the shard waits for its next turn" ;;
    4) verdict="**the baseline failed**: the crate's tests fail on main without any mutation"; failed=1 ;;
    *) verdict="**cargo-mutants exited with $status**"; failed=1 ;;
  esac
  local total=0 caught missed timeouts unviable tested seconds_per_mutant=0
  if [[ -f "$m/mutants.json" ]]; then total="$(jq length "$m/mutants.json")"; fi
  caught="$(count_lines "$m/caught.txt")"
  missed="$(count_lines "$m/missed.txt")"
  timeouts="$(count_lines "$m/timeout.txt")"
  unviable="$(count_lines "$m/unviable.txt")"
  tested=$(( caught + missed + timeouts + unviable ))
  if (( tested > 0 )); then
    seconds_per_mutant=$(( elapsed / tested ))
  fi
  {
    echo
    echo "### $crate: shard $shard of $shards ($verdict)"
    echo
    echo "| In the shard | Tested | Caught | Missed | Timed out | Unviable | Minutes | Seconds per mutant |"
    echo "| --- | --- | --- | --- | --- | --- | --- | --- |"
    echo "| $total | $tested | $caught | $missed | $timeouts | $unviable | $(( elapsed / 60 )) | $seconds_per_mutant |"
    for kind in missed timeout; do
      if [[ -s "$m/$kind.txt" ]]; then
        echo
        echo "<details><summary>$kind ($(count_lines "$m/$kind.txt"))</summary>"
        echo
        echo '```text'
        head -n 300 "$m/$kind.txt"
        echo '```'
        echo
        echo "</details>"
      fi
    done
  } >> "$report"
}

case "${PART:?}" in
  core) run_crate muster-core 0 1 ;;
  store-[0-9])
    part="${PART#store-}"
    (( part < ${STORE_SHARDS_A_WEEK:?} )) || { echo "mutants: no part $part in a week" >&2; exit 2; }
    run_crate muster-store $(( (week * STORE_SHARDS_A_WEEK + part) % ${STORE_SHARDS:?} )) "$STORE_SHARDS"
    ;;
  *) echo "mutants: PART is core or store-N, not $PART" >&2; exit 2 ;;
esac

# memory.peak counts the file cache too, which the kernel takes back at the limit: a peak near the
# limit with no process killed isn't a shortage.
if [[ -n "${MEMORY_MAX:-}" ]]; then
  {
    echo
    echo "Memory, file cache included: at most $(( $(cat "$cgroup/memory.peak") >> 20 )) MiB of $MEMORY_MAX;" \
      "processes killed at the limit: $(awk '$1 == "oom_kill" { print $2 }' "$cgroup/memory.events")."
  } >> "$report"
fi
cat "$report" >> "$GITHUB_STEP_SUMMARY"
exit "$failed"
