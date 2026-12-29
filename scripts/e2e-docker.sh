#!/bin/sh
# Run the end-to-end scenarios, each in a Docker container of its own: its own
# network namespace, /run and state, so scenarios run side by side and nothing
# on the host changes.
#
#   scripts/e2e-docker.sh                 run every scenario
#   scripts/e2e-docker.sh network join    run the scenarios in network/, and join
#
# RODDARE_BIN, RODDARE_GATEWAY_BIN and RODDARE_CERTS_BIN override the release
# binaries, JOBS how many scenarios run at once (default 4). A failed scenario's
# output is printed whole.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
bin=$(realpath "${RODDARE_BIN:-$repo/target/release/roddare}")
gateway=$(realpath "${RODDARE_GATEWAY_BIN:-$repo/target/release/roddare-gateway}")
certs=$(realpath "${RODDARE_CERTS_BIN:-$repo/target/release/roddare-certs}")
for file in "$bin" "$gateway" "$certs"; do
  [ -x "$file" ] || { echo "missing $file; run cargo build --release --workspace" >&2; exit 1; }
done

image=roddare-e2e
seed=roddare-e2e-images
docker build -q -t "$image" - >/dev/null <<'EOF'
FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates iproute2 nftables procps python3 runc \
    && rm -rf /var/lib/apt/lists/*
EOF

# Pull each image once, into a volume every scenario starts from.
docker run --rm -v "$bin:/roddare:ro" -v "$seed:/seed" "$image" sh -ec '
  for image in alpine nginx:alpine httpd:alpine python:3-alpine debian:trixie-slim; do
    /roddare image pull "$image" --store /seed >/dev/null 2>&1 ||
      { echo "cannot pull $image" >&2; exit 1; }
  done'

logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT
export repo bin gateway certs image seed logs

# The scenarios to run: a directory stands for those in it, no name at all for every one.
cd "$repo/scripts/e2e/scenarios"
[ $# -gt 0 ] || set -- [a-z]*/
names=$(for name in "$@"; do
  if [ -d "$name" ]; then (cd "$name" && ls *.py | sed 's/\.py$//'); else echo "$name"; fi
done | sort -u)

# The Keeper needs to create namespaces, mounts, cgroups and firewall rules. That
# is every capability inside the container, but not --privileged: no host device
# is exposed, and the cgroup and network namespaces are the container's own.
# Each name is an argument of the script and not pasted into it: macOS limits how
# long that may get.
if printf '%s\n' "$names" | xargs -P "${JOBS:-4}" -n 1 sh -c '
  if docker run --rm --init --cap-add ALL --cgroupns private \
      --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
      --security-opt systempaths=unconfined --device /dev/net/tun \
      -v "$repo:/repo:ro" -v "$bin:/roddare:ro" -v "$gateway:/gateway:ro" \
      -v "$certs:/certs-bin:ro" \
      -v "$seed:/seed:ro" -v /tmp \
      -e RODDARE_BIN=/roddare -e RODDARE_GATEWAY_BIN=/gateway \
      -e RODDARE_CERTS_BIN=/certs-bin \
      -e RODDARE_E2E_IMAGES=/seed -e PYTHONDONTWRITEBYTECODE=1 \
      "$image" sh /repo/scripts/e2e/container.sh "$1" >"$logs/$1" 2>&1
  then echo "ok    $1"
  else echo "FAIL  $1"; sed "s/^/      /" "$logs/$1"; exit 1
  fi' sh
then echo "ALL SCENARIOS PASSED"
else exit 1
fi
