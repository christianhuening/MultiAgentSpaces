import unittest

from _bootstrap import stock_level
import inventory_api
import label_printer


class LabelPrinterTest(unittest.TestCase):
    def test_label_shows_name_and_stock(self):
        for item in inventory_api.list_items():
            expected = "%s x%d" % (item["name"], stock_level(item))
            self.assertEqual(label_printer.label(item["id"]), expected)

    def test_all_labels_cover_every_item(self):
        expected = [
            "%s x%d" % (item["name"], stock_level(item))
            for item in inventory_api.list_items()
        ]
        self.assertEqual(label_printer.all_labels(), expected)

    def test_format_label(self):
        self.assertEqual(label_printer.format_label("Cog", 2), "Cog x2")


if __name__ == "__main__":
    unittest.main()
