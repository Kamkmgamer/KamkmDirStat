#!/bin/sh
# Makes the macOS installers from a built, signed KamkmDirStat.app:
#   KamkmDirStat-macos-universal.pkg  an Installer wizard that puts the app in /Applications
#   KamkmDirStat-macos-universal.dmg  a disk image to drag the app to Applications
#
# Usage: packaging/macos/make-installers.sh path/to/KamkmDirStat.app VERSION [OUTPUT_DIR]
set -eu

app=$1
version=$2
out=${3:-.}
here=$(cd "$(dirname "$0")" && pwd)
id=io.github.kamkmgamer.kamkmdirstat
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir -p "$out"

# Installer wizard. The app is not relocatable, so Installer always puts it in /Applications
# instead of updating a copy it finds elsewhere.
mkdir -p "$work/root"
ditto "$app" "$work/root/KamkmDirStat.app"
pkgbuild --analyze --root "$work/root" "$work/components.plist"
/usr/libexec/PlistBuddy -c "Set :0:BundleIsRelocatable false" "$work/components.plist"
pkgbuild --root "$work/root" --component-plist "$work/components.plist" \
	--identifier "$id" --version "$version" --install-location /Applications \
	"$work/KamkmDirStat-app.pkg"
sed "s/@VERSION@/$version/g" "$here/installer/distribution.xml" > "$work/distribution.xml"
productbuild --distribution "$work/distribution.xml" --resources "$here/installer" \
	--package-path "$work" "$out/KamkmDirStat-macos-universal.pkg"

# Disk image with a shortcut to Applications beside the app.
mkdir -p "$work/dmg"
ditto "$app" "$work/dmg/KamkmDirStat.app"
ln -s /Applications "$work/dmg/Applications"
hdiutil create -volname KamkmDirStat -srcfolder "$work/dmg" -fs HFS+ -format UDZO -ov \
	"$out/KamkmDirStat-macos-universal.dmg"
