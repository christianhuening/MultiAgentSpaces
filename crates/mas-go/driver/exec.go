package main

import (
	"bytes"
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
// does not tell which processes it has started, and does not end them when it is ended. What tests
// ask Go to put somewhere for them comes into temp.
func execute(notes, temp string, command []string) {
	where, err := os.Getwd()
	if err != nil {
		give(err)
	}
	id := os.Getpid()
	note := begun(id) + "\n" + where
	if err := os.WriteFile(filepath.Join(notes, strconv.Itoa(id)), []byte(note), 0o600); err != nil {
		give(err)
	}
	if _, err := os.Lstat(filepath.Join(notes, over)); err == nil {
		give(errLate)
	}
	if err := os.Setenv("GOTMPDIR", temp); err != nil {
		give(err)
	}
	err = syscall.Exec(command[0], command, os.Environ())
	give(fmt.Errorf("%s%s: %w", cannotStart, command[0], err))
}

// begun is when a process was started, in a unit of the system's. It is empty if there is none, or
// if the system does not say so.
func begun(id int) string {
	text, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", id))
	if err != nil {
		return ""
	}
	// The second field is the name of the program in parentheses, which can have anything in it.
	fields := strings.Fields(string(text[bytes.LastIndexByte(text, ')')+1:]))
	const at = 22 - 3
	if len(fields) <= at {
		return ""
	}
	return fields[at]
}

// program is a process that runs the tests of a package, or has done so.
type program struct {
	id int
	// begun is when it was started, dir the directory of the package.
	begun, dir string
}

// signal sends a signal to a program unless it has ended. Then somebody else can have its id.
func (p program) signal(what os.Signal) {
	// Where the system can do that, this stays with the process that has the id now.
	process, err := os.FindProcess(p.id)
	if err != nil {
		return
	}
	defer process.Release()
	same := begun(p.id) == p.begun
	if p.begun == "" {
		group, err := syscall.Getpgid(p.id)
		same = err == nil && group == syscall.Getpgrp()
	}
	if same {
		_ = process.Signal(what)
	}
}

// programs are those of packages that are not done.
func (r *reading) programs() (found []program) {
	notes, err := os.ReadDir(r.notes)
	if err != nil {
		return nil
	}
	isDone := map[string]bool{}
	for path := range r.over {
		isDone[r.suite.dirs[path]] = true
	}
	for _, note := range notes {
		id, err := strconv.Atoi(note.Name())
		if err != nil {
			continue
		}
		text, err := os.ReadFile(filepath.Join(r.notes, note.Name()))
		begun, dir, isWhole := strings.Cut(string(text), "\n")
		if err == nil && isWhole && !isDone[dir] {
			found = append(found, program{id, begun, dir})
		}
	}
	return found
}

// interrupt has the tests print what they are doing, and end.
func (r *reading) interrupt() {
	// Whoever has not left its note yet finds this.
	if err := os.WriteFile(filepath.Join(r.notes, over), nil, 0o600); err != nil {
		fmt.Fprintln(r.suite.log, err)
	}
	for _, p := range r.programs() {
		p.signal(syscall.SIGQUIT)
	}
}

// end ends "go test" and the tests of packages that are not done.
func (r *reading) end(command *exec.Cmd) {
	for _, p := range r.programs() {
		p.signal(syscall.SIGKILL)
	}
	_ = command.Process.Kill()
}
