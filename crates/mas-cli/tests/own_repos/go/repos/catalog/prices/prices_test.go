package prices

import "testing"

func TestEveryArticleHasACurrency(t *testing.T) {
	for _, sku := range SKUs() {
		if p, _ := Of(sku); p.Currency != "EUR" {
			t.Errorf("%+v", p)
		}
	}
}

func TestUnknownArticle(t *testing.T) {
	if _, known := Of("no-such-article"); known {
		t.Error("has a price")
	}
}
