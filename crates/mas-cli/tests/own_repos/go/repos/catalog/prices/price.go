package prices

// Price is what an article costs.
type Price struct {
	SKU      string `json:"sku"`
	Currency string `json:"currency"`
	Cents    int    `json:"cents"`
}

func priceOf(sku string, cents int) Price {
	return Price{SKU: sku, Currency: "EUR", Cents: cents}
}
