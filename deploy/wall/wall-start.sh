#!/bin/sh
set -eu
: "${WALL_URL:?WALL_URL required}"
# magpie picks its language from ?locale= over the stored setting, and its
# setting over navigator.language, so the language is set in the URL.
sep="?"
case "$WALL_URL" in *\?*) sep="&" ;; esac
if [ -n "${MAGPIE_WEB_KEY:-}" ]; then
  WALL_URL="${WALL_URL}${sep}k=${MAGPIE_WEB_KEY}"
  sep="&"
fi
if [ -n "${WALL_LOCALE:-}" ]; then WALL_URL="${WALL_URL}${sep}locale=${WALL_LOCALE}"; fi
export WALL_URL
export WLR_BACKENDS="${WLR_BACKENDS:-drm}"
export WLR_RENDERER="${WLR_RENDERER:-pixman}"
export WLR_RENDERER_ALLOW_SOFTWARE=1
export LIBSEAT_BACKEND=builtin
# chromium aborts with SIGTRAP when HOME is unset (the container has none).
export HOME=/tmp
export XDG_RUNTIME_DIR=/tmp/wall
mkdir -p "$XDG_RUNTIME_DIR"
chown 1000:44 "$XDG_RUNTIME_DIR"
# libseat's builtin backend opens /dev/tty0 (VT bookkeeping) and the
# compositor opens /dev/dri/card0; both are 0660 root:<group>, so the
# unprivileged process joins those groups instead of the nodes being widened.
video_gid=$(stat -c %g /dev/dri/card0)
tty_gid=$(stat -c %g /dev/tty0)
# /dev/tty0 is 0620 root:tty — the group may write but not read, and libseat
# opens it O_RDWR. Joining the group and letting it read is the smallest fix
# (0660, not open to everyone); the host's node keeps this until reboot, and
# every container start redoes it.
chmod 660 /dev/tty0 /dev/tty1 2>/dev/null || true
echo "wall: compositor=$WALL_COMPOSITOR renderer=$WLR_RENDERER url=${WALL_URL%%\?*}"
# Chromium 156 still offers to translate a page whose lang= disagrees with its
# text (magpie serves lang="en" in every language); the flag alone does not
# stop it, so the profile pref says it too.
prefs=/tmp/chrome-profile/Default/Preferences
mkdir -p /tmp/chrome-profile/Default
python3 - "$prefs" <<'PY'
import json, sys
path = sys.argv[1]
try:
    with open(path) as file:
        data = json.load(file)
except Exception:
    data = {}
data.setdefault("translate", {})["enabled"] = False
with open(path, "w") as file:
    json.dump(data, file)
PY
chown -R 1000:44 /tmp/chrome-profile
# The declared URL wins on every start; /nav only changes it until then.
printf '%s\n' "$WALL_URL" > "$XDG_RUNTIME_DIR/url"
chmod 644 "$XDG_RUNTIME_DIR/url"
/usr/local/bin/wall-control.py &
# Both compositors refuse to run as root; the uid change also clears the
# permitted capabilities, so setuid(0) fails the way cage checks for.
setpriv_cmd="setpriv --reuid=1000 --regid=$video_gid --groups $tty_gid --bounding-set=-setuid,-setgid --inh-caps=-all --ambient-caps=-all"
case "${WALL_COMPOSITOR:-sway}" in
  sway) exec $setpriv_cmd /usr/bin/sway -c /etc/wall/sway.conf ;;
  cage) exec $setpriv_cmd /usr/bin/cage -- /usr/local/bin/wall-client.sh ;;
  *) echo "unknown WALL_COMPOSITOR=${WALL_COMPOSITOR}" >&2; exit 2 ;;
esac
