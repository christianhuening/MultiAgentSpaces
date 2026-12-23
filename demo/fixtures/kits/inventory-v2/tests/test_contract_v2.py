"""Provider kit for the new item contract: stock is served as "quantity".

With MAS_OLD_PATH=off the old field "qty" must also be gone.
"""

import os
import unittest

import _bootstrap  # noqa: F401  (sets sys.path)
import inventory_api


class ContractV2Test(unittest.TestCase):
    def check_item(self, item):
        self.assertIsInstance(item["id"], str)
        self.assertIsInstance(item["name"], str)
        self.assertIn("quantity", item)
        self.assertIsInstance(item["quantity"], int)
        self.assertGreaterEqual(item["quantity"], 0)
        if os.environ.get("MAS_OLD_PATH", "on") == "off":
            self.assertNotIn("qty", item)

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
