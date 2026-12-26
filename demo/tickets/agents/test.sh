#!/bin/sh
# Scripted agent for tasks of the role "test". Like any agent it has a checkout of one repository
# as its working directory and its task on standard input.
set -eu
task=$(cat)

if [ -d pricing ]; then
    cat > tests/test_voucher.py <<'PY'
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import pricing  # noqa: E402


class VoucherTest(unittest.TestCase):
    def test_a_voucher_takes_something_off(self):
        quote = pricing.quote("mug", 2, voucher="WELCOME10")
        self.assertEqual((quote["cents"], quote["discount_cents"]), (2550, 255))

    def test_an_unknown_voucher_takes_nothing_off(self):
        quote = pricing.quote("mug", 2, voucher="nonsense")
        self.assertEqual((quote["cents"], quote["discount_cents"]), (2550, 0))


if __name__ == "__main__":
    unittest.main()
PY
    echo "Tests that a quote takes the code of a voucher and says in discount_cents what it takes off."
    exit 0
fi

[ -d shop ] || { echo "test: no known repository in $(pwd)" >&2; exit 1; }
# What pricing calls the amount is in the result of the job over there, once that is done.
field=$(printf '%s\n' "$task" | sed -n '/^<document name="result of job/,/^<\/document>/p' |
    grep -o '[a-z]*_cents' | head -n 1 || true)
if [ -z "$field" ]; then
    cat > MAS_REPORT.json <<'JSON'
{
  "outcome": "blocked",
  "summary": "The shop only shows what pricing quotes, and pricing knows no vouchers yet. Quotes have to say first what a voucher takes off.",
  "found": [
    {
      "title": "Quotes take the code of a voucher",
      "description": "quote() takes the code of a voucher, and its answer says how many cents that takes off. An unknown code takes nothing off. The checkout of the shop needs this for its receipt. Say in your report what the new field is called.",
      "realm": "pricing",
      "wants": "code",
      "needed": true
    },
    {
      "title": "Receipts lose a zero: 12.05 EUR is printed as 12.5 EUR",
      "description": "euros() in shop/__init__.py does not pad the cents, so every amount with less than ten cents after the point is wrong. No test has such an amount.",
      "realm": "shop",
      "wants": "code",
      "needed": false
    }
  ]
}
JSON
    exit 0
fi

cat > tests/test_voucher.py <<PY
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import shop  # noqa: E402


class VoucherTest(unittest.TestCase):
    def test_pricing_is_told_the_code(self):
        asked = shop.requests({"mug": 2}, voucher="WELCOME10")
        self.assertEqual(
            asked, [{"item": "mug", "quantity": 2, "voucher": "WELCOME10"}]
        )

    def test_the_receipt_says_what_the_voucher_takes_off(self):
        quotes = [{"item": "mug", "quantity": 2, "cents": 2550, "$field": 255}]
        self.assertEqual(
            shop.receipt(quotes),
            ["2 x mug: 25.50 EUR", "Voucher: -2.55 EUR", "Total: 22.95 EUR"],
        )


if __name__ == "__main__":
    unittest.main()
PY
echo "Tests that pricing is told the code of the voucher, and that the receipt shows $field and a lower total."
