"""Provider kit for the old item contract: stock is served as "qty"."""

import unittest

import _bootstrap  # noqa: F401  (sets sys.path)
import inventory_api


class ContractV1Test(unittest.TestCase):
    def check_item(self, item):
        self.assertIsInstance(item["id"], str)
        self.assertIsInstance(item["name"], str)
        self.assertIn("qty", item)
        self.assertIsInstance(item["qty"], int)
        self.assertGreaterEqual(item["qty"], 0)

    def test_listed_items_have_the_shape(self):
        items = inventory_api.list_items()
        self.assertTrue(items)
        for item in items:
            self.check_item(item)

    def test_fetched_items_have_the_shape(self):
        for item in inventory_api.list_items():
            self.check_item(inventory_api.get_item(item["id"]))


if __name__ == "__main__":
    unittest.main()
