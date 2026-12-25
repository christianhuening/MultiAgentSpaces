#!/bin/sh
# Scripted agent for a consumer: read "quantity" instead of "qty", in Go or in JSON. Never
# touches a test.
set -eu
found=
for file in stockreport/*.go reordercheck/*.go labelprinter/*.go cmd/label-printer/*.go; do
    case $file in *_test.go) continue ;; esac
    [ -f "$file" ] || continue
    found=$file
    text=$(sed -e 's/\.Spec\.Qty/.Spec.Quantity/g' -e 's/"qty"/"quantity"/g' "$file")
    printf '%s\n' "$text" > "$file"
done
[ -n "$found" ] || { echo "adapt: no known consumer in $(pwd)" >&2; exit 1; }
