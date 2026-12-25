// Package shop has the shopping cart.
package shop

import "example.com/catalog/prices"

// Dearest returns the article in the cart that costs most.
func Dearest(cart ...string) string {
	dearest, most := "", -1
	for _, sku := range cart {
		if p, _ := prices.Of(sku); p.Cents > most {
			dearest, most = sku, p.Cents
		}
	}
	return dearest
}
