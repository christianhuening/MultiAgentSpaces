package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"go/build/constraint"
	"go/parser"
	"go/token"
	"go/version"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
)

// alone is what listing says of whether a module builds without the provider's checkout.
type alone struct {
	Answer string `json:"answer"`
	// Text says why, if the answer is not yes, and otherwise why nobody can tell here whether its
	// tests can be built as well, if so.
	Text string `json:"text"`
	// Outside are the lines of go.mod by which others do not get what is tested (outside).
	Outside []string `json:"outside"`
	// VendorDiffers says that there is a vendor directory, but it is not known to be what
	// "go mod vendor" makes.
	VendorDiffers bool `json:"vendor_differs"`
}

const (
	yes     = "yes"
	no      = "no"
	unknown = "unknown"

	// These are texts by which others find a reason in the log.
	notAlone      = "It does not build with its own go.mod: "
	testsNotAlone = "Its tests do not pass with its own go.mod: "
	notDownloaded = "could not be downloaded"
	notInGoMod    = "go.mod does not require its module"

	// enough is the most characters of a reason that is passed on.
	enough = 4000
	// keep is the most output kept of a single test or package.
	keep = 64 << 10
)

// build compiles all packages with the flags for the tests. It returns the compiler's messages
// if something in the repository keeps it from doing so.
func (s *suite) build() ([]string, error) {
	flags, err := s.buildFlags(s.off)
	if err != nil {
		return nil, err
	}
	said, err := s.compile(flags)
	if err == nil {
		said, err = s.linked(said, flags)
	}
	if err != nil || said == "" {
		return nil, err
	}
	if !s.isInRepository(said) {
		s.tell(said)
		return nil, s.machine("the module", said, nil)
	}
	return s.tell(said), nil
}

