#!/bin/sh
# Stands in for a coding agent: removes the field "cents".
set -eu
cat > prices/__init__.py <<'PY'
"""Prices of the articles. A price is {"sku", "currency", "amount"}."""

_CENTS = {"cap": 1250, "mug": 899, "pen": 120}


def price(sku):
    amount = "%d.%02d" % divmod(_CENTS[sku], 100)
    return {"sku": sku, "currency": "EUR", "amount": amount}


def skus():
    return sorted(_CENTS)
PY
cat > contract/price.json <<'JSON'
{"price": {"sku": "string", "currency": "string", "amount": "decimal string"}}
JSON
