#!/usr/bin/env bash
# The weekly mutation run (.github/workflows/nightly.yml, job mutants): one shard of muster-core's
# mutants, then one of muster-store's, each under a wall-clock cap. Writes a Markdown report to the
# job summary and to the step output `report`, which the next job posts on the issue.
#
# Environment: CORE_SHARDS, CORE_MINUTES, STORE_SHARDS, STORE_MINUTES; RUNNER_TEMP,
# GITHUB_OUTPUT and GITHUB_STEP_SUMMARY from the runner. SHARD_WEEK overrides the week number
# (weeks since 1970-01-01, UTC) that picks each crate's shard.
#
# Exits non-zero only when a crate couldn't be tested: a failing baseline (cargo-mutants exit 4),
# a usage or internal error. Missed mutants (2), timeouts (3) and the wall-clock cap (124) are
# results, and are reported.
set -euo pipefail

week="${SHARD_WEEK:-$(( $(date -u +%s) / 604800 ))}"
out_root="$RUNNER_TEMP/mutants"
report="$RUNNER_TEMP/mutants-report.md"
rm -rf "$out_root"
mkdir -p "$out_root"
# The build folder target-dir.sh picked, on the PC's runners. Mutated crates are built from
# cargo-mutants' copy of the tree, at another path, so cargo gives them other names than CI's
# builds of the same crates and never mixes the two (neither crate has a binary, so no executable
# a CI test runs is replaced). Elsewhere, a folder of the job's own.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$RUNNER_TEMP/mutants-target}"

failed=0
{
  echo "## Mutation testing, week $week"
  echo
  echo "Commit $(git rev-parse HEAD). Each crate's mutants are split into shards; this run tested the shard numbered by the week. A mutant listed as missed survived: no test failed when the code was changed this way."
} > "$report"

count_lines() { if [[ -f "$1" ]]; then grep -c . "$1" || true; else echo 0; fi; }

run_crate() {
  local crate="$1" shards="$2" minutes="$3"
  local shard=$(( week % shards )) dir="$out_root/$crate" status=0 started elapsed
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

run_crate muster-core "${CORE_SHARDS:?}" "${CORE_MINUTES:?}"
run_crate muster-store "${STORE_SHARDS:?}" "${STORE_MINUTES:?}"

cat "$report" >> "$GITHUB_STEP_SUMMARY"
# A job's outputs are capped at 1 MB in all; the issue comment at 65,536 characters.
{
  delimiter="MUTANTS_REPORT_$RANDOM$RANDOM"
  echo "report<<$delimiter"
  head -c 60000 "$report"
  if (( $(wc -c < "$report") > 60000 )); then
    echo
    echo "(cut at 60,000 characters: the whole report is in the run's job summary)"
  fi
  echo
  echo "$delimiter"
} >> "$GITHUB_OUTPUT"
exit "$failed"
