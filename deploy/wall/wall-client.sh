#!/bin/sh
set -eu
exec /usr/bin/chromium \
  --no-sandbox --disable-dev-shm-usage --kiosk \
  --disable-gpu --ozone-platform=wayland \
  --force-device-scale-factor="${WALL_SCALE:-2}" \
  --lang="${WALL_LANG:-zh-CN}" --accept-lang="${WALL_LANG:-zh-CN},zh,en" \
  --disable-translate --disable-features=Translate,TranslateUI \
  --user-data-dir=/tmp/chrome-profile \
  --hide-scrollbars \
  ${WALL_CHROME_FLAGS:-} \
  "${1:-$WALL_URL}"
