package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"time"
)

// suite is a module with what its tests need.
type suite struct {
	options
	command string
	// root is the checkout, module the directory of go.mod in it.
	root, module, provider string
	off                    bool
	// limit is the time there is for all of it; 0 if somebody else sees to that.
	limit time.Duration
	// env is the environment for what runs code of the repository or may, online that for
	// downloading.
	env, online []string
	log         io.Writer
	// verbose logs the tests that pass as well.
	verbose bool

	// temp is a directory for this alone, once it is prepared.
	temp string
	// ctx ends when there is no time left, at the deadline.
	ctx      context.Context
	deadline time.Time
	mod      *goMod
	// before is go.mod before the change, if there is no listing that says what was taken from
	// the provider then.
	before []byte
	// itself says that the module is its own provider.
	itself bool
	// modules are the provider's by their paths, and taken those that go.mod requires.
	modules map[string]*goMod
	taken   []string
	// replaced says that there is a copy of go.mod that takes from the provider's checkout,
	// and flags make the go command use it.
	replaced bool
	flags    []string
	// overlay is the file that leaves out the provider's old behaviour, once it is needed.
	overlay string
	// aliases has the paths of files that are read in the place of others, each followed by what
	// people know it as.
	aliases []string
	// dirs are those of the packages, tested and untested the arguments for "go test": what is
	// run, and what is only compiled.
	dirs             map[string]string
	tested, untested []string
	// said are the messages of the compiler that were logged.
	said map[string]bool
}

// goMod is what "go mod edit -json" prints.
type goMod struct {
	Module  struct{ Path string }
	Require []struct{ Path string }
	Replace []replacement
	// dir is where it is.
	dir string
}

type replacement struct {
	Old, New struct{ Path, Version string }
}

// String is as in go.mod.
func (r replacement) String() string {
	version := func(path, version string) string { return strings.TrimSpace(path + " " + version) }
	return version(r.Old.Path, r.Old.Version) + " => " + version(r.New.Path, r.New.Version)
}

func (m *goMod) requires(path string) bool {
	return slices.ContainsFunc(m.Require, func(r struct{ Path string }) bool { return r.Path == path })
}

// prepared does work with a directory of its own.
func (s suite) prepared(work func(*suite) error) error {
	var err error
	if s.temp, err = os.MkdirTemp(s.temp, "mas-go-mod-"); err != nil {
		return err
	}
	defer os.RemoveAll(s.temp)
	for _, dir := range []string{s.building(), s.running()} {
		if err := os.Mkdir(dir, 0o700); err != nil {
			return err
		}
	}
	s.said = map[string]bool{}
	s.ctx = untilStopped
	if s.limit != 0 {
		s.deadline = time.Now().Add(s.limit)
		ctx, cancel := context.WithDeadline(s.ctx, s.deadline)
		defer cancel()
		s.ctx = ctx
	}
	if err = s.prepare(); err == nil {
		err = work(&s)
	}
	// Whatever goes wrong at the end does so because it is ended.
	switch {
	case err != nil && untilStopped.Err() != nil:
		return errStopped
	case err != nil && s.ctx.Err() != nil:
		return errLate
	}
	return err
}

// building is where the go command works, and running where tests that run are known.
func (s *suite) building() string { return filepath.Join(s.temp, "build") }
func (s *suite) running() string  { return filepath.Join(s.temp, "running") }

// goCommandIn makes a go command. A workspace, flags or a platform from outside would change
// what is tested, and the repository must not choose the program that tests it. None of these is
// empty: then what "go env -w" has stored would count.
func (s *suite) goCommandIn(ctx context.Context, env []string, args []string) *exec.Cmd {
	cmd := exec.CommandContext(ctx, s.command, args...)
	cmd.WaitDelay = 5 * time.Second
	cmd.Dir = s.module
	flags := "-buildvcs=false"
	if s.OwnModules {
		// Whoever made the directory can then remove it.
		flags += " -modcacherw"
	}
	cmd.Env = append(slices.Clone(env), "GOWORK=off", "GOFLAGS="+flags, "GOTOOLCHAIN=local",
		"GOOS="+runtime.GOOS, "GOARCH="+runtime.GOARCH, "GOTMPDIR="+s.building())
	return cmd
}

// downloading makes a go command that may download modules, and runs no code.
func (s *suite) downloading(args ...string) *exec.Cmd {
	cmd := s.goCommandIn(s.ctx, s.online, args)
	cmd.Env = append(cmd.Env, "GIT_TERMINAL_PROMPT=0")
	return cmd
}

// goCommand makes a go command that downloads nothing.
func (s *suite) goCommand(args ...string) *exec.Cmd {
	return s.offline(s.ctx, args)
}

