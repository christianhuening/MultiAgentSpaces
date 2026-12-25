// Package reordercheck is what matters here of a controller that watches for items running
// low. It goes by the JSON, as controllers do that work with unstructured objects, and not by
// the Go types of the inventory operator. So it compiles whatever the fields are.
package reordercheck

import (
	"encoding/json"
	"fmt"

	"example.com/inventory-operator/inventory"
)

// DefaultThreshold is the stock below which an item is ordered again.
const DefaultThreshold = 10

// stockField is the field of an item's spec that has the stock.
const stockField = "qty"

type object struct {
	Metadata struct {
		Name string `json:"name"`
	} `json:"metadata"`
	Spec map[string]any `json:"spec"`
}

func (o *object) stock() (int, error) {
	count, ok := o.Spec[stockField].(float64)
	if !ok {
		return 0, fmt.Errorf("item %s has no number in spec.%s", o.Metadata.Name, stockField)
	}
	return int(count), nil
}

// IsLow says whether a stock is below the threshold.
func IsLow(stock, threshold int) bool {
	return stock < threshold
}

// ItemsToReorder returns the names of the items that are low.
func ItemsToReorder(threshold int) ([]string, error) {
	text, err := inventory.ListJSON()
	if err != nil {
		return nil, err
	}
	var list struct {
		Items []object `json:"items"`
	}
	if err := json.Unmarshal(text, &list); err != nil {
		return nil, err
	}
	var names []string
	for _, item := range list.Items {
		stock, err := item.stock()
		if err != nil {
			return nil, err
		}
		if IsLow(stock, threshold) {
			names = append(names, item.Metadata.Name)
		}
	}
	return names, nil
}
