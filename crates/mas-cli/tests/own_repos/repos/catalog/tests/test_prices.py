import os
import sys
import unittest

sys.path.insert(0, os.environ.get("MAS_FIXTURE_DIR") or os.getcwd())
import prices  # noqa: E402


class PricesTest(unittest.TestCase):
    def test_every_article_has_a_currency(self):
        self.assertTrue(prices.skus())
        for sku in prices.skus():
            self.assertEqual(prices.price(sku)["currency"], "EUR")

    def test_unknown_article(self):
        with self.assertRaises(KeyError):
            prices.price("no-such-article")
