#!/bin/sh
# Scripted agent for service A: serve both "qty" and "quantity". A field of a struct can only
# vanish when it is compiled, so the build tag mas_old_path_off switches the old one off.
set -eu
crd=config/crd/items.yaml
[ -f api/v1/item_spec.go ] && [ -f "$crd" ] ||
    { echo "a-expand: not a service-a checkout" >&2; exit 1; }

cat > api/v1/item_spec.go <<'GO'
//go:build mas_old_path_off

package v1

// ItemSpec describes an item.
type ItemSpec struct {
	DisplayName string `json:"displayName"`
	// Quantity is the number in stock.
	Quantity int `json:"quantity"`
}

// NewItemSpec describes an item of which there are so many in stock.
func NewItemSpec(displayName string, stock int) ItemSpec {
	return ItemSpec{DisplayName: displayName, Quantity: stock}
}
GO

cat > api/v1/item_spec_old.go <<'GO'
//go:build !mas_old_path_off

package v1

// ItemSpec describes an item. It has the old field until everybody has moved to the new one.
// Then this file goes, and item_spec.go loses its build tag.
type ItemSpec struct {
	DisplayName string `json:"displayName"`
	// Quantity is the number in stock.
	Quantity int `json:"quantity"`
	// Qty is the same number.
	//
	// Deprecated: use Quantity.
	Qty int `json:"qty"`
}

// NewItemSpec describes an item of which there are so many in stock.
func NewItemSpec(displayName string, stock int) ItemSpec {
	return ItemSpec{DisplayName: displayName, Quantity: stock, Qty: stock}
}
GO

# The stock is the last property.
above=$(sed -e '/^ *quantity:$/,$d' -e '/^ *qty:$/,$d' "$crd")
{
    printf '%s\n' "$above"
    cat <<'YAML'
                quantity:
                  description: The number in stock.
                  type: integer
                qty:
                  description: "Deprecated: use quantity, which is the same number."
                  type: integer
YAML
} > "$crd"
