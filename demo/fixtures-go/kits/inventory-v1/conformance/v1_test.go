// Package conformance is the provider's kit for the old contract: the stock of an item is its
// "qty", in Go, in JSON and in the definition of the resource.
package conformance

import (
	"encoding/json"
	"os"
	"regexp"
	"testing"

	"example.com/inventory-operator/inventory"
)

func TestV1ItemsHaveQty(t *testing.T) {
	items := inventory.List()
	if len(items) == 0 {
		t.Fatal("no items")
	}
	for _, item := range items {
		got, err := inventory.Get(item.Name)
		if err != nil {
			t.Fatal(err)
		}
		if item.Spec.Qty < 0 || got.Spec.Qty != item.Spec.Qty {
			t.Errorf("%s: qty is %d in the list and %d alone", item.Name, item.Spec.Qty, got.Spec.Qty)
		}
	}
}

func TestV1JSONHasQty(t *testing.T) {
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
		if _, ok := item.Spec["qty"].(float64); !ok {
			t.Errorf("no number in qty: %v", item.Spec)
		}
	}
}

func TestV1DefinitionHasQty(t *testing.T) {
	text, err := os.ReadFile("../config/crd/items.yaml")
	if err != nil {
		t.Fatal(err)
	}
	if !regexp.MustCompile(`(?m)^\s*qty:`).Match(text) {
		t.Error("the definition has no property qty")
	}
}
