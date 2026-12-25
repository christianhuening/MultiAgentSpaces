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
	counts map[string]int
	bad    []string
}

func (r *textReport) discovered([]string) {}
func (r *textReport) start(string)        {}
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
func (r *textReport) why([]string, string) {}
func (r *textReport) timeout()             {}
func (r *textReport) broken(string)        {}
func (r *textReport) alone(alone)          {}
func (r *textReport) seen(seen)            {}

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
	temp, err := os.MkdirTemp(dir, "t")
	if err != nil {
		return 0, err
	}
	defer remove(temp)
	for _, name := range []string{"home", "tmp"} {
		if err := os.Mkdir(filepath.Join(temp, name), 0o700); err != nil {
			return 0, err
		}
	}
	above := filepath.Dir(dir)
	c := checking{
		arrangement: set, temp: temp,
		workspace: filepath.Join(above, set.Workspace),
		provider:  filepath.Join(above, set.Provider),
	}
	noFlags(os.Stdout, c.Go, append(os.Environ(), c.testEnv()...))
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
	private := []string{"GOCACHE=" + c.Cache, "GOMODCACHE=" + c.Modules}
	temp := "TMPDIR=" + filepath.Join(c.temp, "tmp")
	s := suite{
		options:  options{settings: c.settings, OwnModules: c.OwnModules},
		command:  c.Go,
		root:     root,
		module:   filepath.Join(root, c.Module),
		provider: c.provider,
		off:      old == "off",
		limit:    time.Duration(c.Seconds) * time.Second,
		temp:     c.temp,
		env: slices.Concat([]string{temp}, c.testEnv(), private, []string{
			"HOME=" + filepath.Join(c.temp, "home"), "PATH=" + c.Path,
			"MAS_FIXTURE_DIR=" + c.provider, "MAS_OLD_PATH=" + old,
		}),
		online: slices.Concat(os.Environ(), []string{temp}, private),
		log:    log,
	}
	if c.workspace == c.provider {
		s.provider = root
	}
	return s
}

func (c *checking) run(switches []string) (int, error) {
	before, err := c.git(c.workspace, "cat-file", "blob",
		c.Base+":"+filepath.ToSlash(filepath.Join(c.Module, "go.mod")))
	if err != nil {
		before = nil // There was none.
	}
	bad, tested := false, 0
	for at, old := range switches {
		fmt.Printf("== tests with MAS_OLD_PATH=%s\n", old)
		r := &textReport{counts: map[string]int{}}
		said, err := c.fetch(c.suite(c.workspace, old, nil))
		if err == nil {
			s := c.suite(c.workspace, old, os.Stdout)
			s.before = before
			err = s.judge(false, r)
		}
		if err == nil && at == len(switches)-1 && !slices.Contains(r.bad, compiles) {
			said, err = c.checkAlone(r)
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
		if errors.Is(err, errStopped) {
			return someFailed, err
		} else if err != nil {
			fmt.Printf("the tests could not be run to the end: %v\n", err)
		}
		bad = bad || err != nil || r.counts[failed] > 0
		tested += r.counts[passed]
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
			s.fetchAlone()
		} else {
			s.fetch()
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
// before the change: then the runner turns it down. It returns what fetching said.
func (c *checking) checkAlone(r *textReport) ([]byte, error) {
	if c.workspace == c.provider {
		return nil, nil
	}
	now, said, err := c.alone(c.workspace)
	if err != nil || now.Answer == yes && !now.VendorDiffers {
		return said, err
	}
	var base alone
	if checkout, err := c.checkoutOfBase(); err != nil {
		base = alone{Answer: unknown, Text: err.Error()}
	} else if base, _, err = c.alone(checkout); err != nil {
		return nil, err
	}
	s := c.suite(c.workspace, "on", os.Stdout)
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
		why, err := s.notAlone(added)
		if why != "" {
			fmt.Printf("Without the provider's checkout this does not build, but before your "+
				"change it did. go.mod has to name a version of the provider that has what you use "+
				"now, and the rest has to fit.\n%s%s\n", notAlone, why)
			r.result(ownGoMod, failed)
		}
		return err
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

// checkoutOfBase makes a checkout of the state before the change.
func (c *checking) checkoutOfBase() (string, error) {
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
