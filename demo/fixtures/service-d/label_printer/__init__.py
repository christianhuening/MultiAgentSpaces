"""Label printer: renders shelf labels for inventory items."""

import inventory_api


def format_label(name, count):
    """Render a label as "<name> x<count>"."""
    return "%s x%d" % (name, count)


def label(item_id):
    """Return the label of one item."""
    item = inventory_api.get_item(item_id)
    return format_label(item["name"], item["qty"])


def all_labels():
    """Return the labels of all items."""
    return [
        format_label(item["name"], item["qty"])
        for item in inventory_api.list_items()
    ]
