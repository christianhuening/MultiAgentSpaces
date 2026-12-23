"""Provider kit for the contract (remove) step: "qty" is gone for good.

The kit turns the old path on before importing the provider, whatever the caller set,
so a provider that merely hides "qty" behind the switch does not pass.
"""

import os
import unittest

import _bootstrap  # noqa: F401  (sets sys.path)

os.environ["MAS_OLD_PATH"] = "on"

import inventory_api  # noqa: E402


class QtyRemovedTest(unittest.TestCase):
    def check_item(self, item):
        self.assertIn("quantity", item)
        self.assertNotIn("qty", item)

    def test_listed_items_have_no_old_field(self):
        items = inventory_api.list_items()
        self.assertTrue(items)
        for item in items:
            self.check_item(item)

    def test_fetched_items_have_no_old_field(self):
        for item in inventory_api.list_items():
            self.check_item(inventory_api.get_item(item["id"]))


if __name__ == "__main__":
    unittest.main()
