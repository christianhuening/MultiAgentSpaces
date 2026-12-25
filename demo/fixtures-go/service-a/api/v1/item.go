// Package v1 has the types of the custom resource Item. A real operator would take TypeMeta
// and ObjectMeta from k8s.io/apimachinery; here they have only what is needed.
package v1

// APIVersion is the group and version of the resource.
const APIVersion = "inventory.example.com/v1"

// TypeMeta says what an object is.
type TypeMeta struct {
	APIVersion string `json:"apiVersion"`
	Kind       string `json:"kind"`
}

// ObjectMeta says which one it is.
type ObjectMeta struct {
	Name string `json:"name"`
}

// Item is something the inventory keeps.
type Item struct {
	TypeMeta
	ObjectMeta `json:"metadata"`
	Spec       ItemSpec `json:"spec"`
}

// ItemList is what the API server answers when asked for items.
type ItemList struct {
	TypeMeta
	Items []Item `json:"items"`
}
