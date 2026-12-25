package main

import (
	"go/parser"
	"go/token"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
)

// Tests that use what the provider no longer has without its old behaviour. No patch may change
// tests, so whoever owns them has to know. That is only sure if a complaint names something of a
// package of the provider's: what a test uses of its own module can still be there after another
// patch.

// complaints are the ways in which the compiler says that something is not there or not as it was. In
// each, Q stands for the names of the provider's packages, with the dot behind them.
const complaints = `^undefined: Q` +
	`|^unknown field \S+ in struct literal of type Q` +
	`| undefined \(type \*?Q[^()]* has no field or method ` +
	`|^(?:not enough|too many) arguments in call to Q` +
	`|^assignment mismatch: .* but Q.* returns `

// The go command says at which line a test imports a package that is not there, but if there are
// only files that do not count it names what imports it. That a package of the provider's imports
// another one in vain is not the tests' fault, so there is nothing in between.
var (
	notThereAtAll = regexp.MustCompile(`^no Go files in |but does not contain package `)
	leftOutByAll  = regexp.MustCompile(
		`^package \S+(?: \(test\)|_test)\n\s+imports (\S+): build constraints exclude all Go files in `)
)

// usesGone picks the messages about tests that use what is gone.
func (s *suite) usesGone(messages []string) (found []string) {
	files := map[string]*providerImports{}
	for _, message := range messages {
		message = strings.TrimPrefix(message, "vet: ")
		if m := leftOutByAll.FindStringSubmatch(message); m != nil && s.isProviders(m[1]) {
			found = append(found, message)
			continue
		}
		m := inCode.FindStringSubmatch(message)
		if m == nil || !strings.HasPrefix(message, m[1]) || !strings.HasSuffix(m[1], "_test.go") {
			continue
		}
		file, line, text := m[1], m[2], m[3]
		if files[file] == nil {
			files[file] = s.importsIn(file)
		}
		of := files[file]
		all := notThereAtAll.MatchString(text) && slices.Contains(of.lines, line)
		if (all || of.gone != nil && of.gone.MatchString(text)) && !slices.Contains(found, message) {
			found = append(found, message)
		}
	}
	return found
}

// providerImports are the packages of the provider's that a file imports.
type providerImports struct {
	// gone matches complaints about what they lack. It is nil if there are none.
	gone *regexp.Regexp
	// lines are where they are imported.
	lines []string
}

func (s *suite) importsIn(file string) *providerImports {
	found := &providerImports{}
	if !filepath.IsAbs(file) {
		file = filepath.Join(s.module, file)
	}
	files := token.NewFileSet()
	parsed, err := parser.ParseFile(files, file, nil, parser.ImportsOnly)
	if err != nil {
		return found
	}
	var names []string
	for _, one := range parsed.Imports {
		of, err := strconv.Unquote(one.Path.Value)
		if err != nil || !s.isProviders(of) {
			continue
		}
		found.lines = append(found.lines, strconv.Itoa(files.Position(one.Pos()).Line))
		// The file has its own name for a package. Types are called by that of the package, or by
		// its path if there are several of that name.
		if one.Name != nil && one.Name.Name != "." && one.Name.Name != "_" {
			names = append(names, one.Name.Name)
		}
		names = append(names, s.packageNames(of)...)
		names = append(names, strconv.Quote(of))
	}
	if len(names) > 0 {
		for i, name := range names {
			names[i] = regexp.QuoteMeta(name)
		}
		one := `(?:` + strings.Join(names, "|") + `)\.`
		found.gone = regexp.MustCompile(strings.ReplaceAll(complaints, "Q", one))
	}
	return found
}

// packageNames are what the files of a package of the provider's say that it is called.
func (s *suite) packageNames(of string) (names []string) {
	if mod := s.modules[s.moduleOf(of)]; mod != nil {
		dir := filepath.Join(mod.dir, filepath.FromSlash(strings.TrimPrefix(of, mod.Module.Path)))
		entries, _ := os.ReadDir(dir)
		for _, entry := range entries {
			name := entry.Name()
			if !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {
				continue
			}
			file, err := parser.ParseFile(token.NewFileSet(), filepath.Join(dir, name), nil,
				parser.PackageClauseOnly)
			// A program beside a package is a tool for making it.
			if err == nil && file.Name.Name != "main" && !slices.Contains(names, file.Name.Name) {
				names = append(names, file.Name.Name)
			}
		}
	}
	if len(names) == 0 {
		names = []string{path.Base(of)}
	}
	return names
}

// moduleOf is the module that a package is in by its path, of those that are known: the module
// itself, those that it requires, and the provider's. It is empty if there is none.
func (s *suite) moduleOf(of string) (found string) {
	consider := func(module string) {
		if len(module) > len(found) && (of == module || strings.HasPrefix(of, module+"/")) {
			found = module
		}
	}
	consider(s.mod.Module.Path)
	for _, r := range s.mod.Require {
		consider(r.Path)
	}
	for module := range s.modules {
		consider(module)
	}
	for _, module := range s.named() {
		consider(module)
	}
	return found
}

// isProviders says whether a package is in one of the provider's modules that are used from its
// checkout, or would be if they were still there.
func (s *suite) isProviders(of string) bool {
	module := s.moduleOf(of)
	return module != "" && module != s.mod.Module.Path &&
		(s.needed()[module] || slices.Contains(s.named(), module))
}
