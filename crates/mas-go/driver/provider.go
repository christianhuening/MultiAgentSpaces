package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"go/build/constraint"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
)

// replace makes a copy of go.mod that takes the provider's modules from its checkout, if the
// module requires any of them. Otherwise the checkout is all a test can use of it, and go.mod
// counts as it is, a vendor directory included.
func (s *suite) replace() error {
	var err error
	if s.modules, err = s.findModules(s.provider); err != nil {
		return err
	}
	delete(s.modules, s.mod.Module.Path)
	s.taken = s.takenBy(s.mod)
	if s.before != nil {
		if err := s.nameModules(); err != nil {
			return err
		}
	}
	dirs := map[string]string{}
	for path := range s.needed() {
		dirs[path] = s.modules[path].dir
	}
	// What listing found and is there no longer is gone for the module, too. The version that it
	// names can still be had, but testing that would tell nothing about the provider.
	for at, path := range s.named() {
		if s.mod.requires(path) && s.modules[path] == nil {
			dir := filepath.Join(s.temp, "gone", strconv.Itoa(at))
			if err := os.MkdirAll(dir, 0o700); err != nil {
				return err
			}
			text := "module " + strconv.Quote(path) + "\n"
			if err := os.WriteFile(filepath.Join(dir, "go.mod"), []byte(text), 0o600); err != nil {
				return err
			}
			dirs[path] = dir
			s.alias(dir, "the provider, which no longer has it")
		}
	}
	if len(dirs) == 0 {
		return nil
	}
	copied, err := s.copyOfGoMod("replaced")
	if err != nil {
		return err
	}
	drop := []string{"mod", "edit"}
	for _, r := range s.mod.Replace {
		if dirs[r.Old.Path] != "" {
			what := r.Old.Path
			if r.Old.Version != "" {
				what += "@" + r.Old.Version
			}
			drop = append(drop, "-dropreplace="+what)
		}
	}
	if len(drop) > 2 {
		if _, err := output(s.goCommand(append(drop, copied)...)); err != nil {
			return err
		}
	}
	var lines bytes.Buffer
	for _, path := range slices.Sorted(maps.Keys(dirs)) {
		fmt.Fprintf(&lines, "\nreplace %s => %s\n", strconv.Quote(path), strconv.Quote(dirs[path]))
	}
	file, err := os.OpenFile(copied, os.O_APPEND|os.O_WRONLY, 0)
	if err != nil {
		return err
	}
	if _, err := file.Write(lines.Bytes()); err != nil {
		return err
	}
	if err := file.Close(); err != nil {
		return err
	}
	s.replaced = true
	// The provider may need modules, or versions, that the consumer has not heard of.
	s.flags = []string{"-modfile=" + copied, "-mod=mod"}
	return nil
}

// copyOfGoMod copies go.mod and go.sum into a new directory, for the go command to complete.
func (s *suite) copyOfGoMod(name string) (string, error) {
	dir := filepath.Join(s.temp, name)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return "", err
	}
	for _, name := range []string{"go.mod", "go.sum"} {
		text, err := os.ReadFile(filepath.Join(s.module, name))
		if errors.Is(err, fs.ErrNotExist) && name == "go.sum" {
			continue
		} else if err != nil {
			return "", err
		}
		if err := os.WriteFile(filepath.Join(dir, name), text, 0o600); err != nil {
			return "", err
		}
		s.alias(filepath.Join(dir, name), name)
	}
	return filepath.Join(dir, "go.mod"), nil
}

// findModules finds the modules in a checkout by their paths. In a real one there are also files
// called go.mod that are none, such as templates.
func (s *suite) findModules(root string) (map[string]*goMod, error) {
	found := map[string]*goMod{}
	err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		name := entry.Name()
		if entry.IsDir() {
			// As for "./...".
			hidden := strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")
			if path != root && (hidden || name == "vendor" || name == "testdata") {
				return filepath.SkipDir
			}
			return nil
		}
		if name != "go.mod" || !entry.Type().IsRegular() {
			return nil
		}
		where, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		mod, err := s.readGoMod(path)
		var broken *fault
		if errors.As(err, &broken) && where == "go.mod" {
			return &fault{"the provider's go.mod cannot be used: " + broken.why}
		} else if errors.As(err, &broken) {
			fmt.Fprintf(s.log, "The provider's %s is left out: %s\n", where, broken.why)
			return nil
		} else if err != nil {
			return err
		}
		if mod.Module.Path == "" {
			return nil
		}
		other := found[mod.Module.Path]
		if other == nil {
			found[mod.Module.Path] = mod
			return nil
		}
		// The outermost counts.
		depth := func(m *goMod) int { return strings.Count(m.dir, string(filepath.Separator)) }
		if depth(mod) < depth(other) {
			found[mod.Module.Path], mod = mod, other
		}
		fmt.Fprintf(s.log, "The provider has two modules %s. The one in %s is left out.\n",
			mod.Module.Path, mod.dir)
		return nil
	})
	return found, err
}

