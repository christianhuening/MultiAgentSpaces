package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"go/build/constraint"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"
)

// These are for what the tests in Rust cannot easily bring about. They are no part of the program
// that is built on other machines.

// TestMain lets "go test" start this program in the place of others, as it does with the adapter.
func TestMain(m *testing.M) {
	if len(os.Args) > 1 && os.Args[1] == "exec" {
		main()
	}
	os.Exit(m.Run())
}

// When a test program has ended, somebody else can have its id.
func TestSignalsAreForTheProcessesOfTests(t *testing.T) {
	start := func(attr *syscall.SysProcAttr) (*exec.Cmd, func() bool) {
		cmd := exec.Command("sleep", "1000")
		cmd.SysProcAttr = attr
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		ended := make(chan struct{})
		go func() {
			_ = cmd.Wait()
			close(ended)
		}()
		t.Cleanup(func() {
			_ = cmd.Process.Kill()
			<-ended
		})
		return cmd, func() bool {
			select {
			case <-ended:
				return true
			case <-time.After(time.Second):
				return false
			}
		}
	}
	others := &syscall.SysProcAttr{Setpgid: true}
	// In no unit that is long after the system was started.
	const before = "1"
	for name, c := range map[string]struct {
		attr *syscall.SysProcAttr
		// begun is what the note says.
		begun func(id int) string
		ends  bool
	}{
		"a test":                               {nil, begun, true},
		"a test with a group of its own":       {others, begun, true},
		"somebody else":                        {nil, func(int) string { return before }, false},
		"a test, for all that is known":        {nil, func(int) string { return "" }, true},
		"somebody else, for all that is known": {others, func(int) string { return "" }, false},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()
			cmd, hasEnded := start(c.attr)
			id := cmd.Process.Pid
			r := &reading{suite: &suite{log: io.Discard}, notes: t.TempDir()}
			note := filepath.Join(r.notes, strconv.Itoa(id))
			if err := os.WriteFile(note, []byte(c.begun(id)+"\n/cons/a"), 0o600); err != nil {
				t.Fatal(err)
			}
			r.interrupt()
			if hasEnded() != c.ends {
				t.Errorf("it should have ended: %v", c.ends)
			}
		})
	}
	// Nobody has this id.
	program{1 << 30, before, ""}.signal(syscall.SIGKILL)
}

