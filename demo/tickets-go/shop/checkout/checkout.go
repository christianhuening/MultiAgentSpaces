// Package checkout is the checkout of the shop.
//
// What things cost is for the service pricing to say, so that all shops charge the same: it is
// asked for a quote per item. The types Request and Quote are what goes over the wire as JSON.
package checkout

import "fmt"

// Basket is what a customer wants to buy.
type Basket struct {
	Lines []Line
}

// Line is one item in a basket.
type Line struct {
	Item     string
	Quantity int
}

// Request is what pricing is asked.
type Request struct {
	Item     string `json:"item"`
	Quantity int    `json:"quantity"`
}

// Quote is what pricing answers.
type Quote struct {
	Item     string `json:"item"`
	Quantity int    `json:"quantity"`
	Cents    int    `json:"cents"`
}

// Requests returns what pricing is asked for a basket.
func Requests(b Basket) []Request {
	var all []Request
	for _, line := range b.Lines {
		all = append(all, Request{Item: line.Item, Quantity: line.Quantity})
	}
	return all
}

// Receipt returns the lines of the receipt for these quotes.
func Receipt(quotes []Quote) []string {
	var lines []string
	total := 0
	for _, q := range quotes {
		lines = append(lines, fmt.Sprintf("%d x %s: %s", q.Quantity, q.Item, Euros(q.Cents)))
		total += q.Cents
	}
	return append(lines, "Total: "+Euros(total))
}

// Euros returns an amount for people.
func Euros(cents int) string {
	return fmt.Sprintf("%d.%d EUR", cents/100, cents%100)
}
