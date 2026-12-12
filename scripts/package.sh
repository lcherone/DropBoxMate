#!/bin/bash
# Build an installable macOS application and disk image.
set -euo pipefail

# Retry the transient resource error that macOS can report just after creating the image.
verify_disk_image() {
    local image="$1" attempt output status
    for attempt in 1 2 3; do
        if output="$(LC_ALL=C hdiutil verify "$image" 2>&1)"; then
            printf '%s\n' "$output"
            return 0
        else
            status=$?
        fi
        printf '%s\n' "$output" >&2
        if [[ "$attempt" == 3 || "${output##*$'\n'}" != "hdiutil: verify failed - Resource temporarily unavailable" ]]; then
            return "$status"
        fi
        printf 'Retrying disk image verification after %s second(s).\n' "$attempt" >&2
        sleep "$attempt"
    done
}

cd "$(dirname "$0")/.."
profile="${DROPBOXMATE_PROFILE:-release}"
architecture="$(uname -m)"
rust_target="${architecture/#arm64/aarch64}-apple-darwin"
target_directory="$(cargo metadata --locked --format-version 1 --no-deps | plutil -extract target_directory raw -o - -)"
cargo build --locked --target "$rust_target" --profile "$profile" --bin dropboxmate-service --bin dropboxmate-cli
case "$profile" in
    dev|test) profile=debug ;;
    bench) profile=release ;;
esac
rust_binaries="$target_directory/$rust_target/$profile"
app="$PWD/dist/DropBoxMate.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" target
swiftc -parse-as-library -module-cache-path "$PWD/target/swift-module-cache" -O -target "$architecture-apple-macos13.0" platform/Design.swift platform/Desktop.swift platform/RecoveryHistory.swift -o "$app/Contents/MacOS/DropBoxMate"
install -m 755 "$rust_binaries/dropboxmate-service" "$app/Contents/MacOS/dropboxmate-service"
install -m 755 "$rust_binaries/dropboxmate-cli" "$app/Contents/MacOS/dropboxmate-cli"
install -m 644 scripts/Info.plist "$app/Contents/Info.plist"
swiftc -parse-as-library -module-cache-path "$PWD/target/swift-module-cache" -O -target "$architecture-apple-macos13.0" platform/Design.swift platform/AppIcon.swift -o target/dropboxmate-icon
target/dropboxmate-icon "$PWD/target/DropBoxMate.iconset"
iconutil -c icns "$PWD/target/DropBoxMate.iconset" -o "$app/Contents/Resources/DropBoxMate.icns"
install -m 755 scripts/login-agent.sh scripts/run-at-login.sh "$app/Contents/Resources/"
helper="$app/Contents/Helpers/DropBoxMateMenu.app"
mkdir -p "$helper/Contents/MacOS"
swiftc -module-cache-path "$PWD/target/swift-module-cache" -O -target "$architecture-apple-macos13.0" platform/MenuBar.swift -o "$helper/Contents/MacOS/DropBoxMateMenu"
install -m 644 scripts/MenuInfo.plist "$helper/Contents/Info.plist"
identity="${DROPBOXMATE_SIGNING_IDENTITY:--}"
sign_options=(--force --sign "$identity")
if [[ "$identity" != - ]]; then sign_options+=(--options runtime --timestamp); fi
codesign "${sign_options[@]}" "$helper"
codesign "${sign_options[@]}" "$app/Contents/MacOS/dropboxmate-service"
codesign "${sign_options[@]}" "$app/Contents/MacOS/dropboxmate-cli"
codesign "${sign_options[@]}" "$app"
codesign --verify --strict --deep "$app"
if [[ "${1:-}" != --app-only ]]; then
    hdiutil create -ov -srcfolder "$app" -volname DropBoxMate -format UDZO "$PWD/dist/DropBoxMate.dmg"
    if [[ -n "${DROPBOXMATE_NOTARY_PROFILE:-}" ]]; then
        if [[ "$identity" == - ]]; then
            printf 'Notarisation requires a Developer ID signing identity.\n' >&2
            exit 2
        fi
        xcrun notarytool submit "$PWD/dist/DropBoxMate.dmg" --keychain-profile "$DROPBOXMATE_NOTARY_PROFILE" --wait
        xcrun stapler staple "$PWD/dist/DropBoxMate.dmg"
        xcrun stapler validate "$PWD/dist/DropBoxMate.dmg"
    fi
    verify_disk_image "$PWD/dist/DropBoxMate.dmg"
fi
