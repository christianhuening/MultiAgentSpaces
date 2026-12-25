package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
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
	// Text says why, if the answer is not yes.
	Text string `json:"text"`
	// Outside are the replacements in go.mod that lead out of the repository.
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

// aloneAsItIs tells whether the module builds with its own go.mod, and vendor directory if it
// has one, which is what everybody else will do with it.
func (s *suite) aloneAsItIs() alone {
	found := alone{Answer: yes, Outside: s.outside()}
	if len(found.Outside) > 0 {
		found.Answer, found.Text = no, leadsOut(found.Outside)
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
	return found
}

// added are the replacements that lead out of the repository and were not there before.
func (s *suite) added(before []string) []string {
	return slices.DeleteFunc(s.outside(), func(r string) bool { return slices.Contains(before, r) })
}

// notAlone tells why the module does not build with its own go.mod as it did before.
func (s *suite) notAlone(added []string) (string, error) {
	if len(added) > 0 {
		return leadsOut(added), nil
	}
	if why, err := s.buildAlone(); why != "" || err != nil {
		return why, err
	}
	if s.Base.VendorDiffers {
		fmt.Fprintln(s.log, "Not checked: whether vendor/ is what \"go mod vendor\" makes. It was not "+
			"known to be before the change.")
		return "", nil
	}
	why, err := s.vendorDiffers()
	if err != nil {
		fmt.Fprintf(s.log, "Not checked: whether vendor/ is what \"go mod vendor\" makes. %v\n", err)
		return "", nil
	}
	return why, nil
}

// outside are the replacements in go.mod that lead out of the repository, where others have
// nothing or something else.
func (s *suite) outside() (found []string) {
	for _, r := range s.mod.Replace {
		if r.New.Version != "" {
			continue
		}
		dir := r.New.Path
		if !filepath.IsAbs(dir) {
			dir = filepath.Join(s.module, dir)
		}
		if inside, err := filepath.Rel(s.root, dir); err != nil || !filepath.IsLocal(inside) {
			found = append(found, r.String())
		}
	}
	return found
}

func leadsOut(replaced []string) string {
	return fmt.Sprintf("go.mod has a replace that leads out of this repository: %s",
		strings.Join(replaced, ", "))
}

// buildAlone builds the module with go.mod as it is. If that fails because of what is in the
// repository it tells why.
func (s *suite) buildAlone() (why string, err error) {
	said, err := s.compile(s.tags())
	if err != nil || said == "" {
		return "", err
	}
	// A module that is not what go.sum says could also be damaged here. But this proves nothing
	// if it fails, so it need not be as sure as the build for the tests.
	wrongSum := strings.Contains(said, "checksum mismatch") && strings.Contains(said, "go.sum:")
	if !wrongSum && !s.isInRepository(said) {
		s.tell(said)
		return "", s.machine("the module with its own go.mod", said, nil)
	}
	return strings.Join(messages(said), "\n"), nil
}

func (s *suite) hasVendor() bool {
	info, err := os.Lstat(filepath.Join(s.module, "vendor"))
	return err == nil && info.IsDir()
}

// vendor makes what the vendor directory should be, elsewhere.
func (s *suite) vendor(command func(...string) *exec.Cmd) error {
	copied, err := s.copyOfGoMod("own")
	if err != nil {
		return err
	}
	if _, err := output(command("mod", "vendor", "-modfile="+copied, "-o", s.vendored())); err != nil {
		return fmt.Errorf("go mod vendor: %w", err)
	}
	return nil
}

func (s *suite) vendored() string { return filepath.Join(s.temp, "vendor") }

// vendorDiffers tells in what the vendor directory is not what "go mod vendor" makes of go.mod,
// if there is one: others build what is in there, whatever go.mod says.
func (s *suite) vendorDiffers() (string, error) {
	if !s.hasVendor() {
		return "", nil
	}
	if err := s.vendor(s.goCommand); err != nil {
		return "", err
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

// inCode matches a message about a position in a source file, and says what the message is.
var inCode = regexp.MustCompile(
	`(?m)^\s*(?:vet: )?[^\s:][^:\n]*\.(?:go|mod|sum|[sSchm]|cc|cpp|cxx|hpp):\d+(?::\d+)?: (.*)$`)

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
	" outside main module or its selected dependencies",
	"missing go.sum entry",
	"updates to go.mod needed",
	"inconsistent vendoring",
	"use of cgo in test ",
}

// noLookup is what the go command says instead of downloading a module, and notRequired matches
// that if there is none to download.
const noLookup = "module lookup disabled by GOPROXY=off"

var notRequired = regexp.MustCompile(`(cannot find module providing package \S+): ` + noLookup)

// notImported matches what the compiler says if a file with what it knows of an imported package
// has vanished from Go's cache, or is damaged. It says so of a position in the code.
var notImported = regexp.MustCompile(`could not import .* \((?:open |can't find export data)`)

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
	if notImported.MatchString(output) || tooNew.MatchString(output) {
		return false
	}
	// Nothing in go.mod provides it. That is no matter of downloading.
	if strings.Contains(notRequired.ReplaceAllString(output, ""), noLookup) {
		return false
	}
	return inCode.MatchString(output) || isInLayout(output)
}

func isInLayout(output string) bool {
	return slices.ContainsFunc(inLayout, func(text string) bool {
		return strings.Contains(output, text)
	})
}

// machine is the error for what failed for no reason in the repository: err, or that something
// could not be built. The output belongs to it and has been logged, unless there is an err.
func (s *suite) machine(what, output string, err error) error {
	if m := tooNew.FindStringSubmatch(output); m != nil {
		return fmt.Errorf("%s asks for Go %s, but this machine has Go %s. Install Go %s or newer",
			s.known(m[1]), m[2], m[3], m[2])
	}
	if err != nil && output != "" {
		err = errors.New(output)
	}
	if strings.Contains(output, noLookup) {
		hint := fmt.Errorf("%s needs a module that %s. Whoever runs this needs access to it, and "+
			"for a private one GOPRIVATE", what, notDownloaded)
		if err != nil {
			return fmt.Errorf("%w\n%w", err, hint)
		}
		return hint
	}
	if err != nil {
		return err
	}
	return fmt.Errorf("%s could not be built, and not because of what is in the repository", what)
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
	for line := range strings.Lines(output) {
		line = strings.TrimRight(line, "\r\n")
		if of, isHeader := strings.CutPrefix(line, "# "); isHeader {
			about, _, _ = strings.Cut(strings.Trim(of, "[]"), " ")
			continue
		}
		switch {
		case line == "":
		case len(all) > 0 && strings.TrimLeft(line, " \t") != line:
			all[len(all)-1] += "\n" + line
		case about == "" || inCode.MatchString(line) || isInLayout(line) && !strings.Contains(line, noMain):
			all = append(all, line)
		default:
			all = append(all, about+": "+line)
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
func ending(text string) string {
	runes := []rune(text)
	if len(runes) <= enough {
		return text
	}
	return "[...]\n" + string(runes[len(runes)-enough:])
}

func tail(text []byte) []byte {
	if len(text) <= keep {
		return text
	}
	return append([]byte("[...]\n"), text[len(text)-keep:]...)
}
