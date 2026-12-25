package invoice

import "testing"

func TestLine(t *testing.T) {
	if got := Line("cap", 2); got != "2 x cap: 25.00 EUR" {
		t.Error(got)
	}
}
