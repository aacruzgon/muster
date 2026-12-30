#!/usr/bin/env bash
# Posts the weekly mutation run's summary comment on its tracking issue
# (.github/workflows/nightly.yml, job mutants-report). Runs for every weekly run on main,
# including when mutants-week fails and mutants is skipped, or when one or more shards fail.
#
# Environment: GITHUB_SHA, RUN_URL, WEEK_RESULT (needs.mutants-week.result),
# MUTANTS_RESULT (needs.mutants.result), RUNNER_TEMP, GH_TOKEN, GITHUB_REPOSITORY.
set -euo pipefail

sha="${GITHUB_SHA:?}"
run_url="${RUN_URL:?}"
week_result="${WEEK_RESULT:?}"
mutants_result="${MUTANTS_RESULT:?}"
runner_temp="${RUNNER_TEMP:?}"

title="Weekly: surviving mutants in muster-core and muster-store"
body="$runner_temp/body.md"
scripts_dir="$(dirname "${BASH_SOURCE[0]}")"

if [[ "$week_result" != "success" ]]; then
  if [[ "$mutants_result" == "skipped" ]]; then
    overall="$week_result"
    {
      printf '## Mutation testing at %s: %s\n\n' "$sha" "$overall"
      printf "The \`mutants-week\` job ended with **%s**, so \`mutants\` was skipped and no shards ran.\n\nRun: %s\n" \
        "$week_result" "$run_url"
    } > "$body"
  else
    if [[ "$week_result" == "failure" || "$mutants_result" == "failure" ]]; then
      overall="failure"
    elif [[ "$week_result" == "cancelled" || "$mutants_result" == "cancelled" ]]; then
      overall="cancelled"
    else
      overall="$week_result"
    fi
    {
      printf '## Mutation testing at %s: %s\n\n' "$sha" "$overall"
      printf "The \`mutants-week\` job ended with **%s** and \`mutants\` ended with **%s**.\n\nRun: %s\n" \
        "$week_result" "$mutants_result" "$run_url"
    } > "$body"
  fi
elif [[ "$mutants_result" == "skipped" ]]; then
  {
    printf '## Mutation testing at %s: skipped\n\n' "$sha"
    printf "The \`mutants\` job was **skipped** after \`mutants-week\` succeeded, so no shards ran.\n\nRun: %s\n" \
      "$run_url"
  } > "$body"
else
  {
    printf '## Mutation testing at %s: %s\n\n' "$sha" "$mutants_result"
    if [[ "$mutants_result" != "success" ]]; then
      printf "The \`mutants\` job ended with **%s** (one or more shards did not succeed; see the run).\n\n" \
        "$mutants_result"
    fi
    printf 'A mutant listed as missed survived: no test failed when the code was changed this way. '
    printf 'Each job adds its part here; one that ended before it reported is missing.\n\nRun: %s\n' "$run_url"
  } > "$body"
fi

if [[ "$mutants_result" != "skipped" ]]; then
  # An issue comment holds 65,536 characters. Each job's summary has its whole report.
  found=0
  # download-artifact gives each artifact a folder, but puts a lone one straight into reports/.
  for report in "$runner_temp"/reports/mutants-report.md "$runner_temp"/reports/*/mutants-report.md; do
    [ -f "$report" ] || continue
    found=1
    if (( $(wc -c < "$body") + $(wc -c < "$report") > 60000 )); then
      printf '\n(more in the run: this comment is full)\n' >> "$body"
      break
    fi
    cat "$report" >> "$body"
  done
  if (( found == 0 )); then
    printf '\nNo shard uploaded a report.\n' >> "$body"
  fi
fi

"$scripts_dir/report-issue.sh" comment "$title" "$body"
