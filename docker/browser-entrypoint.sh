#!/bin/bash
# Start a private X display, then hand over to sonde. Headful Chromium needs a
# display; Xvfb listens on a Unix socket only, inside this container.
set -euo pipefail
socket="/tmp/.X11-unix/X${DISPLAY#:}"
mkdir -p -m 1777 /tmp/.X11-unix
Xvfb "$DISPLAY" -screen 0 "${SONDE_SCREEN:-1920x1080x24}" -nolisten tcp -nolock &
for _ in {1..100}; do
  [[ -S $socket ]] && exec sonde "$@"
  sleep 0.1
done
echo "sonde-browser: Xvfb did not start on $DISPLAY" >&2
exit 1
