package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"time"
)

// arrangement is what the worker leaves beside the program.
type arrangement struct {
	settings
	// Workspace and Provider are relative to the parent of the program's directory.
	Workspace string   `json:"workspace"`
	Provider  string   `json:"provider"`
	Module    string   `json:"module"`
	OldPath   []string `json:"old_path"`
	Seconds   int      `json:"seconds"`
	// Base is the commit that the change begins with.
	Base string `json:"base"`
	// TestEnv are variables for the tests besides those that every run has.
	TestEnv    map[string]string `json:"test_env"`
	Go         string            `json:"go"`
	Path       string            `json:"path"`
	Cache      string            `json:"cache"`
	Modules    string            `json:"modules"`
	OwnModules bool              `json:"own_modules"`
}

// textReport remembers what matters for the exit status.
type textReport struct {
	silent
	counts map[string]int
	bad    []string
	// gone are the complaints about tests that use what is gone.
	gone string
}

func (r *textReport) usesGone(text string) { r.gone = text }

func (r *textReport) result(test, outcome string) {
	ours := test == compiles || test == testsCompile || test == ownGoMod ||
		strings.HasPrefix(test, fromProvider)
	if ours && outcome == passed {
		return // Not something that was tested.
	}
	r.counts[outcome]++
	if outcome == failed && !slices.Contains(r.bad, test) {
		r.bad = append(r.bad, test)
	}
}

// Exit statuses.
const (
	allPassed     = 0
	someFailed    = 1
	nothingTested = 5
)

// check runs the tests like the runner will, once for each setting of the old behaviour.
func check(switches []string) {
	status, err := checked(switches)
	if err != nil {
		give(err)
	}
	os.Exit(status)
}

func checked(switches []string) (int, error) {
	program, err := os.Executable()
	if err != nil {
		return 0, err
	}
	dir := filepath.Dir(program)
	text, err := os.ReadFile(filepath.Join(dir, "settings.json"))
	if err != nil {
		return 0, err
	}
	var set arrangement
	if err := json.Unmarshal(text, &set); err != nil {
		return 0, fmt.Errorf("settings.json: %w", err)
	}
	if len(switches) == 0 {
		switches = set.OldPath
	}
	for _, old := range switches {
		if old != "on" && old != "off" {
			return 0, fmt.Errorf("say on or off, for MAS_OLD_PATH, not %q", old)
		}
	}
	stopOnSignal()
	// Whoever made this directory removes it, should this program not come to that.
	temp, err := newDir(dir)
	if err != nil {
		return 0, err
	}
	defer remove(temp)
	above := filepath.Dir(dir)
	// The worker reads it if its agent has changed nothing (USES_GONE).
	gone := filepath.Join(dir, "uses-gone")
	if err := os.Remove(gone); err != nil && !errors.Is(err, fs.ErrNotExist) {
		return 0, err
	}
	c := checking{
		arrangement: set, temp: temp, gone: gone,
		workspace: filepath.Join(above, set.Workspace),
		provider:  filepath.Join(above, set.Provider),
	}
	if text := noFlags(c.Go, append(os.Environ(), c.testEnv()...)); text != "" {
		fmt.Println(text)
	}
	return c.run(switches)
}

// remove removes a directory even if tests have made directories that nobody may write to.
func remove(dir string) {
	if os.RemoveAll(dir) == nil {
		return
	}
	_ = filepath.WalkDir(dir, func(path string, entry fs.DirEntry, err error) error {
		if err == nil && entry.IsDir() {
			_ = os.Chmod(path, 0o700)
		}
		return nil
	})
	_ = os.RemoveAll(dir)
}

type checking struct {
	arrangement
	temp, workspace, provider string
	// gone is the file for complaints about tests that use what is gone.
	gone string
	// base is a checkout of the state before the change, or why there is none, once somebody has
	// asked for it.
	base    string
	noBase  error
	hasBase bool
	// before is a copy of the workspace, if there will be several runs.
	before *copied
}

// renew makes new directories for the tests, as each run of a runner has them.
func (c *checking) renew() error {
	home, tmp := filepath.Join(c.temp, "home"), filepath.Join(c.temp, "tmp")
	remove(home)
	remove(tmp)
	return errors.Join(noAccounts(home), os.Mkdir(tmp, 0o700))
}

// changed is what has changed in the workspace since the beginning. It can be the tests that have done
// that, or the agent.
func (c *checking) changed() ([]string, error) {
	if c.before == nil {
		return nil, nil
	}
	return c.before.changes(c.workspace)
}

// place is a checkout with what the workspace had at the beginning: the workspace itself as long as
// nothing has changed there. A runner has a new one for each run, too.
func (c *checking) place() (string, error) {
	if changed, err := c.changed(); err != nil || len(changed) == 0 {
		return c.workspace, err
	}
	dir, err := newDir(c.temp)
	if err == nil {
		_, err = copyOf(untilStopped, c.before.dir, dir, false)
	}
	return dir, err
}

func (c *checking) testEnv() (env []string) {
	for name, value := range c.TestEnv {
		env = append(env, name+"="+value)
	}
	return env
}

