// The adapter of MultiAgentSpaces for Go's tests. Not part of any tested repository.
//
//	go-test fetch|list|run <module directory> <go command> <seconds> [own-go-mod]
//	check [on|off]...
//
// The first form is for the runner and for whoever wants to see what it will see. The working
// directory is the checkout under test, MAS_FIXTURE_DIR names the one of the provider and
// MAS_OLD_PATH says whether that shows its old behaviour. Standard output carries the report,
// one JSON object per line, each with the token read from standard input; everything for
// people goes to standard error. No code of a repository runs in this process.
//
// The second form is for agents, with a file settings.json beside the program.
//
// What runs is "go test ./...", with three differences:
//
//   - The provider's modules are replaced by its checkout, in a copy of go.mod, if go.mod
//     requires one of them. The checkout under test is not changed.
//   - Without the old behaviour the build tag mas_old_path_off is set.
//   - Nothing is downloaded. That is what "fetch" is for, which runs no code either.
//
// That everything compiles, untested packages included, counts as a test of its own. It is
// what a removed field breaks. Tests in a package that does not compile have failed. If one
// cannot be built for a reason that is not in the repository, such as a module that is not
// there, or if the tests are killed or take too long, the report breaks off: that says
// nothing about the code.
//
// "list" tells the tests from their source and builds them without running any.
package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"go/doc"
	"go/parser"
	"go/token"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"
)

const (
	// oldPathOffTag is set when the provider is to leave out its old behaviour.
	oldPathOffTag = "mas_old_path_off"
	// compiles stands for the build of all packages, provider replaced.
	compiles = "go build ./..."
	// ownGoMod stands for the build with the versions that go.mod names itself.
	ownGoMod = "go build -mod=readonly ./..."
	// keep is the most output kept of a single test or package.
	keep = 64 << 10
)

func main() {
	if len(os.Args) >= 5 && (os.Args[1] == "fetch" || os.Args[1] == "list" || os.Args[1] == "run") {
		adapter()
		return
	}
	check(os.Args[1:])
}

// reporter is told what is found out, as soon as it is.
type reporter interface {
	discovered(tests []string)
	start(test string)
	result(test, outcome string)
	// timeout says that a test did not end in time. No more results follow.
	timeout()
}

// Outcomes of a test, best first.
const (
	passed  = "passed"
	skipped = "skipped"
	failed  = "failed"
)

// ---- for the runner

// jsonReport writes the lines the runner reads.
type jsonReport struct {
	token string
	out   io.Writer
}

func (r *jsonReport) emit(event string, more map[string]any) {
	line := map[string]any{"token": r.token, "event": event}
	for k, v := range more {
		line[k] = v
	}
	text, err := json.Marshal(line)
	if err == nil {
		_, err = r.out.Write(append(text, '\n'))
	}
	if err != nil {
		give(fmt.Errorf("cannot write the report: %w", err))
	}
}

func (r *jsonReport) discovered(tests []string) {
	if tests == nil {
		tests = []string{}
	}
	r.emit("discovered", map[string]any{"tests": tests})
}
func (r *jsonReport) start(test string) { r.emit("start", map[string]any{"test": test}) }
func (r *jsonReport) result(test, outcome string) {
	r.emit("result", map[string]any{"test": test, "outcome": outcome})
}
func (r *jsonReport) timeout() { r.emit("timeout", nil) }

func adapter() {
	mode, module, command := os.Args[1], os.Args[2], os.Args[3]
	seconds, err := strconv.Atoi(os.Args[4])
	if err != nil {
		give(err)
	}
	alone := slices.Contains(os.Args[5:], "own-go-mod")
	token, err := bufio.NewReader(os.Stdin).ReadString('\n')
	if err != nil {
		give(fmt.Errorf("no token: %w", err))
	}
	report := &jsonReport{token: strings.TrimSpace(token), out: os.Stdout}
	report.emit("ready", nil)
	root, err := os.Getwd()
	if err != nil {
		give(err)
	}
	s := suite{
		command:  command,
		root:     root,
		module:   filepath.Join(root, module),
		provider: os.Getenv("MAS_FIXTURE_DIR"),
		off:      os.Getenv("MAS_OLD_PATH") == "off",
		limit:    time.Duration(seconds) * time.Second,
		alone:    alone,
		log:      os.Stderr,
		verbose:  true,
	}
	err = s.prepared(func(s *suite) error {
		switch mode {
		case "fetch":
			s.fetch()
			// Nothing was looked for, but the report is complete.
			report.discovered(nil)
			return nil
		case "list":
			return s.list(report)
		}
		return s.run(report)
	})
	if err != nil {
		give(err)
	}
	report.emit("done", nil)
}

