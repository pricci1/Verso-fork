#!/usr/bin/env bash
# Builds Read along's output helper for the Kindle (crates/verso-audio/helper)
# with zig cc. Unlike everything else it is linked against glibc, because it
# loads the firmware's GStreamer; it asks only for glibc 2.4, and runs on
# hard-float firmware (5.16.3 and later). scripts/deploy.sh and
# scripts/package.sh run this, and stage.sh puts it in verso/bin.
#
# Output: target/kindle-audio/verso-audioout.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
OUT=target/kindle-audio
mkdir -p "$OUT"
"${ZIG:-zig}" cc -target arm-linux-gnueabihf.2.12 -mcpu=cortex_a9 -O2 -s -Wall -Wextra -Werror \
    -o "$OUT/verso-audioout" crates/verso-audio/helper/audioout.c -ldl
