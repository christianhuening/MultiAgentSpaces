"""Reorder check: flags items whose stock is below a threshold."""

import inventory_api

DEFAULT_THRESHOLD = 10


def is_low(count, threshold):
    """Tell whether a stock count is below the threshold."""
    return count < threshold


def items_to_reorder(threshold=DEFAULT_THRESHOLD):
    """Return the ids of the items that need reordering."""
    return [
        item["id"]
        for item in inventory_api.list_items()
        if is_low(item["qty"], threshold)
    ]


def needs_reorder(item_id, threshold=DEFAULT_THRESHOLD):
    """Tell whether one item needs reordering."""
    return is_low(inventory_api.get_item(item_id)["qty"], threshold)