// suite is the module in a checkout. The tests get what a runner gives them, and nothing else of
// the environment of whoever this runs for: it has the way to their clusters and accounts. Only
// what downloads modules needs that.
func (c *checking) suite(root, old string, log io.Writer) suite {
	provider := c.provider
	if c.workspace == provider {
		provider = root
	}
	private := []string{"GOCACHE=" + c.Cache, "GOMODCACHE=" + c.Modules}
	temp := "TMPDIR=" + filepath.Join(c.temp, "tmp")
	return suite{
		options:  options{settings: c.settings, OwnModules: c.OwnModules},
		command:  c.Go,
		root:     root,
		module:   filepath.Join(root, c.Module),
		provider: provider,
		off:      old == "off",
		limit:    time.Duration(c.Seconds) * time.Second,
		temp:     c.temp,
		env: slices.Concat([]string{temp}, c.testEnv(), private, []string{
			"HOME=" + filepath.Join(c.temp, "home"), "PATH=" + c.Path,
			"MAS_FIXTURE_DIR=" + provider, "MAS_OLD_PATH=" + old,
		}),
		online: slices.Concat(os.Environ(), []string{temp}, private),
		log:    log,
	}
}

func (c *checking) run(switches []string) (int, error) {
	before, err := c.git(c.workspace, "cat-file", "blob",
		c.Base+":"+filepath.ToSlash(filepath.Join(c.Module, "go.mod")))
	if err != nil {
		before = nil // There was none.
	}
	if len(switches) > 1 || c.workspace != c.provider {
		dir, err := newDir(c.temp)
		if err == nil {
			c.before, err = copyOf(untilStopped, c.workspace, dir, true)
		}
		if err != nil {
			return someFailed, fmt.Errorf("the workspace cannot be copied: %w", err)
		}
	}
	bad, tested := false, 0
	// did is what the tests did with the old behaviour, if that was looked at.
	var did *ran
	for at, old := range switches {
		fmt.Printf("== tests with MAS_OLD_PATH=%s\n", old)
		r := &textReport{counts: map[string]int{}}
		if err := c.renew(); err != nil {
			return someFailed, err
		}
		root, err := c.place()
		var said []byte
		if err == nil {
			said, err = c.fetch(c.suite(root, old, nil))
		}
		if err == nil {
			s := c.suite(root, old, os.Stdout)
			s.before, s.usedBefore = before, func() (string, error) { return c.usedBefore(old) }
			s.ran = &ran{}
			if err = s.judge(false, r); err == nil && old == "on" {
				did = s.ran
			}
		}
		if err == nil && at == len(switches)-1 && !slices.Contains(r.bad, compiles) {
			said, err = c.checkAlone(r, did)
		}
		if err != nil {
			// Perhaps because of a module that could not be had.
			os.Stdout.Write(tail(said))
		}
		for _, test := range r.bad {
			fmt.Printf("FAILED %s\n", test)
		}
		fmt.Printf("%d passed, %d failed, %d skipped\n",
			r.counts[passed], r.counts[failed], r.counts[skipped])
		if r.gone != "" {
			fmt.Printf("Not for you to mend: these tests use what the provider no longer has without "+
				"its old behaviour. You must not change tests, and nothing else helps. Whoever owns "+
				"them is told. See to it that everything else is in order.\n%s\n", r.gone)
			if err := os.WriteFile(c.gone, []byte(r.gone), 0o600); err != nil {
				return someFailed, err
			}
		}
		if errors.Is(err, errStopped) {
			return someFailed, err
		} else if err != nil {
			fmt.Printf("the tests could not be run to the end: %v\n", err)
		}
		if errors.Is(err, errLate) {
			fmt.Printf("The limit of %d s for each step is run_timeout in the table [worker] of the "+
				"profile, or what was left of max_wall_clock. Whoever runs the worker can raise it.\n",
				c.Seconds)
		}
		bad = bad || err != nil || r.counts[failed] > 0
		tested += r.counts[passed]
	}
	if changed, err := c.changed(); err == nil && len(changed) > 0 {
		const most = 5
		names := strings.Join(changed[:min(most, len(changed))], ", ")
		if more := len(changed) - most; more > 0 {
			names += fmt.Sprintf(" and %d more", more)
		}
		fmt.Printf("In your workspace this has changed while the tests ran: %s. If it is they that did "+
			"it, undo it before you run them again: a runner begins with a new checkout.\n", names)
	}
	switch {
	case bad:
		fmt.Println("== some tests failed")
		return someFailed, nil
	case tested == 0:
		fmt.Println("== nothing was tested: there are no tests, or all were skipped")
		return nothingTested, nil
	}
	fmt.Println("== all passed")
	return allPassed, nil
}

// fetch downloads what a suite needs, and returns what was said about it.
func (c *checking) fetch(s suite) ([]byte, error) {
	var said bytes.Buffer
	s.log = &said
	err := s.prepared(func(s *suite) error {
		if s.AskAlone {
			s.fetchAlone(nil)
		} else {
			s.fetch(nil)
		}
		return nil
	})
	var broken *fault
	if errors.As(err, &broken) || errors.Is(err, errLate) {
		// It will be found again, or not matter.
		err = nil
	}
	return said.Bytes(), err
}

