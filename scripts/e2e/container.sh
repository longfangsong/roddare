#!/bin/sh
# Entry point inside the container scripts/e2e-docker.sh starts: make its cgroup
# usable by runc, then run the named scenarios.
set -e
mount -o remount,rw /sys/fs/cgroup
# cgroup v2 hands no controllers to a group's children while processes sit in the
# group itself, so move them into a child first.
mkdir -p /sys/fs/cgroup/init
for pid in $(cat /sys/fs/cgroup/cgroup.procs); do
  echo "$pid" >/sys/fs/cgroup/init/cgroup.procs 2>/dev/null || true
done
exec python3 /repo/scripts/e2e.py "$@"
