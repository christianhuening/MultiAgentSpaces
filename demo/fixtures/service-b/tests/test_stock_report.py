import unittest

from _bootstrap import stock_level
import inventory_api
import stock_report


class StockReportTest(unittest.TestCase):
    def expected_total(self):
        return sum(stock_level(item) for item in inventory_api.list_items())

    def test_total_sums_every_item(self):
        self.assertEqual(stock_report.total_stock(), self.expected_total())

    def test_report_line_carries_the_total(self):
        self.assertEqual(stock_report.report(), "total stock: %d" % self.expected_total())

    def test_format_total(self):
        self.assertEqual(stock_report.format_total(5), "total stock: 5")


if __name__ == "__main__":
    unittest.main()
