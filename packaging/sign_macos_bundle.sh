#!/usr/bin/env bash
# @author kongweiguang
# Explicit manual release entry: sign the full app inside-out in order, notarize and read back before rebuilding the DMG/updater archive.
# This script does not import certificates or create Secrets; callers must prepare an isolated keychain and notarytool profile first.
set -euo pipefail

if [[ $# != 1 || "$1" != *.app || ! -d "$1/Contents/MacOS" ]]; then
  echo 'usage: sign_macos_bundle.sh /absolute/path/Kerminal.app' >&2
  exit 2
fi
: "${APPLE_SIGNING_IDENTITY:?Set the Developer ID Application identity}"
: "${APPLE_NOTARY_PROFILE:?Set the preconfigured notarytool keychain profile}"
bundle="$1"
for name in kerminal-plugin kerminal-mcp kerminal; do
  executable="$bundle/Contents/MacOS/$name"
  [[ -f "$executable" && ! -L "$executable" ]] || { echo "Missing bundle executable: $name" >&2; exit 1; }
  codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$executable"
  codesign --verify --strict --verbose=2 "$executable"
done
# Sign any additional Mach-O binaries inside Contents/Resources explicitly instead of relying on --deep discovery.
while IFS= read -r -d '' executable; do
  if file "$executable" | grep -q 'Mach-O'; then
    codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$executable"
  fi
done < <(find "$bundle/Contents/Resources" -type f -print0)
codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$bundle"
codesign --verify --deep --strict --verbose=2 "$bundle"
archive="$(mktemp -d)/Kerminal-notary.zip"
trap 'rm -f "$archive"; rmdir "$(dirname "$archive")"' EXIT
ditto -c -k --keepParent "$bundle" "$archive"
xcrun notarytool submit "$archive" --keychain-profile "$APPLE_NOTARY_PROFILE" --wait
xcrun stapler staple "$bundle"
xcrun stapler validate "$bundle"
spctl --assess --type execute --verbose=2 "$bundle"