// give ends the program without the report's last line, so that it does not count.
func give(err error) {
	fmt.Fprintln(os.Stderr, err)
	os.Exit(1)
}

// ---- for agents

// settings are what the worker leaves beside the program.
type settings struct {
	// Workspace and Provider are relative to the parent of the program's directory.
	Workspace string   `json:"workspace"`
	Provider  string   `json:"provider"`
	Module    string   `json:"module"`
	OldPath   []string `json:"old_path"`
	Go        string   `json:"go"`
	Seconds   int      `json:"seconds"`
}

// textReport remembers what matters for the exit status.
type textReport struct {
	counts map[string]int
	bad    []string
}

func (r *textReport) discovered([]string) {}
func (r *textReport) start(string)        {}
func (r *textReport) result(test, outcome string) {
	if test == ownGoMod || test == compiles && outcome == passed {
		return
	}
	r.counts[outcome]++
	if outcome == failed && !slices.Contains(r.bad, test) {
		r.bad = append(r.bad, test)
	}
}
func (r *textReport) timeout() {}

// check runs the tests like the runner will, once for each setting of the old behaviour.
// It exits with 0 if all passed, with 5 if there was nothing to run, and with 1 otherwise.
func check(switches []string) {
	program, err := os.Executable()
	if err != nil {
		give(err)
	}
	dir := filepath.Dir(program)
	text, err := os.ReadFile(filepath.Join(dir, "settings.json"))
	if err != nil {
		give(err)
	}
	var set settings
	if err := json.Unmarshal(text, &set); err != nil {
		give(fmt.Errorf("settings.json: %w", err))
	}
	if len(switches) == 0 {
		switches = set.OldPath
	}
	above := filepath.Dir(dir)
	root, provider := filepath.Join(above, set.Workspace), filepath.Join(above, set.Provider)
	bad, tested := false, 0
	for at, old := range switches {
		if old != "on" && old != "off" {
			give(fmt.Errorf("say on or off, for MAS_OLD_PATH, not %q", old))
		}
		fmt.Printf("== tests with MAS_OLD_PATH=%s\n", old)
		os.Setenv("MAS_OLD_PATH", old)
		os.Setenv("MAS_FIXTURE_DIR", provider)
		s := suite{
			command:  set.Go,
			root:     root,
			module:   filepath.Join(root, set.Module),
			provider: provider,
			off:      old == "off",
			limit:    time.Duration(set.Seconds) * time.Second,
		}
		r := &textReport{counts: map[string]int{}}
		var said bytes.Buffer
		s.log = &said
		err := s.prepared(func(s *suite) error {
			s.fetch()
			return nil
		})
		s.log = os.Stdout
		if err == nil {
			err = s.prepared(func(s *suite) error { return s.run(r) })
		}
		if err != nil {
			// Perhaps because of a module that could not be had.
			os.Stdout.Write(tail(said.Bytes()))
		}
		for _, test := range r.bad {
			fmt.Printf("FAILED %s\n", test)
		}
		fmt.Printf("%d passed, %d failed, %d skipped\n",
			r.counts[passed], r.counts[failed], r.counts[skipped])
		if err != nil {
			fmt.Printf("the tests could not be run to the end: %v\n", err)
		} else if at == len(switches)-1 && !slices.Contains(r.bad, compiles) {
			s.noteOwnGoMod()
		}
		bad = bad || err != nil || r.counts[failed] > 0
		tested += r.counts[passed]
	}
	switch {
	case bad:
		fmt.Println("== some tests failed")
		os.Exit(1)
	case tested == 0:
		fmt.Println("== nothing was tested: there are no tests, or all were skipped")
		os.Exit(5)
	}
	fmt.Println("== all passed")
}

