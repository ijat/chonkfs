#!/bin/sh
# Builds the r3 probe against macFUSE's libfuse3 (/usr/local). Output: build/probe
set -eu
cd "$(dirname "$0")"
mkdir -p build
cc -std=c11 -O2 -Wall -Wextra -Werror -D_DARWIN_C_SOURCE \
  $(pkg-config fuse3 --cflags) probe.c $(pkg-config fuse3 --libs) -o build/probe
echo "built $(pwd)/build/probe"
