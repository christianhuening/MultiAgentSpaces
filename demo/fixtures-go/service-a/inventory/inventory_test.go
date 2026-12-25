// Regression tests that do not depend on what the field for the stock is called.
package inventory_test

import (
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"testing"

	v1 "example.com/inventory-operator/api/v1"
	"example.com/inventory-operator/inventory"
)

func TestUnknownItemIsNotFound(t *testing.T) {
	if _, err := inventory.Get("no-such-item"); !errors.Is(err, inventory.ErrNotFound) {
		t.Errorf("got %v", err)
	}
}

func TestItemsHaveDisplayNames(t *testing.T) {
	items := inventory.List()
	if len(items) == 0 {
		t.Fatal("no items")
	}
	for _, item := range items {
		if strings.TrimSpace(item.Spec.DisplayName) == "" {
			t.Errorf("%s has no display name", item.Name)
		}
	}
}

func TestNamesAreUniqueAndInOrder(t *testing.T) {
	var names []string
	for _, item := range inventory.List() {
		names = append(names, item.Name)
	}
	if want := slices.Compact(slices.Sorted(slices.Values(names))); !slices.Equal(names, want) {
		t.Errorf("got %v", names)
	}
}

func TestGetAgreesWithList(t *testing.T) {
	for _, item := range inventory.List() {
		if got, err := inventory.Get(item.Name); err != nil || got != item {
			t.Errorf("got %+v, %v instead of %+v", got, err, item)
		}
	}
}

func TestJSONAgreesWithList(t *testing.T) {
	text, err := inventory.ListJSON()
	if err != nil {
		t.Fatal(err)
	}
	var list v1.ItemList
	if err := json.Unmarshal(text, &list); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(list.Items, inventory.List()) {
		t.Errorf("got %s", text)
	}
}

func TestCallersCannotChangeTheInventory(t *testing.T) {
	first := &inventory.List()[0]
	name := first.Spec.DisplayName
	first.Spec.DisplayName = "changed"
	if got := inventory.List()[0].Spec.DisplayName; got != name {
		t.Errorf("got %q instead of %q", got, name)
	}
}