// takenBy are the provider's modules that a go.mod requires, sorted.
func (s *suite) takenBy(mod *goMod) (paths []string) {
	for path := range s.modules {
		if mod.requires(path) {
			paths = append(paths, path)
		}
	}
	slices.Sort(paths)
	return paths
}

// idOf is the test that these modules are taken from the provider.
func idOf(paths []string) string { return fromProvider + strings.Join(paths, ", ") }

// nameModules does what listing does for the runner.
func (s *suite) nameModules() error {
	file := filepath.Join(s.temp, "before.mod")
	if err := os.WriteFile(file, s.before, 0o600); err != nil {
		return err
	}
	mod, err := s.readGoMod(file)
	var broken *fault
	if errors.As(err, &broken) {
		return nil // Then nothing was taken.
	} else if err != nil {
		return err
	}
	if paths := s.takenBy(mod); len(paths) > 0 {
		s.FromProvider = idOf(paths)
	}
	return nil
}

// needed are the modules of the provider that take part in a build: those that go.mod requires,
// and those that they require in turn.
func (s *suite) needed() map[string]bool {
	found := map[string]bool{}
	for next := slices.Clone(s.taken); len(next) > 0; next = next[1:] {
		path := next[0]
		if found[path] {
			continue
		}
		found[path] = true
		for _, r := range s.modules[path].Require {
			if s.modules[r.Path] != nil {
				next = append(next, r.Path)
			}
		}
	}
	return found
}

// named are the modules that listing found to be taken from the provider.
func (s *suite) named() []string {
	names, ok := strings.CutPrefix(s.FromProvider, fromProvider)
	if !ok {
		return nil
	}
	return strings.Split(names, ", ")
}

// notFromProvider says why it is not the provider's checkout that is tested with, if so.
func (s *suite) notFromProvider() string {
	for _, path := range s.named() {
		if s.mod.requires(path) && s.modules[path] == nil {
			return fmt.Sprintf("go.mod requires %s, which the provider no longer has.", path)
		}
	}
	if len(s.taken) == 0 {
		return "go.mod no longer requires a module of the provider's, so nothing of it was used."
	}
	return ""
}

// endings are those of files that can have a build constraint.
var endings = []string{".go", ".s", ".S", ".sx", ".c", ".cc", ".cpp", ".cxx", ".m", ".h", ".hh",
	".hpp", ".hxx", ".f", ".F", ".for", ".f90", ".swig", ".swigcxx"}

// leaveOut makes an overlay in which the provider's files are what they are with the build tag
// for leaving out its old behaviour. The tag itself would also choose among the consumer's own
// files, which everybody else builds without it.
func (s *suite) leaveOut() error {
	replaced := map[string]string{}
	err := filepath.WalkDir(s.provider, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if entry.IsDir() {
			if name := entry.Name(); name == ".git" || name == "vendor" {
				return filepath.SkipDir
			}
			return nil
		}
		if !entry.Type().IsRegular() || !slices.Contains(endings, filepath.Ext(path)) {
			return nil
		}
		text, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		without, changed := withoutOldPath(text)
		if !changed {
			return nil
		}
		if without == nil {
			replaced[path] = ""
			return nil
		}
		dir := filepath.Join(s.temp, "off", strconv.Itoa(len(replaced)))
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return err
		}
		to := filepath.Join(dir, entry.Name())
		replaced[path] = to
		known, err := filepath.Rel(s.module, path)
		if err != nil || len(known) > len(path) {
			known = path
		}
		s.alias(to, known)
		return os.WriteFile(to, without, 0o600)
	})
	if err != nil {
		return err
	}
	text, err := json.Marshal(map[string]any{"Replace": replaced})
	if err != nil {
		return err
	}
	overlay := filepath.Join(s.temp, "overlay.json")
	if err := os.WriteFile(overlay, text, 0o600); err != nil {
		return err
	}
	s.overlay = overlay
	return nil
}

