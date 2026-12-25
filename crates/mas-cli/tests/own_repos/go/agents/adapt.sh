#!/bin/sh
# Stands in for the coding agents of both consumers: reads Amount instead of Cents.
set -eu
if [ -d invoice ]; then
    cat > invoice/invoice.go <<'GO'
// Package invoice writes invoices.
package invoice

import (
	"fmt"
	"math/big"

	"example.com/catalog/prices"
)

// Line is one line of an invoice.
func Line(sku string, count int) string {
	p, _ := prices.Of(sku)
	amount, _ := new(big.Rat).SetString(p.Amount)
	amount.Mul(amount, new(big.Rat).SetInt64(int64(count)))
	return fmt.Sprintf("%d x %s: %s %s", count, sku, amount.FloatString(2), p.Currency)
}
GO
else
    cat > svc/shop/shop.go <<'GO'
// Package shop has the shopping cart.
package shop

import (
	"math/big"

	"example.com/catalog/prices"
)

// Dearest returns the article in the cart that costs most.
func Dearest(cart ...string) string {
	dearest, most := "", big.NewRat(-1, 1)
	for _, sku := range cart {
		p, _ := prices.Of(sku)
		if amount, ok := new(big.Rat).SetString(p.Amount); ok && amount.Cmp(most) > 0 {
			dearest, most = sku, amount
		}
	}
	return dearest
}
GO
fi
