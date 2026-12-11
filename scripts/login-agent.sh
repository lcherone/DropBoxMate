#!/bin/bash
# Register or remove the user-level DropBoxMate launch agent.
set -euo pipefail
label=local.dropboxmate.service
domain="gui/$(id -u)"
agent="$HOME/Library/LaunchAgents/$label.plist"
if [[ -n "${DROPBOXMATE_STATE_DIR:-}" ]]; then
    suffix="$(printf '%s' "$DROPBOXMATE_STATE_DIR" | shasum -a 256 | cut -c1-12)"
    label="$label.$suffix"
    agent="$DROPBOXMATE_STATE_DIR/$label.plist"
fi
case "${1:-}" in
    enable)
        app="$(cd "${2:?Pass the installed DropBoxMate.app path}" && pwd -P)"
        service="$app/Contents/Resources/run-at-login.sh"
        test -x "$service"
        mkdir -p "$(dirname "$agent")"
        temp="$(mktemp "$(dirname "$agent")/.dropboxmate.XXXXXX")"
        trap 'rm -f "$temp"' EXIT
        plutil -create xml1 "$temp"
        plutil -insert Label -string "$label" "$temp"
        plutil -insert ProgramArguments -array "$temp"
        plutil -insert ProgramArguments.0 -string "$service" "$temp"
        if [[ -n "${DROPBOXMATE_STATE_DIR:-}" ]]; then
            plutil -insert EnvironmentVariables -dictionary "$temp"
            plutil -insert EnvironmentVariables.DROPBOXMATE_STATE_DIR -string "$DROPBOXMATE_STATE_DIR" "$temp"
        fi
        plutil -insert RunAtLoad -bool YES "$temp"
        plutil -insert KeepAlive -bool YES "$temp"
        launchctl bootout "$domain/$label" 2>/dev/null || true
        mv -f "$temp" "$agent"
        launchctl enable "$domain/$label"
        launchctl bootstrap "$domain" "$agent"
        ;;
    disable)
        launchctl bootout "$domain/$label" 2>/dev/null || true
        rm -f "$agent"
        ;;
    status)
        launchctl print "$domain/$label"
        ;;
    *)
        printf 'Usage: %s enable /path/to/DropBoxMate.app | disable | status\n' "$0" >&2
        exit 2
        ;;
esac
