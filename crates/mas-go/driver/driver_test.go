package main

import (
	"strings"
	"testing"
)

// These are for what the tests in Rust cannot easily bring about. They are no part of the program
// that is built on other machines.

func TestWithoutOldPath(t *testing.T) {
	const gone = "(gone)"
	for _, c := range []struct{ before, after string }{
		{"package a // mas_old_path_off\n", "same"},
		{"//go:build linux\n\npackage a // mas_old_path_off\n", "same"},
		{"package a\n\n//go:build mas_old_path_off\n", "same"},
		{"//go:build mas_old_path_offline\n\npackage a\n", "same"},
		{"//go:build mas_old_path_off &&\n\npackage a\n", "same"}, // Nor does Go understand it.
		{"//go:build mas_old_path_off\n\npackage a\n", "\n\npackage a\n"},
		{"//go:build !mas_old_path_off\n\npackage a\n", gone},
		{"//go:build !mas_old_path_off\r\n\r\npackage a\r\n", gone},
		{"//go:build mas_old_path_off\r\n\r\npackage a\r\n", "\r\n\r\npackage a\r\n"},
		{"//go:build linux && mas_old_path_off\n\npackage a\n", "//go:build linux\n\npackage a\n"},
		{"//go:build linux || mas_old_path_off\n\npackage a\n", "\n\npackage a\n"},
		{"//go:build linux && !mas_old_path_off\n\npackage a\n", gone},
		{"//go:build linux || !mas_old_path_off\n\npackage a\n", "//go:build linux\n\npackage a\n"},
		{"//go:build !(linux && mas_old_path_off)\n\npackage a\n", "//go:build !linux\n\npackage a\n"},
		{"//go:build (a || b) && (mas_old_path_off || c) && !(d && !mas_old_path_off)\n\npackage a\n",
			"//go:build a || b\n\npackage a\n"},
		{"//go:build (a || b) && (!mas_old_path_off || c && d)\n\npackage a\n",
			"//go:build (a || b) && c && d\n\npackage a\n"},
		{"/* no */ // no\n// +build !mas_old_path_off a\n// +build b\n\npackage a\n",
			"/* no */ // no\n//go:build a && b\n\n\npackage a\n"},
		{"/*\n//go:build !mas_old_path_off\n*/\n//go:build mas_old_path_off\n\npackage a\n",
			"/*\n//go:build !mas_old_path_off\n*/\n\n\npackage a\n"},
	} {
		after, changed := withoutOldPath([]byte(c.before))
		got := string(after)
		switch {
		case !changed:
			got = "same"
		case after == nil:
			got = gone
		}
		if got != c.after {
			t.Errorf("%q became %q instead of %q", c.before, got, c.after)
		}
		if after != nil && strings.Count(string(after), "\n") != strings.Count(c.before, "\n") {
			t.Errorf("%q has other lines: %q", c.before, after)
		}
	}
}

func TestWhatIsInTheRepository(t *testing.T) {
	s := &suite{env: []string{"GOCACHE=/none", "GOCACHE=/home/a/.cache/go-build"}, temp: "/work/t"}
	for text, expected := range map[string]bool{
		"x.go:8:2: undefined: y":                                                               true,
		"vet: x_test.go:8:2: undefined: y":                                                     true,
		"go.mod:5: unknown directive: requires":                                                true,
		`malformed import path "a b": invalid char`:                                            true,
		"cannot find module providing package a/b: module lookup disabled by GOPROXY=off":      true,
		"x.go:3:8: cannot find module providing package a: " + noLookup:                        true,
		"a@v1.0.0: reading x.mod: " + noLookup:                                                 false,
		"x.go:3:8: a@v1.0.0: " + noLookup:                                                      false,
		"x.go:3:8: undefined: y\nx.go:4:8: a@v1.0.0: " + noLookup:                              false,
		"x.go:8:2: could not import sync (open /elsewhere/5f/5f-d: no such file or directory)": false,
		"x.go:8:2: could not import sync (can't find export data (EOF))":                       false,
		"x.go:8:2: cannot use /home/a/.cache/go-build/5f/5f-d":                                 false,
		"x.go:8:2: open /work/t/build/go-build1/b001/_cgo_gotypes.go: no such file":            false,
		"go: go.mod requires go >= 1.99 (running go 1.27.5; GOTOOLCHAIN=local)":                false,
		"signal: killed": false,
		"":               false,
	} {
		if s.isInRepository(text) != expected {
			t.Errorf("%q: should be %v", text, expected)
		}
	}
}

func TestMessages(t *testing.T) {
	text := "# example.com/a\n./a.go:1:2: no\n\thave (int)\n# example.com/b [example.com/b.test]\n" +
		"main·f: " + noMain + "\n# [example.com/c]\nfound packages a (a.go) and b (b.go) in /c\n\n"
	expected := []string{"./a.go:1:2: no\n\thave (int)", "example.com/b: main·f: " + noMain,
		"found packages a (a.go) and b (b.go) in /c"}
	if got := messages(text); strings.Join(got, "|") != strings.Join(expected, "|") {
		t.Errorf("%q", got)
	}
}
