// The adapter of MultiAgentSpaces for Go's tests. Not part of any tested repository.
//
//	go-test fetch|list|run <module directory> <go command> <seconds> <options>
//	check [on|off]...
//
// The first form is for the runner and for whoever wants to see what it will see. The working
// directory is the checkout under test, MAS_FIXTURE_DIR names the one of the provider and
// MAS_OLD_PATH says whether that shows its old behaviour. The options are JSON; see the type.
// Standard output carries the report, one JSON object per line, each with the token read from
// standard input; everything for people goes to standard error. No code of a repository runs in
// this process.
//
// The second form is for agents, with a file settings.json beside the program (check.go).
//
// What runs is "go test ./...", with these differences:
//
//   - The provider's modules are replaced by its checkout, in a copy of go.mod, if go.mod
//     requires one of them. The checkout under test is not changed (provider.go).
//   - Those that use the provider run once more with go.mod as it is (own.go). What the first run
//     has left behind is not there then: a copy of the checkout is in its place, and the tests have
//     new directories of their own (again.go).
//   - Without the old behaviour, the files of a replaced provider are read as with the build tag
//     mas_old_path_off. A module that is tested for itself gets the tag.
//   - The realm's build tags are set, and packages that it leaves out are only compiled.
//   - Nothing is downloaded. That is what "fetch" is for, which runs no code either.
//   - All of it has to be done within one time limit, not every package in one of its own.
//
// Some things that are true or not of the whole module are tests as well: that its packages
// compile, that its tests do, and that it uses the provider's checkout. Tests in a package that
// does not compile have failed. If the module has no package yet, there is only the first of them. If something cannot be built for a reason that is not in the
// repository, such as a module that is not there, or if the tests are killed or take too long,
// the report breaks off: that says nothing about the code (build.go). Only if it is the build
// without the provider's checkout that lacks a module, everything else is reported (modules.go).
//
// "list" tells the tests from their source and builds them without running any.
package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
)

const (
	// oldPathOffTag is set when the provider is to leave out its old behaviour.
	oldPathOffTag = "mas_old_path_off"
	// compiles stands for the build of all packages without their tests.
	compiles = "go build ./..."
	// testsCompile stands for the build of all tests, and for what "go test" has "go vet" look at.
	testsCompile = "go vet ./..."
	// fromProvider begins the test that the provider's checkout is what is used of it. The
	// modules that this is about follow, and one of the others if the code uses none of them.
	fromProvider = "go.mod takes from the provider: "
	forTests     = " (for tests only)"
	forNothing   = " (not used)"
	// ownGoMod stands for the build with the versions that go.mod names itself, and for the tests
	// that use the provider with these (own.go).
	ownGoMod = "go build -mod=readonly ./..."
)

// options are what the runner says besides.
type options struct {
	settings
	// FromProvider is the id that listing gave the test of that name, if it did.
	FromProvider string `json:"from_provider"`
	// AskAlone asks whether the module builds without the provider's checkout. Listing tells.
	AskAlone bool `json:"ask_alone"`
	// Base is what listing said of the state before the change. The module must not be worse.
	Base *alone `json:"base"`
	// OwnModules says that nobody else uses the module cache.
	OwnModules bool `json:"own_modules"`
}

// settings are those of the realm.
type settings struct {
	BuildTags    []string `json:"build_tags"`
	SkipPackages []string `json:"skip_packages"`
}

func main() {
	args := os.Args[1:]
	switch {
	case len(args) == 5 && slices.Contains([]string{"fetch", "list", "run"}, args[0]):
		adapter(args)
	case len(args) > 3 && args[0] == "exec":
		execute(args[1], args[2], args[3:])
	case len(args) > 0 && args[0] == "pass":
		// In the place of a test that is not to be run.
	default:
		check(args)
	}
}

// reporter is told what is found out, as soon as it is.
type reporter interface {
	discovered(tests []string)
	start(test string)
	result(test, outcome string)
	// why says what failed tests have printed, or what the compiler says of them. It is for people,
	// and not there for every one.
	why(tests []string, text string)
	// timeout says that there is no time left. No more results follow.
	timeout()
	// missing names modules that are not on this machine. Without a test it says why, and otherwise
	// what cannot be told for lack of them.
	missing(test string, modules []missing)
	// usesGone has complaints about tests that use what the provider no longer has.
	usesGone(text string)
	// broken says that something does not compile, for a listing.
	broken(broken)
	alone(alone)
	seen(seen)
}

// Outcomes of a test, best first.
const (
	passed  = "passed"
	skipped = "skipped"
	failed  = "failed"
)

// jsonReport writes the lines the runner reads.
type jsonReport struct {
	token string
	out   io.Writer
	// said is how much why has said.
	said int
}

