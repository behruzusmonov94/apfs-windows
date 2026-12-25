#!/bin/bash
# Checks on a Mac what try-disk.ps1 wrote. Usage: check-disk.sh /Volumes/NAME
set -euo pipefail
volume=$1
(cd "$volume/apfs-test" && shasum -a 256 --quiet -c manifest.txt)
[ -d "$volume/apfs-test/finished" ] && [ ! -e "$volume/apfs-test/delete-me" ]
found=$(find "$volume/apfs-test" -type f ! -name manifest.txt ! -name '.*' | wc -l)
[ "$found" -eq "$(wc -l < "$volume/apfs-test/manifest.txt")" ]
echo "OK: macOS reads all $((found)) files correctly"
device=$(diskutil info "$volume" | awk '/Device Node:/ {print $3}')
diskutil unmount "$device" >/dev/null
trap 'diskutil mount "$device" >/dev/null || true' EXIT
diskutil verifyVolume "$device"
