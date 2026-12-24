import os
import sys
import unittest

sys.path[:0] = [os.getcwd(), os.environ["MAS_FIXTURE_DIR"]]
import shop  # noqa: E402


class ShopTest(unittest.TestCase):
    def test_total(self):
        self.assertEqual(shop.total({"cap": 1, "mug": 2}), "30.48")

    def test_empty_cart(self):
        self.assertEqual(shop.total({}), "0.00")
