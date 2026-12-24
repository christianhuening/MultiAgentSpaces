"""One line of an invoice."""

import prices


def line(sku, count):
    p = prices.price(sku)
    cents = p["cents"] * count
    return "%d x %s: %d.%02d %s" % (count, sku, cents // 100, cents % 100, p["currency"])
