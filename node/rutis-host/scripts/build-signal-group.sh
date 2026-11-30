#!/bin/sh
# Build for the machine running the tests, or for the Linux release target
# with zig cc. No Node headers or libraries are needed.
set -eu
out=$1
src=$(dirname "$0")/npm-signal-group.c
if [ -n "${2:-}" ]; then
    python -m ziglang cc -target "$2" -nostdlib -shared -fPIC "$src" -o "$out"
elif [ "$(uname -s)" = Darwin ]; then
    cc -bundle -undefined dynamic_lookup "$src" -o "$out"
else
    cc -nostdlib -shared -fPIC "$src" -o "$out"
fi
