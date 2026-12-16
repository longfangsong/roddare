#!/usr/bin/env bash
# End-to-end test for PoC 0001: a minimal runnable cluster.
# Run by hand against a real Docker daemon; kept out of CI.
# Covers the seven scenarios listed in docs/poc/0001-minimal-cluster.md.
set -euo pipefail

BIN="${RODDARE_BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release/roddare}"
PORT=17777
COORD="http://127.0.0.1:$PORT"
WORK="$(mktemp -d)"
STATE="$WORK/desired-state.json"

pids=()
cleanup() {
  for pid in "${pids[@]:-}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  # Remove only containers this script created.
  docker ps -aq --filter "name=^/roddare-" | xargs -r docker rm -f >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

start_init() {
  "$BIN" init --name m1 --listen "127.0.0.1:$PORT" --state "$STATE" >"$WORK/init.log" 2>&1 &
  pids+=($!)
  INIT_PID=$!
}

join_machine() { # name, extra args...
  local name=$1; shift
  "$BIN" join "$COORD" --name "$name" "$@" >"$WORK/$name.log" 2>&1 &
  pids+=($!)
}

# Wait until a command succeeds, up to a timeout.
retry() { # timeout_secs description command...
  local deadline=$((SECONDS + $1)); local desc=$2; shift 2
  until "$@" >/dev/null 2>&1; do
    if (( SECONDS >= deadline )); then echo "FAIL: $desc" >&2; return 1; fi
    sleep 0.5
  done
}

# Wait until `service ls` shows a given state for a service.
# The state column may contain spaces (e.g. "restarting (last exit 137)"),
# so match against the whole line, not a single field.
wait_service_state() { # name expected_substring timeout_secs
  local name=$1 want=$2 deadline=$((SECONDS + ${3:-60})) line
  while true; do
    line=$("$BIN" --coordinator "$COORD" service ls | awk -v n="$name" '$1==n') || true
    if [[ "$line" == *"$want"* ]]; then echo "$line"; return 0; fi
    if (( SECONDS >= deadline )); then
      echo "FAIL: service $name never reached '$want' (last: ${line:-<missing>})" >&2
      return 1
    fi
    sleep 1
  done
}

# Extract a numeric field from `service ls` for a given service.
svc_field() { # name column_number
  "$BIN" --coordinator "$COORD" service ls | awk -v n="$1" -v c="$2" '$1==n{print $c}'
}

echo "=== Step 1: init m1 and join m2 ==="
start_init
sleep 1.5
join_machine m2
retry 15 "m1 visible in machine ls" \
  bash -c "$BIN --coordinator $COORD machine ls | grep -q m1"
retry 15 "m2 visible in machine ls" \
  bash -c "$BIN --coordinator $COORD machine ls | grep -q m2"
echo "PASS: both Machines joined"

echo ""
echo "=== Step 2: two Services land on different Machines ==="
"$BIN" --coordinator "$COORD" service run web1 --image nginx:alpine >/dev/null
"$BIN" --coordinator "$COORD" service run web2 --image nginx:alpine >/dev/null
wait_service_state web1 running 60 >/dev/null
wait_service_state web2 running 60 >/dev/null
m_web1=$("$BIN" --coordinator "$COORD" service ls | awk '$1=="web1"{print $5}')
m_web2=$("$BIN" --coordinator "$COORD" service ls | awk '$1=="web2"{print $5}')
if [[ "$m_web1" == "$m_web2" ]]; then
  echo "FAIL: both Services landed on $m_web1" >&2; exit 1
fi
echo "PASS: web1 on $m_web1, web2 on $m_web2"

echo ""
echo "=== Step 3: kill a container, check it is restarted ==="
docker kill roddare-web1 >/dev/null
# Wait for the restart count to reach >= 1 while running. The "restarting"
# phase may be missed entirely (heartbeats carry observed state every 3 s and
# the back-off can be shorter than one heartbeat interval), so the restart
# count is the only reliable signal.
declare -i deadline=$((SECONDS + 60))
while true; do
  line=$("$BIN" --coordinator "$COORD" service ls | awk -v n="web1" '$1==n') || true
  rc=$(echo "$line" | awk '{print $NF}')
  if [[ "$line" == *"running"* ]] && (( rc >= 1 )); then break; fi
  if (( SECONDS >= deadline )); then
    echo "FAIL: web1 never restarted (last: ${line:-<missing>})" >&2; exit 1
  fi
  sleep 0.5
done
echo "PASS: web1 restarted (count=$rc)"

echo ""
echo "=== Step 4: update a Service's image, check the Instance is replaced ==="
old_id=$(docker inspect -f '{{.Id}}' roddare-web1)
"$BIN" --coordinator "$COORD" service run web1 --image httpd:alpine >/dev/null
retry 90 "web1 running on new image" \
  bash -c "[[ \"\$(docker inspect -f '{{.Config.Image}}' roddare-web1)\" == 'httpd:alpine' ]]"
new_id=$(docker inspect -f '{{.Id}}' roddare-web1)
if [[ "$old_id" == "$new_id" ]]; then
  echo "FAIL: container was not replaced (same id)" >&2; exit 1
fi
echo "PASS: Instance replaced ($old_id -> $new_id)"

echo ""
echo "=== Step 5: gpu constraint waits, then a suitable Machine appears ==="
"$BIN" --coordinator "$COORD" service run gpujob --image alpine --constraint gpu=true -- sleep 3600 >/dev/null
wait_service_state gpujob "waiting: no Machine with label gpu=true" 30 >/dev/null
echo "PASS: gpujob waits with a reason"
join_machine m3 --label gpu=true
retry 60 "gpujob placed on m3" \
  bash -c "$BIN --coordinator $COORD service ls | awk '\$1==\"gpujob\" && \$5==\"m3\"' | grep -q ."
wait_service_state gpujob running 90 >/dev/null
echo "PASS: gpujob started on m3 after it joined with gpu=true"

echo ""
echo "=== Step 6: Coordinator down, containers keep running; restart adopts them ==="
before=$(docker ps -q --filter "name=^/roddare-" | sort)
kill "$INIT_PID"; wait "$INIT_PID" 2>/dev/null || true
sleep 3
mid=$(docker ps -q --filter "name=^/roddare-" | sort)
if [[ "$before" != "$mid" ]]; then
  echo "FAIL: containers did not keep running while Coordinator was down" >&2; exit 1
fi
echo "PASS: containers kept running while Coordinator was down"

start_init
sleep 8
after=$(docker ps -q --filter "name=^/roddare-" | sort)
if [[ "$before" != "$after" ]]; then
  echo "FAIL: containers were recreated instead of adopted" >&2; exit 1
fi
retry 30 "services still listed after Coordinator restart" \
  bash -c "$BIN --coordinator $COORD service ls | grep -q web1"
echo "PASS: containers adopted (same ids), services still listed"

echo ""
echo "=== Step 7: remove a Service, its container is gone ==="
"$BIN" --coordinator "$COORD" service rm web2 >/dev/null
retry 30 "roddare-web2 container removed" \
  bash -c "[[ -z \"\$(docker ps -aq --filter name=^/roddare-web2)\" ]]"
echo "PASS: web2 removed, container gone"

echo ""
echo "=== Step 8: a container has a writable rootfs, /tmp, /dev and /sys ==="
# The container only stays running when every check passes: if one fails the
# script exits at once and the Service shows as restarting instead of running.
# Writing to /etc (not just /tmp) proves the overlay layer is really there.
"$BIN" --coordinator "$COORD" service run fscheck --image alpine -- sh -c \
  'set -e; echo hi > /tmp/probe; echo hi > /etc/probe; cat /dev/null; head -c 16 /dev/urandom > /dev/null; ls /sys > /dev/null; grep -q "roddare-fscheck" /etc/hosts; sleep 3600' \
  >/dev/null
wait_service_state fscheck running 90 >/dev/null
echo "PASS: container wrote to its rootfs and /tmp, opened /dev/null, read /sys and /etc/hosts"

echo ""
echo ""
echo "=== Step 9: a Volume's data outlives the Service that wrote it ==="
"$BIN" --coordinator "$COORD" volume create data --on m1 >/dev/null
"$BIN" --coordinator "$COORD" service run writer --image alpine --volume data:/data -- \
  sh -c 'echo kept > /data/marker; sleep 3600' >/dev/null
wait_service_state writer running 90 >/dev/null
retry 30 "writer placed on m1 (its Volume's Machine)" \
  bash -c "$BIN --coordinator $COORD service ls | awk '\$1==\"writer\" && \$5==\"m1\"' | grep -q ."
echo "PASS: writer pinned to m1 by its Volume"

# Removing the Service must not touch the Volume (story 40).
"$BIN" --coordinator "$COORD" service rm writer >/dev/null
"$BIN" --coordinator "$COORD" service run reader --image alpine --volume data:/data -- \
  sh -c 'grep -q kept /data/marker && sleep 3600' >/dev/null
wait_service_state reader running 90 >/dev/null
echo "PASS: data written before service rm was there for the next Service"

# A Volume in use cannot be deleted: data loss is always deliberate (story 43).
if "$BIN" --coordinator "$COORD" volume rm data >/dev/null 2>&1; then
  echo "FAIL: volume rm succeeded while reader still mounts it" >&2; exit 1
fi
"$BIN" --coordinator "$COORD" service rm reader >/dev/null
retry 30 "reader removed" \
  bash -c "! $BIN --coordinator $COORD service ls | awk '\$1==\"reader\"' | grep -q ."
"$BIN" --coordinator "$COORD" volume rm data >/dev/null
echo "PASS: volume rm refused while in use, allowed once free"

echo ""
echo "ALL STEPS PASSED"