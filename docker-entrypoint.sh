#!/bin/sh
set -eu

if [ "$(id -u)" -eq 0 ] && [ "${RAILWAY_VOLUME_MOUNT_PATH:-}" = /app/runtime ]; then
    chown appuser:appgroup /app/runtime
    exec setpriv --reuid appuser --regid appgroup --clear-groups -- "$@"
fi

exec "$@"