// compile runs "go build" and returns what it says if it fails.
func (s *suite) compile(flags []string) (string, error) {
	cmd := s.goCommand(append(append([]string{"build", "-json", "-o", os.DevNull}, flags...), "./...")...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	var exit *exec.ExitError
	if err == nil || !errors.As(err, &exit) || s.ctx.Err() != nil {
		return "", err
	}
	var text strings.Builder
	for lines := bufio.NewReader(bytes.NewReader(out)); ; {
		line, err := lines.ReadBytes('\n')
		var e event
		if json.Unmarshal(line, &e) == nil {
			text.WriteString(e.Output)
		} else {
			text.Write(line)
		}
		if err != nil {
			break
		}
	}
	text.Write(stderr.Bytes())
	if said := s.clean(strings.TrimSpace(text.String())); said != "" {
		return said, nil
	}
	return exit.Error(), nil
}

// linked takes out what is said of programs that are none on this system. A directory can hold one
// for another, beside files for all. Then the linker finds no function main, but nobody expects it
// to. "go vet" and "go test" have no objection either.
func (s *suite) linked(said string, flags []string) (string, error) {
	if !strings.Contains(said, noMain) {
		return said, nil
	}
	var kept []string
	about := ""
	for line := range strings.Lines(said) {
		line = strings.TrimRight(line, "\r\n")
		if of, isHeader := strings.CutPrefix(line, "# "); isHeader {
			about = of
		} else if strings.Contains(line, noMain) && about != "" {
			file, err := s.mainElsewhere(about, flags)
			if err != nil {
				return "", err
			}
			if file != "" {
				if text := fmt.Sprintf("%s is not linked: its function main is in %s, which build "+
					"constraints leave out here", about, file); !s.said[text] {
					s.said[text] = true
					fmt.Fprintln(s.log, text)
				}
				continue
			}
		}
		kept = append(kept, line)
	}
	isHeader := func(line string) bool { return line == "" || strings.HasPrefix(line, "# ") }
	if len(slices.DeleteFunc(slices.Clone(kept), isHeader)) == 0 {
		return "", nil
	}
	return strings.Join(kept, "\n"), nil
}

// mainElsewhere is a file with the function main of a package that is only a program for another
// system, or with other build tags. It is empty if there is none.
func (s *suite) mainElsewhere(of string, flags []string) (string, error) {
	args := append([]string{"list", "-e", "-find", "-json=Dir,IgnoredGoFiles"}, flags...)
	out, err := output(s.goCommand(append(args, "--", of)...))
	if err != nil {
		return "", fmt.Errorf("go list: %w", err)
	}
	var one struct {
		Dir            string
		IgnoredGoFiles []string
	}
	if err := json.Unmarshal(out, &one); err != nil {
		return "", fmt.Errorf("go list: %w", err)
	}
	for _, name := range one.IgnoredGoFiles {
		file := filepath.Join(one.Dir, name)
		text, err := os.ReadFile(file)
		if err != nil {
			continue
		}
		// What must be run by its name is a tool beside the package.
		if expr, _, _ := constraintOf(bytes.SplitAfter(text, []byte("\n"))); expr != nil && !canBe(expr, true) {
			continue
		}
		parsed, err := parser.ParseFile(token.NewFileSet(), file, text, parser.SkipObjectResolution)
		if err != nil || parsed.Name.Name != "main" {
			continue
		}
		for _, decl := range parsed.Decls {
			f, ok := decl.(*ast.FuncDecl)
			if ok && f.Recv == nil && f.Name.Name == "main" {
				if inside, err := filepath.Rel(s.module, file); err == nil {
					file = inside
				}
				return file, nil
			}
		}
	}
	return "", nil
}

// canBe says whether a constraint can have a value for somebody, as nobody sets the tag "ignore".
func canBe(expr constraint.Expr, value bool) bool {
	switch expr := expr.(type) {
	case *constraint.TagExpr:
		return expr.Tag != "ignore" || !value
	case *constraint.NotExpr:
		return canBe(expr.X, !value)
	case *constraint.AndExpr:
		if value {
			return canBe(expr.X, true) && canBe(expr.Y, true)
		}
		return canBe(expr.X, false) || canBe(expr.Y, false)
	case *constraint.OrExpr:
		if value {
			return canBe(expr.X, true) || canBe(expr.Y, true)
		}
		return canBe(expr.X, false) && canBe(expr.Y, false)
	}
	return false
}

// aloneAsItIs tells whether the module builds with its own go.mod, and vendor directory if it
// has one, which is what everybody else will do with it.
func (s *suite) aloneAsItIs() alone {
	found := alone{Answer: yes, Outside: s.outside()}
	if out := slices.DeleteFunc(slices.Clone(found.Outside), s.leadsInside); len(out) > 0 {
		found.Answer, found.Text = no, s.notForOthers(out)
		return found
	}
	why, err := s.buildAlone()
	if err != nil {
		found.Answer, found.Text = unknown, err.Error()
		return found
	} else if why != "" {
		found.Answer, found.Text = no, why
		return found
	}
	why, err = s.vendorDiffers()
	if err != nil {
		why = "it could not be compared: " + err.Error()
	}
	if found.VendorDiffers = why != ""; found.VendorDiffers {
		fmt.Fprintf(s.log, "Whether vendor/ is what \"go mod vendor\" makes will not be checked: %s\n",
			why)
	}
	found.Text = s.testsLack()
	return found
}

// added are the lines of go.mod by which others do not get what is tested, and that were not there
// before.
func (s *suite) added(before []string) []string {
	return slices.DeleteFunc(s.outside(), func(r string) bool { return slices.Contains(before, r) })
}

// notAlone tells why the module does not build with its own go.mod as it did before.
func (s *suite) notAlone(added []string) (string, error) {
	if len(added) > 0 {
		return s.notForOthers(added), nil
	}
	if why, err := s.buildAlone(); why != "" || err != nil {
		return why, err
	}
	if s.Base.VendorDiffers {
		fmt.Fprintln(s.log, "Not checked: whether vendor/ is what \"go mod vendor\" makes. It was not "+
			"known to be before the change.")
		return "", nil
	}
	return s.vendorDiffers()
}

// outside are the lines of go.mod by which others do not get what is tested: where a replace leads
// out of the repository they have nothing or something else, and one of a module of the provider's
// is not used for the tests. If it only names another version, that is judged like the one that is
// required. A toolchain that is newer than this one they have to download, if it exists.
func (s *suite) outside() (found []string) {
	if s.mod.Toolchain != "" && version.Compare(s.mod.Toolchain, s.goVersion()) > 0 {
		found = append(found, toolchainLine+s.mod.Toolchain)
	}
	for _, r := range s.mod.Replace {
		providers := s.modules[r.Old.Path] != nil || slices.Contains(s.named(), r.Old.Path)
		if s.leadsOut(r) || providers && !r.isVersion() {
			found = append(found, r.String())
		}
	}
	return found
}

func (s *suite) leadsOut(r replacement) bool {
	if r.New.Version != "" {
		return false
	}
	dir := r.New.Path
	if !filepath.IsAbs(dir) {
		dir = filepath.Join(s.module, dir)
	}
	inside, err := filepath.Rel(s.root, dir)
	return err != nil || !filepath.IsLocal(inside)
}

// leadsInside says of a replacement, as go.mod has it, that others have what it leads to.
func (s *suite) leadsInside(replaced string) bool {
	return !slices.ContainsFunc(s.mod.Replace, func(r replacement) bool {
		return r.String() == replaced && s.leadsOut(r)
	})
}

// toolchainLine begins one in go.mod.
const toolchainLine = "toolchain "

// notForOthers says what is wrong with lines of go.mod. Only the beginning of each line of this is
// shown to people in the end, so what to do about it has one of its own.
func (s *suite) notForOthers(replaced []string) string {
	if strings.HasPrefix(replaced[0], toolchainLine) {
		return fmt.Sprintf("go.mod has the line %q, but this machine has %s. So others would not run "+
			"this with the Go that it was tested with, if they can have that one at all.\nTake the line "+
			"out, or have whoever runs this install that version", replaced[0], s.goVersion())
	}
	begins := "go.mod has a replace for a module of the provider's: "
	why := "\nThe tests do not use it, as they take that module from the provider's checkout."
	if out := slices.DeleteFunc(slices.Clone(replaced), s.leadsInside); len(out) > 0 {
		replaced, begins, why = out, "go.mod has a replace that leads out of this repository: ", ""
	}
	var modules []string
	for _, r := range replaced {
		module, _, _ := strings.Cut(r, " ")
		modules = merged(modules, []string{module})
	}
	mend := "\nTake this replace out of go.mod, or have it name a published version of "
	if len(replaced) > 1 {
		mend = "\nTake these out of go.mod, or have them name published versions of "
	}
	return begins + strings.Join(replaced, ", ") + "." + why + mend + strings.Join(modules, ", ")
}

// buildAlone builds the module with go.mod as it is. If that fails because of what is in the
// repository it tells why.
func (s *suite) buildAlone() (why string, err error) {
	said, err := s.compile(s.tags())
	if err == nil {
		said, err = s.linked(said, s.tags())
	}
	if err != nil || said == "" {
		return "", err
	}
	return s.wrongAlone(said)
}

// wrongAlone sorts what the go command says without the provider's checkout.
func (s *suite) wrongAlone(said string) (why string, err error) {
	// A module that is not what go.sum says could also be damaged here. But this proves nothing
	// if it fails, so it need not be as sure as the build for the tests.
	wrongSum := strings.Contains(said, "checksum mismatch") && strings.Contains(said, "go.sum:")
	if !wrongSum && !s.isInRepository(said) {
		s.tell(said)
		return "", s.machine("the module with its own go.mod", said, nil)
	}
	return s.pinned() + strings.Join(messages(said), "\n"), nil
}

// hasVendor says whether there is a vendor directory. The go command also uses one that is a link.
func (s *suite) hasVendor() bool {
	info, err := os.Stat(filepath.Join(s.module, "vendor"))
	return err == nil && info.IsDir()
}

// vendor makes what the vendor directory should be, elsewhere. If the go command does not, it
// returns what that says.
func (s *suite) vendor(command func(...string) *exec.Cmd) (said string, err error) {
	copied, err := s.copyOfGoMod("own")
	if err != nil {
		return "", err
	}
	out, err := command("mod", "vendor", "-modfile="+copied, "-o", s.vendored()).CombinedOutput()
	var exit *exec.ExitError
	if errors.As(err, &exit) && exit.Exited() && s.ctx.Err() == nil {
		return "go mod vendor:\n" + s.clean(strings.TrimSpace(string(out))), nil
	}
	return "", err
}

func (s *suite) vendored() string { return filepath.Join(s.temp, "vendor") }

// vendorDiffers tells in what the vendor directory is not what "go mod vendor" makes of go.mod,
// if there is one: others build what is in there, whatever go.mod says.
func (s *suite) vendorDiffers() (string, error) {
	if !s.hasVendor() {
		return "", nil
	}
	said, err := s.vendor(s.goCommand)
	if err != nil {
		return "", err
	}
	if said != "" {
		return s.wrongAlone(said)
	}
	have, err := files(filepath.Join(s.module, "vendor"))
	if err != nil {
		return "", err
	}
	want, err := files(s.vendored())
	if err != nil {
		return "", err
	}
	const should = "vendor/%s is not what \"go mod vendor\" makes of go.mod: %s"
	for _, name := range want {
		if !slices.Contains(have, name) {
			return fmt.Sprintf(should, name, "it is missing"), nil
		}
	}
	for _, name := range have {
		if !slices.Contains(want, name) {
			return fmt.Sprintf(should, name, "it is one too many"), nil
		}
		left, err := os.ReadFile(filepath.Join(s.module, "vendor", name))
		if err != nil {
			return "", err
		}
		right, err := os.ReadFile(filepath.Join(s.vendored(), name))
		if err != nil {
			return "", err
		}
		if !bytes.Equal(left, right) {
			return fmt.Sprintf(should, name, "it has another content"), nil
		}
	}
	return "", nil
}

// files are the paths of all files below a directory, sorted. There are none if there is no such
// directory.
func files(root string) (found []string, err error) {
	if real, err := filepath.EvalSymlinks(root); err == nil {
		root = real
	}
	err = filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() {
			return err
		}
		name, err := filepath.Rel(root, path)
		found = append(found, name)
		return err
	})
	if errors.Is(err, fs.ErrNotExist) && len(found) == 0 {
		return nil, nil
	}
	return found, err
}

