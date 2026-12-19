#!/usr/bin/env bash
# Only the release workflow passes credentials, after the ad-hoc build and tests.
set -euo pipefail
cd "$(dirname "$0")/../.."
keys=(MACOS_CERTIFICATE_P12_BASE64 MACOS_CERTIFICATE_PASSWORD MACOS_SIGN_IDENTITY
      MACOS_NOTARY_KEY_BASE64 MACOS_NOTARY_KEY_ID MACOS_NOTARY_ISSUER)
count=0
for key in "${keys[@]}"; do
    if [[ -n "${!key:-}" ]]; then count=$((count + 1)); fi
done
if [[ $count == 0 ]]; then
    echo "::warning::No Developer ID configured. The macOS app and DMG are ad-hoc signed."
    exit 0
fi
if [[ $count != ${#keys[@]} ]]; then
    echo "::error::Incomplete macOS signing or notarization credentials." >&2
    exit 1
fi
[[ "$GITHUB_REF" == refs/heads/master && "$GITHUB_EVENT_NAME" != pull_request ]]
previous_umask=$(umask)
umask 077
work=$(mktemp -d "$RUNNER_TEMP/tiny-sign.XXXXXXXX")
chain="$work/release.keychain-db"
cleanup() {
    security delete-keychain "$chain" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
password=$(openssl rand -hex 32)
security create-keychain -p "$password" "$chain"
security set-keychain-settings -lut 3600 "$chain"
security unlock-keychain -p "$password" "$chain"
printf %s "$MACOS_CERTIFICATE_P12_BASE64" | base64 -D > "$work/id.p12"
printf %s "$MACOS_NOTARY_KEY_BASE64" | base64 -D > "$work/key.p8"
unset MACOS_CERTIFICATE_P12_BASE64 MACOS_NOTARY_KEY_BASE64
security import "$work/id.p12" -k "$chain" -P "$MACOS_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
unset MACOS_CERTIFICATE_PASSWORD
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$chain" >/dev/null
xcrun notarytool store-credentials tiny-player --keychain "$chain" \
    --key "$work/key.p8" --key-id "$MACOS_NOTARY_KEY_ID" --issuer "$MACOS_NOTARY_ISSUER"
export TINY_MACOS_KEYCHAIN="$chain" TINY_MACOS_SIGN_IDENTITY="$MACOS_SIGN_IDENTITY"
export TINY_MACOS_NOTARY_PROFILE=tiny-player
umask "$previous_umask"
source packaging/macos/env.sh
python3 -B packaging/macos/bundle.py "$CARGO_TARGET_DIR/release/tiny-player"
echo 'signature=Developer ID, notarized' >> "$GITHUB_OUTPUT"
