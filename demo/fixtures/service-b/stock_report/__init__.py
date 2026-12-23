"""Stock report: totals the quantities held in the inventory."""

import inventory_api


def total_stock():
    """Return the sum of quantities across all items."""
    return sum(item["qty"] for item in inventory_api.list_items())


def format_total(total):
    """Render the report line for a total."""
    return "total stock: %d" % total


def report():
    """Return the stock report line."""
    return format_total(total_stock())