func (s *suite) offline(ctx context.Context, args []string) *exec.Cmd {
	cmd := s.goCommandIn(ctx, s.env, args)
	cmd.Env = append(cmd.Env, "GOPROXY=off", "GOSUMDB=off")
	return cmd
}

// output runs a command and returns what it prints. The error has what it says about it.
func output(cmd *exec.Cmd) ([]byte, error) {
	out, err := cmd.Output()
	var exit *exec.ExitError
	if errors.As(err, &exit) && len(exit.Stderr) > 0 {
		return nil, errors.New(strings.TrimSpace(string(exit.Stderr)))
	}
	return out, err
}

// readGoMod reads a go.mod without its surroundings. What the go command cannot read is a fault.
func (s *suite) readGoMod(file string) (*goMod, error) {
	cmd := s.goCommand("mod", "edit", "-json", file)
	// Not in the module, whose own go.mod can be the broken one.
	cmd.Dir = s.temp
	out, err := cmd.Output()
	var exit *exec.ExitError
	if errors.As(err, &exit) && exit.Exited() {
		return nil, &fault{s.clean(strings.TrimSpace(string(exit.Stderr)))}
	} else if err != nil {
		return nil, fmt.Errorf("%s: %w", file, err)
	}
	mod := goMod{dir: filepath.Dir(file)}
	if err := json.Unmarshal(out, &mod); err != nil {
		return nil, fmt.Errorf("%s: %w", file, err)
	}
	return &mod, nil
}

// prepare reads go.mod and lets it take from the provider's checkout, if it has to.
func (s *suite) prepare() error {
	own := filepath.Join(s.module, "go.mod")
	if info, err := os.Lstat(own); err != nil || !info.Mode().IsRegular() {
		dir, err := filepath.Rel(s.root, s.module)
		if err != nil {
			dir = s.module
		}
		return fmt.Errorf("there is no go.mod in the directory %q of the repository. That is where "+
			"test_dir of the realm says it is", dir)
	}
	var err error
	if s.mod, err = s.readGoMod(own); err != nil {
		return err
	}
	s.itself = s.provider == "" || same(s.provider, s.root)
	if s.itself {
		return nil
	}
	return s.replace()
}

func same(a, b string) bool {
	left, err := os.Stat(a)
	if err != nil {
		return false
	}
	right, err := os.Stat(b)
	return err == nil && os.SameFile(left, right)
}

// tags is the flag for the build tags, with others besides the realm's.
func (s *suite) tags(more ...string) []string {
	if all := append(slices.Clone(s.BuildTags), more...); len(all) > 0 {
		return []string{"-tags=" + strings.Join(all, ",")}
	}
	return nil
}

// buildFlags are those that decide what is compiled, with the provider's old behaviour or
// without it.
func (s *suite) buildFlags(off bool) ([]string, error) {
	flags := slices.Clone(s.flags)
	if off && s.itself {
		return append(flags, s.tags(oldPathOffTag)...), nil
	}
	if off && s.replaced {
		if s.overlay == "" {
			if err := s.leaveOut(); err != nil {
				return nil, err
			}
		}
		flags = append(flags, "-overlay="+s.overlay)
	}
	return append(flags, s.tags()...), nil
}

// fetch downloads what the tests will need, as far as it can, and logs what it cannot. What
// is missing in the end is noticed when it is needed. The copy of go.mod that this completes
// must not be used for the tests, so that a go.mod that lacks something is noticed as well.
func (s *suite) fetch() {
	for _, off := range []bool{false, true} {
		flags, err := s.buildFlags(off)
		if err != nil {
			fmt.Fprintln(s.log, err)
		}
		s.download(append(flags, "-test"))
	}
}

func (s *suite) download(flags []string) {
	args := []string{"list", "-e", "-deps", "-f={{with .Error}}{{.}}{{end}}"}
	cmd := s.downloading(append(append(args, flags...), "./...")...)
	cmd.Stdout, cmd.Stderr = s.log, s.log
	if err := cmd.Run(); err != nil {
		fmt.Fprintln(s.log, "go list:", err)
	}
}

// fetchAlone downloads what the module needs without the provider's checkout.
func (s *suite) fetchAlone() {
	if s.replaced {
		s.download(s.tags())
	}
	if s.hasVendor() {
		if err := s.vendor(s.downloading); err != nil {
			fmt.Fprintln(s.log, err)
		}
	}
}

