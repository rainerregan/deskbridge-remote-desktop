#!/bin/sh
# Wraps the DeskBridge host in DeskBridge.app: an app that is opened like
# any other and then lives in the menu bar.
#
#   scripts/make-mac-app.sh <deskbridge-host program> <folder to put the app in>
#
# Needs a Mac: it uses sips, iconutil and codesign. The app is signed
# "ad hoc" (for this Mac's eyes only), like the other programs of a release.
set -eu

host=$1
out=$2
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$(dirname "$0")/../host/Cargo.toml" | head -n 1)
app="$out/DeskBridge.app"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$host" "$app/Contents/MacOS/DeskBridge"
chmod 755 "$app/Contents/MacOS/DeskBridge"

# The program draws its own icon. sips packs each picture small.
work=$(mktemp -d)
"$host" --write-icons "$work/plain"
mkdir "$work/DeskBridge.iconset"
for picture in "$work"/plain/*.png; do
    sips -s format png "$picture" --out "$work/DeskBridge.iconset/$(basename "$picture")" > /dev/null
done
iconutil --convert icns --output "$app/Contents/Resources/DeskBridge.icns" "$work/DeskBridge.iconset"
rm -rf "$work"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>DeskBridge</string>
    <key>CFBundleDisplayName</key>
    <string>DeskBridge</string>
    <key>CFBundleIdentifier</key>
    <string>app.deskbridge.DeskBridge</string>
    <key>CFBundleExecutable</key>
    <string>DeskBridge</string>
    <key>CFBundleIconFile</key>
    <string>DeskBridge</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <!-- In the menu bar only: no Dock icon, no menus of its own. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>DeskBridge answers viewers on your network that are looking for this Mac.</string>
</dict>
</plist>
PLIST

plutil -lint "$app/Contents/Info.plist" > /dev/null
codesign --force --sign - "$app"
codesign --verify --strict "$app"
echo "made $app (version $version)"
