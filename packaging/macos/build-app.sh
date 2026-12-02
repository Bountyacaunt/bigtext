#!/usr/bin/env bash
# Builds BigText.app from release binaries and zips it: build-app.sh VERSION BIN_DIR OUT.zip
# (macOS only: uses sips, iconutil, codesign and ditto). The app gets an ad-hoc signature, not
# a Developer ID one, and is not notarized.
set -euo pipefail
version="$1"
bin="$2"
mkdir -p "$(dirname "$3")"
out="$(cd "$(dirname "$3")" && pwd)/$(basename "$3")"
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
app="$work/BigText.app"

mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin/bigtext" "$bin/bigtext-cli" "$app/Contents/MacOS/"
sed "s/@VERSION@/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"

# The icon, from the 256 px PNG.
png="$here/../../assets/icon-256.png"
iconset="$work/bigtext.iconset"
mkdir "$iconset"
for s in 16 32 128 256; do
    sips -z "$s" "$s" "$png" --out "$iconset/icon_${s}x${s}.png" > /dev/null
    d=$((s * 2))
    sips -z "$d" "$d" "$png" --out "$iconset/icon_${s}x${s}@2x.png" > /dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/bigtext.icns"

# An ad-hoc signature over the whole bundle. The linker signs each arm64 binary on its own,
# but that seals neither Info.plist nor the resources, and a quarantined app with such a
# signature is "damaged and can't be opened" (Move to Trash, nothing else). Sealed, macOS says
# it could not verify the app, and Privacy & Security offers Open Anyway. The helper first:
# the bundle's signature covers it.
codesign --force --sign - --timestamp=none "$app/Contents/MacOS/bigtext-cli"
codesign --force --sign - --timestamp=none "$app"

rm -f "$out"
(cd "$work" && ditto -c -k --keepParent BigText.app "$out")

# What a download unpacks must still carry the whole signature.
check="$work/check"
mkdir "$check"
ditto -x -k "$out" "$check"
codesign --verify --deep --strict --verbose=2 "$check/BigText.app"