// ---- what a failure means

// inCode matches a message about a position in a source file, and gives the file, the line and
// what the message says.
var inCode = regexp.MustCompile(
	`(?m)^\s*(?:vet: )?([^\s:][^:\n]*\.(?:go|mod|sum|[sSchm]|cc|cpp|cxx|hpp)):(\d+)(?::\d+)?: (.*)$`)

// aboutFile matches the file that a message is about. Another one can follow in a line of its own,
// such as where a name was declared before.
var aboutFile = regexp.MustCompile(`(?m)^(?:vet: )?([^\s:][^:\n]*):\d+`)

// noMain is what the linker says of a program without a function main.
const noMain = "function main is undeclared in the main package"

// inLayout are messages without a position that are about the repository nevertheless.
var inLayout = []string{
	"import cycle not allowed",
	"cannot find module providing package ",
	"no required module provides package ",
	"found packages ",
	"no Go files in ",
	"no non-test Go files in ",
	"build constraints exclude all Go files in ",
	noMain,
	"malformed import path ",
	"invalid input directory name ",
	"invalid input file name ",
	"can only use path@version syntax with ",
	": parsing //go:build line: ",
	": unexpected NUL in input",
	"invalid flag in #cgo ",
	" source files not allowed when not using cgo",
	": relocation target ",
	"case-insensitive file name collision: ",
	"case-insensitive import collision: ",
	" is not in std (",
	" but was required as: ",
	"replacement directory ",
	" outside main module or its selected dependencies",
	"missing go.sum entry",
	"updates to go.mod needed",
	"inconsistent vendoring",
	"use of cgo in test ",
}

