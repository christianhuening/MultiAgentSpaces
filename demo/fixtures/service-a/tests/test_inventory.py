"""Regression tests of service A that do not depend on the item's quantity field."""

import unittest

import _bootstrap  # noqa: F401  (sets sys.path)
import inventory_api


class InventoryRegressionTest(unittest.TestCase):
    def test_unknown_id_raises_key_error(self):
        with self.assertRaises(KeyError):
            inventory_api.get_item("no-such-item")

    def test_names_are_non_empty(self):
        items = inventory_api.list_items()
        self.assertTrue(items)
        for item in items:
            self.assertTrue(item["name"].strip())

    def test_ids_are_unique(self):
        ids = [item["id"] for item in inventory_api.list_items()]
        self.assertEqual(len(ids), len(set(ids)))

    def test_get_item_agrees_with_listing(self):
        for item in inventory_api.list_items():
            self.assertEqual(inventory_api.get_item(item["id"]), item)

    def test_callers_cannot_mutate_the_store(self):
        first = inventory_api.list_items()[0]
        original = first["name"]
        first["name"] = "changed"
        self.assertEqual(inventory_api.get_item(first["id"])["name"], original)


if __name__ == "__main__":
    unittest.main()
