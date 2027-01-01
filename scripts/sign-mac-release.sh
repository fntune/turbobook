#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

[[ $# == 2 ]] || fail "usage: $0 staged-app.zip output.zip"
: "${APPLE_DEVELOPER_IDENTITY:?A Developer ID Application identity is required}"
: "${APPLE_CERT_P12:?A Developer ID signing certificate is required}"
[[ "$APPLE_DEVELOPER_IDENTITY" =~ ^Developer\ ID\ Application:\ .+\ \(([A-Z0-9]{10})\)$ ]] \
    || fail "APPLE_DEVELOPER_IDENTITY must be a full Developer ID Application identity"
team_id="${BASH_REMATCH[1]}"

if [[ -n "${APPLE_NOTARY_KEY:-}${APPLE_NOTARY_KEY_ID:-}${APPLE_NOTARY_ISSUER_ID:-}" ]]; then
    : "${APPLE_NOTARY_KEY:?A notarization API key is required}"
    : "${APPLE_NOTARY_KEY_ID:?A notarization API key ID is required}"
    : "${APPLE_NOTARY_ISSUER_ID:?A notarization API issuer ID is required}"
elif [[ -n "${APPLE_NOTARY_PROFILE:-}" ]]; then
    # Local or pre-provisioned self-hosted macOS machines only: requires a keychain profile
    # previously stored via `xcrun notarytool store-credentials`. Ephemeral GitHub-hosted
    # runners must authenticate with APPLE_NOTARY_KEY instead.
    :
else
    : "${APPLE_NOTARY_APPLE_ID:?An Apple ID or notarization API credentials are required (or set APPLE_NOTARY_PROFILE on a local/self-hosted machine)}"
    : "${APPLE_NOTARY_PASSWORD:?An app-specific password is required}"
    : "${APPLE_NOTARY_TEAM_ID:?An Apple Developer team ID is required}"
fi

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
input_zip="$1"
output_zip="$2"
umask 077
work="$(mktemp -d "${TMPDIR:-/tmp}/turbobook-signing.XXXXXX")"
keychain="$work/signing.keychain-db"
cleanup() {
    security delete-keychain "$keychain" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
keychain_password="$(openssl rand -base64 32)"

ditto -x -k "$input_zip" "$work/staged"
app_path="$work/staged/Turbobook.app"

cert_path="$work/developer-id.p12"
printf '%s' "$APPLE_CERT_P12" | tr -d '[:space:]' | base64 --decode > "$cert_path"
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 3600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$cert_path" \
    -P "${APPLE_CERT_P12_PASSWORD:-}" \
    -T /usr/bin/codesign -t cert -f pkcs12 -k "$keychain"
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" "$keychain"
rm -f "$cert_path"

keychains=("$keychain")
while IFS= read -r kc; do
    kc="$(printf '%s' "$kc" | sed 's/^[[:space:]]*"//; s/"[[:space:]]*$//')"
    if [[ -n "$kc" ]]; then
        keychains+=("$kc")
    fi
done < <(security list-keychains -d user)
security list-keychains -d user -s "${keychains[@]}"

CODESIGN_IDENTITY="$APPLE_DEVELOPER_IDENTITY" CODESIGN_KEYCHAIN="$keychain" \
    "$script_dir/sign-mac-app.sh" "$app_path"
security delete-keychain "$keychain"

if [[ -n "${APPLE_NOTARY_KEY:-}" ]]; then
    key_path="$work/notary-key.p8"
    printf '%s' "$APPLE_NOTARY_KEY" | tr -d '[:space:]' | base64 --decode > "$key_path"
    notary_args=(--key "$key_path" --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER_ID")
elif [[ -n "${APPLE_NOTARY_PROFILE:-}" ]]; then
    # Local or pre-provisioned self-hosted macOS machines only (not ephemeral GitHub-hosted
    # runners): expects an existing `notarytool` keychain profile on this host.
    notary_args=(--keychain-profile "$APPLE_NOTARY_PROFILE")
    if [[ -n "${APPLE_NOTARY_KEYCHAIN:-}" ]]; then
        notary_args+=(--keychain "$APPLE_NOTARY_KEYCHAIN")
    fi
else
    printf 'warning: APPLE_NOTARY_PASSWORD is passed via CLI arguments to notarytool; prefer APPLE_NOTARY_KEY (or APPLE_NOTARY_PROFILE on local/self-hosted machines).\n' >&2
    notary_args=(--apple-id "$APPLE_NOTARY_APPLE_ID" --password "$APPLE_NOTARY_PASSWORD" --team-id "$APPLE_NOTARY_TEAM_ID")
fi

submission="$work/notarize.zip"
ditto -c -k --sequesterRsrc --keepParent "$app_path" "$submission"
xcrun notarytool submit "$submission" "${notary_args[@]}" --wait --timeout 30m --output-format json \
    > "$work/notary-result.json"
cat "$work/notary-result.json"
[[ "$(plutil -extract status raw -o - "$work/notary-result.json")" == Accepted ]] \
    || fail "Apple did not accept this notarization submission"
xcrun stapler staple "$app_path"

mkdir -p "$(dirname "$output_zip")"
ditto -c -k --sequesterRsrc --keepParent "$app_path" "$work/release.zip"
"$script_dir/verify-mac-archive.sh" "$work/release.zip" "$team_id"
mv "$work/release.zip" "$output_zip"
