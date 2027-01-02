#!/bin/sh
# Run on a Mac to collect the faces the wall draws with; they are the
# Machine's own and are not redistributable, so they stay out of git.
set -eu
here=$(dirname "$0")
mkdir -p "$here/fonts"
for weight in Regular Medium Semibold Bold; do
  cp "/Library/Fonts/SF-Pro-Text-$weight.otf" "$here/fonts/"
done
cp "$(find /System/Library/AssetsV2 -name PingFang.ttc | head -1)" "$here/fonts/"
ls -l "$here/fonts"
