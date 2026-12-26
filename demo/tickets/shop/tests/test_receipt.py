import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import shop  # noqa: E402


class ReceiptTest(unittest.TestCase):
    def test_every_item_needs_a_quote(self):
        asked = shop.requests({"mug": 2, "tea": 1})
        self.assertEqual(
            asked, [{"item": "mug", "quantity": 2}, {"item": "tea", "quantity": 1}]
        )

    def test_the_receipt_has_the_items_and_the_total(self):
        quotes = [
            {"item": "mug", "quantity": 2, "cents": 2550},
            {"item": "tea", "quantity": 1, "cents": 460},
        ]
        self.assertEqual(
            shop.receipt(quotes),
            ["2 x mug: 25.50 EUR", "1 x tea: 4.60 EUR", "Total: 30.10 EUR"],
        )


if __name__ == "__main__":
    unittest.main()
