#!/usr/bin/env bash
# Installs the pinned tools a CI job needs, on Linux x64 or macOS arm64:
#
#   install-tools.sh TOOL...     TOOL: surreal, age, nextest, rex
#
# Each tool is one release asset, checked against the SHA-256 written here before anything is
# unpacked, and only the binaries the tests run are used, from a folder in RUNNER_TEMP. The
# checksums of SurrealDB, age and nextest are GitHub's asset digests, and Rex's Linux one is its
# package index's; each was confirmed by downloading and hashing the file. Upstream publishes no
# SHA-256 of Rex's macOS image: that one was computed from a download whose code signature verified.
#
# For the steps after it, the script writes to GITHUB_ENV and GITHUB_PATH where the tools are, and
# the MUSTER_REQUIRE_* variables that make a test fail, not skip, without them.
#
# A new version changes the version and both checksums here. SurrealDB's changes with
# PINNED_VERSION in muster-testkit's surreal.rs, and age's with AGE_VERSION in deploy/install-pc.sh;
# test_install_tools.py checks both. macOS's own Bash is 3.2, so nothing here needs a newer one.
set -euo pipefail

usage() { echo "usage: install-tools.sh surreal|age|nextest|rex..." >&2; exit 2; }
(( $# > 0 )) || usage
for tool in "$@"; do
  case "$tool" in surreal | age | nextest | rex) ;; *) usage ;; esac
done
: "${GITHUB_ENV:?}" "${GITHUB_PATH:?}"
root="${RUNNER_TEMP:?}/muster-tools"

platform="$(uname -s)-$(uname -m)"
case "$platform" in
  Linux-x86_64 | Darwin-arm64) ;;
  *) echo "install-tools: no pinned tools for $platform" >&2; exit 1 ;;
esac

pick() { if [[ "$platform" == Linux-x86_64 ]]; then echo "$1"; else echo "$2"; fi; }

# download TOOL FILE URL SHA256: an empty folder for TOOL, with the checked asset in it as FILE.
download() {
  local dir="${root:?}/${1:?}" file="${2:?}" url="$3" want="$4" got
  case "$dir" in
    */../* | */..) echo "install-tools: $dir is outside $root" >&2; exit 1 ;;
    "$root"/?*) ;;
    *) echo "install-tools: $dir is outside $root" >&2; exit 1 ;;
  esac
  rm -rf "${dir:?}"
  mkdir -p "$dir"
  curl -fsSL --retry 5 --retry-all-errors -o "$dir/$file" "$url"
  got="$(sha256sum "$dir/$file")"
  got="${got%% *}"
  if [[ "$got" != "$want" ]]; then
    rm -f "${dir:?}/${file:?}"
    echo "install-tools: $url has the SHA-256 $got, not the pinned $want" >&2
    exit 1
  fi
}

# For the tests that need a real server (the testkit's throwaway SurrealDB, docs/testing.md), on
# the release of ADR 0001.
install_surreal() {
  local version=4.0.1 dir="$root/surreal"
  download surreal surreal.tgz \
    "https://github.com/surrealdb/surrealdb/releases/download/v$version/surreal-v$version.$(pick linux-amd64 darwin-arm64).tgz" \
    "$(pick 9d9d26313bf3f1aeffd066def9493932c79053fc9bca8f1b39f83d511f65577d \
      82ef9da958ccccbf13a7d8574208dbeec2ebf4f8732a510246c8d73ef6e3947d)"
  tar -xzf "$dir/surreal.tgz" -C "$dir" --no-same-owner surreal
  "$dir/surreal" version
  echo "MUSTER_SURREAL_BIN=$dir/surreal" >> "$GITHUB_ENV"
  echo "MUSTER_REQUIRE_SURREAL=1" >> "$GITHUB_ENV"
}

# For the backup jobs' tests. Backups use post-quantum keys (age1pq1...): age supports them from
# 1.3.0, and age-keygen makes them by default from 1.4.0.
install_age() {
  local version=1.4.0 dir="$root/age"
  download age age.tar.gz \
    "https://github.com/FiloSottile/age/releases/download/v$version/age-v$version-$(pick linux-amd64 darwin-arm64).tar.gz" \
    "$(pick 63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd \
      4df1e454ac5385da12332df159e74c1c834cd59aac80dc084d0dcac3a9ce4876)"
  tar -xzf "$dir/age.tar.gz" -C "$dir" --no-same-owner --strip-components=1 age/age age/age-keygen
  "$dir/age" --version
  {
    echo "MUSTER_AGE_BIN=$dir/age"
    echo "MUSTER_AGE_KEYGEN_BIN=$dir/age-keygen"
    echo "MUSTER_REQUIRE_AGE=1"
  } >> "$GITHUB_ENV"
}

install_nextest() {
  local version=0.9.152 dir="$root/nextest"
  download nextest cargo-nextest.tar.gz \
    "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$version/cargo-nextest-$version-$(pick x86_64-unknown-linux-gnu universal-apple-darwin).tar.gz" \
    "$(pick d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a \
      2fadf57df4243e691f088ee3bff4f4ab9af16da0c95a1db84b5cb1685e098a76)"
  tar -xzf "$dir/cargo-nextest.tar.gz" -C "$dir" --no-same-owner cargo-nextest
  "$dir/cargo-nextest" nextest --version
  echo "$dir" >> "$GITHUB_PATH"
}

# The Rex CLI, whose embedded Lua runs the tests of tools/rex-agent/rex/agents.lua. The package is
# unpacked, not installed, so no service starts: on Linux the Debian package, and on macOS the
# app's disk image, whose Rex 1.0.2 (build 2522) holds the CLI 1.0.1.
install_rex() {
  local version=1.0.1 dir="$root/rex" bin copied=0
  if [[ "$platform" == Linux-x86_64 ]]; then
    download rex rex.deb \
      "https://pkgs.superlogical.com/rex/apt/pool/main/r/rex/rex_${version}_amd64.deb" \
      184bdd3c16baac8f9aa5b9624b129962ad3e9e6b717b13a6388be1ee07a13810
    dpkg-deb --extract "$dir/rex.deb" "$dir/package"
    bin="$dir/package/usr/bin"
  else
    download rex rex.dmg \
      "https://blob.superlogical.com/public/rex-app/stable-arm64/Rex-1.0.2-2522.dmg" \
      cf0828390391bf631e5b3624ac1f8e7a3936a741164aa8d5bada913a9cec36d4
    mkdir "$dir/image"
    hdiutil attach -nobrowse -readonly -noautoopen -mountpoint "$dir/image" "$dir/rex.dmg"
    ditto "$dir/image/Rex.app/Contents/Helpers/Rex Server.rex" "$dir/Rex Server.rex" || copied=$?
    hdiutil detach "$dir/image"
    (( copied == 0 )) || exit "$copied"
    bin="$dir/Rex Server.rex/Contents/MacOS"
  fi
  [[ "$("$bin/rex" version)" == "rex $version"* ]] \
    || { echo "install-tools: the Rex installed isn't $version" >&2; exit 1; }
  echo "rex $version"
  echo "$bin" >> "$GITHUB_PATH"
  echo "MUSTER_REQUIRE_LUA=1" >> "$GITHUB_ENV"
}

for tool in "$@"; do "install_$tool"; done
