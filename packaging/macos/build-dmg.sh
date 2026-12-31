#!/usr/bin/env bash
# Build SQLvanta.app and a disk image with a link to Applications (macOS only).
# usage: build-dmg.sh <dir with sqlvanta and sqlvanta-cli> <version> <output.dmg>
set -euo pipefail
bin=$1 version=$2 out=$3
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

app="$work/dmg/SQLvanta.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin/sqlvanta" "$bin/sqlvanta-cli" "$app/Contents/MacOS/"
cp "$root/LICENSE" "$app/Contents/Resources/LICENSE.txt"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

icons="$work/sqlvanta.iconset"
mkdir -p "$icons"
draw() { # pixels, name: up to 32 pixels a simpler drawing
  local from="$root/packaging/macos/icon.png"
  [ "$1" -gt 32 ] || from="$root/packaging/macos/icon-small.png"
  sips -z "$1" "$1" "$from" --out "$icons/icon_$2.png" >/dev/null
}
for size in 16 32 128 256 512; do
  draw $size "${size}x${size}"
  draw $((size * 2)) "${size}x${size}@2x"
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/sqlvanta.icns"

# macOS 26 and later: an icon that follows light and dark mode. It needs
# Xcode 26; without it the app has the light icon only, as on older systems.
mkdir "$work/catalog"
if xcrun actool "$root/packaging/macos/sqlvanta.icon" --compile "$work/catalog" --app-icon sqlvanta \
    --platform macosx --target-device mac --minimum-deployment-target 11.0 \
    --output-partial-info-plist "$work/catalog.plist" --errors --warnings &&
    xcrun assetutil --info "$work/catalog/Assets.car" | grep -qi dark; then
  cp "$work/catalog/Assets.car" "$app/Contents/Resources/"
  plutil -insert CFBundleIconName -string sqlvanta "$app/Contents/Info.plist"
  echo "The icon follows light and dark mode"
else
  echo "::warning::No icon for dark mode on macOS: the light one is used"
fi

# With a certificate (see signing-key.sh) macOS opens the app without a
# warning. Else an ad-hoc signature: without any, Apple silicon refuses to
# start the app, and Gatekeeper still asks once.
sign=(--force --sign -)
if [ -n "${MAC_IDENTITY:-}" ]; then
  sign=(--force --timestamp --options runtime --entitlements "$root/packaging/macos/entitlements.plist" --sign "$MAC_IDENTITY")
fi
codesign "${sign[@]}" "$app/Contents/MacOS/sqlvanta-cli"
codesign "${sign[@]}" "$app"
codesign --verify --strict --verbose=2 "$app"

ln -s /Applications "$work/dmg/Applications"
rm -f "$out"
# hdiutil sometimes fails with "Resource busy" on hosted runners.
for try in 1 2 3; do
  hdiutil create -volname "SQLvanta $version" -srcfolder "$work/dmg" -fs HFS+ -format UDZO -ov "$out" && break
  [ "$try" = 3 ] && exit 1
  sleep 5
done
hdiutil verify "$out"

if [ -n "${MAC_IDENTITY:-}" ]; then
  codesign --force --timestamp --sign "$MAC_IDENTITY" "$out"
  # Apple checks the disk image; the ticket is then attached to it.
  answer=$(xcrun notarytool submit "$out" --key "$NOTARY_KEY_FILE" --key-id "$APPLE_NOTARY_KEY_ID" \
    --issuer "$APPLE_NOTARY_ISSUER" --wait --timeout 45m --output-format json) || true
  echo "$answer"
  if [ "$(plutil -extract status raw - <<< "$answer")" != Accepted ]; then
    id=$(plutil -extract id raw - <<< "$answer") &&
      xcrun notarytool log "$id" --key "$NOTARY_KEY_FILE" --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER"
    echo "::error::Apple did not accept the disk image"
    exit 1
  fi
  xcrun stapler staple "$out"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$out"
fi
