import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import pricing  # noqa: E402


class QuoteTest(unittest.TestCase):
    def test_more_pieces_cost_more(self):
        self.assertEqual(pricing.quote("mug", 1)["cents"], 1275)
        self.assertEqual(pricing.quote("mug", 2)["cents"], 2550)

    def test_what_is_not_sold_has_no_price(self):
        with self.assertRaises(KeyError):
            pricing.quote("spoon", 1)


if __name__ == "__main__":
    unittest.main()