// noteOwnGoMod says so if the module only builds with the provider's checkout. The runner
// will object if it was otherwise before the change.
func (s suite) noteOwnGoMod() {
	s.alone = true
	s.log = io.Discard
	var why string
	err := s.prepared(func(s *suite) (err error) {
		if s.replaced {
			s.fetch()
			why, err = s.buildAlone()
		}
		return err
	})
	switch {
	case err != nil:
		fmt.Printf("Not checked: whether this also builds without the provider's checkout, with "+
			"the versions that go.mod names. %v\n", err)
	case why != "":
		fmt.Printf("Note: without the provider's checkout, with the versions that go.mod names, "+
			"this does not build. If it did before your change, go.mod has to name a version of "+
			"the provider that has what you use now: %s\n", why)
	}
}

// ---- the tests

// suite is a module with what its tests need.
type suite struct {
	command string
	// root is the checkout, module the directory of go.mod in it.
	root, module, provider string
	off                    bool
	limit                  time.Duration
	// alone asks for the build with go.mod as it is.
	alone bool
	log   io.Writer
	// verbose logs the tests that pass as well.
	verbose bool

	temp string
	// replaced says that go.mod requires a module of the provider's.
	replaced bool
	// flags make the go command use the copy of go.mod.
	flags []string
}

// goMod is what "go mod edit -json" prints.
type goMod struct {
	Module  struct{ Path string }
	Require []struct{ Path string }
	Replace []struct {
		Old struct{ Path, Version string }
		New struct{ Path, Version string }
	}
}

// prepared does work with a copy of go.mod of its own, which the go command may complete.
func (s suite) prepared(work func(*suite) error) error {
	var err error
	if s.temp, err = os.MkdirTemp(os.Getenv("GOTMPDIR"), "mas-go-mod-"); err != nil {
		return err
	}
	defer os.RemoveAll(s.temp)
	if err := s.prepare(); err != nil {
		return err
	}
	return work(&s)
}

// online makes a go command that may download modules. A workspace, flags or a platform from
// outside would change what is tested, and the repository must not choose the program that
// tests it. None of these is empty: then what "go env -w" has stored would count.
func (s *suite) online(args ...string) *exec.Cmd {
	cmd := exec.Command(s.command, args...)
	cmd.Dir = s.module
	cmd.Env = append(os.Environ(), "GOWORK=off", "GOFLAGS=-buildvcs=false", "GOTOOLCHAIN=local",
		"GOOS="+runtime.GOOS, "GOARCH="+runtime.GOARCH)
	return cmd
}

// goCommand makes a go command that downloads nothing.
func (s *suite) goCommand(args ...string) *exec.Cmd {
	cmd := s.online(args...)
	cmd.Env = append(cmd.Env, "GOPROXY=off", "GOSUMDB=off")
	return cmd
}

func (s *suite) readGoMod(file string) (*goMod, error) {
	out, err := s.goCommand("mod", "edit", "-json", file).Output()
	if err != nil {
		return nil, fmt.Errorf("%s: %w", file, withOutput(err))
	}
	var mod goMod
	if err := json.Unmarshal(out, &mod); err != nil {
		return nil, fmt.Errorf("%s: %w", file, err)
	}
	return &mod, nil
}

func withOutput(err error) error {
	var exit *exec.ExitError
	if errors.As(err, &exit) && len(exit.Stderr) > 0 {
		return errors.New(strings.TrimSpace(string(exit.Stderr)))
	}
	return err
}

