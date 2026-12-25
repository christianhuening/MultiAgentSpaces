package main

import (
	"bytes"
	"errors"
	"fmt"
	"maps"
	"path/filepath"
	"slices"
	"strings"
	"time"
)

// The tests with go.mod as it is. Whoever merges a change has a branch on which nothing is replaced.
// That it can be built there is not enough: what comes from the provider over a wire, or as YAML, is
// missing only when the tests run.

// ran is what the tests did with the provider's checkout.
type ran struct {
	packs []*pack
	// root is the checkout, dirs are those of the packages.
	root     string
	dirs     map[string]string
	outcomes map[string]string
	// took is how long the tests of each package ran.
	took map[string]time.Duration
}

// silent is a reporter that nobody listens to.
type silent struct{}

func (silent) discovered([]string)       {}
func (silent) start(string)              {}
func (silent) result(string, string)     {}
func (silent) why([]string, string)      {}
func (silent) timeout()                  {}
func (silent) missing(string, []missing) {}
func (silent) usesGone(string)           {}
func (silent) broken(broken)             {}
func (silent) alone(alone)               {}
func (silent) seen(seen)                 {}

// recorder remembers what it passes on.
type recorder struct {
	reporter
	outcomes, texts map[string]string
}

func recording(r reporter) *recorder {
	return &recorder{reporter: r, outcomes: map[string]string{}, texts: map[string]string{}}
}

func (r *recorder) result(test, outcome string) {
	if r.outcomes[test] != failed {
		r.outcomes[test] = outcome
	}
	r.reporter.result(test, outcome)
}

func (r *recorder) why(tests []string, text string) {
	for _, test := range tests {
		r.texts[test] = text
	}
	r.reporter.why(tests, text)
}

// failsAlone tells which tests pass with the provider's checkout, but not with go.mod as it is.
// Those that failed anyway tell nothing, and those that have nothing of the provider's in them do the
// same again. If there is no time left for this, nobody can tell, and the log says so.
func (s *suite) failsAlone(before *ran) (string, error) {
	if !s.replaced {
		return "", nil // It was go.mod as it is that they were built with.
	}
	const notChecked = "Not checked: whether the tests pass with the version of the provider that " +
		"go.mod names, too. "
	packs := s.usingProvider(slices.DeleteFunc(slices.Clone(before.packs), func(p *pack) bool {
		return !slices.ContainsFunc(p.ids(), func(id string) bool { return before.outcomes[id] == passed })
	}))
	if len(packs) == 0 {
		return "", nil
	}
	var paths []string
	for _, p := range packs {
		paths = append(paths, p.path)
	}
	fmt.Fprintf(s.log, "Tests that use the provider are run again, with %s.\n", s.whatIsNamed())
	var said bytes.Buffer
	again, quiet := recording(silent{}), *s
	quiet.log, quiet.said, quiet.verbose = &said, map[string]bool{}, false
	env, err := s.renewed()
	if err != nil {
		return "", err
	}
	quiet.env, quiet.dirs = env, map[string]string{}
	for path, dir := range before.dirs {
		if dir, err = filepath.Rel(before.root, dir); err != nil {
			return "", err
		}
		quiet.dirs[path] = filepath.Join(s.root, dir)
	}
	done, err := quiet.goTest(s.tags(), paths, packs, again)
	isLate := errors.Is(err, errLate)
	var l *lacking
	if errors.As(err, &l) && s.Base != nil && s.Base.Text != "" {
		fmt.Fprintf(s.log, "%s%s. It was like that before the change.\n", notChecked, l)
		return "", nil
	} else if err != nil && !isLate {
		_, _ = s.log.Write(tail(said.Bytes()))
		return "", err
	}
	// Tests can share their reason, such as what the compiler says.
	var bad, reasons []string
	for _, p := range packs {
		for _, id := range p.ids() {
			if before.outcomes[id] == passed && again.outcomes[id] == failed {
				bad = append(bad, id)
				reasons = merged(reasons, []string{endOf(again.texts[id], enough/4)})
			}
		}
	}
	switch {
	case len(bad) == 0 && isLate:
		why := s.hangsAlone(before, done, said.String())
		if why == "" {
			fmt.Fprintf(s.log, "%sThere was no time left for that.\n", notChecked)
		}
		return why, nil
	case len(bad) == 0:
		return "", nil
	}
	const most = 20
	text := fmt.Sprintf("These tests pass with the provider's checkout, but not with %s:\n%s\n",
		s.whatIsNamed(), strings.Join(bad[:min(most, len(bad))], "\n"))
	if more := len(bad) - most; more > 0 {
		text += fmt.Sprintf("and %d more\n", more)
	}
	return text + s.howToMend() + "\n" + strings.Join(reasons[:min(most, len(reasons))], "\n"), nil
}

