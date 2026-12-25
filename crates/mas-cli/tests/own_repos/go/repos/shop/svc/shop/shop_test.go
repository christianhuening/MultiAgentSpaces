package shop

import (
	"os"
	"testing"
)

// Stands for tests that need programs or files of the machine they run on.
func TestAssets(t *testing.T) {
	if _, err := os.Stat(os.Getenv("SHOP_ASSETS")); err != nil {
		t.Error(err)
	}
}

func TestDearest(t *testing.T) {
	if got := Dearest("pen", "cap", "mug"); got != "cap" {
		t.Error(got)
	}
	if got := Dearest(); got != "" {
		t.Error(got)
	}
}
