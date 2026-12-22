#!/bin/sh
# Install roddare on a Machine and run it as a service: systemd on Linux
# (`roddare.service`), launchd on macOS (`org.roddare`).
#
#   curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh \
#     | sudo sh -s -- init --name m1
#   curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh \
#     | sudo sh -s -- join 192.168.0.100:7777 --name m2
#   curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh \
#     | sudo sh -s -- uninstall
#   curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh \
#     | sh -s -- cli
#
# `cli` only installs the roddare binary into PATH; it does not install
# runtime dependencies or set up or start a service.
#
# Set RODDARE_VERSION=v0.0.1 to pin a release; the latest release is used
# otherwise. Set RODDARE_ACCESS_KEY (or pass --access-key) when joining a
# cluster whose Coordinator requires an Access key.
set -eu

REPO="longfangsong/roddare"
BIN_NAME="roddare"
BIN_DIR="${RODDARE_BIN_DIR:-/usr/local/bin}"
BIN_PATH="$BIN_DIR/$BIN_NAME"
STATE_DIR="${RODDARE_STATE_DIR:-/var/lib/roddare}"
LOG_FILE="$STATE_DIR/roddare.log"
ACCESS_KEY_FILE="${RODDARE_ACCESS_KEY_FILE:-/etc/roddare/access-key}"
VERSION="${RODDARE_VERSION:-}"
TMP_DIR=""

log() {
  printf 'roddare install: %s\n' "$*" >&2
}

warn() {
  log "warning: $*"
}

die() {
  log "error: $*"
  exit 1
}

OS="$(uname -s)"
case "$OS" in
  Linux)
    UNIT_NAME="${RODDARE_UNIT_NAME:-roddare.service}"
    UNIT_DIR="${RODDARE_SYSTEMD_DIR:-${RODDARE_UNIT_DIR:-${RODDARE_SYSTEMD_UNIT_DIR:-/etc/systemd/system}}}"
    UNIT_PATH="$UNIT_DIR/$UNIT_NAME"
    SYSTEMCTL="${RODDARE_SYSTEMCTL:-systemctl}"
    ;;
  Darwin)
    LABEL="org.roddare"
    UNIT_DIR="${RODDARE_LAUNCHD_DIR:-${RODDARE_UNIT_DIR:-/Library/LaunchDaemons}}"
    UNIT_PATH="$UNIT_DIR/$LABEL.plist"
    LAUNCHCTL="${RODDARE_LAUNCHCTL:-launchctl}"
    ;;
  *)
    die "unsupported OS '$OS' (supported: Linux, macOS)"
    ;;
 esac

usage() {
  cat <<'EOF'
Usage:
  install.sh init --name MACHINE [roddare init options]
  install.sh join COORDINATOR --name MACHINE [roddare join options]
  install.sh uninstall
  install.sh cli

Environment:
  RODDARE_VERSION      release tag to install (default: latest)
  RODDARE_ACCESS_KEY   Access key for the Keeper (required when joining)
EOF
}

cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup 0 1 2 15

if [ "$#" -eq 0 ]; then
  usage >&2
  exit 2
fi

case "$1" in
  -h|--help)
    usage
    exit 0
    ;;
  init|join|uninstall|cli)
    ACTION="$1"
    ;;
  install-cli)
    ACTION="cli"
    ;;
  *)
    usage >&2
    die "expected init, join, uninstall or cli, got '$1'"
    ;;
esac

if [ "$ACTION" != "cli" ] && [ "$(id -u)" -ne 0 ]; then
  die "must be run as root (try piping to sudo sh -s -- ...)"
fi

uninstall_service() {
  if [ "$OS" = "Darwin" ]; then
    if command -v "$LAUNCHCTL" >/dev/null 2>&1; then
      "$LAUNCHCTL" bootout "system/$LABEL" >/dev/null 2>&1 || true
      "$LAUNCHCTL" disable "system/$LABEL" >/dev/null 2>&1 || true
    fi
  else
    if command -v "$SYSTEMCTL" >/dev/null 2>&1; then
      "$SYSTEMCTL" disable --now "$UNIT_NAME" >/dev/null 2>&1 || true
    fi
  fi
  rm -f "$UNIT_PATH"
  if [ "$OS" != "Darwin" ] && command -v "$SYSTEMCTL" >/dev/null 2>&1; then
    "$SYSTEMCTL" daemon-reload >/dev/null 2>&1 || true
  fi
  # Keep the Access key: it is a credential, not part of the unit, and the
  # Coordinator's Desired state only stores its hash. Removing it would leave
  # a reinstall or upgrade unable to authenticate.
  log "removed $UNIT_PATH (kept $ACCESS_KEY_FILE)"
}