// replacedByNothing matches a complaint about a replace that leads to a directory without a module.
var replacedByNothing = regexp.MustCompile(`\(replaced by \.{0,2}/[^)\n]*\): reading `)

// noLookup is what the go command says instead of downloading a module, and notRequired matches
// that if there is none to download.
const noLookup = "module lookup disabled by GOPROXY=off"

var notRequired = regexp.MustCompile(`(cannot find module providing package \S+): ` + noLookup)

// notImported matches what the compiler says if a file with what it knows of an imported package
// has vanished from Go's cache, or is damaged. It says so of a position in the code. Of builtin
// there is none, as it only describes the language.
var notImported = regexp.MustCompile(`could not import .* \((?:open |can't find export data)`)

const builtin = "could not import builtin (open : no such file or directory)"

// notInStd matches what the go command says of a package that is not where Go's own are.
var notInStd = regexp.MustCompile(`package \S+ is not in std \(([^()\n]+)\)`)

// tooNew matches what the go command says if something asks for a newer one.
var tooNew = regexp.MustCompile(`(\S+) requires go >= (\S+) \(running go ([^\s;)]+)`)

// isInRepository says whether a build failed because of what is in the repository, rather than
// because this machine could not build it. If in doubt it is the machine: a failure that says
// nothing about the code must not be taken for a result.
func (s *suite) isInRepository(output string) bool {
	for _, dir := range []string{lookup(s.env, "GOCACHE"), s.building()} {
		if dir != "" && strings.Contains(output, dir+string(filepath.Separator)) {
			return false
		}
	}
	output = strings.ReplaceAll(output, builtin, "builtin cannot be imported")
	if notImported.MatchString(output) || tooNew.MatchString(output) || s.isInGo(output) {
		return false
	}
	// Nothing in go.mod provides it. That is no matter of downloading.
	if strings.Contains(notRequired.ReplaceAllString(output, ""), noLookup) {
		return false
	}
	return inCode.MatchString(output) || isInLayout(output)
}