// whatIsNamed are the versions of the provider's modules that go.mod has.
func (s *suite) whatIsNamed() string {
	var names []string
	for _, r := range s.mod.Require {
		if !slices.Contains(s.taken, r.Path) {
			continue
		}
		name := r.Path + " " + r.Version
		if instead := s.mod.insteadOf(r); instead != nil {
			name = instead.String()
			if instead.isVersion() {
				name = instead.New.Path + " " + instead.New.Version
			}
		}
		names = append(names, name)
	}
	return strings.Join(names, ", ") + ", which go.mod names"
}

// pinned tells of the lines in go.mod that decide which version of the provider is used, whatever it
// requires. "go get" does not change them, nor does it say so. It is empty if there are none.
func (s *suite) pinned() (text string) {
	for _, r := range s.mod.Require {
		instead := s.mod.insteadOf(r)
		if !slices.Contains(s.taken, r.Path) || instead == nil {
			continue
		}
		line := "replace " + instead.String()
		if instead.New.Version == r.Version {
			text += fmt.Sprintf("go.mod has the line %q, and that decides which version is used, "+
				"whatever it requires.\nIf this takes another one, name that there, too, or take the "+
				"line out.\n", line)
			continue
		}
		text += fmt.Sprintf("go.mod requires %s %s, but its line %q is in the way.\nThat is used "+
			"instead. Name the version there, too, or take the line out.\n", r.Path, r.Version, line)
	}
	return text
}

func (s *suite) howToMend() string {
	const others = "Everybody else tests this branch with what go.mod names."
	if pinned := s.pinned(); pinned != "" {
		return pinned + others
	}
	return "go.mod has to require a version of the provider that has what they need. " + others
}

// usingProvider are the packages that have something of the provider's in the program with their
// tests, with go.mod as it is. Those of which that cannot be found out are among them.
func (s *suite) usingProvider(packs []*pack) []*pack {
	args := append([]string{"list", "-e", "-test",
		`-f={{if eq .Name "main"}}{{.ImportPath}}{{range .Deps}}{{"\t"}}{{.}}{{end}}{{end}}`}, s.tags()...)
	for _, p := range packs {
		args = append(args, p.path)
	}
	if len(packs) == 0 {
		return nil
	}
	out, err := output(s.goCommand(args...))
	if err != nil {
		return packs
	}
	providers := map[string]bool{}
	uses := func(of string) bool {
		// A package that was built for a test is followed by the test.
		of, _, _ = strings.Cut(of, " ")
		is, known := providers[of]
		if !known {
			is = s.isProviders(of)
			providers[of] = is
		}
		return is
	}
	without := map[string]bool{}
	for line := range strings.Lines(string(out)) {
		names := strings.Split(strings.TrimSpace(line), "\t")
		without[names[0]] = !slices.ContainsFunc(names[1:], uses)
	}
	return slices.DeleteFunc(packs, func(p *pack) bool { return without[p.path+".test"] })
}

// testsLack says which modules the tests that use the provider need without its checkout, if some
// are not on this machine. It is empty if there are all.
func (s *suite) testsLack() string {
	if !s.replaced {
		return ""
	}
	if s.packs == nil {
		if _, err := s.discover(); err != nil {
			return err.Error()
		}
	}
	args := append([]string{"list", "-e", "-deps", "-test", "-f={{with .Error}}{{.}}{{end}}"}, s.tags()...)
	packs := s.usingProvider(slices.Clone(s.packs))
	if len(packs) == 0 {
		return ""
	}
	for _, p := range packs {
		args = append(args, p.path)
	}
	out, err := s.goCommand(args...).CombinedOutput()
	said := s.clean(strings.TrimSpace(string(out)))
	if err != nil || strings.Contains(notRequired.ReplaceAllString(said, ""), noLookup) {
		return s.machine("a test without the provider's checkout", said, err).Error()
	}
	return ""
}

// hangsAlone judges tests that were not done when there was no time left. A test can wait for what
// only a newer version of the provider ever says, and that must not look like a slow machine. It is
// taken for that if the same tests were done long before with the checkout. If it may be either, the
// result is empty.
func (s *suite) hangsAlone(before *ran, now *finished, said string) string {
	for _, path := range slices.Sorted(maps.Keys(now.running)) {
		took, takes := before.took[path], now.running[path]
		if takes < 3*took+s.limit/10 {
			continue
		}
		// Of what follows, that is where they were and what of the package was going on then.
		_, where, _ := strings.Cut(said, "\n")
		where, stacks, _ := strings.Cut(where, "\nSIGQUIT: quit\n")
		for stack := range strings.SplitSeq(stacks, "\n\n") {
			if strings.Contains(stack, path) {
				where += "\n\n" + stack
			}
		}
		return fmt.Sprintf("The tests of %s were done after %s with the provider's checkout, but with "+
			"%s, they were not done after %s. %s\n%s", path, took.Round(time.Second/10), s.whatIsNamed(),
			takes.Round(time.Second/10), s.howToMend(), where)
	}
	return ""
}
