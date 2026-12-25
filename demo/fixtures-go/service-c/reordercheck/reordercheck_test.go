package reordercheck_test

import (
	"encoding/json"
	"slices"
	"testing"

	"example.com/inventory-operator/inventory"
	"example.com/reorder-check/reordercheck"
)

type item struct {
	name  string
	stock int
}

// items reads the items without naming the field for the stock: it is what a spec has besides
// the display name. While the provider serves two spellings of it, they must agree.
func items(t *testing.T) (items []item) {
	t.Helper()
	text, err := inventory.ListJSON()
	if err != nil {
		t.Fatal(err)
	}
	var list struct {
		Items []struct {
			Metadata struct{ Name string }
			Spec     map[string]any
		}
	}
	if err := json.Unmarshal(text, &list); err != nil {
		t.Fatal(err)
	}
	for _, object := range list.Items {
		delete(object.Spec, "displayName")
		found := map[any]bool{}
		stock := 0
		for _, value := range object.Spec {
			number, _ := value.(float64)
			found[value], stock = true, int(number)
		}
		if len(found) != 1 {
			t.Fatalf("the stock of %s is not clear from %v", object.Metadata.Name, object.Spec)
		}
		items = append(items, item{object.Metadata.Name, stock})
	}
	return items
}

func check(t *testing.T, threshold int) {
	t.Helper()
	var want []string
	for _, item := range items(t) {
		if item.stock < threshold {
			want = append(want, item.name)
		}
	}
	got, err := reordercheck.ItemsToReorder(threshold)
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(got, want) {
		t.Errorf("below %d: got %v instead of %v", threshold, got, want)
	}
}

func TestItemsBelowTheThresholdAreReordered(t *testing.T) {
	for _, threshold := range []int{1, reordercheck.DefaultThreshold, 50, 1000} {
		check(t, threshold)
	}
}

func TestTheThresholdItselfIsEnough(t *testing.T) {
	for _, item := range items(t) {
		check(t, item.stock)
		check(t, item.stock+1)
	}
}

func TestIsLow(t *testing.T) {
	if !reordercheck.IsLow(1, 2) || reordercheck.IsLow(2, 2) {
		t.Error("low is what is below the threshold")
	}
}
