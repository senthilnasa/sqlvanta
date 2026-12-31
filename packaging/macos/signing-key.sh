#!/usr/bin/env bash
# Put the Developer ID certificate in a keychain of its own (GitHub Actions
# only) and sign the programs. Passes MAC_IDENTITY and NOTARY_KEY_FILE on to
# the next steps.
# usage: signing-key.sh <dir with sqlvanta and sqlvanta-cli>
# needs: APPLE_CERTIFICATE_P12 (base64), APPLE_CERTIFICATE_PASSWORD, APPLE_NOTARY_KEY
set -euo pipefail
umask 077
root=$(cd "$(dirname "$0")/../.." && pwd)
keychain="$RUNNER_TEMP/signing.keychain-db" password=$(openssl rand -hex 24)
printf %s "$APPLE_CERTIFICATE_P12" | base64 --decode > "$RUNNER_TEMP/certificate.p12"
printf '%s\n' "$APPLE_NOTARY_KEY" > "$RUNNER_TEMP/notary.p8"
security create-keychain -p "$password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$password" "$keychain"
security import "$RUNNER_TEMP/certificate.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
rm "$RUNNER_TEMP/certificate.p12"
security set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$keychain" >/dev/null
security list-keychains -d user -s "$keychain" login.keychain-db
identity=$(security find-identity -v -p codesigning "$keychain" | sed -n 's/.*"\(Developer ID Application: .*\)"/\1/p' | head -1)
[ -n "$identity" ] || { echo "::error::The certificate is not a valid Developer ID Application certificate"; exit 1; }
for program in sqlvanta sqlvanta-cli; do
  codesign --force --timestamp --options runtime --entitlements "$root/packaging/macos/entitlements.plist" --sign "$identity" "$1/$program"
done
{ echo "MAC_IDENTITY=$identity"; echo "NOTARY_KEY_FILE=$RUNNER_TEMP/notary.p8"; } >> "$GITHUB_ENV"
