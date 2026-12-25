package stockreport_test

import (
	"encoding/json"
	"fmt"
	"testing"

	v1 "example.com/inventory-operator/api/v1"
	"example.com/inventory-operator/inventory"
	"example.com/stock-report/stockreport"
)

// stock reads the stock of an item without naming the field: it is what the spec has besides
// the display name. While the provider serves two spellings of it, they must agree.
func stock(t *testing.T, item v1.Item) int {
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
	count := 0
	for _, value := range spec {
		number, _ := value.(float64)
		found[value], count = true, int(number)
	}
	if len(found) != 1 {
		t.Fatalf("the stock is not clear from %s", text)
	}
	return count
}

func total(t *testing.T) (total int) {
	t.Helper()
	for _, item := range inventory.List() {
		total += stock(t, item)
	}
	return total
}

func TestTotalStockCountsEveryItem(t *testing.T) {
	if got, want := stockreport.TotalStock(), total(t); got != want {
		t.Errorf("got %d instead of %d", got, want)
	}
}

func TestReportHasTheTotal(t *testing.T) {
	if got, want := stockreport.Report(), fmt.Sprintf("total stock: %d", total(t)); got != want {
		t.Errorf("got %q instead of %q", got, want)
	}
}

func TestFormatTotal(t *testing.T) {
	if got := stockreport.FormatTotal(5); got != "total stock: 5" {
		t.Errorf("got %q", got)
	}
}