if [ "$ACTION" = "uninstall" ]; then
  uninstall_service
  exit 0
fi

# Pick out options we need to know about while still passing every argument
# through unchanged to roddare.
state_path=""
access_key_arg=""
machine_name=""
want_state=0
want_key=0
want_name=0
for arg in "$@"; do
  if [ "$want_state" = 1 ]; then
    state_path="$arg"
    want_state=0
    continue
  fi
  if [ "$want_key" = 1 ]; then
    access_key_arg="$arg"
    want_key=0
    continue
  fi
  if [ "$want_name" = 1 ]; then
    machine_name="$arg"
    want_name=0
    continue
  fi
  case "$arg" in
    --state) want_state=1 ;;
    --state=*) state_path=${arg#--state=} ;;
    --access-key) want_key=1 ;;
    --access-key=*) access_key_arg=${arg#--access-key=} ;;
    --name) want_name=1 ;;
    --name=*) machine_name=${arg#--name=} ;;
  esac
done

if [ -z "$state_path" ]; then
  state_path="$STATE_DIR/desired-state.json"
else
  case "$state_path" in
    /*) ;;
    *) state_path="$STATE_DIR/$state_path" ;;
  esac
fi

# The arguments the service re-runs, minus `--access-key`: the key belongs in
# the access-key file, not on the command line.
service_args=""
skip_next=0
for arg in "$@"; do
  if [ "$skip_next" = 1 ]; then
    skip_next=0
    continue
  fi
  case "$arg" in
    --access-key)
      skip_next=1
      continue
      ;;
    --access-key=*) continue ;;
  esac
  service_args="$service_args
$arg"
done

is_musl() {
  if [ -f /etc/alpine-release ]; then
    return 0
  fi
  if command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; then
    return 0
  fi
  for lib in /lib/ld-musl-*.so.1 /usr/lib/ld-musl-*.so.1; do
    if [ -e "$lib" ]; then
      return 0
    fi
  done
  return 1
}

arch=$(uname -m)
if [ "$OS" = "Darwin" ]; then
  case "$arch" in
    arm64) TARGET="aarch64-apple-darwin" ;;
    x86_64) TARGET="x86_64-apple-darwin" ;;
    *) die "unsupported architecture '$arch' (supported: arm64, x86_64)" ;;
  esac
else
  case "$arch" in
    x86_64|amd64)
      if is_musl; then
        TARGET="x86_64-unknown-linux-musl"
      else
        TARGET="x86_64-unknown-linux-gnu"
      fi
      ;;
    aarch64|arm64)
      TARGET="aarch64-unknown-linux-gnu"
      if is_musl; then
        warn "no aarch64 musl release is published; using $TARGET (needs glibc)"
      fi
      ;;
    *)
      die "unsupported architecture '$arch' (supported: x86_64, aarch64)"
      ;;
  esac
fi

download() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 -o "$dest" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    die "curl or wget is required to download roddare"
  fi
}

if [ -z "$VERSION" ] || [ "$VERSION" = "latest" ]; then
  VERSION=""
  if command -v curl >/dev/null 2>&1; then
    resolved=$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
      "https://github.com/$REPO/releases/latest" 2>/dev/null || true)
    case "$resolved" in
      */releases/tag/*) VERSION=${resolved##*/} ;;
    esac
    if [ -z "$VERSION" ]; then
      body=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null || true)
      VERSION=$(printf '%s\n' "$body" | \
        sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    fi
  elif command -v wget >/dev/null 2>&1; then
    body=$(wget -qO- "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null || true)
    VERSION=$(printf '%s\n' "$body" | \
      sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  else
    die "curl or wget is required to download roddare"
  fi
  [ -n "$VERSION" ] || die "could not determine the latest release; set RODDARE_VERSION=vX.Y.Z"
fi
case "$VERSION" in
  v*) ;;
  *) VERSION="v$VERSION" ;;
esac

ASSET="roddare-${VERSION}-${TARGET}"
BASE_URL="${RODDARE_RELEASE_BASE_URL:-https://github.com/$REPO/releases/download/$VERSION}"
TAR_URL="$BASE_URL/$ASSET.tar.gz"
SHA_URL="$TAR_URL.sha256"

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/roddare-install.XXXXXX") || die "could not create a temporary directory"
TAR_FILE="$TMP_DIR/$ASSET.tar.gz"
SHA_FILE="$TMP_DIR/$ASSET.tar.gz.sha256"

log "downloading roddare $VERSION for $TARGET"
if ! download "$TAR_URL" "$TAR_FILE"; then
  die "failed to download $TAR_URL"
fi
if ! download "$SHA_URL" "$SHA_FILE"; then
  die "failed to download $SHA_URL"
fi

expected=$(sed -n '1{s/[[:space:]].*//;p;}' "$SHA_FILE" | tr -d '\r')
[ -n "$expected" ] || die "checksum file $SHA_URL is empty"
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$TAR_FILE" | sed 's/[[:space:]].*//')
elif command -v shasum >/dev/null 2>&1; then
  actual=$(shasum -a 256 "$TAR_FILE" | sed 's/[[:space:]].*//')
elif command -v openssl >/dev/null 2>&1; then
  actual=$(openssl dgst -sha256 "$TAR_FILE" | sed 's/^.*= //')
else
  die "need sha256sum, shasum or openssl to verify the download"
fi
if [ "$actual" != "$expected" ]; then
  die "checksum mismatch for $ASSET.tar.gz (expected $expected, got $actual)"
fi
log "checksum verified"

install_dependencies() {
  missing=""
  for tool in runc nft ip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      missing="$missing $tool"
    fi
  done
  if [ -z "$missing" ]; then
    return 0
  fi

  packages=""
  for tool in $missing; do
    case "$tool" in
      ip) packages="$packages iproute2" ;;
      nft) packages="$packages nftables" ;;
      *) packages="$packages $tool" ;;
    esac
  done
  log "installing missing runtime dependencies:$packages"
  if command -v apt-get >/dev/null 2>&1; then
    if DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null 2>&1 \
      && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $packages >/dev/null 2>&1; then
      log "installed:$packages"
      return 0
    fi
  elif command -v apk >/dev/null 2>&1; then
    if apk add --no-cache $packages >/dev/null 2>&1; then
      log "installed:$packages"
      return 0
    fi
  elif command -v dnf >/dev/null 2>&1; then
    if dnf install -y -q $packages >/dev/null 2>&1; then
      log "installed:$packages"
      return 0
    fi
  elif command -v yum >/dev/null 2>&1; then
    if yum install -y -q $packages >/dev/null 2>&1; then
      log "installed:$packages"
      return 0
    fi
  fi
  warn "could not install runtime dependencies automatically; install them with your package manager:$packages"
}

