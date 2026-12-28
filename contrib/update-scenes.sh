#!/usr/bin/env bash
# Refresh the vendored scenes from an AsciiWm checkout.
set -euo pipefail
src=${1:?usage: contrib/update-scenes.sh /path/to/asciiwm}
here=$(cd "$(dirname "$0")/.." && pwd)
for f in "$here"/vendor/asciiwm/*.h; do
  cp -- "$src/lib/eye/$(basename "$f")" "$f"
done
cp -- "$src/NOTICE" "$here/vendor/asciiwm/NOTICE"
echo "Copied from $(git -C "$src" rev-parse HEAD)."
echo "Update the commit in vendor/asciiwm/README.md, then run: cargo test"
