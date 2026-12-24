"""Prices of the articles. A price is {"sku", "currency", "cents"}."""

_CENTS = {"cap": 1250, "mug": 899, "pen": 120}


def price(sku):
    return {"sku": sku, "currency": "EUR", "cents": _CENTS[sku]}


def skus():
    return sorted(_CENTS)
