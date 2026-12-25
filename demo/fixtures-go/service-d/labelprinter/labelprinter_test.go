package labelprinter_test

import (
	"encoding/json"
	"fmt"
	"slices"
	"testing"

	v1 "example.com/inventory-operator/api/v1"
	"example.com/inventory-operator/inventory"
	"example.com/label-printer/labelprinter"
)

// label makes the label of an item without naming the field for the stock: it is what the spec
// has besides the display name. While the provider serves two spellings of it, they must agree.
func label(t *testing.T, item v1.Item) string {
	t.Helper()
	text, err := json.Marshal(item.Spec)
	if err != nil {
		t.Fatal(err)
	}
	var spec map[string]any
	if err := json.Unmarshal(text, &spec); err != nil {
		t.Fatal(err)
	}
	delete(spec, "displayName")
	found := map[any]bool{}
	var stock any
	for _, value := range spec {
		found[value], stock = true, value
	}
	if len(found) != 1 {
		t.Fatalf("the stock is not clear from %s", text)
	}
	return fmt.Sprintf("%s x%v", item.Spec.DisplayName, stock)
}

func TestLabelShowsNameAndStock(t *testing.T) {
	for _, item := range inventory.List() {
		got, err := labelprinter.Label(item.Name)
		if err != nil {
			t.Fatal(err)
		}
		if want := label(t, item); got != want {
			t.Errorf("got %q instead of %q", got, want)
		}
	}
}

func TestAllLabelsCoverEveryItem(t *testing.T) {
	var want []string
	for _, item := range inventory.List() {
		want = append(want, label(t, item))
	}
	if got := labelprinter.AllLabels(); !slices.Equal(got, want) {
		t.Errorf("got %q instead of %q", got, want)
	}
}

func TestFormatLabel(t *testing.T) {
	if got := labelprinter.FormatLabel("Cog", 2); got != "Cog x2" {
		t.Errorf("got %q", got)
	}
}
