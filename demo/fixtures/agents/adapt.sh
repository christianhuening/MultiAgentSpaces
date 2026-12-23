#!/bin/sh
# Scripted agent for a consumer: read "quantity" instead of "qty". Never touches tests/.
set -eu
found=
for package in stock_report reorder_check label_printer; do
    file=$package/__init__.py
    [ -f "$file" ] || continue
    found=$package
    python3 - "$file" <<'PY'
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    source = handle.read()
with open(path, "w", encoding="utf-8") as handle:
    handle.write(source.replace('["qty"]', '["quantity"]'))
PY
done
[ -n "$found" ] || { echo "adapt: no known consumer in $(pwd)" >&2; exit 1; }
