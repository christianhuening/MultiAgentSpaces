#!/bin/sh
# Stands in for a coding agent: removes the field Cents and the build tag.
set -eu
rm prices/price_old.go
sed -i '1,2d' prices/price.go
cat > contract/price.json <<'JSON'
{"price": {"sku": "string", "currency": "string", "amount": "decimal string"}}
JSON