// prepare finds out whether the provider's modules have to be replaced, and does so in a
// copy of go.mod.
func (s *suite) prepare() error {
	own := filepath.Join(s.module, "go.mod")
	if info, err := os.Lstat(own); err != nil || !info.Mode().IsRegular() {
		return fmt.Errorf("there is no go.mod in %s", s.module)
	}
	mod, err := s.readGoMod(own)
	if err != nil {
		return err
	}
	if s.provider == "" || same(s.provider, s.root) {
		return nil
	}
	provided, err := s.modules(s.provider)
	if err != nil {
		return err
	}
	// Without a module of the provider's, its checkout is all a test can use, and go.mod
	// counts as it is, a vendor directory included.
	if !slices.ContainsFunc(mod.Require, func(r struct{ Path string }) bool {
		return provided[r.Path] != ""
	}) {
		return nil
	}
	s.replaced = true
	copied := filepath.Join(s.temp, "go.mod")
	for _, name := range []string{"go.mod", "go.sum"} {
		text, err := os.ReadFile(filepath.Join(s.module, name))
		if errors.Is(err, fs.ErrNotExist) && name == "go.sum" {
			continue
		} else if err != nil {
			return err
		}
		if err := os.WriteFile(filepath.Join(s.temp, name), text, 0o600); err != nil {
			return err
		}
	}
	drop := []string{"mod", "edit"}
	for _, r := range mod.Replace {
		if provided[r.Old.Path] != "" {
			what := r.Old.Path
			if r.Old.Version != "" {
				what += "@" + r.Old.Version
			}
			drop = append(drop, "-dropreplace="+what)
		}
	}
	if len(drop) > 2 {
		if _, err := s.goCommand(append(drop, copied)...).Output(); err != nil {
			return withOutput(err)
		}
	}
	var lines bytes.Buffer
	for path, dir := range provided {
		if path != mod.Module.Path {
			fmt.Fprintf(&lines, "\nreplace %s => %s\n", strconv.Quote(path), strconv.Quote(dir))
		}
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
	// The provider may need modules, or versions, that the consumer has not heard of.
	s.flags = []string{"-modfile=" + copied, "-mod=mod"}
	return nil
}

func same(a, b string) bool {
	left, err := os.Stat(a)
	if err != nil {
		return false
	}
	right, err := os.Stat(b)
	return err == nil && os.SameFile(left, right)
}

// modules finds the modules in a checkout, with their directories.
func (s *suite) modules(root string) (map[string]string, error) {
	found := map[string]string{}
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
		mod, err := s.readGoMod(path)
		if err != nil {
			return err
		}
		if mod.Module.Path != "" {
			found[mod.Module.Path] = filepath.Dir(path)
		}
		return nil
	})
	return found, err
}

// buildFlags are those that decide what is compiled.
func (s *suite) buildFlags(off bool) []string {
	flags := slices.Clone(s.flags)
	if off {
		flags = append(flags, "-tags="+oldPathOffTag)
	}
	return flags
}

// fetch downloads what the tests will need, as far as it can, and logs what it cannot. What
// is missing in the end is noticed when it is needed. The copy of go.mod that this completes
// must not be used for the tests, so that a go.mod that lacks something is noticed as well.
func (s *suite) fetch() {
	get := func(args ...string) {
		cmd := s.online(append([]string{"list", "-e", "-deps", "-f={{with .Error}}{{.}}{{end}}"},
			append(args, "./...")...)...)
		cmd.Env = append(cmd.Env, "GIT_TERMINAL_PROMPT=0")
		cmd.Stdout, cmd.Stderr = s.log, s.log
		if err := cmd.Run(); err != nil {
			fmt.Fprintln(s.log, "go list:", err)
		}
	}
	for _, off := range []bool{false, true} {
		get(append(s.buildFlags(off), "-test")...)
	}
	if s.replaced && s.alone {
		get()
	}
}

// pack is a package with tests.
type pack struct {
	path string
	// names of the tests in the order they are found, and their ids by name: a name can
	// occur twice, in the package itself and in its external test package.
	names []string
	tests map[string][]string
}

// ids are those of all its tests.
func (p *pack) ids() (ids []string) {
	for _, name := range p.names {
		ids = append(ids, p.tests[name]...)
	}
	return ids
}

