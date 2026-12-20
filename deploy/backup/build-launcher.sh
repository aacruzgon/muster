#!/bin/bash
# Builds "Muster Backup.app" (../macos-launcher), the program the P7 job's LaunchAgent starts,
# and signs it. It runs the installed p7-backup, as `p7-backup run`, and nothing else.
#
#   build-launcher.sh [DIR]     # DIR defaults to ~/.local/libexec/muster
#
# Run it from a checkout, on the Mac (docs/runbook.md, "Install the P7 job"). build.sh there
# says how it is signed.
set -euo pipefail

SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
app="${1:-$HOME/.local/libexec/muster}/Muster Backup.app"

# -I: python takes no PYTHON* variables and nothing from the user's site-packages.
exec bash "$SOURCE_DIR/../macos-launcher/build.sh" "$app" "$SOURCE_DIR/launcher-Info.plist" muster-p7-backup \
  '-DLAUNCHER_NAME="muster-p7-backup"' \
  '-DLAUNCHER_INTERPRETER="/usr/bin/python3"' \
  '-DLAUNCHER_OPTION="-I"' \
  '-DLAUNCHER_SCRIPT=".local/libexec/muster/p7-backup"' \
  '-DLAUNCHER_ARGUMENT="run"'
