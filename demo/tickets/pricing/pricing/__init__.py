"""What things cost, in cents. Other services ask for quotes and get them as JSON."""

_CENTS = {"mug": 1275, "tea": 460}


def quote(item, quantity):
    """What some pieces of an item cost. Raises KeyError for one that is not sold."""
    return {"item": item, "quantity": quantity, "cents": _CENTS[item] * quantity}
