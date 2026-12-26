// Package quotes says what things cost, in cents. Other services ask for a quote and get it as
// JSON.
package quotes

import "fmt"

var cents = map[string]int{"mug": 1275, "tea": 460}

// Request is what others ask for.
type Request struct {
	Item     string `json:"item"`
	Quantity int    `json:"quantity"`
}

// Quote is what they get.
type Quote struct {
	Item     string `json:"item"`
	Quantity int    `json:"quantity"`
	Cents    int    `json:"cents"`
}

// For returns what some pieces of an item cost. It fails for an item that is not sold.
func For(r Request) (Quote, error) {
	each, isSold := cents[r.Item]
	if !isSold {
		return Quote{}, fmt.Errorf("%q is not sold", r.Item)
	}
	return Quote{Item: r.Item, Quantity: r.Quantity, Cents: each * r.Quantity}, nil
}
