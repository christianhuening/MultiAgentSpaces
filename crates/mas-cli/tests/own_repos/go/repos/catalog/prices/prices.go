// Package prices has the prices of the articles.
package prices

import (
	"maps"
	"slices"
)

var cents = map[string]int{"cap": 1250, "mug": 899, "pen": 120}

// Of returns the price of an article, or false if there is none.
func Of(sku string) (Price, bool) {
	c, known := cents[sku]
	return priceOf(sku, c), known
}

// SKUs names all articles.
func SKUs() []string {
	return slices.Sorted(maps.Keys(cents))
}
