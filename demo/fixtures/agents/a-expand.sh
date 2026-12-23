#!/bin/sh
# Scripted agent for service A: serve both "qty" and "quantity"; the old path is
# switched off at call time by MAS_OLD_PATH=off.
set -eu
[ -f inventory_api/__init__.py ] || { echo "a-expand: not a service-a checkout" >&2; exit 1; }

cat > inventory_api/__init__.py <<'PY'
"""Inventory API: the provider whose item contract is consumed by other services."""

import os

_ITEMS = {
    "bolt": {"name": "Bolt", "quantity": 120},
    "gear": {"name": "Gear", "quantity": 7},
    "nut": {"name": "Nut", "quantity": 3},
    "spring": {"name": "Spring", "quantity": 45},
}


def get_item(item_id):
    """Return one item resource; raise KeyError for an unknown id."""
    record = _ITEMS[item_id]
    item = {"id": item_id, "name": record["name"], "quantity": record["quantity"]}
    if os.environ.get("MAS_OLD_PATH", "on") != "off":
        item["qty"] = record["quantity"]  # old field, until consumers have moved
    return item


def list_items():
    """Return every item resource, ordered by id."""
    return [get_item(item_id) for item_id in sorted(_ITEMS)]
PY

cat > contract/inventory.json <<'JSON'
{
  "resource": "item",
  "fields": [
    {"name": "id", "type": "string"},
    {"name": "name", "type": "string"},
    {"name": "quantity", "type": "integer"},
    {"name": "qty", "type": "integer", "deprecated": true}
  ]
}
JSON
