#!/usr/bin/env bash
# Makes the repository's labels match .github/labels.tsv: creates or updates every label in the
# file and, with --prune, deletes labels that aren't in it.
#   .github/sync-labels.sh [--prune]
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
repo="aacruzgon/muster"
wanted=""  # newline-separated (macOS has Bash 3.2: no associative arrays)
while IFS=$'\t' read -r name color description; do
  [[ -z "$name" || "$name" == \#* ]] && continue
  wanted+="$name"$'\n'
  gh label create "$name" --repo "$repo" --color "$color" --description "$description" --force >/dev/null
  echo "label: $name"
done < labels.tsv
if [[ "${1:-}" == "--prune" ]]; then
  while IFS= read -r name; do
    grep -qxF -- "$name" <<<"$wanted" && continue
    gh label delete "$name" --repo "$repo" --yes >/dev/null
    echo "deleted: $name"
  done < <(gh label list --repo "$repo" --limit 500 --json name --jq '.[].name')
fi
