#!/bin/sh
# Stands in for the coding agents of both consumers: reads "amount" instead of "cents".
set -eu
if [ -d invoice ]; then
    cat > invoice/__init__.py <<'PY'
"""One line of an invoice."""

from decimal import Decimal

import prices


def line(sku, count):
    p = prices.price(sku)
    return "%d x %s: %s %s" % (count, sku, Decimal(p["amount"]) * count, p["currency"])
PY
else
    cat > shop/__init__.py <<'PY'
"""The shopping cart."""

from decimal import Decimal

import prices


def total(cart):
    """Sum of a cart {sku: count}, as a decimal string."""
    amounts = (Decimal(prices.price(sku)["amount"]) * n for sku, n in cart.items())
    return str(sum(amounts, Decimal("0.00")))
PY
fi
