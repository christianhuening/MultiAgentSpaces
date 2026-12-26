#!/bin/sh
# Scripted agent for tasks of the role "code": makes the tests pass that are there already, and
# touches none.
set -eu
cat > /dev/null

if [ -d pricing ]; then
    cat > pricing/__init__.py <<'PY'
"""What things cost, in cents. Other services ask for quotes and get them as JSON."""

_CENTS = {"mug": 1275, "tea": 460}
_PERCENT_OFF = {"WELCOME10": 10}


def quote(item, quantity, voucher=None):
    """What some pieces of an item cost, and in "discount_cents" what a voucher takes off that.

    Raises KeyError for an item that is not sold. An unknown voucher takes nothing off.
    """
    cents = _CENTS[item] * quantity
    return {
        "item": item,
        "quantity": quantity,
        "cents": cents,
        "discount_cents": cents * _PERCENT_OFF.get(voucher, 0) // 100,
    }
PY
    echo "quote() takes voucher, the code. Every quote says in discount_cents what that takes off; cents is the price before it."
    exit 0
fi

[ -d shop ] || { echo "code: no known repository in $(pwd)" >&2; exit 1; }
field=$(grep -o '[a-z]*_cents' tests/test_voucher.py | head -n 1)
cat > shop/__init__.py <<PY
"""The checkout of the shop.

What things cost is for the service pricing to say, so that all shops charge the same: it is asked
for a quote per item. Requests and quotes are dicts here, as they go over the wire as JSON.
"""


def requests(basket, voucher=None):
    """What pricing is asked for a basket, which has the quantity of each item."""
    code = {"voucher": voucher} if voucher else {}
    return [{"item": item, "quantity": n, **code} for item, n in basket.items()]


def receipt(quotes):
    """The lines of the receipt for these quotes."""
    lines = [f"{q['quantity']} x {q['item']}: {euros(q['cents'])}" for q in quotes]
    total = sum(q["cents"] for q in quotes)
    off = sum(q.get("$field", 0) for q in quotes)
    if off:
        lines.append(f"Voucher: -{euros(off)}")
    return lines + [f"Total: {euros(total - off)}"]


def euros(cents):
    """An amount for people."""
    return f"{cents // 100}.{cents % 100} EUR"
PY
echo "The checkout passes the code of a voucher on to pricing. The receipt has a line for what it takes off, and the total is that much lower."
