import unittest

import _provider  # noqa: F401
import prices


class PriceOld(unittest.TestCase):
    def test_cents_are_integers(self):
        for sku in prices.skus():
            self.assertIsInstance(prices.price(sku)["cents"], int)
