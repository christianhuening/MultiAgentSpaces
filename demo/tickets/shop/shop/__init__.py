"""The checkout of the shop.

What things cost is for the service pricing to say, so that all shops charge the same: it is asked
for a quote per item. Requests and quotes are dicts here, as they go over the wire as JSON.
"""


def requests(basket):
    """What pricing is asked for a basket, which has the quantity of each item."""
    return [{"item": item, "quantity": n} for item, n in basket.items()]


def receipt(quotes):
    """The lines of the receipt for these quotes."""
    lines = [f"{q['quantity']} x {q['item']}: {euros(q['cents'])}" for q in quotes]
    return lines + [f"Total: {euros(sum(q['cents'] for q in quotes))}"]


def euros(cents):
    """An amount for people."""
    return f"{cents // 100}.{cents % 100} EUR"
