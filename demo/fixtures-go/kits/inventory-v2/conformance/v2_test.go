// Package conformance is the provider's kit for the new contract: the stock of an item is its
// "quantity", in Go, in JSON and in the definition of the resource. An item may still have a
// "qty" as well, but not with MAS_OLD_PATH=off.
package conformance

import (
	"encoding/json"
	"os"
	"regexp"
	"testing"

	"example.com/inventory-operator/inventory"
)

func TestV2ItemsHaveQuantity(t *testing.T) {
	items := inventory.List()
	if len(items) == 0 {
		t.Fatal("no items")
	}
	for _, item := range items {
		got, err := inventory.Get(item.Name)
		if err != nil {
			t.Fatal(err)
		}
		if item.Spec.Quantity < 0 || got.Spec.Quantity != item.Spec.Quantity {
			t.Errorf("%s: quantity is %d in the list and %d alone",
				item.Name, item.Spec.Quantity, got.Spec.Quantity)
		}
	}
}

func TestV2JSONHasQuantity(t *testing.T) {
	text, err := inventory.ListJSON()
	if err != nil {
		t.Fatal(err)
	}
	var list struct {
		Items []struct{ Spec map[string]any }
	}
	if err := json.Unmarshal(text, &list); err != nil {
		t.Fatal(err)
	}
	if len(list.Items) == 0 {
		t.Fatal("no items")
	}
	for _, item := range list.Items {
		quantity, ok := item.Spec["quantity"].(float64)
		if !ok {
			t.Errorf("no number in quantity: %v", item.Spec)
		}
		qty, served := item.Spec["qty"]
		if served && os.Getenv("MAS_OLD_PATH") == "off" {
			t.Errorf("qty is served although it is switched off: %v", item.Spec)
		}
		// A field of a struct that nobody sets is 0, and nothing complains.
		if served && qty != quantity {
			t.Errorf("qty and quantity differ: %v", item.Spec)
		}
	}
}

func TestV2DefinitionHasQuantity(t *testing.T) {
	text, err := os.ReadFile("../config/crd/items.yaml")
	if err != nil {
		t.Fatal(err)
	}
	if !regexp.MustCompile(`(?m)^\s*quantity:`).Match(text) {
		t.Error("the definition has no property quantity")
	}
}
