#!/usr/bin/env bash
# Keeps one open issue per scheduled check (.github/workflows/nightly.yml), found by its exact
# title, so a check that fails every night adds comments to one issue instead of opening one a
# night.
#
#   report-issue.sh open    TITLE BODY_FILE   a failure: comment on the open issue, or open one
#   report-issue.sh comment TITLE BODY_FILE   the same; used where a pass doesn't close it
#   report-issue.sh close   TITLE BODY_FILE   a pass: comment on the open issue and close it
#
# It needs gh, GH_TOKEN with issues: write, and GITHUB_REPOSITORY (owner/name).
set -euo pipefail

usage() { echo "usage: report-issue.sh open|comment|close TITLE BODY_FILE" >&2; exit 2; }
(( $# == 3 )) || usage
action="$1" title="$2" body="$3"
case "$action" in open | comment | close) ;; *) usage ;; esac
[[ -f "$body" ]] || { echo "report-issue: $body is not a file" >&2; exit 2; }
repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"
retry="$(dirname "${BASH_SOURCE[0]}")/retry-network.sh"

# The search narrows by words and author; the exact title and the author decide. On a public
# repository anyone can open an issue with the title, and only the workflow's own is this script's
# to comment on and close. The oldest match wins if there are two.
number="$(TITLE="$title" "$retry" gh issue list --repo "$repo" --state open --limit 100 \
  --search "in:title author:app/github-actions $title" --json number,title,author \
  --jq '[.[] | select(.title == env.TITLE and .author.is_bot
    and .author.login == "app/github-actions") | .number] | sort | first // empty')"

if [[ -n "$number" ]]; then
  # Only retry a write if the connection failed before the request could be sent.
  "$retry" --connect-only gh issue comment "$number" --repo "$repo" --body-file "$body"
  if [[ "$action" == close ]]; then
    "$retry" --connect-only gh issue close "$number" --repo "$repo"
    echo "closed #$number: $title"
  else
    echo "commented on #$number: $title"
  fi
elif [[ "$action" != close ]]; then
  "$retry" --connect-only gh issue create --repo "$repo" --title "$title" --body-file "$body"
else
  echo "no open issue to close: $title"
fi
