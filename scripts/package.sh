#!/bin/bash
# Build an installable macOS application and disk image.
set -euo pipefail
cd "$(dirname "$0")/.."
profile="${DROPBOXMATE_PROFILE:-release}"
cargo build --locked --profile "$profile" --bin dropboxmate-service --bin dropboxmate-cli
if [[ "$profile" == dev ]]; then profile=debug; fi
app="$PWD/dist/DropBoxMate.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
swiftc -parse-as-library -module-cache-path "$PWD/target/swift-module-cache" -O -target "$(uname -m)-apple-macos13.0" platform/Design.swift platform/Desktop.swift platform/RecoveryHistory.swift -o "$app/Contents/MacOS/DropBoxMate"
install -m 755 "target/$profile/dropboxmate-service" "$app/Contents/MacOS/dropboxmate-service"
install -m 755 "target/$profile/dropboxmate-cli" "$app/Contents/MacOS/dropboxmate-cli"
install -m 644 scripts/Info.plist "$app/Contents/Info.plist"
swiftc -parse-as-library -module-cache-path "$PWD/target/swift-module-cache" -O -target "$(uname -m)-apple-macos13.0" platform/Design.swift platform/AppIcon.swift -o target/dropboxmate-icon
target/dropboxmate-icon "$PWD/target/DropBoxMate.iconset"
iconutil -c icns "$PWD/target/DropBoxMate.iconset" -o "$app/Contents/Resources/DropBoxMate.icns"
install -m 755 scripts/login-agent.sh scripts/run-at-login.sh "$app/Contents/Resources/"
helper="$app/Contents/Helpers/DropBoxMateMenu.app"
mkdir -p "$helper/Contents/MacOS"
swiftc -module-cache-path "$PWD/target/swift-module-cache" -O -target "$(uname -m)-apple-macos13.0" platform/MenuBar.swift -o "$helper/Contents/MacOS/DropBoxMateMenu"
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
    hdiutil verify "$PWD/dist/DropBoxMate.dmg"
fi
