#!/usr/bin/env bash
# A local export cannot create profiles or upload a build.
set -euo pipefail
if [[ $# -ne 1 && ( $# -ne 2 || "$2" != --upload ) ]]; then
  echo "Usage: scripts/export-mac-store.sh ARCHIVE.xcarchive [--upload]" >&2
  exit 2
fi
: "${APPLE_TEAM_ID:?Set the Apple Developer team ID}"
archive="$(cd "$1" && pwd -P)"
"$(dirname "$0")/../desktop/store/verify.sh" "$archive"
out="$(mktemp -d "${archive%.xcarchive}-distribution.XXXXXXXX")"
options="$out/ExportOptions.plist"
destination="export"
if [[ "${2:-}" == --upload ]]; then
  destination=upload
  set -- -allowProvisioningUpdates
else
  set --
fi
plutil -create xml1 "$options"
plutil -insert method -string app-store-connect "$options"
plutil -insert destination -string "$destination" "$options"
plutil -insert signingStyle -string automatic "$options"
plutil -insert teamID -string "$APPLE_TEAM_ID" "$options"
plutil -insert manageAppVersionAndBuildNumber -bool false "$options"
plutil -insert testFlightInternalTestingOnly -bool false "$options"
echo "Distribution records: $out"
xcodebuild -exportArchive -archivePath "$archive" -exportPath "$out" \
  -exportOptionsPlist "$options" "$@"
if [[ "$destination" == export ]]; then
  pkgutil --check-signature "$out/Turbobook.pkg"
fi
