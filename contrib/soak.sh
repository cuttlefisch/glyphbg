#!/usr/bin/env bash
# Run every scene under the address and undefined-behaviour sanitizers.
# Usage: contrib/soak.sh [frames per size]
set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mktemp -d)
trap 'rm -rf -- "$out"' EXIT
read -ra cairo <<< "$(pkg-config --cflags --libs cairo)"
"${CC:-cc}" -O1 -g -fno-math-errno -fsanitize=address,undefined -fno-sanitize-recover=address \
  -Ivendor/asciiwm csrc/soak.c "${cairo[@]}" -lm -o "$out/soak"
ASAN_OPTIONS=detect_leaks=0 "$out/soak" "${1:-24}"