// discover reads the names of the tests from their source, by the rules of "go test".
func (s *suite) discover() ([]*pack, error) {
	args := append([]string{"list", "-find", "-e",
		"-json=Dir,ImportPath,TestGoFiles,XTestGoFiles"}, s.buildFlags(s.off)...)
	cmd := s.goCommand(append(args, "./...")...)
	out, err := cmd.Output()
	if err != nil {
		return nil, withOutput(err)
	}
	var packs []*pack
	for decoder := json.NewDecoder(bytes.NewReader(out)); ; {
		var listed struct {
			Dir, ImportPath           string
			TestGoFiles, XTestGoFiles []string
		}
		if err := decoder.Decode(&listed); errors.Is(err, io.EOF) {
			break
		} else if err != nil {
			return nil, fmt.Errorf("go list: %w", err)
		}
		p := &pack{path: listed.ImportPath, tests: map[string][]string{}}
		for _, name := range slices.Concat(listed.TestGoFiles, listed.XTestGoFiles) {
			// What does not parse does not compile either, which is found out later.
			file, _ := parser.ParseFile(token.NewFileSet(), filepath.Join(listed.Dir, name), nil,
				parser.ParseComments|parser.SkipObjectResolution)
			if file == nil {
				continue
			}
			for _, test := range testsIn(file) {
				id := p.path + "." + test
				if n := len(p.tests[test]); n > 0 {
					id += "#" + strconv.Itoa(n+1)
				} else {
					p.names = append(p.names, test)
				}
				p.tests[test] = append(p.tests[test], id)
			}
		}
		if len(p.names) > 0 {
			packs = append(packs, p)
		}
	}
	return packs, nil
}

// testsIn names the tests of a file, fuzz tests, which run with their seeds, and examples
// with an output included.
func testsIn(file *ast.File) (names []string) {
	for _, decl := range file.Decls {
		f, ok := decl.(*ast.FuncDecl)
		if !ok || f.Recv != nil {
			continue
		}
		name := f.Name.Name
		if isTest(name, "Test") && takes(f, "T") || isTest(name, "Fuzz") && takes(f, "F") {
			names = append(names, name)
		}
	}
	for _, example := range doc.Examples(file) {
		if example.Output != "" || example.EmptyOutput {
			names = append(names, "Example"+example.Name)
		}
	}
	return names
}

func isTest(name, prefix string) bool {
	rest, ok := strings.CutPrefix(name, prefix)
	if !ok {
		return false
	}
	first, _ := utf8.DecodeRuneInString(rest)
	return rest == "" || !unicode.IsLower(first)
}

// takes says whether the only parameter of a function is a *testing.T, or another type of
// that package.
func takes(f *ast.FuncDecl, kind string) bool {
	params := f.Type.Params.List
	if f.Type.Results != nil && len(f.Type.Results.List) > 0 ||
		len(params) != 1 || len(params[0].Names) > 1 {
		return false
	}
	pointer, ok := params[0].Type.(*ast.StarExpr)
	if !ok {
		return false
	}
	switch of := pointer.X.(type) {
	case *ast.Ident:
		return of.Name == kind
	case *ast.SelectorExpr:
		return of.Sel.Name == kind
	}
	return false
}

// list reports the tests. They must compile: otherwise nobody could tell a package that the
// change breaks from one that was broken before.
func (s *suite) list(r reporter) error {
	packs, err := s.discover()
	if err != nil {
		return err
	}
	// Builds and vets what "go test" does, and runs true instead of the tests.
	built, err := s.goTest(nil, nil, "-exec=true")
	if err != nil {
		return err
	}
	if len(built.broken) > 0 {
		return fmt.Errorf("does not compile although nothing was changed: %s",
			strings.Join(built.broken, ", "))
	}
	ids := []string{compiles}
	if s.alone && s.replaced {
		why, err := s.buildAlone()
		if err != nil {
			why = err.Error()
		}
		if why == "" {
			ids = append(ids, ownGoMod)
		} else {
			fmt.Fprintf(s.log, "Not checked: whether it builds with its own go.mod. "+
				"It does not to begin with: %s\n", why)
		}
	}
	for _, p := range packs {
		ids = append(ids, p.ids()...)
	}
	r.discovered(ids)
	return nil
}

