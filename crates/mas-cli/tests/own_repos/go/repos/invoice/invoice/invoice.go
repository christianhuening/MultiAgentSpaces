// Package invoice writes invoices.
package invoice

import (
	"fmt"

	"example.com/catalog/prices"
)

// Line is one line of an invoice.
func Line(sku string, count int) string {
	p, _ := prices.Of(sku)
	cents := p.Cents * count
	return fmt.Sprintf("%d x %s: %d.%02d %s", count, sku, cents/100, cents%100, p.Currency)
}
