#!/usr/bin/env bash
set -euo pipefail
: "${APPLE_TEAM_ID:?Set the Apple Developer team ID}"
archive="${1:?Pass a Turbobook archive}"
info="$archive/Info.plist"
[[ "$(plutil -extract ApplicationProperties.Team raw "$info")" == "$APPLE_TEAM_ID" ]] || {
  echo "Archive belongs to another signing team" >&2
  exit 1
}
[[ "$(plutil -extract ApplicationProperties.CFBundleIdentifier raw "$info")" == com.fntune.turbobook ]] || {
  echo "Unexpected app identifier" >&2
  exit 1
}
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
app="$archive/Products/Applications/Turbobook.app"
codesign --verify --deep --strict "$app"
for binary in "$app" "$app/Contents/Helpers/"{turbobook,python3.13}; do
  codesign -d --entitlements - --xml "$binary" > "$stage/signed.plist"
  plutil -lint "$stage/signed.plist"
  [[ "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.app-sandbox' "$stage/signed.plist")" == true ]]
  if [[ "$binary" == "$app" ]]; then
    [[ "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.files.bookmarks.app-scope' "$stage/signed.plist")" == true ]]
  else
    [[ "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.inherit' "$stage/signed.plist")" == true ]]
  fi
done
plutil -lint "$app/Contents/Resources/PrivacyInfo.xcprivacy"