// isInGo says whether something is about Go's own files: whatever this machine's Go cannot build,
// others can.
func (s *suite) isInGo(output string) bool {
	for _, m := range notInStd.FindAllStringSubmatch(output, -1) {
		// It is there after all. That there is only a directory is nothing special.
		if files, _ := filepath.Glob(filepath.Join(m[1], "*.go")); len(files) > 0 {
			return true
		}
	}
	root := s.whereGoIs()
	for _, m := range aboutFile.FindAllStringSubmatch(output, -1) {
		if s.isGoFile(m[1], root) {
			return true
		}
	}
	return false
}

// isGoFile says whether the go command means a file of its own, below root.
func (s *suite) isGoFile(file, root string) bool {
	if strings.HasPrefix(file, "$GOROOT") {
		return true
	}
	if root == "" {
		return false
	}
	if !filepath.IsAbs(file) {
		if _, err := os.Lstat(filepath.Join(root, "src", file)); err == nil && filepath.IsLocal(file) {
			// It also names them as seen from the directory with its packages.
			_, err := os.Lstat(filepath.Join(s.module, file))
			return err != nil
		}
		file = filepath.Join(s.module, file)
	}
	inside, err := filepath.Rel(root, file)
	return err == nil && filepath.IsLocal(inside)
}

// whereGoIs is the directory with Go, or empty if that cannot be found out.
func (s *suite) whereGoIs() string {
	root, _ := s.installed()
	return root
}

// goVersion is that of the go command, like go1.27.5. As for that itself it is go1.28 while 1.28 is
// being developed.
func (s *suite) goVersion() string {
	_, is := s.installed()
	for word := range strings.FieldsSeq(is) {
		if number, _, _ := strings.Cut(word, "-"); version.IsValid(number) {
			return number
		}
	}
	return is
}

