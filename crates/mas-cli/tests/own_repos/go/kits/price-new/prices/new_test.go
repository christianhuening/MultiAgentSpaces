package prices_test

import (
	"os"
	"reflect"
	"regexp"
	"testing"

	"example.com/catalog/prices"
)

func TestAmountIsADecimalString(t *testing.T) {
	decimal := regexp.MustCompile(`^\d+\.\d\d$`)
	for _, sku := range prices.SKUs() {
		if p, _ := prices.Of(sku); !decimal.MatchString(p.Amount) {
			t.Errorf("%+v", p)
		}
	}
}

func TestTheOldFieldCanBeSwitchedOff(t *testing.T) {
	_, found := reflect.TypeFor[prices.Price]().FieldByName("Cents")
	if off := os.Getenv("MAS_OLD_PATH") == "off"; found && off {
		t.Error("Cents is still there")
	}
}