// judge lists the tests or runs them, and reports what it finds.
func (s suite) judge(listing bool, r reporter) error {
	r = &untilTimeout{reporter: r}
	err := s.prepared(func(s *suite) error {
		if listing {
			return s.list(r)
		}
		return s.run(r)
	})
	var broken *fault
	if errors.As(err, &broken) {
		// Which tests there are is not known then, but that nothing compiles is.
		fmt.Fprintln(s.log, broken.why)
		ids := []string{compiles, testsCompile}
		if !listing && s.FromProvider != "" {
			ids = append(ids, s.FromProvider)
		}
		r.discovered(ids)
		if !listing {
			for _, id := range ids {
				r.result(id, failed)
			}
			r.why(ids, shorten(broken.why))
			return nil
		}
		r.broken(broken.why)
		if s.AskAlone {
			r.alone(alone{Answer: no, Text: broken.why})
		}
		return nil
	}
	if errors.Is(err, errLate) {
		r.timeout()
	}
	return err
}

// untilTimeout reports a timeout once.
type untilTimeout struct {
	reporter
	over bool
}

func (r *untilTimeout) timeout() {
	if !r.over {
		r.over = true
		r.reporter.timeout()
	}
}

// list reports the tests, and whether everything compiles to begin with: a failure would show
// nothing otherwise.
func (s *suite) list(r reporter) error {
	packs, err := s.discover()
	if err != nil {
		return err
	}
	why, err := s.build()
	if err != nil {
		return err
	}
	// Builds and vets what "go test" does, and runs nothing.
	built, err := s.goTest([]string{"./..."}, nil, nil)
	if err != nil {
		return err
	}
	ids := []string{compiles, testsCompile}
	if len(s.taken) > 0 {
		ids = append(ids, idOf(s.taken))
	} else if !s.itself {
		fmt.Fprintln(s.log, "go.mod requires no module of the provider's. Only what the tests get "+
			"from MAS_FIXTURE_DIR is taken from it.")
	}
	for _, p := range packs {
		ids = append(ids, p.ids()...)
	}
	r.discovered(ids)
	var more seen
	if err := s.notRun(&more); err != nil {
		return err
	}
	if why = merged(why, built.why); len(why) > 0 {
		r.broken(shorten(strings.Join(why, "\n")))
		if more.hopeless, err = s.hopeless(); err != nil {
			return err
		}
	}
	if s.AskAlone {
		more.reachesProvider = s.reachesProvider(packs)
		base := s.aloneAsItIs()
		base.Text = shorten(base.Text)
		r.alone(base)
	}
	r.seen(more)
	return nil
}

func (s *suite) run(r reporter) error {
	packs, err := s.discover()
	if err != nil {
		return err
	}
	ids := []string{compiles, testsCompile}
	if s.FromProvider != "" {
		ids = append(ids, s.FromProvider)
	}
	var added []string
	if s.Base != nil {
		added = s.added(s.Base.Outside)
	}
	checksAlone := s.Base != nil && (s.Base.Answer == yes || len(added) > 0)
	if checksAlone {
		ids = append(ids, ownGoMod)
	} else if s.Base != nil {
		fmt.Fprintf(s.log, "Not checked: whether it builds with its own go.mod. %s\n",
			map[string]string{no: "It did not before the change: ", unknown: "Whether it did " +
				"before the change is not known: "}[s.Base.Answer]+s.Base.Text)
	}
	for _, p := range packs {
		ids = append(ids, p.ids()...)
	}
	r.discovered(ids)
	// Nothing is wrong if there is nothing to say.
	report := func(id, why string) {
		if why == "" {
			r.result(id, passed)
			return
		}
		fmt.Fprintf(s.log, "FAILED %s\n", id)
		r.result(id, failed)
		r.why([]string{id}, shorten(why))
	}
	if s.FromProvider != "" {
		why := s.notFromProvider()
		if why != "" {
			fmt.Fprintln(s.log, why)
		}
		report(s.FromProvider, why)
	}
	why, err := s.build()
	if err != nil {
		return err
	}
	report(compiles, strings.Join(why, "\n"))
	why = nil
	if len(s.tested) > 0 {
		done, err := s.goTest(s.tested, packs, r)
		if err != nil {
			return err
		}
		why = done.why
	}
	if len(s.untested) > 0 {
		built, err := s.goTest(s.untested, nil, nil)
		if err != nil {
			return err
		}
		why = merged(why, built.why)
	}
	report(testsCompile, strings.Join(why, "\n"))
	if checksAlone {
		why, err := s.notAlone(added)
		if err != nil {
			return err
		}
		if why != "" {
			fmt.Fprintf(s.log, "%s%s\n", notAlone, why)
		}
		report(ownGoMod, why)
	}
	return nil
}

// merged adds the messages that are new.
func merged(messages, more []string) []string {
	for _, message := range more {
		if !slices.Contains(messages, message) {
			messages = append(messages, message)
		}
	}
	return messages
}