if [ "$ACTION" != "cli" ] && [ "$OS" = "Linux" ]; then
  install_dependencies
fi

mkdir -p "$TMP_DIR/extract"
tar -xzf "$TAR_FILE" -C "$TMP_DIR/extract"
SRC_BIN="$TMP_DIR/extract/$ASSET/$BIN_NAME"
[ -f "$SRC_BIN" ] || die "archive did not contain $ASSET/$BIN_NAME"

if [ "$ACTION" = "cli" ]; then
  mkdir -p "$BIN_DIR"
else
  mkdir -p "$BIN_DIR" "$STATE_DIR" "$(dirname "$ACCESS_KEY_FILE")"
fi
NEW_BIN="$BIN_PATH.tmp.$$"
cp "$SRC_BIN" "$NEW_BIN"
chmod 0755 "$NEW_BIN"
mv "$NEW_BIN" "$BIN_PATH"
log "installed $BIN_PATH ($VERSION, $TARGET)"

if [ "$ACTION" = "cli" ]; then
  exit 0
fi

write_access_key() {
  key="$1"
  mkdir -p "$(dirname "$ACCESS_KEY_FILE")"
  (umask 077; printf 'RODDARE_ACCESS_KEY=%s\n' "$key" > "$ACCESS_KEY_FILE")
  chmod 0600 "$ACCESS_KEY_FILE"
}

ensure_access_key_file() {
  mkdir -p "$(dirname "$ACCESS_KEY_FILE")"
  if [ ! -f "$ACCESS_KEY_FILE" ]; then
    (umask 077; : > "$ACCESS_KEY_FILE")
  fi
  chmod 0600 "$ACCESS_KEY_FILE"
}

