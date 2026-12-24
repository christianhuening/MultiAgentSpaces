import os
import re
import unittest

import _provider  # noqa: F401
import prices


class PriceNew(unittest.TestCase):
    def test_amount_is_a_decimal_string(self):
        for sku in prices.skus():
            self.assertRegex(prices.price(sku)["amount"], re.compile(r"^\d+\.\d\d$"))

    def test_the_old_field_can_be_switched_off(self):
        if os.environ.get("MAS_OLD_PATH") == "off":
            for sku in prices.skus():
                self.assertNotIn("cents", prices.price(sku))
