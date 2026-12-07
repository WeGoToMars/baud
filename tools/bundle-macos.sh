#!/bin/sh
# Wraps a built baud binary into baud.app (ad-hoc signed) so Finder launches it as an app. The bundle
# declares the vmrc:// scheme, so macOS can hand VMware Remote Console links to baud.
# Usage: tools/bundle-macos.sh path/to/baud out-dir. Needs Xcode 26+ (actool compiles assets/baud.icon).
set -eu
bin=$1
out=$2
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
app="$out/baud.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/baud"
# Assets.car carries the layered icon (dark, tinted, clear); baud.icns is the fallback.
xcrun actool assets/baud.icon --compile "$app/Contents/Resources" --app-icon baud \
  --platform macosx --minimum-deployment-target 13.0 \
  --output-partial-info-plist /dev/null >/dev/null
cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>baud</string>
	<key>CFBundleDisplayName</key><string>baud</string>
	<key>CFBundleIdentifier</key><string>io.github.wegotomars.baud</string>
	<key>CFBundleExecutable</key><string>baud</string>
	<key>CFBundleIconFile</key><string>baud</string>
	<key>CFBundleIconName</key><string>baud</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
	<key>LSMinimumSystemVersion</key><string>13.0</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>CFBundleURLTypes</key>
	<array>
		<dict>
			<key>CFBundleURLName</key><string>VMware Remote Console link</string>
			<key>CFBundleURLSchemes</key><array><string>vmrc</string></array>
			<key>CFBundleTypeRole</key><string>Viewer</string>
		</dict>
	</array>
</dict>
</plist>
EOF
codesign --force --sign - "$app"
