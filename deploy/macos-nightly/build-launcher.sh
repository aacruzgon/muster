#!/bin/bash
# Builds "Muster Nightly.app" (../macos-launcher), the program the LaunchAgent starts, and
# signs it.
#
#   build-launcher.sh [DIR]     # DIR defaults to ~/.local/libexec/muster-macos-nightly
#
# Run it from a checkout, on the Mac. build.sh there says how it is signed.
set -euo pipefail

SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
app="${1:-$HOME/.local/libexec/muster-macos-nightly}/Muster Nightly.app"

# -p: bash reads no $BASH_ENV and takes no functions from the environment.
exec bash "$SOURCE_DIR/../macos-launcher/build.sh" "$app" "$SOURCE_DIR/launcher-Info.plist" muster-nightly \
  '-DLAUNCHER_NAME="muster-nightly"' \
  '-DLAUNCHER_INTERPRETER="/bin/bash"' \
  '-DLAUNCHER_OPTION="-p"' \
  '-DLAUNCHER_SCRIPT=".local/libexec/muster-macos-nightly/nightly-macos.sh"'
