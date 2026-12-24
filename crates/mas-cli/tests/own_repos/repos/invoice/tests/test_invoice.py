import os
import sys
import unittest

sys.path[:0] = [os.getcwd(), os.environ["MAS_FIXTURE_DIR"]]
import invoice  # noqa: E402


class InvoiceTest(unittest.TestCase):
    def test_line(self):
        self.assertEqual(invoice.line("cap", 2), "2 x cap: 25.00 EUR")
