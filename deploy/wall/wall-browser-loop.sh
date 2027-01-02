#!/bin/sh
# Runs inside sway: keeps one chromium on the panel, on the URL in /tmp/wall/url.
set -u
while :; do
  url=$(cat /tmp/wall/url 2>/dev/null || true)
  [ -n "$url" ] || url="${WALL_URL:-}"
  /usr/local/bin/wall-client.sh "$url"
  sleep 0.5
done