// installed says where Go is, and which.
func (s *suite) installed() (root, is string) {
	if s.goIs == nil {
		out, _ := s.elsewhere(s.goCommand("env", "GOROOT", "GOVERSION")).Output()
		root, is, _ := strings.Cut(strings.TrimSpace(string(out)), "\n")
		s.goIs = &[2]string{root, strings.TrimSpace(is)}
	}
	return s.goIs[0], s.goIs[1]
}

func isInLayout(output string) bool {
	return replacedByNothing.MatchString(output) || slices.ContainsFunc(inLayout, func(text string) bool {
		return strings.Contains(output, text)
	})
}

// machine is the error for what failed for no reason in the repository: err, or that something
// could not be built. The output belongs to it and has been logged, unless there is an err.
func (s *suite) machine(what, output string, err error) error {
	if m := tooNew.FindStringSubmatch(output); m != nil {
		return lacksGo(s.known(m[1]), m[2], m[3])
	}
	if err != nil && output != "" {
		err = errors.New(output)
	}
	if strings.Contains(output, noLookup) {
		l := &lacking{what: what, modules: notHere(output), hint: s.hint(output)}
		if err != nil {
			return fmt.Errorf("%w\n%w", err, l)
		}
		return l
	}
	if err != nil {
		return err
	}
	return fmt.Errorf("%s could not be built, and it is not clear whether the repository or this "+
		"machine is at fault", what)
}

// known is what people know a go.mod as that the go command names by its directory.
func (s *suite) known(path string) string {
	dir := path
	if !filepath.IsAbs(dir) {
		dir = filepath.Join(s.module, dir)
	}
	inside, err := filepath.Rel(s.provider, dir)
	if s.itself || err != nil || !filepath.IsLocal(inside) {
		return path
	}
	return "the provider's " + filepath.Join(inside, "go.mod")
}

// alias has the log call a file, or a directory, by another name.
func (s *suite) alias(path, name string) {
	// The go command prefers relative paths if they are shorter.
	if relative, err := filepath.Rel(s.module, path); err == nil {
		s.aliases = append(s.aliases, relative, name)
	}
	s.aliases = append(s.aliases, path, name)
}

func (s *suite) clean(text string) string {
	return strings.NewReplacer(s.aliases...).Replace(text)
}

// messages are those of the compiler, each with the lines that belong to it. A package is only
// named if nothing else tells which it is.
func messages(output string) (all []string) {
	output = notRequired.ReplaceAllString(output, "$1: "+notInGoMod)
	about := ""
	var of []string
	for line := range strings.Lines(output) {
		line = strings.TrimRight(line, "\r\n")
		if name, isHeader := strings.CutPrefix(line, "# "); isHeader {
			about, _, _ = strings.Cut(strings.Trim(name, "[]"), " ")
			continue
		}
		switch {
		case line == "":
		case len(all) > 0 && strings.TrimLeft(line, " \t") != line:
			all[len(all)-1] += "\n" + line
		default:
			all, of = append(all, line), append(of, about)
		}
	}
	for i, message := range all {
		tells := inCode.MatchString(message) || isInLayout(message) && !strings.Contains(message, noMain)
		if of[i] != "" && !tells {
			all[i] = of[i] + ": " + message
		}
	}
	return all
}

// tell logs the messages of the compiler, each once, and returns them.
func (s *suite) tell(output string) []string {
	all := messages(output)
	for _, message := range all {
		if !s.said[message] {
			s.said[message] = true
			fmt.Fprintln(s.log, message)
		}
	}
	return all
}

// shorten keeps the beginning of a text.
func shorten(text string) string {
	runes := []rune(text)
	if len(runes) <= enough {
		return text
	}
	return string(runes[:enough]) + "\n[...]"
}

// ending keeps the end of a text.
func ending(text string) string { return endOf(text, enough) }

func endOf(text string, most int) string {
	runes := []rune(text)
	if len(runes) <= most {
		return text
	}
	return "[...]\n" + string(runes[len(runes)-most:])
}

func tail(text []byte) []byte {
	if len(text) <= keep {
		return text
	}
	return append([]byte("[...]\n"), text[len(text)-keep:]...)
}
