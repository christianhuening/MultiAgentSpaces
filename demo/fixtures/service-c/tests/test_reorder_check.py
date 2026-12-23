import unittest

from _bootstrap import stock_level
import inventory_api
import reorder_check


class ReorderCheckTest(unittest.TestCase):
    def test_flags_exactly_the_items_below_threshold(self):
        items = inventory_api.list_items()
        for threshold in (1, 10, 50, 1000):
            expected = [i["id"] for i in items if stock_level(i) < threshold]
            self.assertEqual(reorder_check.items_to_reorder(threshold), expected)

    def test_single_item_threshold_is_strict(self):
        item = inventory_api.list_items()[0]
        count = stock_level(item)
        self.assertFalse(reorder_check.needs_reorder(item["id"], count))
        self.assertTrue(reorder_check.needs_reorder(item["id"], count + 1))

    def test_is_low(self):
        self.assertTrue(reorder_check.is_low(1, 2))
        self.assertFalse(reorder_check.is_low(2, 2))


if __name__ == "__main__":
    unittest.main()
