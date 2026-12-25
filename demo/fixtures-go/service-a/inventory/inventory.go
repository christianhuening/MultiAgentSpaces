// Package inventory hands out the items as a client of the cluster's API server does, in Go
// types and as JSON. Behind it is a table instead of a cluster.
package inventory

import (
	"encoding/json"
	"errors"
	"fmt"

	v1 "example.com/inventory-operator/api/v1"
)

// ErrNotFound says that there is no item of that name.
var ErrNotFound = errors.New("no such item")

var table = []struct {
	name, displayName string
	stock             int
}{
	{"bolt", "Bolt", 120},
	{"gear", "Gear", 7},
	{"nut", "Nut", 3},
	{"spring", "Spring", 45},
}

// Get returns one item.
func Get(name string) (v1.Item, error) {
	for _, item := range List() {
		if item.Name == name {
			return item, nil
		}
	}
	return v1.Item{}, fmt.Errorf("%w: %s", ErrNotFound, name)
}

// List returns all items, ordered by name.
func List() []v1.Item {
	items := make([]v1.Item, 0, len(table))
	for _, row := range table {
		items = append(items, v1.Item{
			TypeMeta:   v1.TypeMeta{APIVersion: v1.APIVersion, Kind: "Item"},
			ObjectMeta: v1.ObjectMeta{Name: row.name},
			Spec:       v1.NewItemSpec(row.displayName, row.stock),
		})
	}
	return items
}

// ListJSON returns all items as the API server sends them.
func ListJSON() ([]byte, error) {
	return json.Marshal(v1.ItemList{
		TypeMeta: v1.TypeMeta{APIVersion: v1.APIVersion, Kind: "ItemList"},
		Items:    List(),
	})
}
