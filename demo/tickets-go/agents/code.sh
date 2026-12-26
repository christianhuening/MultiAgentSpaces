#!/bin/sh
# Scripted agent for tasks of the role "code": makes the tests pass that are there already, and
# touches none.
set -eu
cat > /dev/null

if [ -d quotes ]; then
    cat > quotes/quotes.go <<'GO'
// Package quotes says what things cost, in cents. Other services ask for a quote and get it as
// JSON.
package quotes

import "fmt"

var (
	cents      = map[string]int{"mug": 1275, "tea": 460}
	percentOff = map[string]int{"WELCOME10": 10}
)

// Request is what others ask for.
type Request struct {
	Item     string `json:"item"`
	Quantity int    `json:"quantity"`
	// Voucher is the code of a voucher, if there is one.
	Voucher string `json:"voucher,omitempty"`
}

// Quote is what they get.
type Quote struct {
	Item     string `json:"item"`
	Quantity int    `json:"quantity"`
	// Cents is the price without the voucher.
	Cents int `json:"cents"`
	// DiscountCents is what the voucher takes off.
	DiscountCents int `json:"discount_cents"`
}

// For returns what some pieces of an item cost. It fails for an item that is not sold. An unknown
// voucher takes nothing off.
func For(r Request) (Quote, error) {
	each, isSold := cents[r.Item]
	if !isSold {
		return Quote{}, fmt.Errorf("%q is not sold", r.Item)
	}
	all := each * r.Quantity
	return Quote{
		Item:          r.Item,
		Quantity:      r.Quantity,
		Cents:         all,
		DiscountCents: all * percentOff[r.Voucher] / 100,
	}, nil
}
GO
    echo "A request takes voucher, the code. Every quote says in discount_cents what that takes off; cents is the price before it."
    exit 0
fi

[ -d checkout ] || { echo "code: no known repository in $(pwd)" >&2; exit 1; }
field=$(grep -o '[a-z]*_cents' checkout/voucher_test.go | head -n 1)
cat > checkout/checkout.go <<GO
// Package checkout is the checkout of the shop.
//
// What things cost is for the service pricing to say, so that all shops charge the same: it is
// asked for a quote per item. The types Request and Quote are what goes over the wire as JSON.
package checkout

import "fmt"

// Basket is what a customer wants to buy.
type Basket struct {
	Lines []Line
	// Voucher is the code of a voucher, if the customer has one.
	Voucher string
}

// Line is one item in a basket.
type Line struct {
	Item     string
	Quantity int
}

// Request is what pricing is asked.
type Request struct {
	Item     string \`json:"item"\`
	Quantity int    \`json:"quantity"\`
	Voucher  string \`json:"voucher,omitempty"\`
}

// Quote is what pricing answers.
type Quote struct {
	Item     string \`json:"item"\`
	Quantity int    \`json:"quantity"\`
	// Cents is the price without the voucher.
	Cents int \`json:"cents"\`
	// OffCents is what the voucher takes off.
	OffCents int \`json:"$field"\`
}

// Requests returns what pricing is asked for a basket.
func Requests(b Basket) []Request {
	var all []Request
	for _, line := range b.Lines {
		all = append(all, Request{Item: line.Item, Quantity: line.Quantity, Voucher: b.Voucher})
	}
	return all
}

// Receipt returns the lines of the receipt for these quotes.
func Receipt(quotes []Quote) []string {
	var lines []string
	total, off := 0, 0
	for _, q := range quotes {
		lines = append(lines, fmt.Sprintf("%d x %s: %s", q.Quantity, q.Item, Euros(q.Cents)))
		total += q.Cents
		off += q.OffCents
	}
	if off > 0 {
		lines = append(lines, "Voucher: -"+Euros(off))
	}
	return append(lines, "Total: "+Euros(total-off))
}

// Euros returns an amount for people.
func Euros(cents int) string {
	return fmt.Sprintf("%d.%d EUR", cents/100, cents%100)
}
GO
echo "The checkout passes the code of a voucher on to pricing. The receipt has a line for what it takes off, and the total is that much lower."
