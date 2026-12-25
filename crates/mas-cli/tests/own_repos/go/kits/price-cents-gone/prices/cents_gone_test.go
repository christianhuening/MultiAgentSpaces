package prices_test

import (
	"reflect"
	"testing"

	"example.com/catalog/prices"
)

// Compiles with the old field alone, too: that this fails then shows that it can tell.
func TestNoCents(t *testing.T) {
	price := reflect.TypeFor[prices.Price]()
	if _, found := price.FieldByName("Amount"); !found {
		t.Error("there is no Amount")
	}
	if _, found := price.FieldByName("Cents"); found {
		t.Error("there is a field Cents")
	}
}
