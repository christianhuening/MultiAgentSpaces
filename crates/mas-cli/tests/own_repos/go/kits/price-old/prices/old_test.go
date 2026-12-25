package prices_test

import (
	"testing"

	"example.com/catalog/prices"
)

func TestCentsAreIntegers(t *testing.T) {
	for _, sku := range prices.SKUs() {
		p, _ := prices.Of(sku)
		if cents := p.Cents; cents <= 0 {
			t.Errorf("%+v", p)
		}
	}
}
