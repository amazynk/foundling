#!/bin/sh
# Import the distribution certificate only for the packaging step on a GitHub runner.
# --check validates the configuration without touching the keychain.
set -eu

fail() {
    echo "::error::$1" >&2
    exit 1
}

identity=${APPLE_SIGN_APP_IDENTITY:-${APPLE_SIGNING_IDENTITY:-}}
cert=${APPLE_CERT_P12_BASE64:-}
password=${APPLE_CERT_PASSWORD:-}
apple=${APPLE_ID:-}
team=${APPLE_TEAM_ID:-}
app_password=${APPLE_APP_PASSWORD:-}
api_key=${APPLE_API_KEY_P8_BASE64:-}
key_id=${APPLE_API_KEY_ID:-}
issuer=${APPLE_API_ISSUER:-}
if [ -z "$identity$cert$password$apple$team$app_password$api_key$key_id$issuer" ]; then
    [ "${GITHUB_EVENT_NAME:-}" = workflow_dispatch ] && [ "${REQUIRE_SIGNED_MAC:-}" != true ] ||
        fail "A Mac release needs Developer ID and notarization credentials."
    echo "::warning::No Apple secrets configured. Building a local test image with an ad hoc signature."
    [ "${1:-}" != --check ] || exit 0
    exec sh packaging/macos/build-app.sh --package-only
fi

[ -n "$cert" ] && [ -n "$password" ] && [ -n "$identity" ] ||
    fail "Set APPLE_CERT_P12_BASE64, APPLE_CERT_PASSWORD and APPLE_SIGN_APP_IDENTITY."
if [ -n "$api_key$key_id$issuer" ]; then
    [ -n "$api_key" ] && [ -n "$key_id" ] && [ -n "$issuer" ] ||
        fail "Set all three Apple API key secrets or remove them to use an Apple ID."
    export FOUNDLING_NOTARY_KEY_ID="$key_id" FOUNDLING_NOTARY_ISSUER_ID="$issuer" FOUNDLING_NOTARY_KEY_P8_BASE64="$api_key"
else
    [ -n "$apple" ] && [ -n "$team" ] && [ -n "$app_password" ] ||
        fail "Set APPLE_ID, APPLE_TEAM_ID and APPLE_APP_PASSWORD for notarization."
    export FOUNDLING_NOTARY_APPLE_ID="$apple" FOUNDLING_MAC_TEAM_ID="$team" FOUNDLING_NOTARY_PASSWORD="$app_password"
fi
export FOUNDLING_MAC_SIGN_IDENTITY="$identity"
[ "${1:-}" != --check ] || exit 0

umask 077
tmp=$(mktemp -d "${RUNNER_TEMP:?}/foundling-sign.XXXXXXXX")
kc=$tmp/distribution.keychain-db
cleanup() {
    security delete-keychain "$kc" >/dev/null 2>&1 || true
    rm -rf "$tmp"
}
trap cleanup EXIT
kcpass=$(openssl rand -hex 32)
security create-keychain -p "$kcpass" "$kc"
security set-keychain-settings -lut 21600 "$kc"
security unlock-keychain -p "$kcpass" "$kc"
printf '%s' "$cert" | base64 -D > "$tmp/distribution.p12"
security import "$tmp/distribution.p12" -k "$kc" -P "$password" -T /usr/bin/codesign >/dev/null
rm -f "$tmp/distribution.p12"
security set-key-partition-list -S apple-tool:,apple: -s -k "$kcpass" "$kc" >/dev/null
security list-keychains -d user -s "$kc" "$HOME/Library/Keychains/login.keychain-db"
unset APPLE_CERT_P12_BASE64 APPLE_CERT_PASSWORD APPLE_APP_PASSWORD APPLE_API_KEY_P8_BASE64
umask 022
sh packaging/macos/build-app.sh --package-only
