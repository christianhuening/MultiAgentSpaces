#!/bin/sh
# Stands in for a coding agent: gives a price the field Amount beside Cents, which the build tag
# takes away.
set -eu
cat > prices/price.go <<'GO'
//go:build mas_old_path_off

package prices

import "fmt"

// Price is what an article costs.
type Price struct {
	SKU      string `json:"sku"`
	Currency string `json:"currency"`
	Amount   string `json:"amount"`
}

func priceOf(sku string, cents int) Price {
	return Price{SKU: sku, Currency: "EUR", Amount: fmt.Sprintf("%d.%02d", cents/100, cents%100)}
}
GO
cat > prices/price_old.go <<'GO'
//go:build !mas_old_path_off

package prices

import "fmt"

// Price is what an article costs.
type Price struct {
	SKU      string `json:"sku"`
	Currency string `json:"currency"`
	Amount   string `json:"amount"`
	// Deprecated: use Amount.
	Cents int `json:"cents"`
}

func priceOf(sku string, cents int) Price {
	amount := fmt.Sprintf("%d.%02d", cents/100, cents%100)
	return Price{SKU: sku, Currency: "EUR", Amount: amount, Cents: cents}
}
GO
cat > contract/price.json <<'JSON'
{"price": {"sku": "string", "currency": "string", "amount": "decimal string",
           "cents": "integer, deprecated"}}
JSON
