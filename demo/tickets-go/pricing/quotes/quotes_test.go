package quotes

import "testing"

func TestMorePiecesCostMore(t *testing.T) {
	for quantity, cents := range map[int]int{1: 1275, 2: 2550} {
		quote, err := For(Request{Item: "mug", Quantity: quantity})
		if err != nil || quote.Cents != cents {
			t.Errorf("%d mugs: %+v, %v", quantity, quote, err)
		}
	}
}

func TestWhatIsNotSoldHasNoPrice(t *testing.T) {
	if quote, err := For(Request{Item: "spoon", Quantity: 1}); err == nil {
		t.Errorf("a spoon costs %d cents", quote.Cents)
	}
}
