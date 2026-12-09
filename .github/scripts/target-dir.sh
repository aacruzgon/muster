#!/usr/bin/env bash
# Points cargo at a build folder keyed by the toolchain and Cargo.lock, inside the runner's own
# target directory, and deletes the folders no recent job used. Every job that builds runs it as
# a step after checkout and `rustup toolchain install` (ci.yml, nightly.yml):
#
#   .github/scripts/target-dir.sh
#
# Each runner keeps one target directory (CARGO_TARGET_DIR, ~muster-ci/target[-N], set in its
# systemd unit by setup-runner.sh) between jobs, so unchanged crates stay built. Cargo never
# deletes what it built for an older toolchain or an older Cargo.lock, so without this the
# directory grows until the pre-job hook deletes it at 40 GiB (job-started.sh). One directory
# per runner serves every branch, so wiping it whenever the stamp changes would rebuild from
# scratch each time jobs alternate between main and a branch with another Cargo.lock (a
# Dependabot bump, a long-lived branch). Instead each stamp gets its own folder,
# $CARGO_TARGET_DIR/<stamp>, exported to the job's later steps through GITHUB_ENV, and the
# KEEP folders used most recently are kept:
#
#   KEEP=3: main's current stamp, one other Cargo.lock in flight (a Dependabot or long-lived
#   branch), and the outgoing stamp while a toolchain or lock change reaches every branch. A
#   cold `check` leaves about 10 to 13 GiB, so three stay under the hook's 40 GiB, which
#   remains the backstop for everything in the directory.
#
# The stamp is the first 16 hex digits of the SHA-256 of `rustc -vV` (the version, its commit
# and the host) and Cargo.lock's SHA-256. A folder's .stamp file holds what was hashed, and its
# modification time is when a job last used the folder. Anything else at the top of the
# runner's target directory (a build from before the stamps) is deleted. Each folder, and the
# runner's target directory itself, gets the CACHEDIR.TAG that cargo writes only into a target
# directory it creates, so backup tools skip them and the hook recognises the directory.
#
# On a runner with no CARGO_TARGET_DIR (GitHub-hosted, vars.CI_RUNS_ON), it does nothing.
set -euo pipefail

KEEP=3

base="${CARGO_TARGET_DIR:-}"
if [[ -z "$base" ]]; then
  echo "CARGO_TARGET_DIR isn't set (not one of the PC's runners): cargo's own target/ is used"
  exit 0
fi
# Only a runner's own target directory: the same rule as job-started.sh's prune, so a mistake in
# the runner's environment can't make this delete anything else.
if [[ "$(dirname "$base")" != "${HOME:?}" || -L "$base" ]] \
  || [[ ! "$(basename "$base")" =~ ^target(-[0-9]+)?$ ]]; then
  echo "::error::CARGO_TARGET_DIR ($base) isn't a runner's target directory (~/target or ~/target-N)"
  exit 1
fi
[[ -f Cargo.lock ]] || { echo "::error::no Cargo.lock in $(pwd)"; exit 1; }

cachedir_tag() {
  printf '%s\n' 'Signature: 8a477f597d28d172789f06886806bc55' \
    '# This file is a cache directory tag created by cargo.' \
    '# For information about cache directory tags see https://bford.info/cachedir/' \
    > "$1/CACHEDIR.TAG"
}
is_stamp() { [[ "$1" =~ ^[0-9a-f]{16}$ ]]; }

stamp_text="$(rustc -vV; sha256sum Cargo.lock)"
stamp="$(printf '%s\n' "$stamp_text" | sha256sum | cut -c1-16)"
dir="$base/$stamp"
state="reused"
if [[ ! -d "$dir" ]]; then state="new"; fi
mkdir -p "$dir"
cachedir_tag "$base"
cachedir_tag "$dir"
printf '%s\n' "$stamp_text" > "$dir/.stamp" # rewritten every time: its mtime is the last use

removed=()
remove() {
  local started=$SECONDS
  rm -rf --one-file-system -- "$1"
  removed+=("$(basename "$1") ($((SECONDS - started)) s)")
}
# A build from before the stamps, or anything else that isn't a stamp folder.
shopt -s dotglob nullglob
for entry in "$base"/*; do
  name="$(basename "$entry")"
  if [[ "$name" == CACHEDIR.TAG ]]; then continue; fi
  if is_stamp "$name" && [[ -d "$entry" && ! -L "$entry" ]]; then continue; fi
  remove "$entry"
done
# Stamp folders past the KEEP most recently used. This job's folder was just touched, so it is
# always among them.
kept=0
while read -r _ folder; do
  kept=$((kept + 1))
  if ((kept > KEEP)); then remove "$folder"; fi
done < <(for folder in "$base"/*/; do
  folder="${folder%/}"
  is_stamp "$(basename "$folder")" || continue
  printf '%s %s\n' "$(stat -c %Y "$folder/.stamp" 2> /dev/null || echo 0)" "$folder"
done | sort -rn)

echo "CARGO_TARGET_DIR=$dir" >> "${GITHUB_ENV:?}"
echo "Build folder: $dir ($state; $(rustc -V), Cargo.lock $(sha256sum Cargo.lock | cut -c1-12))"
if ((${#removed[@]} > 0)); then echo "Deleted: ${removed[*]}"; fi
