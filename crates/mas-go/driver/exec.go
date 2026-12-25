package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
)

// Everything that is started ends with this context.
var untilStopped, stop = context.WithCancel(context.Background())

var errStopped = errors.New("this was stopped by a signal")

// stopOnSignal lets the program come to an orderly end.
func stopOnSignal() {
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGINT, syscall.SIGTERM, syscall.SIGHUP)
	go func() {
		<-signals
		stop()
	}()
}

// cannotStart is what both the go command and this program say if a test program cannot be
// started.
const cannotStart = "fork/exec "

// over is the name of a file that says that no more tests are to be started.
const over = "over"

// inPlaceOfTests is the value of the flag -exec with which "go test" starts this program, with
// some arguments, instead of the tests.
func inPlaceOfTests(args ...string) (string, error) {
	program, err := os.Executable()
	if err != nil {
		return "", err
	}
	args = append([]string{program}, args...)
	for i, arg := range args {
		switch {
		case !strings.Contains(arg, `'`):
			args[i] = `'` + arg + `'`
		case !strings.Contains(arg, `"`):
			args[i] = `"` + arg + `"`
		default:
			return "", fmt.Errorf("both kinds of quotation marks are in the path %s", arg)
		}
	}
	return strings.Join(args, " "), nil
}

// execute becomes a test program, after leaving a note in a directory that it runs. "go test"
// does not tell which processes it has started, and does not end them when it is ended.
func execute(dir string, command []string) {
	where, err := os.Getwd()
	if err != nil {
		give(err)
	}
	note := filepath.Join(dir, strconv.Itoa(os.Getpid()))
	if err := os.WriteFile(note, []byte(where), 0o600); err != nil {
		give(err)
	}
	if _, err := os.Lstat(filepath.Join(dir, over)); err == nil {
		give(errLate)
	}
	err = syscall.Exec(command[0], command, os.Environ())
	give(fmt.Errorf("%s%s: %w", cannotStart, command[0], err))
}

// tests are the processes that run tests of packages that are not done, by their ids, with the
// directories of the packages.
func (s *suite) tests(done map[string]bool) map[int]string {
	notes, err := os.ReadDir(s.running())
	if err != nil {
		return nil
	}
	isDone := map[string]bool{}
	for path := range done {
		isDone[s.dirs[path]] = true
	}
	found := map[int]string{}
	for _, note := range notes {
		id, err := strconv.Atoi(note.Name())
		if err != nil {
			continue
		}
		// Somebody else can have the id of a process that has ended.
		dir, err := os.ReadFile(filepath.Join(s.running(), note.Name()))
		if err == nil && !isDone[string(dir)] {
			found[id] = string(dir)
		}
	}
	return found
}

// interrupt has the tests print what they are doing, and end.
func (s *suite) interrupt(done map[string]bool) {
	if err := os.WriteFile(filepath.Join(s.running(), over), nil, 0o600); err != nil {
		fmt.Fprintln(s.log, err)
	}
	for id := range s.tests(done) {
		_ = syscall.Kill(id, syscall.SIGQUIT)
	}
}

// end ends "go test" and the tests of packages that are not done.
func (s *suite) end(command *exec.Cmd, done map[string]bool) {
	for id := range s.tests(done) {
		_ = syscall.Kill(id, syscall.SIGKILL)
	}
	_ = command.Process.Kill()
}