// mostSaid bounds the texts of all failures together, as the runner does not read a report of any
// length.
const mostSaid = 1 << 20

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
func (r *jsonReport) why(tests []string, text string) {
	if r.said += len(text); text != "" && r.said <= mostSaid {
		r.emit("why", map[string]any{"tests": tests, "text": text})
	}
}
func (r *jsonReport) timeout()         { r.emit("timeout", nil) }
func (r *jsonReport) note(text string) { r.emit("note", map[string]any{"text": text}) }
func (r *jsonReport) missing(test string, modules []missing) {
	all := []map[string]any{}
	for _, m := range modules {
		all = append(all, map[string]any{"module": m.module, "version": m.version,
			"reason": orNull(m.reason)})
	}
	r.emit("missing", map[string]any{"test": orNull(test), "modules": all})
}
func (r *jsonReport) usesGone(text string) { r.emit("uses_gone", map[string]any{"text": text}) }
func (r *jsonReport) broken(b broken) {
	r.emit("broken", map[string]any{"text": b.text, "compiles": b.compiles,
		"tests_unknown": b.testsUnknown, "alone": orNull(b.alone)})
}
func (r *jsonReport) alone(a alone) {
	if a.Outside == nil {
		a.Outside = []string{}
	}
	r.emit("alone", map[string]any{"answer": a.Answer, "text": a.Text, "outside": a.Outside,
		"vendor_differs": a.VendorDiffers})
}

// orNull is null in JSON for an empty text.
func orNull(text string) any {
	if text == "" {
		return nil
	}
	return text
}

func (r *jsonReport) seen(s seen) {
	list := func(texts []string) []string { return append([]string{}, texts...) }
	r.emit("seen", map[string]any{"ignored": list(s.ignored), "left_out": list(s.leftOut),
		"nested": list(s.nested), "hopeless": list(s.hopeless), "reaches_provider": s.reachesProvider})
}

func adapter(args []string) {
	begun := time.Now()
	mode, module, command := args[0], args[1], args[2]
	seconds, err := strconv.Atoi(args[3])
	if err != nil {
		give(err)
	}
	var opts options
	if err := json.Unmarshal([]byte(args[4]), &opts); err != nil {
		give(fmt.Errorf("the options: %w", err))
	}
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
		options:  opts,
		command:  command,
		root:     root,
		module:   filepath.Join(root, module),
		provider: os.Getenv("MAS_FIXTURE_DIR"),
		off:      os.Getenv("MAS_OLD_PATH") == "off",
		temp:     os.Getenv("GOTMPDIR"),
		env:      os.Environ(),
		online:   os.Environ(),
		log:      os.Stderr,
		verbose:  true,
	}
	if text := noFlags(s.command, s.env); text != "" {
		report.note(text)
	}
	limit := time.Duration(seconds) * time.Second
	if mode == "fetch" {
		// A host that does not answer must not take the time to tell what it was asked for.
		kept := min(limit/2, max(limit/10, 15*time.Second))
		s.limit, s.toTell = limit-kept-time.Since(begun), kept*3/4
		waited := ""
		err = s.prepared(func(s *suite) error {
			found := func(m missing) { report.missing("", []missing{m}) }
			s.fetch(found)
			if s.AskAlone || s.Base != nil && s.Base.Answer == yes {
				s.fetchAlone(found)
			}
			if len(s.waitedFor) > 0 {
				waited = ". Still missing: " + named(s.waitedFor)
			}
			return s.ctx.Err()
		})
		if errors.Is(err, errLate) {
			report.timeout()
			err = fmt.Errorf("Downloading modules was not done after %s%s",
				(limit - kept).Round(time.Second), waited)
		}
		if err == nil {
			// Nothing was looked for, but the report is complete.
			report.discovered(nil)
		}
	} else {
		// Ends before this program is ended, and tells where the tests hang.
		s.limit = limit*9/10 - time.Since(begun)
		err = s.judge(mode == "list", report)
	}
	if err != nil {
		give(err)
	}
	report.emit("done", nil)
}

// noFlags says that flags for all go commands, from the environment or stored by "go env -w", do
// not count, if there are any.
func noFlags(command string, env []string) string {
	cmd := exec.Command(command, "env", "GOFLAGS")
	cmd.Dir, cmd.Env = "/", env
	out, err := cmd.Output()
	flags := strings.TrimSpace(string(out))
	if err != nil || flags == "" {
		return ""
	}
	return fmt.Sprintf("GOFLAGS (%s) is not used. Build tags are set by build_tags in the table go "+
		"of the realm.", flags)
}

// lookup finds a variable. The last one counts, as for a program that is started with them.
func lookup(env []string, name string) string {
	for _, variable := range slices.Backward(env) {
		if value, ok := strings.CutPrefix(variable, name+"="); ok {
			return value
		}
	}
	return ""
}

// give ends the program without the report's last line, so that it does not count.
func give(err error) {
	fmt.Fprintln(os.Stderr, err)
	os.Exit(1)
}

// fault is an error that is in the repository: whoever runs the tests again, or elsewhere, will
// see it again.
type fault struct{ why string }

func (f *fault) Error() string { return f.why }

// errLate is the error if there is no time left.
var errLate = errors.New("the tests took too long")
