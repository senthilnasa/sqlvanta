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
for size in 16 32 128 256; do
  double=$((size * 2))
  sips -z $size $size "$root/packaging/icon.png" --out "$icons/icon_${size}x${size}.png" >/dev/null
  sips -z $double $double "$root/packaging/icon.png" --out "$icons/icon_${size}x${size}@2x.png" >/dev/null
done
sips -z 512 512 "$root/packaging/icon.png" --out "$icons/icon_512x512.png" >/dev/null
iconutil -c icns "$icons" -o "$app/Contents/Resources/sqlvanta.icns"

# An ad-hoc signature: without any, Apple silicon refuses to start the app.
# There is no Apple Developer certificate, so Gatekeeper still asks once.
codesign --force --sign - "$app/Contents/MacOS/sqlvanta-cli"
codesign --force --sign - "$app"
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