if [ "$ACTION" = "join" ]; then
  if [ -n "$access_key_arg" ]; then
    write_access_key "$access_key_arg"
  elif [ -n "${RODDARE_ACCESS_KEY:-}" ]; then
    write_access_key "$RODDARE_ACCESS_KEY"
  else
    ensure_access_key_file
    warn "no Access key supplied; pass --access-key or set RODDARE_ACCESS_KEY if the Coordinator requires one"
  fi
else
  # On a fresh init, let roddare create the Desired state and its default
  # Access key once in the foreground, capture the key (it is only printed
  # once), then stop it and let the service manager take over with the key
  # persisted in the access-key file.
  if [ ! -s "$ACCESS_KEY_FILE" ] || [ ! -f "$state_path" ]; then
    pre_log="$TMP_DIR/pre-run.log"
    (cd "$STATE_DIR" && exec "$BIN_PATH" "$@") >"$pre_log" 2>&1 &
    pre_pid=$!
    if [ -f "$state_path" ]; then
      max_tries=2
    else
      max_tries=5
    fi
    tries=0
    key=""
    while [ "$tries" -lt "$max_tries" ]; do
      key=$(sed -n "s/^Access key '[^']*': //p" "$pre_log" 2>/dev/null | head -n 1)
      if [ -n "$key" ]; then
        break
      fi
      if ! kill -0 "$pre_pid" 2>/dev/null; then
        break
      fi
      sleep 1
      tries=$((tries + 1))
    done
    if [ -z "$key" ]; then
      key=$(sed -n "s/^Access key '[^']*': //p" "$pre_log" 2>/dev/null | head -n 1)
    fi
    if kill -0 "$pre_pid" 2>/dev/null; then
      kill "$pre_pid" 2>/dev/null || true
    fi
    wait "$pre_pid" 2>/dev/null || true

    if [ -n "$key" ]; then
      write_access_key "$key"
      printf "Access key 'default': %s\n" "$key"
      printf "Access key saved to %s\n" "$ACCESS_KEY_FILE"
    else
      if [ -n "${RODDARE_ACCESS_KEY:-}" ]; then
        write_access_key "$RODDARE_ACCESS_KEY"
      else
        ensure_access_key_file
      fi
      if [ ! -s "$ACCESS_KEY_FILE" ]; then
        warn "could not read the initial Access key; check roddare's logs or set RODDARE_ACCESS_KEY"
      fi
    fi
  fi
fi

systemd_escape_arg() {
  value="$1"
  quoted=0
  case "$value" in
    ""|*[!A-Za-z0-9_@%+=:,./-]*) quoted=1 ;;
  esac
  escaped=$(printf '%s' "$value" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/%/%%/g' -e 's/\$/$$/g')
  if [ "$quoted" = 1 ]; then
    printf '"%s"' "$escaped"
  else
    printf '%s' "$escaped"
  fi
}

exec_start=$(systemd_escape_arg "$BIN_PATH")

xml_escape() {
  printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' -e 's/"/\&quot;/g' -e "s/'/\&apos;/g"
}

# launchd has no EnvironmentFile, so the Access key value goes into the plist's
# EnvironmentVariables.
access_key_value() {
  [ -s "$ACCESS_KEY_FILE" ] || return 0
  value=$(sed -n 's/^RODDARE_ACCESS_KEY=//p' "$ACCESS_KEY_FILE" | head -n 1)
  if [ -z "$value" ] && ! grep -q '=' "$ACCESS_KEY_FILE"; then
    value=$(tr -d '\r\n' < "$ACCESS_KEY_FILE")
  fi
  printf '%s' "$value"
}

if [ "$ACTION" = "init" ]; then
  description="roddare Coordinator and Keeper"
else
  description="roddare Keeper"
fi
if [ -n "$machine_name" ]; then
  description="$description for $machine_name"
fi