// checkAlone reports a module that does not build without the provider's checkout, if it did
// before the change, or of which tests fail without it that pass otherwise: then the runner turns it
// down. did is what they do with the checkout, if somebody has looked. It returns what fetching said.
func (c *checking) checkAlone(r *textReport, did *ran) ([]byte, error) {
	if c.workspace == c.provider {
		return nil, nil
	}
	root, err := c.place()
	if err != nil {
		return nil, err
	}
	now, said, err := c.alone(root)
	if err != nil {
		return said, err
	}
	s := c.suite(root, "on", os.Stdout)
	var tests string
	failing := func(s *suite) error {
		if did == nil {
			return nil
		}
		tests, err = s.failsAlone(did)
		return err
	}
	builds := now.Answer == yes && !now.VendorDiffers && len(now.Outside) == 0
	var l *lacking
	if builds {
		// If all is well, nobody has to know what it was like before.
		err = s.prepared(failing)
		if err == nil && tests == "" || err != nil && !errors.As(err, &l) {
			return said, err
		}
	}
	var base alone
	if checkout, err := c.checkoutOfBase(); err != nil {
		base = alone{Answer: unknown, Text: err.Error()}
	} else if base, _, err = c.alone(checkout); err != nil {
		return nil, err
	}
	s.Base = &base
	err = s.prepared(func(s *suite) error {
		added := s.added(base.Outside)
		if base.Answer != yes && len(added) == 0 {
			if base.Answer == unknown {
				fmt.Printf("Not checked: whether this also builds without the provider's checkout, "+
					"with the versions that go.mod names. %s\n", base.Text)
			}
			return nil
		}
		if !builds {
			why, err := s.notAlone(added)
			if why != "" {
				fmt.Printf("Without the provider's checkout this does not build, but before your "+
					"change it did. go.mod has to name a version of the provider that has what you "+
					"use now, and the rest has to fit.\n%s%s\n", notAlone, why)
				r.result(ownGoMod, failed)
			}
			if why != "" || err != nil {
				return err
			}
		}
		if tests == "" {
			// Now it is known what does not matter as it was like that before.
			if err := failing(s); err != nil {
				return err
			}
		}
		if tests != "" {
			fmt.Printf("%s%s\n", testsNotAlone, tests)
			r.result(ownGoMod, failed)
		}
		return nil
	})
	return said, err
}

// alone tells whether the module in a checkout builds with its own go.mod, and what was said when
// that was prepared.
func (c *checking) alone(checkout string) (found alone, said []byte, err error) {
	s := c.suite(checkout, "on", io.Discard)
	s.AskAlone = true
	if said, err = c.fetch(s); err != nil {
		return found, said, err
	}
	err = s.prepared(func(s *suite) error {
		found = s.aloneAsItIs()
		return s.ctx.Err()
	})
	var broken *fault
	if errors.As(err, &broken) {
		return alone{Answer: no, Text: broken.why}, said, nil
	}
	return found, said, err
}

// usedBefore tells what of the module used the provider before the change.
func (c *checking) usedBefore(old string) (used string, err error) {
	checkout, err := c.checkoutOfBase()
	if err != nil {
		return "", err
	}
	s := c.suite(checkout, old, io.Discard)
	if _, err := c.fetch(s); err != nil {
		return "", err
	}
	err = s.prepared(func(s *suite) error {
		used, err = s.usage()
		return err
	})
	return used, err
}

// checkoutOfBase makes a checkout of the state before the change, once.
func (c *checking) checkoutOfBase() (string, error) {
	if !c.hasBase {
		c.hasBase = true
		c.base, c.noBase = c.makeBase()
	}
	return c.base, c.noBase
}

func (c *checking) makeBase() (string, error) {
	dir := filepath.Join(c.temp, "base")
	if _, err := c.git(c.temp, "clone", "--quiet", "--shared", "--no-checkout", "--template=",
		c.workspace, dir); err != nil {
		return "", err
	}
	// The workspace has files as they were committed, whatever the repository says about them.
	attributes, err := os.ReadFile(filepath.Join(c.workspace, ".git", "info", "attributes"))
	if err == nil {
		info := filepath.Join(dir, ".git", "info")
		if err := os.MkdirAll(info, 0o700); err != nil {
			return "", err
		}
		if err := os.WriteFile(filepath.Join(info, "attributes"), attributes, 0o600); err != nil {
			return "", err
		}
	}
	_, err = c.git(dir, "checkout", "--quiet", "--detach", c.Base, "--")
	return dir, err
}

func (c *checking) git(dir string, args ...string) ([]byte, error) {
	args = append([]string{"-c", "core.hooksPath=/dev/null"}, args...)
	cmd := exec.CommandContext(untilStopped, "git", args...)
	cmd.Dir = dir
	return output(cmd)
}
