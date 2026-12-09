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
# For an accepted job it also deletes the runner's target directory if that
# has grown past a threshold (prune_target below). That never fails the job.
#
# setup-runner.sh installs a root-owned copy outside the runner directory.
# After editing this file, run setup-runner.sh again to reinstall it.
set -euo pipefail

repo="aacruzgon/muster"
allowed_workflows=(
  ".github/workflows/ci.yml"
  # Scheduled and manual runs only, checked below: a branch that adds another
  # trigger to its copy of nightly.yml is refused.
  ".github/workflows/nightly.yml"
)

# A runner's target directory (CARGO_TARGET_DIR, set in its unit) is kept
# between jobs so that unchanged crates stay built, and it grows with every
# branch and every dependency bump. Above this size, the hook deletes it
# before an accepted job starts, and that job builds from scratch.
prune_target_above_gb=40

workflow_ref="${GITHUB_WORKFLOW_REF:-}"
event="${GITHUB_EVENT_NAME:-}"
summary="repo=${GITHUB_REPOSITORY:-?} workflow=${workflow_ref:-?} event=${event:-?} actor=${GITHUB_ACTOR:-?} run=${GITHUB_RUN_ID:-?}"

reject() {
  echo "::error::The CI runner refused this job: $1"
  echo "This runner runs only ${allowed_workflows[*]}, on pull_request, push, schedule and workflow_dispatch."
  logger -t muster-ci "REJECTED ($1) $summary" || true
  exit 1
}

# Deletes the runner's target directory if it is over prune_target_above_gb
# GiB. A runner runs one job at a time and this hook runs before the job's
# first step, so nothing is using the directory now. Every failure is logged
# and the job goes on: an oversized target directory costs disk, not results.
#
# The directory is renamed, which is instant, and deleted in the background at
# the lowest CPU priority while the job starts: deleting 8.8 GiB took 7.6 s on
# the PC under load, so 40 GiB could hold the job up for a minute. Its idle I/O
# class does nothing on the PC's NVMe, whose none scheduler ignores I/O
# priorities (HOST-CI-BUDGET.md, "Disk priority"). If the runner's cleanup at
# the end of a short job stops the delete, the next job's hook deletes the
# rest. cargo never sees a half-deleted target directory.
#
# du is quick on a target directory whose metadata is cached, as it usually
# is right after the runner's last job, and takes seconds under heavy disk
# load. Measured on the PC on 2026-11-24: 0.1 s for 48 GiB in 26,146 files
# with the metadata cached, 1.2 s without, and 3.5 to 6 s for 34 GiB in
# 21,650 files while three builds were thrashing the disk. The timeout keeps a
# hook on a stalled disk from holding the job up for long.
prune_target() {
  local dir="${CARGO_TARGET_DIR:-}" size_kib
  [[ -n "$dir" && -d "$dir" ]] || return 0
  # CARGO_TARGET_DIR comes from the runner's environment; a mistake there must
  # not delete anything but a cargo target directory in the runner's home.
  if [[ -z "${HOME:-}" || "$(dirname "$dir")" != "$HOME" || -L "$dir" || ! -f "$dir/CACHEDIR.TAG" ]] \
    || [[ ! "$(basename "$dir")" =~ ^target(-[0-9]+)?$ ]]; then
    logger -t muster-ci "PRUNE SKIPPED ($dir is not a runner's target directory) $summary" || true
    return 0
  fi
  # Deletes in the background, detached from the hook's output, which the
  # runner reads until it closes.
  delete_quietly() {
    nice -n 19 ionice -t -c 3 rm -rf -- "$@" </dev/null >/dev/null 2>&1 &
    disown
  }
  # Deletes that an earlier job's cleanup stopped half way.
  local leftovers=("$dir".pruning.*)
  if [[ -e "${leftovers[0]}" ]]; then delete_quietly "${leftovers[@]}"; fi
  if ! size_kib="$(timeout 30 du -s -k -x -- "$dir" | cut -f1)" || [[ ! "$size_kib" =~ ^[0-9]+$ ]]; then
    logger -t muster-ci "PRUNE SKIPPED (du of $dir failed or took over 30 s) $summary" || true
    return 0
  fi
  (( size_kib > prune_target_above_gb * 1024 * 1024 )) || return 0
  local doomed="$dir.pruning.$$"
  if ! mv -T -- "$dir" "$doomed"; then
    logger -t muster-ci "PRUNE FAILED (could not rename $dir) $summary" || true
    return 0
  fi
  delete_quietly "$doomed"
  echo "CI runner: deleting its target directory ($(( size_kib / 1024 / 1024 )) GiB, over ${prune_target_above_gb} GiB); this job builds from scratch."
  logger -t muster-ci "PRUNED $dir ($(( size_kib / 1024 / 1024 )) GiB, over $prune_target_above_gb GiB), deleting it as $doomed $summary" || true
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
    if [[ "$workflow_path" == ".github/workflows/nightly.yml" && "$event" != schedule && "$event" != workflow_dispatch ]]; then
      reject "nightly.yml runs only on schedule and workflow_dispatch, not '$event'"
    fi
    echo "CI runner accepted: $summary"
    logger -t muster-ci "ACCEPTED $summary" || true
    prune_target || true
    exit 0
  fi
done

reject "workflow is not on the allowlist"
