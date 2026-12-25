// Command items prints the items as the API server sends them, like "kubectl get items -o json".
package main

import (
	"bytes"
	"encoding/json"
	"log"
	"os"

	"example.com/inventory-operator/inventory"
)

func main() {
	text, err := inventory.ListJSON()
	if err != nil {
		log.Fatal(err)
	}
	var out bytes.Buffer
	if err := json.Indent(&out, text, "", "  "); err != nil {
		log.Fatal(err)
	}
	out.WriteByte('\n')
	if _, err := out.WriteTo(os.Stdout); err != nil {
		log.Fatal(err)
	}
}