// withoutOldPath returns what a file is while the tag oldPathOffTag is set: nil if it is no part
// of the build then, or else without the tag in its constraint, and with the same number of
// lines. The second result says whether that is any different.
func withoutOldPath(text []byte) ([]byte, bool) {
	if !bytes.Contains(text, []byte(oldPathOffTag)) {
		return text, false
	}
	lines := bytes.SplitAfter(text, []byte("\n"))
	// As in go/build: a //go:build line counts, or else all +build lines together.
	var expr, old constraint.Expr
	at, plus := -1, []int{}
	for i, line := range header(lines) {
		line := string(line)
		parsed, err := constraint.Parse(line)
		switch {
		case err != nil:
		case constraint.IsGoBuild(line):
			expr, at = parsed, i
		case old == nil:
			old, plus = parsed, append(plus, i)
		default:
			old, plus = &constraint.AndExpr{X: old, Y: parsed}, append(plus, i)
		}
	}
	if at < 0 {
		if len(plus) == 0 {
			return text, false
		}
		expr, at = old, plus[0]
	}
	rest, value, changed := withoutTag(expr)
	if !changed {
		return text, false
	}
	if rest == nil && !value {
		return nil, true
	}
	for _, i := range append(plus, at) {
		lines[i] = lineEnd(lines[i])
	}
	if rest != nil {
		lines[at] = append([]byte("//go:build "+rest.String()), lines[at]...)
	}
	return bytes.Join(lines, nil), true
}

// header are the lines before the first that is no comment, trimmed. Those within a longer
// comment are empty.
func header(lines [][]byte) (found [][]byte) {
	inComment := false
	for _, line := range lines {
		line = bytes.TrimSpace(line)
		kept := line
		if inComment {
			kept = nil
		}
		for len(line) > 0 {
			if inComment {
				_, after, ends := bytes.Cut(line, []byte("*/"))
				inComment, line = !ends, bytes.TrimSpace(after)
			} else if bytes.HasPrefix(line, []byte("//")) {
				break
			} else if bytes.HasPrefix(line, []byte("/*")) {
				inComment, line = true, line[2:]
			} else {
				return found
			}
		}
		found = append(found, kept)
	}
	return found
}

func lineEnd(line []byte) []byte {
	return bytes.Clone(line[len(bytes.TrimRight(line, "\r\n")):])
}

// withoutTag simplifies a constraint for the case that oldPathOffTag is set. If nothing else is
// left of it, it returns nil and its value. The last result says whether the tag occurs.
func withoutTag(expr constraint.Expr) (rest constraint.Expr, value, changed bool) {
	// Either operand can decide alone, or leave it to the other.
	pair := func(x, y constraint.Expr, deciding bool, make func(x, y constraint.Expr) constraint.Expr) (
		constraint.Expr, bool, bool) {
		left, leftValue, leftChanged := withoutTag(x)
		right, rightValue, rightChanged := withoutTag(y)
		changed := leftChanged || rightChanged
		switch {
		case left == nil && leftValue == deciding || right == nil && rightValue == deciding:
			return nil, deciding, changed
		case left == nil:
			return right, rightValue, changed
		case right == nil:
			return left, leftValue, changed
		}
		return make(left, right), false, changed
	}
	switch expr := expr.(type) {
	case *constraint.TagExpr:
		if expr.Tag == oldPathOffTag {
			return nil, true, true
		}
	case *constraint.NotExpr:
		if rest, value, changed := withoutTag(expr.X); rest != nil {
			return &constraint.NotExpr{X: rest}, false, changed
		} else {
			return nil, !value, changed
		}
	case *constraint.AndExpr:
		return pair(expr.X, expr.Y, false, func(x, y constraint.Expr) constraint.Expr {
			return &constraint.AndExpr{X: x, Y: y}
		})
	case *constraint.OrExpr:
		return pair(expr.X, expr.Y, true, func(x, y constraint.Expr) constraint.Expr {
			return &constraint.OrExpr{X: x, Y: y}
		})
	}
	return expr, false, false
}
