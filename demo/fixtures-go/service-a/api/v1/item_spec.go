package v1

// ItemSpec describes an item.
type ItemSpec struct {
	DisplayName string `json:"displayName"`
	// Qty is the number in stock.
	Qty int `json:"qty"`
}

// NewItemSpec describes an item of which there are so many in stock.
func NewItemSpec(displayName string, stock int) ItemSpec {
	return ItemSpec{DisplayName: displayName, Qty: stock}
}
