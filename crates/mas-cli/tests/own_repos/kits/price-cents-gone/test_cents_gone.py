import os
import unittest

import _provider  # noqa: F401

os.environ["MAS_OLD_PATH"] = "on"
import prices  # noqa: E402


class CentsGone(unittest.TestCase):
    def test_no_cents(self):
        for sku in prices.skus():
            self.assertIn("amount", prices.price(sku))
            self.assertNotIn("cents", prices.price(sku))
