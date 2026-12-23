"""Inventory API: the provider whose item contract is consumed by other services."""

_ITEMS = {
    "bolt": {"name": "Bolt", "qty": 120},
    "gear": {"name": "Gear", "qty": 7},
    "nut": {"name": "Nut", "qty": 3},
    "spring": {"name": "Spring", "qty": 45},
}


def get_item(item_id):
    """Return one item resource; raise KeyError for an unknown id."""
    record = _ITEMS[item_id]
    return {"id": item_id, "name": record["name"], "qty": record["qty"]}


def list_items():
    """Return every item resource, ordered by id."""
    return [get_item(item_id) for item_id in sorted(_ITEMS)]