// What one "go test" has started is nothing to the next.
func TestNotesGoAway(t *testing.T) {
	module, temp := t.TempDir(), t.TempDir()
	for name, text := range map[string]string{
		"go.mod":    "module example.com/a\n\ngo 1.24\n",
		"a_test.go": "package a\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n",
	} {
		if err := os.WriteFile(filepath.Join(module, name), []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	var log bytes.Buffer
	s := suite{command: "go", root: module, module: module, temp: temp, env: os.Environ(),
		log: &log, limit: time.Minute}
	err := s.prepared(func(s *suite) error {
		r := &textReport{counts: map[string]int{}}
		packs, err := s.discover()
		if err != nil {
			return err
		}
		if _, err := s.goTest(nil, s.tested, packs, r); err != nil {
			return err
		}
		if r.counts[passed] != 1 {
			t.Errorf("%v", r.counts)
		}
		left, err := os.ReadDir(s.running())
		if len(left) > 0 {
			t.Errorf("left: %v", left)
		}
		return err
	})
	if err != nil {
		t.Fatalf("%v\n%s", err, &log)
	}
}

func TestWithoutOldPath(t *testing.T) {
	const gone = "//go:build ignore && !ignore"
	for _, c := range []struct{ before, after string }{
		{"package a // mas_old_path_off\n", "same"},
		{"//go:build linux\n\npackage a // mas_old_path_off\n", "same"},
		{"package a\n\n//go:build mas_old_path_off\n", "same"},
		{"//go:build mas_old_path_offline\n\npackage a\n", "same"},
		{"//go:build mas_old_path_off &&\n\npackage a\n", "same"}, // Nor does Go understand it.
		{"//go:build mas_old_path_off\n\npackage a\n", "\n\npackage a\n"},
		{"//go:build !mas_old_path_off\n\npackage a\n", gone + "\n\npackage a\n"},
		{"//go:build !mas_old_path_off\r\n\r\npackage a\r\n", gone + "\r\n\r\npackage a\r\n"},
		{"// +build !mas_old_path_off\n// +build linux\n\npackage a\n", gone + "\n\n\npackage a\n"},
		{"\ufeff//go:build !mas_old_path_off\n\npackage a\n", gone + "\n\npackage a\n"},
		{"\ufeff//go:build mas_old_path_off\n\npackage a\n", "\n\npackage a\n"},
		{"\ufeff/* no */\n//go:build mas_old_path_off\n\npackage a\n",
			"\ufeff/* no */\n\n\npackage a\n"},
		{"\n\ufeff//go:build !mas_old_path_off\n\npackage a\n", "same"}, // Go does not allow it there.
		{"//go:build mas_old_path_off\r\n\r\npackage a\r\n", "\r\n\r\npackage a\r\n"},
		{"//go:build linux && mas_old_path_off\n\npackage a\n", "//go:build linux\n\npackage a\n"},
		{"//go:build linux || mas_old_path_off\n\npackage a\n", "\n\npackage a\n"},
		{"//go:build linux && !mas_old_path_off\n\npackage a\n", gone + "\n\npackage a\n"},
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
		if !changed {
			got = "same"
		}
		if got != c.after {
			t.Errorf("%q became %q instead of %q", c.before, got, c.after)
		}
		if strings.Count(string(after), "\n") != strings.Count(c.before, "\n") {
			t.Errorf("%q has other lines: %q", c.before, after)
		}
	}
}

// A file has a path for each way through links to directories. Directories that are linked to each
// other must take no more time and memory than there are.
func TestLinksToDirectories(t *testing.T) {
	// leftOut are the paths of the files that are something else without the old behaviour.
	leftOut := func(dirs int, isLinked func(from, to int) bool) ([]string, error) {
		s := suite{provider: t.TempDir(), temp: t.TempDir(), module: "/"}
		name := func(i int) string { return "d" + strconv.Itoa(i) }
		for from := range dirs {
			dir := filepath.Join(s.provider, name(from))
			if err := os.Mkdir(dir, 0o700); err != nil {
				t.Fatal(err)
			}
			text := []byte("//go:build !" + oldPathOffTag + "\n\npackage d\n")
			if err := os.WriteFile(filepath.Join(dir, "old.go"), text, 0o600); err != nil {
				t.Fatal(err)
			}
			for to := range dirs {
				if isLinked(from, to) {
					if err := os.Symlink("../"+name(to), filepath.Join(dir, "to"+name(to))); err != nil {
						t.Fatal(err)
					}
				}
			}
		}
		if err := s.leaveOut(); err != nil {
			return nil, err
		}
		text, err := os.ReadFile(s.overlay)
		if err != nil {
			t.Fatal(err)
		}
		var overlay struct{ Replace map[string]string }
		if err := json.Unmarshal(text, &overlay); err != nil {
			t.Fatal(err)
		}
		var paths []string
		for path := range overlay.Replace {
			path, err := filepath.Rel(s.provider, path)
			if err != nil {
				t.Fatal(err)
			}
			paths = append(paths, path)
		}
		slices.Sort(paths)
		return paths, nil
	}
	each := func(from, to int) bool { return from != to }
	next := func(from, to int) bool { return from+1 == to }

	paths, err := leftOut(8, next)
	if at := "d0/tod1/tod2/tod3/tod4/tod5/tod6/tod7/old.go"; err != nil || !slices.Contains(paths, at) {
		t.Errorf("%s is not among %q: %v", at, paths, err)
	}
	if most := 8 * 9 / 2; len(paths) != most {
		t.Errorf("%d paths instead of %d: %q", len(paths), most, paths)
	}
	paths, err = leftOut(3, each)
	want := []string{"d0/old.go", "d0/tod1/old.go", "d0/tod1/tod0/old.go", "d0/tod1/tod0/tod2/old.go",
		"d0/tod1/tod2/old.go", "d0/tod1/tod2/tod0/old.go"}
	of0 := slices.DeleteFunc(slices.Clone(paths), func(path string) bool {
		return !strings.HasPrefix(path, "d0/") || strings.HasPrefix(path, "d0/tod2")
	})
	if err != nil || !slices.Equal(of0, want) {
		t.Errorf("%q instead of %q: %v", of0, want, err)
	}
	if again, err := leftOut(3, each); err != nil || !slices.Equal(again, paths) {
		t.Errorf("%q, and then %q: %v", paths, again, err)
	}
	_, err = leftOut(9, each)
	var wrong *fault
	if !errors.As(err, &wrong) || !strings.Contains(wrong.why, "links to directories") {
		t.Error(err)
	}
}

func TestWhatIsInTheRepository(t *testing.T) {
	// Something that looks like Go, and a module.
	root, module := t.TempDir(), t.TempDir()
	for _, file := range []string{root + "/src/fmt/errors.go", root + "/src/odd/lib/x.go",
		root + "/src/fmt/format.go", module + "/fmt/format.go"} {
		if err := os.MkdirAll(filepath.Dir(file), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(file, nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	relative, err := filepath.Rel(module, root+"/src/fmt/errors.go")
	if err != nil {
		t.Fatal(err)
	}
	s := &suite{env: []string{"GOCACHE=/none", "GOCACHE=/home/a/.cache/go-build"}, temp: "/work/t",
		goIs: &[2]string{root, "go1.27.5"}, module: module}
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
		// Whoever has a whole Go does not see these.
		root + "/src/fmt/errors.go:8:2: undefined: y": false,
		relative + ":8:2: undefined: y":               false,
		"$GOROOT/src/fmt/errors.go:8:2: undefined: y": false,
		// This is about both.
		"x.go:3:8: Is already declared\n\t$GOROOT/src/fmt/errors.go:8:2: other declaration":      true,
		"x.go:3:8: Is already declared\n\t" + root + "/src/fmt/errors.go:8:2: other declaration": true,
		"x.go:3:8: undefined: y\nfmt/errors.go:8:2: undefined: y":                                false,
		"fmt/format.go:8:2: undefined: y":                                                        true,
		"fmt/other.go:8:2: undefined: y":                                                         true,
		"x.go:3:8: package odd/lib is not in std (" + root + "/src/odd/lib)":                     false,
		"x.go:3:8: package odd is not in std (" + root + "/src/odd)":                             true,
		"package a\n\timports b: package b is not in std (" + root + "/src/b)":                   true,
		"x.go:3:8: " + builtin: true,
		"x.go:3:8: could not import builtins (open : no such file or directory)": false,
		// These have no position.
		"package a\n\timports b@v2: can only use path@version syntax with 'go get' and 'go install'":        true,
		"package a: b.go: parsing //go:build line: unexpected end of expression":                            true,
		"package a: read /cons/b.go: unexpected NUL in input":                                               true,
		"go build a: invalid flag in #cgo LDFLAGS: -Wl,-x":                                                  true,
		"package a: C source files not allowed when not using cgo or SWIG: a.c":                             true,
		"package a: C++ source files not allowed when not using cgo or SWIG: a.cc":                          true,
		"a/b.f: relocation target runtime.nope not defined":                                                 true,
		`package a: case-insensitive file name collision: "B.go" and "b.go"`:                                true,
		`package b: case-insensitive import collision: "b" and "B"`:                                         true,
		`package a: invalid input file name "-x.go"`:                                                        true,
		"go: b@v1.0.0 (replaced by ../b): reading ../b/go.mod: open /b/go.mod: no such file or directory":   true,
		"go: b@v1.0.0: replacement directory ./b does not exist":                                            true,
		"go: b@v1.0.0: parsing go.mod:\n\tmodule declares its path as: c\n\t        but was required as: b": true,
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

// Texts that surround the names can have the credentials of whoever runs this.
func TestNamesOfModules(t *testing.T) {
	names := func(all []missing) (names []string) {
		for _, m := range all {
			names = append(names, m.String())
		}
		return names
	}
	for text, expected := range map[string][]string{
		"a.go:3:8: a.b/c@v1.2.3: reading https://u:pw@p.q/a.b/c/@v/v1.2.3.mod: 404 Not Found": {"a.b/c v1.2.3"},
		"go: a.b/c@v1.2.3 requires\n\ta.b/d/v2@v2.0.0-rc.1: no":                               {"a.b/d/v2 v2.0.0-rc.1"},
		"a.b/c@v1.2.3 (replaced by a.b/f@v0.1.0): no":                                         {"a.b/f v0.1.0"},
		"a.b/c@v1.2.3: no\na.b/c@v1.2.3: no":                                                  {"a.b/c v1.2.3"},
		"https://u:pw@v1.2.3: no":                                                             nil,
		"u:pw@v1.2.3: no":                                                                     nil,
		"a.b/c@v1.2.3/x.go:3:8: no":                                                           nil,
	} {
		if got := names(complainedOf(text)); !slices.Equal(got, expected) {
			t.Errorf("%q: %q instead of %q", text, got, expected)
		}
	}
	text := "go: downloading a.b/z v1.2.3\na.go:3:8: " + noLookup + "\na.go:3:8: a.b/c@v0.1.0: x\n" +
		"go: a.b/d@v0.1.0: " + noLookup + "\n go: downloading a.b/y v1.2.3\n"
	if got := names(notHere(text)); !slices.Equal(got, []string{"a.b/d v0.1.0", "a.b/z v1.2.3"}) {
		t.Errorf("%q", got)
	}
}

func TestWhatNobodyBuildsIsNoProgram(t *testing.T) {
	for text, expected := range map[string]bool{
		"js && wasm": true, "!linux": true, "ignore": false, "ignore && linux": false,
		"!ignore": true, "ignore || js": true, "!(ignore || js)": true, "!(!ignore || js)": false,
	} {
		expr, err := constraint.Parse("//go:build " + text)
		if err != nil {
			t.Fatal(err)
		}
		if canBe(expr, true) != expected {
			t.Errorf("%q: should be %v", text, expected)
		}
	}
}
