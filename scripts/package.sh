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
dist="$PWD/dist"
published_app="$dist/DropBoxMate.app"
mkdir -p "$dist" target
lock="$dist/.package.lock"
if ! shlock -f "$lock" -p "$$"; then
    printf 'Could not lock the package output at %s\n' "$dist" >&2
    exit 1
fi
staging=

# Preserve the previous app if publishing the verified replacement fails.
cleanup_package() {
    if [[ -n "$staging" ]]; then
        if restore_previous_app; then
            rm -rf "$staging"
        else
            printf 'Package recovery files are available at %s\n' "$staging" >&2
        fi
    fi
    rm -f "$lock"
}

# Roll back a published bundle if its verified disk image is still staged.
restore_previous_app() {
    local previous="$staging/previous.app"
    local staged_app="$staging/DropBoxMate.app"
    if [[ -e "$staging/DropBoxMate.dmg" && ! -e "$staged_app" && -e "$published_app" ]]; then
        mv "$published_app" "$staged_app" || return
    fi
    if [[ ! -e "$published_app" && ! -L "$published_app" ]] &&
        [[ -e "$previous" || -L "$previous" ]]; then
        mv "$previous" "$published_app" || return
    fi
}
trap cleanup_package EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
staging="$(mktemp -d "$dist/.package.XXXXXX")"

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
app="$staging/DropBoxMate.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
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
image=
if [[ "${1:-}" != --app-only ]]; then
    if [[ -d "$dist/DropBoxMate.dmg" ]]; then
        printf 'The disk image output path is a directory: %s\n' "$dist/DropBoxMate.dmg" >&2
        exit 1
    fi
    layout="$staging/installer"
    mkdir "$layout"
    ditto "$app" "$layout/DropBoxMate.app"
    ln -s /Applications "$layout/Applications"
    image="$staging/DropBoxMate.dmg"
    hdiutil create -ov -srcfolder "$layout" -volname DropBoxMate -format UDZO "$image"
    if [[ -n "${DROPBOXMATE_NOTARY_PROFILE:-}" ]]; then
        if [[ "$identity" == - ]]; then
            printf 'Notarisation requires a Developer ID signing identity.\n' >&2
            exit 2
        fi
        xcrun notarytool submit "$image" --keychain-profile "$DROPBOXMATE_NOTARY_PROFILE" --wait
        xcrun stapler staple "$image"
        xcrun stapler validate "$image"
    fi
    verify_disk_image "$image"
fi

if [[ -e "$published_app" || -L "$published_app" ]]; then
    mv "$published_app" "$staging/previous.app"
fi
mv "$app" "$published_app"
if [[ -n "$image" ]]; then
    mv -f "$image" "$dist/DropBoxMate.dmg"
fi