mkdir -p "$UNIT_DIR"
old_ifs=$IFS
IFS='
'
if [ "$OS" = "Darwin" ]; then
  key=$(access_key_value)
  {
    printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>'
    printf '%s\n' '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">'
    printf '%s\n' '<plist version="1.0">'
    printf '%s\n' '<dict>'
    printf '  <key>Label</key>\n  <string>%s</string>\n' "$LABEL"
    printf '%s\n' '  <key>UserName</key>'
    printf '%s\n' '  <string>root</string>'
    printf '  <key>WorkingDirectory</key>\n  <string>%s</string>\n' "$(xml_escape "$STATE_DIR")"
    printf '%s\n' '  <key>ProgramArguments</key>'
    printf '%s\n' '  <array>'
    printf '    <string>%s</string>\n' "$(xml_escape "$BIN_PATH")"
    for arg in $service_args; do
      printf '    <string>%s</string>\n' "$(xml_escape "$arg")"
    done
    printf '%s\n' '  </array>'
    printf '%s\n' '  <key>RunAtLoad</key>'
    printf '%s\n' '  <true/>'
    printf '%s\n' '  <key>KeepAlive</key>'
    printf '%s\n' '  <true/>'
    printf '%s\n' '  <key>ThrottleInterval</key>'
    printf '%s\n' '  <integer>2</integer>'
    printf '  <key>StandardOutPath</key>\n  <string>%s</string>\n' "$(xml_escape "$LOG_FILE")"
    printf '  <key>StandardErrorPath</key>\n  <string>%s</string>\n' "$(xml_escape "$LOG_FILE")"
    printf '%s\n' '  <key>EnvironmentVariables</key>'
    printf '%s\n' '  <dict>'
    printf '    <key>RODDARE_STATE_DIR</key>\n    <string>%s</string>\n' "$(xml_escape "$STATE_DIR")"
    if [ -n "$key" ]; then
      printf '    <key>RODDARE_ACCESS_KEY</key>\n    <string>%s</string>\n' "$(xml_escape "$key")"
    fi
    printf '%s\n' '  </dict>'
    printf '%s\n' '</dict>'
    printf '%s\n' '</plist>'
  } > "$UNIT_PATH"
  IFS=$old_ifs
  # The plist carries the Access key.
  chmod 0600 "$UNIT_PATH"
  log "installed launchd job $UNIT_PATH"
else
  description=$(printf '%s' "$description" | sed 's/%/%%/g')
  for arg in $service_args; do
    exec_start="$exec_start $(systemd_escape_arg "$arg")"
  done
  IFS=$old_ifs
  {
    printf '%s\n' '[Unit]'
    printf 'Description=%s\n' "$description"
    printf '%s\n' 'After=network-online.target'
    printf '%s\n' 'Wants=network-online.target'
    printf '\n'
    printf '%s\n' '[Service]'
    printf '%s\n' 'Type=simple'
    printf '%s\n' 'User=root'
    printf 'WorkingDirectory=%s\n' "$STATE_DIR"
    printf 'Environment=RODDARE_STATE_DIR=%s\n' "$STATE_DIR"
    printf 'EnvironmentFile=%s\n' "$ACCESS_KEY_FILE"
    printf 'ExecStart=%s\n' "$exec_start"
    printf '%s\n' 'Restart=always'
    printf '%s\n' 'RestartSec=2'
    printf '%s\n' 'StandardOutput=journal'
    printf '%s\n' 'StandardError=journal'
    printf '\n'
    printf '%s\n' '[Install]'
    printf '%s\n' 'WantedBy=multi-user.target'
  } > "$UNIT_PATH"
  log "installed systemd unit $UNIT_PATH"
fi

if [ "$OS" = "Darwin" ]; then
  if command -v "$LAUNCHCTL" >/dev/null 2>&1; then
    "$LAUNCHCTL" bootout "system/$LABEL" >/dev/null 2>&1 || true
    if ! "$LAUNCHCTL" enable "system/$LABEL" >/dev/null 2>&1; then
      warn "launchctl enable system/$LABEL failed"
    fi
    if ! "$LAUNCHCTL" bootstrap system "$UNIT_PATH" >/dev/null 2>&1; then
      warn "launchctl bootstrap system $UNIT_PATH failed; load it manually"
    fi
    log "loaded $LABEL (logs: $LOG_FILE)"
  else
    warn "launchctl not found; load $UNIT_PATH manually"
  fi
else
  if command -v "$SYSTEMCTL" >/dev/null 2>&1; then
    if ! "$SYSTEMCTL" daemon-reload >/dev/null 2>&1; then
      warn "systemctl daemon-reload failed"
    fi
    if ! "$SYSTEMCTL" enable "$UNIT_NAME" >/dev/null 2>&1; then
      warn "systemctl enable $UNIT_NAME failed; enable it manually"
    fi
    if ! "$SYSTEMCTL" restart "$UNIT_NAME" >/dev/null 2>&1; then
      warn "systemctl restart $UNIT_NAME failed; start it manually"
    fi
    log "enabled and started $UNIT_NAME (logs: journalctl -u $UNIT_NAME -f)"
  else
    warn "systemctl not found; enable and start $UNIT_NAME manually"
  fi
fi