func (s *suite) run(r reporter) error {
	packs, err := s.discover()
	if err != nil {
		return err
	}
	ids := []string{compiles}
	if s.alone {
		ids = append(ids, ownGoMod)
	}
	for _, p := range packs {
		ids = append(ids, p.ids()...)
	}
	r.discovered(ids)
	done, err := s.goTest(packs, r)
	if err != nil {
		return err
	}
	outcome := passed
	if len(done.broken) > 0 {
		outcome = failed
	}
	r.result(compiles, outcome)
	if s.alone {
		why, err := s.buildAlone()
		if err != nil {
			return err
		}
		outcome = passed
		if why != "" {
			fmt.Fprintf(s.log, "It does not build with its own go.mod: %s\n", why)
			outcome = failed
		}
		r.result(ownGoMod, outcome)
	}
	return nil
}

// buildAlone builds the module with its own go.mod, and vendor directory if it has one, which
// is what everybody else will do with it. If that fails because of what is in the repository
// it tells why.
func (s *suite) buildAlone() (why string, err error) {
	mod, err := s.readGoMod(filepath.Join(s.module, "go.mod"))
	if err != nil {
		return "", err
	}
	for _, r := range mod.Replace {
		if r.New.Version != "" {
			continue
		}
		dir := r.New.Path
		if !filepath.IsAbs(dir) {
			dir = filepath.Join(s.module, dir)
		}
		if inside, err := filepath.Rel(s.root, dir); err != nil || !filepath.IsLocal(inside) {
			return fmt.Sprintf("go.mod replaces %s by %s, which is not in this repository",
				r.Old.Path, r.New.Path), nil
		}
	}
	out, err := s.goCommand("build", "-o", os.DevNull, "./...").CombinedOutput()
	if err == nil {
		return "", nil
	}
	output := string(bytes.TrimSpace(tail(out)))
	if !isInRepository(output) {
		return "", notBuilt("the module with its own go.mod", output)
	}
	return output, nil
}

// event is a line of "go test -json".
type event struct {
	Action, Package, Test, Output, ImportPath, FailedBuild string
}

// state is what is known of a package while its tests run.
type state struct {
	pack *pack
	// How often tests were started and have ended, and their worst outcomes, by name. The
	// events do not tell two tests of the same name apart, so an outcome counts for both.
	// Only failures are reported at once: a package can still fail as a whole.
	started, ended map[string]int
	outcomes       map[string]string
	bad, done      bool
}

// note makes an outcome count, unless there is a worse one.
func (s *state) note(test, outcome string) {
	order := []string{"", passed, skipped, failed}
	if slices.Index(order, outcome) > slices.Index(order, s.outcomes[test]) {
		s.outcomes[test] = outcome
	}
}

type finished struct {
	// broken are the packages that do not compile, or that vet objects to.
	broken []string
}

// inCode matches a message about a position in a source file, and says what the message is.
var inCode = regexp.MustCompile(
	`(?m)^\s*(?:vet: )?[^\s:][^:\n]*\.(?:go|[sSchm]|cc|cpp|cxx|hpp):\d+(?::\d+)?: (.*)$`)

// inLayout are messages without a position that are about the repository nevertheless.
var inLayout = []string{
	"import cycle not allowed",
	"found packages ",
	"no Go files in ",
	"no non-test Go files in ",
	"build constraints exclude all Go files in ",
	"missing go.sum entry",
	"updates to go.mod needed",
	"inconsistent vendoring",
}

// noLookup is what the go command says instead of downloading a module.
const noLookup = "disabled by GOPROXY=off"

// isInRepository says whether a build failed because of what is in the repository, rather than
// because this machine could not build it. If in doubt it is the machine: a failure that says
// nothing about the code must not be taken for a result.
func isInRepository(output string) bool {
	found := slices.ContainsFunc(inLayout, func(text string) bool {
		return strings.Contains(output, text)
	})
	for _, match := range inCode.FindAllStringSubmatch(output, -1) {
		found = true
		// Nothing in go.mod provides it. That is no matter of downloading.
		if strings.HasPrefix(match[1], "cannot find module providing package") {
			output = strings.Replace(output, match[1], "", 1)
		}
	}
	return found && !strings.Contains(output, noLookup)
}

