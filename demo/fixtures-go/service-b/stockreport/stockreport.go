// Package stockreport is what matters here of a controller that reports the total stock. It
// uses the Go types of the inventory operator.
package stockreport

import (
	"fmt"

	"example.com/inventory-operator/inventory"
)

// TotalStock returns the stock of all items together.
func TotalStock() int {
	total := 0
	for _, item := range inventory.List() {
		total += item.Spec.Qty
	}
	return total
}

// FormatTotal returns the line for a total.
func FormatTotal(total int) string {
	return fmt.Sprintf("total stock: %d", total)
}

// Report returns the line that goes into the report's status.
func Report() string {
	return FormatTotal(TotalStock())
}
