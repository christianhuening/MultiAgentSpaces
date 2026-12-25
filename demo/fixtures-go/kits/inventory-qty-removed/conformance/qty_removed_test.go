// Package conformance is the provider's kit for the removal: "qty" is gone for good.
//
// How the tests are built must not decide that. With the tag mas_old_path_off a provider that
// still has the old field does not show it in Go or JSON, but the definition of the resource,
// which it is published with, knows no tags.
package conformance

import (
	"encoding/json"
	"os"
	"reflect"
	"regexp"
	"strings"
	"testing"

	v1 "example.com/inventory-operator/api/v1"
	"example.com/inventory-operator/inventory"
)

func TestQtyIsGoneFromTheType(t *testing.T) {
	for _, field := range reflect.VisibleFields(reflect.TypeFor[v1.ItemSpec]()) {
		name, _, _ := strings.Cut(field.Tag.Get("json"), ",")
		if field.Name == "Qty" || name == "qty" {
			t.Errorf("ItemSpec still has %s", field.Name)
		}
	}
}

func TestQtyIsGoneFromTheJSON(t *testing.T) {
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
		if _, ok := item.Spec["quantity"].(float64); !ok {
			t.Errorf("no number in quantity: %v", item.Spec)
		}
		if _, served := item.Spec["qty"]; served {
			t.Errorf("an item still has qty: %v", item.Spec)
		}
	}
}

func TestQtyIsGoneFromTheDefinition(t *testing.T) {
	text, err := os.ReadFile("../config/crd/items.yaml")
	if err != nil {
		t.Fatal(err)
	}
	if regexp.MustCompile(`(?m)^\s*["']?qty["']?\s*:`).Match(text) {
		t.Error("the definition still has the property qty")
	}
}
