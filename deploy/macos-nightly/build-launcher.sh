#!/bin/bash
# Builds "Muster Nightly.app" (launcher.c), the program the LaunchAgent starts, and signs it.
#
#   build-launcher.sh [DIR]     # DIR defaults to ~/.local/libexec/muster-macos-nightly
#
# Run it from a checkout, on the Mac. macOS ties the disk permission to the signature: with a
# signing certificate in the keychain it survives a rebuild; signed ad hoc ("-"), a rebuild
# that changes the binary has to be allowed again. MUSTER_SIGN_IDENTITY picks the identity.
set -euo pipefail

SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
app="${1:-$HOME/.local/libexec/muster-macos-nightly}/Muster Nightly.app"

identity="${MUSTER_SIGN_IDENTITY:-}"
if [[ -z "$identity" ]]; then
  identities="$(security find-identity -v -p codesigning)"
  for kind in "Developer ID Application" "Apple Development"; do
    identity="$(awk -v kind="\"$kind:" 'index($0, kind) { print $2; exit }' <<< "$identities")"
    if [[ -n "$identity" ]]; then break; fi
  done
  identity="${identity:--}"
fi

rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp "$SOURCE_DIR/launcher-Info.plist" "$app/Contents/Info.plist"
clang -O2 -Wall -Wextra -Werror -o "$app/Contents/MacOS/muster-nightly" "$SOURCE_DIR/launcher.c"
# The hardened runtime: nothing can be injected into the program that holds the permission.
codesign --force --sign "$identity" --options runtime --timestamp=none "$app"
codesign --verify --strict "$app"

if [[ "$identity" == - ]]; then
  echo "built $app, signed ad hoc: after a change to it, allow it on the disk again"
else
  echo "built $app, signed with the keychain identity $identity"
fi
