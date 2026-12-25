#!/bin/sh
# Scripted agent for service A, on top of a-expand.sh: remove "qty" and the build tag.
set -eu
spec=api/v1/item_spec.go
grep -q Quantity "$spec" 2>/dev/null ||
    { echo "a-contract: not an expanded service-a checkout" >&2; exit 1; }

edit() { text=$(sed "$1" "$2") && printf '%s\n' "$text" > "$2"; }

rm -f api/v1/item_spec_old.go
edit '/^\/\/go:build mas_old_path_off$/,/^$/d' "$spec"
edit '/^ *qty:$/,/^ *type:/d' config/crd/items.yaml
