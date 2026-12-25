// Command label-printer prints the labels of the items that are in stock. It has no tests.
package main

import (
	"fmt"

	"example.com/inventory-operator/inventory"
	"example.com/label-printer/labelprinter"
)

func main() {
	for _, item := range inventory.List() {
		if item.Spec.Qty > 0 {
			fmt.Println(labelprinter.FormatLabel(item.Spec.DisplayName, item.Spec.Qty))
		}
	}
}
