#!/usr/bin/env bash
# Pre-job hook for the CI runner (ACTIONS_RUNNER_HOOK_JOB_STARTED).
#
# GitHub runs this before every job that the runner picks up. A non-zero exit
# fails the job before any of its steps run.
#
# This hook is a tripwire, not the security boundary. This runner exists to
# run code from any branch and any pull request, and a pull request can change
# ci.yml itself. What contains a job is the sandbox that setup-runner.sh
# builds: a dedicated user with no sudo and no Docker, a network namespace of
# its own, the egress rule and the systemd limits. The hook only keeps the runner to the workflows and events it was
# set up for, and logs every job to the journal (journalctl -t muster-ci).
#
# setup-runner.sh installs a root-owned copy outside the runner directory.
# After editing this file, run setup-runner.sh again to reinstall it.
set -euo pipefail

repo="aacruzgon/muster"
allowed_workflows=(
  ".github/workflows/ci.yml"
)

workflow_ref="${GITHUB_WORKFLOW_REF:-}"
event="${GITHUB_EVENT_NAME:-}"
summary="repo=${GITHUB_REPOSITORY:-?} workflow=${workflow_ref:-?} event=${event:-?} actor=${GITHUB_ACTOR:-?} run=${GITHUB_RUN_ID:-?}"

reject() {
  echo "::error::The CI runner refused this job: $1"
  echo "This runner runs only ${allowed_workflows[*]}, on pull_request, push, schedule and workflow_dispatch."
  logger -t muster-ci "REJECTED ($1) $summary" || true
  exit 1
}

[[ "${GITHUB_REPOSITORY:-}" == "$repo" ]] || reject "wrong repository"
[[ -n "$workflow_ref" ]] || reject "GITHUB_WORKFLOW_REF is empty"
# pull_request_target and workflow_run run with a write token and secrets
# from the base branch; nothing on this runner needs them.
case "$event" in
  pull_request | push | schedule | workflow_dispatch) ;;
  *) reject "event '$event' is not allowed" ;;
esac

# GITHUB_WORKFLOW_REF is "<owner>/<repo>/<path>@<ref>", for any ref.
workflow_path="${workflow_ref#"$repo/"}"
workflow_path="${workflow_path%%@*}"
for allowed in "${allowed_workflows[@]}"; do
  if [[ "$workflow_path" == "$allowed" ]]; then
    echo "CI runner accepted: $summary"
    logger -t muster-ci "ACCEPTED $summary" || true
    exit 0
  fi
done

reject "workflow is not on the allowlist"
