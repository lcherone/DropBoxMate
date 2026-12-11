#!/bin/bash
# Start the menu companion with the login service.
set -euo pipefail
contents="$(cd "$(dirname "$0")/.." && pwd -P)"
if [[ -z "${DROPBOXMATE_STATE_DIR:-}" ]]; then
    /usr/bin/open -g "$contents/Helpers/DropBoxMateMenu.app" || true
fi
exec "$contents/MacOS/dropboxmate-service"