// cutOff begins the last line about a package whose tests were killed by somebody else, for lack
// of memory for example, or could not be started.
var cutOff = []string{"signal: ", "*** Test killed with ", "fork/exec "}

// notBuilt is the error for a build that failed for no reason in the repository. The output
// belongs to it or has been logged.
func notBuilt(what, output string) error {
	if strings.Contains(output, noLookup) {
		return fmt.Errorf("%s needs a module that could not be downloaded. Whoever runs this "+
			"needs access to it, and for a private one GOPRIVATE", what)
	}
	return fmt.Errorf("%s could not be built, and not because of what is in the repository", what)
}

// goTest runs "go test" for all packages and reports what the tests in packs do, if there is
// a reporter.
func (s *suite) goTest(packs []*pack, r reporter, more ...string) (*finished, error) {
	args := append([]string{"test"}, s.buildFlags(s.off)...)
	// Ends before this program is ended, and tells where the tests hang.
	limit := s.limit * 9 / 10
	args = append(args, "-json", "-count=1", "-timeout="+limit.String())
	args = append(append(args, more...), "./...")
	cmd := s.goCommand(args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	pipe, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	states := map[string]*state{}
	for _, p := range packs {
		states[p.path] = &state{
			pack: p, started: map[string]int{}, ended: map[string]int{},
			outcomes: map[string]string{},
		}
	}
	reading := &reading{
		suite: s, report: r, states: states, last: map[string]string{},
		builds: map[string]*bytes.Buffer{}, outputs: map[[2]string]*bytes.Buffer{},
		timedOut: "panic: test timed out after " + limit.String() + "\n",
	}
	lines := bufio.NewReader(pipe)
	var trouble error
	for {
		line, err := lines.ReadBytes('\n')
		if len(line) > 0 && trouble == nil {
			var e event
			if json.Unmarshal(line, &e) != nil {
				fmt.Fprintf(s.log, "%s", line)
			} else {
				trouble = reading.event(&e)
			}
		}
		if err != nil {
			break
		}
	}
	ended := cmd.Wait()
	if text := bytes.TrimSpace(tail(stderr.Bytes())); len(text) > 0 {
		fmt.Fprintf(s.log, "%s\n", text)
	}
	if trouble != nil {
		return nil, trouble
	}
	if reading.late {
		return nil, errors.New("the tests took too long")
	}
	for _, p := range packs {
		if !states[p.path].done {
			reading.showRest(p.path)
			return nil, fmt.Errorf("the tests of %s ended before they were done", p.path)
		}
	}
	if ended != nil && !reading.failed {
		return nil, fmt.Errorf("go test: %w", ended)
	}
	return &reading.finished, nil
}

// reading turns the events of "go test" into results.
type reading struct {
	finished
	suite  *suite
	report reporter
	states map[string]*state
	// builds has the messages of the compiler by what was built, outputs those of a package's
	// test, last the last line a package has printed.
	builds  map[string]*bytes.Buffer
	outputs map[[2]string]*bytes.Buffer
	last    map[string]string
	failed  bool
	// timedOut is printed when "go test" gives up waiting for a test; late is set by it.
	timedOut string
	late     bool
}

func add[K comparable](to map[K]*bytes.Buffer, key K, text string) {
	buffer := to[key]
	if buffer == nil {
		buffer = &bytes.Buffer{}
		to[key] = buffer
	}
	buffer.WriteString(text)
	if buffer.Len() > 2*keep {
		buffer.Next(buffer.Len() - keep)
	}
}

func (r *reading) event(e *event) error {
	if e.Action == "build-output" {
		add(r.builds, e.ImportPath, e.Output)
		return nil
	}
	if e.Package == "" {
		return nil
	}
	test, _, isSubtest := strings.Cut(e.Test, "/")
	key := [2]string{e.Package, test}
	if e.Action == "output" {
		if e.Output == r.timedOut && !r.late {
			r.show(key)
			r.late = true
			r.report.timeout()
		}
		if r.late {
			// Which tests were running, and where.
			fmt.Fprint(r.suite.log, e.Output)
			return nil
		}
		if !strings.HasPrefix(e.Output, "FAIL\t") {
			r.last[e.Package] = e.Output
		}
		add(r.outputs, key, e.Output)
		return nil
	}
	if r.late {
		// Also the tests that were not to blame are said to have failed now.
		return nil
	}
	if e.Test == "" {
		return r.packageEvent(e)
	}
	if e.Action == "pass" && strings.HasPrefix(r.last[e.Package], "ok  \t"+e.Package+"\t") {
		// It is the package that this says of, but the test had not ended.
		r.showRest(e.Package)
		return fmt.Errorf("the tests of %s ended in the middle of %s", e.Package, e.Test)
	}
	state := r.states[e.Package]
	if state == nil || state.pack.tests[test] == nil {
		return nil // Not a test that the source has.
	}
	ids := state.pack.tests[test]
	switch e.Action {
	case "run":
		if at := state.started[test]; !isSubtest && at < len(ids) {
			state.started[test]++
			r.report.start(ids[at])
		}
	case "pass", "skip", "fail":
		if isSubtest {
			if e.Action == "skip" {
				// The test did not do all it does.
				state.note(test, skipped)
			}
			return nil
		}
		state.ended[test]++
		switch e.Action {
		case "fail":
			state.bad = true
			state.note(test, failed)
			// At once, in case the others do not end.
			for _, id := range ids {
				r.report.result(id, failed)
			}
		case "skip":
			state.note(test, skipped)
		default:
			state.note(test, passed)
		}
		if state.outcomes[test] != passed {
			r.show(key)
		} else if r.suite.verbose {
			fmt.Fprintf(r.suite.log, "ok     %s.%s\n", e.Package, test)
		}
		delete(r.outputs, key)
	}
	return nil
}

func (r *reading) packageEvent(e *event) error {
	if e.Action != "pass" && e.Action != "skip" && e.Action != "fail" {
		return nil
	}
	whole := e.Action == "fail"
	if whole {
		r.failed = true
		if e.FailedBuild != "" {
			var output string
			if built := r.builds[e.FailedBuild]; built != nil {
				output = strings.TrimSpace(built.String())
			}
			fmt.Fprintf(r.suite.log, "%s\n", output)
			if !isInRepository(output) {
				return notBuilt(e.Package, output)
			}
			r.broken = append(r.broken, e.Package)
		} else {
			r.showRest(e.Package)
			last := strings.TrimSpace(r.last[e.Package])
			if slices.ContainsFunc(cutOff, func(text string) bool {
				return strings.HasPrefix(last, text)
			}) {
				return fmt.Errorf("the tests of %s were killed, or not started: %s",
					e.Package, last)
			}
		}
	}
	state := r.states[e.Package]
	if state == nil {
		return nil
	}
	state.done = true
	// Not one test failed, but the program: a build, or TestMain, or an exit.
	whole = whole && !state.bad
	if whole && e.FailedBuild == "" {
		fmt.Fprintf(r.suite.log, "FAILED %s: all its tests, as the program failed\n", e.Package)
	}
	for _, test := range state.pack.names {
		ids, outcome := state.pack.tests[test], state.outcomes[test]
		switch {
		case outcome == failed:
			continue // Said already.
		case whole:
			outcome = failed
		case state.ended[test] < len(ids):
			fmt.Fprintf(r.suite.log, "FAILED %s.%s: there was no result\n", e.Package, test)
			outcome = failed
		}
		for _, id := range ids {
			r.report.result(id, outcome)
		}
	}
	return nil
}

// show logs what a test has printed.
func (r *reading) show(key [2]string) {
	if output := r.outputs[key]; output != nil {
		r.suite.log.Write(tail(output.Bytes()))
	}
}

// showRest logs what a package has printed that belongs to no test, or to one that did not end.
func (r *reading) showRest(path string) {
	if state := r.states[path]; state != nil {
		for _, test := range state.pack.names {
			r.show([2]string{path, test})
		}
	}
	r.show([2]string{path, ""})
}

func tail(text []byte) []byte {
	if len(text) <= keep {
		return text
	}
	return append([]byte("[...]\n"), text[len(text)-keep:]...)
}
