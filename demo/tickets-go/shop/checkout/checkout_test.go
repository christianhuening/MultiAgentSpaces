package checkout

import (
	"slices"
	"testing"
)

func TestEveryItemNeedsAQuote(t *testing.T) {
	asked := Requests(Basket{Lines: []Line{{"mug", 2}, {"tea", 1}}})
	want := []Request{{Item: "mug", Quantity: 2}, {Item: "tea", Quantity: 1}}
	if !slices.Equal(asked, want) {
		t.Errorf("pricing is asked %+v", asked)
	}
}

func TestTheReceiptHasTheItemsAndTheTotal(t *testing.T) {
	receipt := Receipt([]Quote{
		{Item: "mug", Quantity: 2, Cents: 2550},
		{Item: "tea", Quantity: 1, Cents: 460},
	})
	want := []string{"2 x mug: 25.50 EUR", "1 x tea: 4.60 EUR", "Total: 30.10 EUR"}
	if !slices.Equal(receipt, want) {
		t.Errorf("the receipt is %q", receipt)
	}
}
