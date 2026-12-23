#!/bin/sh
# Scripted agent for service A, on top of a-expand.sh: remove "qty" and the switch.
set -eu
grep -q '"quantity"' inventory_api/__init__.py 2>/dev/null ||
    { echo "a-contract: not an expanded service-a checkout" >&2; exit 1; }

cat > inventory_api/__init__.py <<'PY'
"""Inventory API: the provider whose item contract is consumed by other services."""

_ITEMS = {
    "bolt": {"name": "Bolt", "quantity": 120},
    "gear": {"name": "Gear", "quantity": 7},
    "nut": {"name": "Nut", "quantity": 3},
    "spring": {"name": "Spring", "quantity": 45},
}


def get_item(item_id):
    """Return one item resource; raise KeyError for an unknown id."""
    record = _ITEMS[item_id]
    return {"id": item_id, "name": record["name"], "quantity": record["quantity"]}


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
    {"name": "quantity", "type": "integer"}
  ]
}
JSON
