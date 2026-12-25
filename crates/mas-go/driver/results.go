package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"maps"
	"regexp"
	"slices"
	"strings"
	"time"
)

// event is a line of "go test -json" or "go build -json".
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
	bad            bool
}

// note makes an outcome count, unless there is a worse one.
func (s *state) note(test, outcome string) {
	order := []string{"", passed, skipped, failed}
	if slices.Index(order, outcome) > slices.Index(order, s.outcomes[test]) {
		s.outcomes[test] = outcome
	}
}

type finished struct {
	// why are messages about packages that do not compile, or that vet objects to.
	why []string
}

// cutOff begins the last line about a package whose tests were killed by somebody else, for lack
// of memory for example, or could not be started.
var cutOff = []string{"signal: ", "*** Test killed with ", cannotStart}

// goTest runs "go test" for packages and reports what the tests in packs do. Without a reporter
// it only builds them, and has vet look at them.
func (s *suite) goTest(packages []string, packs []*pack, r reporter) (*finished, error) {
	flags, err := s.buildFlags(s.off)
	if err != nil {
		return nil, err
	}
	program, err := inPlaceOfTests("pass")
	if r != nil {
		program, err = inPlaceOfTests("exec", s.running())
	}
	if err != nil {
		return nil, err
	}
	// Go's own limit counts for each package from its start. It is only there for tests that
	// want to know it, and always comes later than the one here.
	limit := time.Until(s.deadline).Round(time.Second) + time.Minute
	args := append([]string{"test"}, flags...)
	args = append(args, "-json", "-count=1", "-timeout="+limit.String(), "-exec="+program)
	cmd := s.offline(untilStopped, append(args, packages...))
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	pipe, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	reading := &reading{
		suite: s, report: r, states: map[string]*state{}, over: map[string]bool{},
		last: map[string]string{}, builds: map[string]*bytes.Buffer{},
		outputs: map[[2]string]*bytes.Buffer{},
	}
	for _, p := range packs {
		reading.states[p.path] = &state{
			pack: p, started: map[string]int{}, ended: map[string]int{},
			outcomes: map[string]string{},
		}
	}
	lines := make(chan []byte)
	go func() {
		defer close(lines)
		for buffered := bufio.NewReader(pipe); ; {
			line, err := buffered.ReadBytes('\n')
			if len(line) > 0 {
				lines <- line
			}
			if err != nil {
				return
			}
		}
	}()
	var trouble error
	var enough <-chan time.Time
	isLate := s.ctx.Done()
	for reads := true; reads; {
		select {
		case line, more := <-lines:
			var e event
			switch {
			case !more:
				reads = false
			case trouble != nil:
			case json.Unmarshal(line, &e) != nil:
				fmt.Fprintf(s.log, "%s", line)
			default:
				if trouble = reading.event(&e); trouble != nil {
					s.end(cmd, reading.over)
				}
			}
		case <-isLate:
			isLate = nil
			if untilStopped.Err() == nil && trouble == nil {
				reading.giveUp()
				s.interrupt(reading.over)
			}
			// They tell where they are, if that is soon.
			enough = time.After(min(max(s.limit/20, time.Second/2), 10*time.Second))
		case <-enough:
			enough = nil
			s.end(cmd, reading.over)
		}
		if isLate == nil && len(s.tests(reading.over)) == 0 || untilStopped.Err() != nil {
			s.end(cmd, reading.over)
		}
	}
	ended := cmd.Wait()
	if reading.late {
		return nil, errLate
	}
	if text := strings.TrimSpace(s.clean(string(tail(stderr.Bytes())))); text != "" {
		fmt.Fprintf(s.log, "%s\n", text)
	}
	if trouble != nil {
		return nil, trouble
	}
	for _, p := range packs {
		if !reading.over[p.path] {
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
	// over has the packages that are done.
	over map[string]bool
	// builds has the messages of the compiler by what was built, outputs those of a package's
	// test, last the last line a package has printed.
	builds  map[string]*bytes.Buffer
	outputs map[[2]string]*bytes.Buffer
	last    map[string]string
	failed  bool
	// late says that there is no time left. Nothing counts any more.
	late bool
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

// giveUp ends the results and tells which tests were running, with what they have printed.
func (r *reading) giveUp() {
	r.late = true
	log := r.suite.log
	fmt.Fprintf(log, "There is no time left after %s.\n", r.suite.limit.Round(time.Second))
	if r.report == nil {
		fmt.Fprintln(log, "Packages were still being built.")
		return
	}
	r.report.timeout()
	dirs := slices.Collect(maps.Values(r.suite.tests(r.over)))
	for path, dir := range r.suite.dirs {
		if !slices.Contains(dirs, dir) {
			continue
		}
		var tests []string
		if state := r.states[path]; state != nil {
			for _, test := range state.pack.names {
				if state.started[test] > state.ended[test] {
					tests = append(tests, test)
				}
			}
		}
		if len(tests) == 0 {
			fmt.Fprintf(log, "Still running: %s, between or before its tests\n", path)
		}
		for _, test := range tests {
			fmt.Fprintf(log, "Still running: %s.%s\n", path, test)
			r.show([2]string{path, test})
		}
		r.show([2]string{path, ""})
	}
	if len(dirs) == 0 {
		fmt.Fprintln(log, "No test was running. Packages were still being built.")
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
	if e.Test == "" && (e.Action == "pass" || e.Action == "skip" || e.Action == "fail") {
		r.over[e.Package] = true
	}
	test, _, isSubtest := strings.Cut(e.Test, "/")
	key := [2]string{e.Package, test}
	state := r.states[e.Package]
	if r.late {
		// Where they were. Also the tests that were not to blame are said to have failed now.
		fmt.Fprint(r.suite.log, e.Output)
		return nil
	}
	if e.Action == "output" {
		if !strings.HasPrefix(e.Output, "FAIL\t") {
			r.last[e.Package] = e.Output
		}
		add(r.outputs, key, e.Output)
		if state != nil && test != "" {
			r.ginkgo(state, test, e.Output)
		}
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
			r.report.why(ids, r.said(key))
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

// A Ginkgo suite is a single test for Go. How many of its specs were run is only in what it
// prints at the end, for example:
//
//	Ran 1 of 3 Specs in 0.001 seconds
//	SUCCESS! -- 1 Passed | 0 Failed | 1 Pending | 1 Skipped
var (
	// Newer versions of Go take the escape character out of what tests print.
	colours       = regexp.MustCompile("\x1b?\\[[0-9;]*m")
	ginkgoRan     = regexp.MustCompile(`^Ran (\d+) of (\d+) Specs in `)
	ginkgoPending = regexp.MustCompile(` \| (\d+) Pending\b`)
	ginkgoSkipped = regexp.MustCompile(` \| (\d+) Skipped\b`)
)

// ginkgo has a suite of which something was skipped count like a test with a skipped subtest. As
// the code under test can print anything, it can only make a result worse.
func (r *reading) ginkgo(state *state, test, line string) {
	line = colours.ReplaceAllString(line, "")
	if m := ginkgoRan.FindStringSubmatch(line); m != nil && isZero(m[1]) && !isZero(m[2]) {
		state.note(test, skipped)
	}
	if m := ginkgoSkipped.FindStringSubmatch(line); m != nil && !isZero(m[1]) {
		state.note(test, skipped)
	}
	if m := ginkgoPending.FindStringSubmatch(line); m != nil && !isZero(m[1]) {
		fmt.Fprintf(r.suite.log, "%s.%s has pending specs, which nobody expects to run: %s\n",
			state.pack.path, test, m[1])
	}
}

func isZero(number string) bool { return strings.Trim(number, "0") == "" }

func (r *reading) packageEvent(e *event) error {
	if !r.over[e.Package] {
		return nil // It has only started.
	}
	whole := e.Action == "fail"
	var why string
	if whole {
		r.failed = true
		if e.FailedBuild != "" {
			var output string
			if built := r.builds[e.FailedBuild]; built != nil {
				output = r.suite.clean(strings.TrimSpace(built.String()))
			}
			lines := r.suite.tell(output)
			if !r.suite.isInRepository(output) {
				return r.suite.machine(e.Package, output, nil)
			}
			r.why = merged(r.why, lines)
			why = shorten(strings.Join(lines, "\n"))
		} else {
			why = ending(r.rest(e.Package))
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
	// Not one test failed, but the program: a build, or TestMain, or an exit.
	whole = whole && !state.bad
	if whole && e.FailedBuild == "" {
		fmt.Fprintf(r.suite.log, "FAILED %s: all its tests, as the program failed\n", e.Package)
	}
	var others []string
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
		if outcome == failed {
			others = append(others, ids...)
		}
	}
	if len(others) > 0 {
		switch {
		case !whole:
			why = "There was no result.\n" + why
		case e.FailedBuild == "":
			why += "All tests of the package have failed, as the program did.\n"
		}
		r.report.why(others, why)
	}
	return nil
}

// said is the end of what a test has printed.
func (r *reading) said(key [2]string) string {
	if output := r.outputs[key]; output != nil {
		return ending(output.String())
	}
	return ""
}

// show logs what a test has printed.
func (r *reading) show(key [2]string) {
	if output := r.outputs[key]; output != nil {
		r.suite.log.Write(tail(output.Bytes()))
	}
}

// showRest logs what a package has printed that belongs to no test, or to one that did not end.
func (r *reading) showRest(path string) {
	for _, key := range r.unfinished(path) {
		r.show(key)
	}
}

// rest is the same as a text.
func (r *reading) rest(path string) string {
	var text strings.Builder
	for _, key := range r.unfinished(path) {
		text.WriteString(r.said(key))
	}
	return text.String()
}

func (r *reading) unfinished(path string) (keys [][2]string) {
	if state := r.states[path]; state != nil {
		for _, test := range state.pack.names {
			keys = append(keys, [2]string{path, test})
		}
	}
	return append(keys, [2]string{path, ""})
}
