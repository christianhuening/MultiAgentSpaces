"""The shopping cart."""

import prices


def total(cart):
    """Sum of a cart {sku: count}, as a decimal string."""
    cents = sum(prices.price(sku)["cents"] * count for sku, count in cart.items())
    return "%d.%02d" % divmod(cents, 100)
