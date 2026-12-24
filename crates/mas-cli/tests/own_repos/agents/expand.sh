#!/bin/sh
# Stands in for a coding agent: gives a price the field "amount" beside "cents".
set -eu
cat > prices/__init__.py <<'PY'
"""Prices of the articles. A price is {"sku", "currency", "amount"}."""

import os

_CENTS = {"cap": 1250, "mug": 899, "pen": 120}


def price(sku):
    cents = _CENTS[sku]
    found = {"sku": sku, "currency": "EUR", "amount": "%d.%02d" % divmod(cents, 100)}
    if os.environ.get("MAS_OLD_PATH") != "off":
        found["cents"] = cents
    return found


def skus():
    return sorted(_CENTS)
PY
cat > contract/price.json <<'JSON'
{"price": {"sku": "string", "currency": "string", "amount": "decimal string",
           "cents": "integer, deprecated"}}
JSON
