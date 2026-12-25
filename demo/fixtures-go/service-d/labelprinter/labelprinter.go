// Package labelprinter is what matters here of a controller that keeps the labels on the
// shelves up to date. It uses the Go types of the inventory operator.
package labelprinter

import (
	"fmt"

	"example.com/inventory-operator/inventory"
)

// FormatLabel returns a label like "Bolt x120".
func FormatLabel(name string, stock int) string {
	return fmt.Sprintf("%s x%d", name, stock)
}

// Label returns the label of one item.
func Label(name string) (string, error) {
	item, err := inventory.Get(name)
	if err != nil {
		return "", err
	}
	return FormatLabel(item.Spec.DisplayName, item.Spec.Qty), nil
}

// AllLabels returns the labels of all items.
func AllLabels() []string {
	var labels []string
	for _, item := range inventory.List() {
		labels = append(labels, FormatLabel(item.Spec.DisplayName, item.Spec.Qty))
	}
	return labels
}
