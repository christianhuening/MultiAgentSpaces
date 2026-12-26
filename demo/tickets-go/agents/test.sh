#!/bin/sh
# Scripted agent for tasks of the role "test". Like any agent it has a checkout of one repository
# as its working directory and its task on standard input. The story is that of ../../tickets.
set -eu
task=$(cat)

if [ -d quotes ]; then
    cat > quotes/voucher_test.go <<'GO'
package quotes

import "testing"

func TestAVoucherTakesSomethingOff(t *testing.T) {
	quote, err := For(Request{Item: "mug", Quantity: 2, Voucher: "WELCOME10"})
	if err != nil || quote.Cents != 2550 || quote.DiscountCents != 255 {
		t.Errorf("%+v, %v", quote, err)
	}
}

func TestAnUnknownVoucherTakesNothingOff(t *testing.T) {
	quote, err := For(Request{Item: "mug", Quantity: 2, Voucher: "nonsense"})
	if err != nil || quote.Cents != 2550 || quote.DiscountCents != 0 {
		t.Errorf("%+v, %v", quote, err)
	}
}
GO
    echo "Tests that a quote takes the code of a voucher and says in DiscountCents what it takes off."
    exit 0
fi

[ -d checkout ] || { echo "test: no known repository in $(pwd)" >&2; exit 1; }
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
      "description": "A Request has the code of a voucher, and the Quote for it says how many cents that takes off. An unknown code takes nothing off. The checkout of the shop needs this for its receipt. Say in your report what the new fields are called in JSON.",
      "realm": "pricing",
      "wants": "code",
      "needed": true
    },
    {
      "title": "Receipts lose a zero: 12.05 EUR is printed as 12.5 EUR",
      "description": "Euros() in checkout/checkout.go does not pad the cents, so every amount with less than ten cents after the point is wrong. No test has such an amount.",
      "realm": "shop",
      "wants": "code",
      "needed": false
    }
  ]
}
JSON
    exit 0
fi

cat > checkout/voucher_test.go <<GO
package checkout

import (
	"encoding/json"
	"slices"
	"testing"
)

func TestPricingIsToldTheCode(t *testing.T) {
	basket := Basket{Lines: []Line{{"mug", 2}}, Voucher: "WELCOME10"}
	asked, err := json.Marshal(Requests(basket))
	want := \`[{"item":"mug","quantity":2,"voucher":"WELCOME10"}]\`
	if err != nil || string(asked) != want {
		t.Errorf("pricing is asked %s, %v", asked, err)
	}
}

func TestTheReceiptSaysWhatTheVoucherTakesOff(t *testing.T) {
	var quotes []Quote
	answer := \`[{"item": "mug", "quantity": 2, "cents": 2550, "$field": 255}]\`
	if err := json.Unmarshal([]byte(answer), &quotes); err != nil {
		t.Fatal(err)
	}
	receipt := Receipt(quotes)
	want := []string{"2 x mug: 25.50 EUR", "Voucher: -2.55 EUR", "Total: 22.95 EUR"}
	if !slices.Equal(receipt, want) {
		t.Errorf("the receipt is %q", receipt)
	}
}
GO
echo "Tests that pricing is told the code of the voucher, and that the receipt shows $field and a lower total."
