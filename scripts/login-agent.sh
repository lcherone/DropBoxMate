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

# Check whether the persisted registration points to the current app.
matches_app() {
    local configured
    configured="$(plutil -extract ProgramArguments.0 raw -o - "$agent" 2>/dev/null || true)"
    [[ "$configured" == "$1" && -x "$configured" ]]
}

case "${1:-}" in
    enable)
        app="$(cd "${2:?Pass the installed DropBoxMate.app path}" && pwd -P)"
        service="$app/Contents/Resources/run-at-login.sh"
        test -x "$service"
        if [[ "${3:-}" == --keep-running ]] && matches_app "$service" &&
            launchctl print "$domain/$label" >/dev/null 2>&1; then
            launchctl enable "$domain/$label"
            exit
        fi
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
        if [[ "${2:-}" == --keep-running ]]; then
            launchctl disable "$domain/$label"
        else
            launchctl bootout "$domain/$label" 2>/dev/null || true
            rm -f "$agent"
        fi
        ;;
    status)
        launchctl print "$domain/$label"
        ;;
    check)
        if [[ ! -e "$agent" ]]; then
            printf 'disabled\n'
        else
            app="$(cd "${2:?Pass the installed DropBoxMate.app path}" && pwd -P)"
            overrides="$(launchctl print-disabled "$domain")"
            if grep -Fq "\"$label\" => disabled" <<< "$overrides" ||
                grep -Fq "\"$label\" => true" <<< "$overrides"; then
                printf 'disabled\n'
            elif matches_app "$app/Contents/Resources/run-at-login.sh" &&
                launchctl print "$domain/$label" >/dev/null 2>&1; then
                printf 'enabled\n'
            else
                printf 'repair\n'
            fi
        fi
        ;;
    *)
        printf 'Usage: %s enable /path/to/DropBoxMate.app | disable | status | check /path/to/DropBoxMate.app\n' "$0" >&2
        exit 2
        ;;
esac
