package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"go/build"
	"go/doc"
	"go/parser"
	"go/scanner"
	"go/token"
	"io"
	"io/fs"
	"maps"
	"os"
	"path"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"
)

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

// source is a package as "go list" tells it.
type source struct {
	Dir, ImportPath           string
	TestGoFiles, XTestGoFiles []string
}

// matchedNone is what the go command says if a pattern has no package.
const matchedNone = "matched no packages"

// sources are the packages that match a pattern. If there are none, that is not an error either, as
// long as it is the go command that says so.
func (s *suite) sources(pattern string) (found []source, err error) {
	flags, err := s.buildFlags(s.off)
	if err != nil {
		return nil, err
	}
	args := append([]string{"list", "-find", "-e",
		"-json=Dir,ImportPath,TestGoFiles,XTestGoFiles"}, flags...)
	cmd := s.goCommand(append(args, pattern)...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	said := s.clean(strings.TrimSpace(stderr.String()))
	switch {
	case err != nil && s.isInRepository(said):
		return nil, &fault{s.explain(strings.Join(messages(said), "\n"))}
	case err != nil:
		return nil, s.machine("the module", said, err)
	case said != "":
		fmt.Fprintln(s.log, said)
	}
	for decoder := json.NewDecoder(bytes.NewReader(out)); ; {
		var one source
		if err := decoder.Decode(&one); errors.Is(err, io.EOF) {
			if len(found) == 0 && !strings.Contains(said, matchedNone) {
				return nil, fmt.Errorf("go list tells nothing of %s", pattern)
			}
			return found, nil
		} else if err != nil {
			return nil, fmt.Errorf("go list: %w", err)
		}
		found = append(found, one)
	}
}

// discover reads the names of the tests from their source, by the rules of "go test", and finds
// out which packages are only to be compiled.
func (s *suite) discover() (packs []*pack, err error) {
	all, err := s.sources("./...")
	if err != nil {
		return nil, err
	}
	s.dirs, s.tested, s.untested = map[string]string{}, []string{"./..."}, nil
	if len(all) == 0 {
		s.tested = nil
		fmt.Fprintln(s.log, "There is no Go package here that go.mod belongs to, so there is nothing "+
			"to test, or to compile, until somebody adds one.")
	}
	for _, one := range all {
		s.dirs[one.ImportPath] = one.Dir
	}
	leftOut := map[string]bool{}
	if len(s.SkipPackages) > 0 {
		s.tested = nil
	}
	for _, pattern := range s.SkipPackages {
		matched, err := s.sources(pattern)
		if err != nil {
			return nil, err
		}
		known := false
		for _, one := range matched {
			leftOut[one.ImportPath] = true
			// What does not exist is listed as well, with an error.
			known = known || s.dirs[one.ImportPath] != ""
		}
		if !known {
			fmt.Fprintf(s.log, "skip_packages: no package matches %s\n", pattern)
		}
	}
	for _, one := range all {
		if len(s.SkipPackages) > 0 {
			// A directory with an impossible name has no package. That it is one is found out
			// by the build of everything.
			dir, err := filepath.Rel(s.module, one.Dir)
			if one.Dir == "" || err != nil {
				continue
			}
			if leftOut[one.ImportPath] {
				s.untested = append(s.untested, "./"+dir)
				continue
			}
			s.tested = append(s.tested, "./"+dir)
		}
		if p := testsOf(one); len(p.names) > 0 {
			packs = append(packs, p)
		}
	}
	s.packs = packs
	return packs, nil
}

// seen is what a listing notices about the tests, for people.
type seen struct {
	// ignored are the files with tests that build constraints leave out, seen from the module.
	ignored []string
	// leftOut are those in packages whose tests are not to be run.
	leftOut []string
	// nested are the directories of other modules that have tests, seen from the root of the
	// repository.
	nested []string
	// hopeless are the mistakes in the others that keep them from compiling whatever the code
	// under test has, each with its place. They are only looked for if something does not compile.
	hopeless []string
	// reachesProvider says whether a package with tests uses the provider, itself or through
	// others. It is nil if nobody has asked, or nothing is taken from there.
	reachesProvider *bool
}

// testFiles calls found for all files with tests in the module, with whether they are part of the
// build. The go command does not name those that are not if a directory has no others.
func (s *suite) testFiles(found func(path string, built bool) error) error {
	rules := build.Default
	rules.BuildTags = s.BuildTags
	if s.off && s.itself {
		rules.BuildTags = append(slices.Clone(s.BuildTags), oldPathOffTag)
	}
	return filepath.WalkDir(s.module, func(path string, entry fs.DirEntry, err error) error {
		if err != nil || path == s.module {
			return err
		}
		dir, name := filepath.Split(path)
		// Neither these nor the following are packages of this module.
		ours := !strings.HasPrefix(name, ".") && !strings.HasPrefix(name, "_")
		if entry.IsDir() {
			_, err := os.Lstat(filepath.Join(path, "go.mod"))
			if !ours || name == "testdata" || name == "vendor" || err == nil {
				return filepath.SkipDir
			}
			return nil
		}
		if !ours || !strings.HasSuffix(name, "_test.go") {
			return nil
		}
		matches, err := rules.MatchFile(dir, name)
		// The compiler says why one cannot be read.
		return found(path, matches || err != nil)
	})
}

// notRun finds the files with tests that nobody runs.
func (s *suite) notRun(found *seen) error {
	return s.testFiles(func(path string, built bool) error {
		inside, err := filepath.Rel(s.module, path)
		if !built {
			found.ignored = append(found.ignored, inside)
		} else if slices.Contains(s.untested, "./"+filepath.Dir(inside)) {
			found.leftOut = append(found.leftOut, inside)
		}
		return err
	})
}

// broken is what a listing says if something does not compile.
type broken struct {
	text string
	// compiles says that it is only tests, or what vet says of them.
	compiles bool
	// testsUnknown says that nobody got as far as looking for tests.
	testsUnknown bool
	// alone is whether all is well without the provider's checkout, if somebody asked.
	alone string
}

// healthyAlone tells whether everything compiles without the provider's checkout, tests included,
// if it builds like that. It is empty if nobody has asked, or if that is no other question.
func (s *suite) healthyAlone(builds string) string {
	if !s.replaced {
		return ""
	}
	if builds != yes {
		return builds
	}
	// What is wrong with it nobody has to know.
	quiet := *s
	quiet.log, quiet.said = io.Discard, map[string]bool{}
	built, err := quiet.goTest(s.tags(), []string{"./..."}, nil, nil)
	switch {
	case err != nil:
		return unknown
	case len(built.why) > 0:
		return no
	}
	return yes
}

// nested finds the other modules in the repository that have tests.
func (s *suite) nested() (found []string, err error) {
	modules, tested := map[string]bool{}, map[string]bool{}
	err = filepath.WalkDir(s.root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return nil // The module itself may be all that can be read.
		}
		name := entry.Name()
		hidden := strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")
		switch {
		case entry.IsDir() && path != s.root && (hidden || name == "testdata" || name == "vendor"):
			return filepath.SkipDir
		case entry.IsDir() || hidden:
		case name == "go.mod":
			modules[filepath.Dir(path)] = true
		case strings.HasSuffix(name, "_test.go"):
			tested[filepath.Dir(path)] = true
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	for dir := range tested {
		for dir != s.root && !modules[dir] {
			dir = filepath.Dir(dir)
		}
		inside, err := filepath.Rel(s.root, dir)
		if err != nil {
			return nil, err
		}
		if modules[dir] && dir != s.module && !slices.Contains(found, inside) {
			found = append(found, inside)
		}
	}
	slices.Sort(found)
	return found, nil
}

// hopeless finds what is no Go, and imports from modules that go.mod does not require. The go
// command stops at the first thing that is wrong with a package, which can be one that a change
// is to mend.
func (s *suite) hopeless() (found []string, err error) {
	modules := s.modules
	if s.itself {
		if modules, err = s.findModules(s.root); err != nil {
			return nil, err
		}
	}
	files := token.NewFileSet()
	at := func(pos token.Position) string {
		inside, _ := filepath.Rel(s.module, pos.Filename)
		return fmt.Sprintf("%s:%d:%d", inside, pos.Line, pos.Column)
	}
	places := map[string]string{}
	err = s.testFiles(func(where string, built bool) error {
		if !built {
			return nil
		}
		file, err := parser.ParseFile(files, where, nil, parser.SkipObjectResolution)
		var wrong scanner.ErrorList
		if errors.As(err, &wrong) && len(wrong) > 0 {
			found = append(found, at(wrong[0].Pos)+": "+wrong[0].Msg)
			return nil
		} else if err != nil {
			return err
		}
		for _, one := range file.Imports {
			name, err := strconv.Unquote(one.Path.Value)
			place := at(files.Position(one.Pos()))
			if err != nil || strings.ContainsFunc(name, unicode.IsControl) {
				found = append(found, place+": "+one.Path.Value+" is no path of a package")
				continue
			}
			// As the go command names it.
			name = path.Clean(name)
			if name != "C" && places[name] == "" && !s.canHave(name, modules) {
				places[name] = place
			}
		}
		return nil
	})
	if err != nil || len(places) == 0 {
		return found, err
	}
	// What is left is in the standard library, or nowhere.
	args := []string{"list", "-e", "-find", "-f={{if .Error}}{{.ImportPath}}{{end}}", "--"}
	out, err := output(s.goCommand(slices.AppendSeq(args, maps.Keys(places))...))
	if err != nil {
		return found, err
	}
	for name := range strings.Lines(string(out)) {
		if name = strings.TrimSpace(name); name != "" {
			found = append(found, fmt.Sprintf("%s: %s is in no module that go.mod requires",
				places[name], name))
		}
	}
	slices.Sort(found)
	return found, nil
}

// canHave says whether a package may be in this module, in one of the provider's or in one that
// go.mod requires.
func (s *suite) canHave(name string, modules map[string]*goMod) bool {
	below := func(module string) bool {
		return name == module || strings.HasPrefix(name, module+"/")
	}
	return below(s.mod.Module.Path) ||
		slices.ContainsFunc(slices.Collect(maps.Keys(modules)), below) ||
		slices.ContainsFunc(s.mod.Require, func(r requirement) bool { return below(r.Path) })
}

func (s *suite) reachesProvider(packs []*pack) *bool {
	if len(s.taken) == 0 || len(packs) == 0 {
		return nil
	}
	flags, err := s.buildFlags(s.off)
	if err != nil {
		return nil
	}
	args := append([]string{"list", "-e", "-deps", "-test", "-f={{with .Module}}{{.Path}}{{end}}"},
		flags...)
	for _, p := range packs {
		args = append(args, p.path)
	}
	out, err := output(s.goCommand(args...))
	if err != nil {
		return nil
	}
	reaches := slices.ContainsFunc(strings.Fields(string(out)), func(module string) bool {
		return slices.Contains(s.taken, module)
	})
	return &reaches
}

func testsOf(one source) *pack {
	p := &pack{path: one.ImportPath, tests: map[string][]string{}}
	for _, name := range slices.Concat(one.TestGoFiles, one.XTestGoFiles) {
		// What does not parse does not compile either, which is found out later.
		file, _ := parser.ParseFile(token.NewFileSet(), filepath.Join(one.Dir, name), nil,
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
	return p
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
