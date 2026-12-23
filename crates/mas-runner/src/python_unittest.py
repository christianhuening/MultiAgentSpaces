"""The runner's own adapter for Python's unittest. Not part of any tested repository.

    python3 -I -B python_unittest.py list|run <test directory>

The working directory is the checkout under test; imports resolve as with
"python3 -B -m unittest discover -s <test directory>". Standard output is a pipe to the
runner and carries the report, one JSON object per line, each with the token read from
standard input. Before any code under test is imported, the pipe is moved to another
descriptor and standard output is pointed at standard error, so whatever that code prints
ends up in the log.

Code under test shares this process. It can find the descriptor and the token, or replace
parts of unittest, if it sets out to.
"""

import json
import os
import sys
import traceback
import unittest
from unittest import util


def flatten(suite):
    if isinstance(suite, unittest.TestSuite):
        for item in suite:
            yield from flatten(item)
    else:
        yield suite


def identify(tests):
    """Unique ids in discovery order; a test that occurs repeatedly gets a suffix."""
    ids, seen = [], {}
    for test in tests:
        name = test.id().encode("utf-8", "backslashreplace").decode("utf-8")
        seen[name] = seen.get(name, 0) + 1
        ids.append(name if seen[name] == 1 else "%s#%d" % (name, seen[name]))
    return ids


class Result(unittest.TestResult):
    """Reports one outcome per test, the worst that was recorded for it."""

    RANK = {"passed": 0, "skipped": 1, "failed": 2}

    def __init__(self, tests, ids, emit, log):
        super().__init__()
        self._tests = tests  # Also keeps the objects, and so their id(), alive.
        self._ids = {id(test): name for test, name in zip(tests, ids)}
        self._emit = emit
        self._log = log
        self._outcomes = {}

    def _note(self, test, outcome, detail=""):
        test = getattr(test, "test_case", test)  # A subtest counts for its test.
        self._log.write("%s ... %s\n%s" % (test.id(), outcome, detail))
        if id(test) in self._ids:
            before = self._outcomes.get(id(test), outcome)
            self._outcomes[id(test)] = max(before, outcome, key=self.RANK.get)
            return
        # A class or module fixture: "setUpClass (test_x.SomeTest)". No test in its
        # scope can count as passed, whether it was reached or not.
        scope = test.id().partition("(")[2].rstrip(")")
        hit = [
            t for t in self._tests
            if scope in (util.strclass(type(t)), type(t).__module__)
        ]
        for t in hit or self._tests:
            self._emit(event="result", test=self._ids[id(t)], outcome=outcome)

    def startTest(self, test):
        super().startTest(test)
        self._emit(event="start", test=self._ids[id(test)])

    def stopTest(self, test):
        super().stopTest(test)
        outcome = self._outcomes.get(id(test), "failed")
        self._emit(event="result", test=self._ids[id(test)], outcome=outcome)

    def addSuccess(self, test):
        self._note(test, "passed")

    def addExpectedFailure(self, test, err):
        self._note(test, "passed", "expected failure\n")

    def addSkip(self, test, reason):
        self._note(test, "skipped", "%s\n" % reason)

    def addUnexpectedSuccess(self, test):
        self._note(test, "failed", "unexpected success\n")

    def addError(self, test, err):
        self._note(test, "failed", "".join(traceback.format_exception(*err)))

    addFailure = addError

    def addSubTest(self, test, subtest, err):
        if err is not None:
            self._log.write("%s\n" % subtest.id())
            self.addError(test, err)


def main():
    mode, test_dir = sys.argv[1:]
    token = sys.stdin.readline().strip()
    report = os.dup(1)  # Not inherited by programs the tests start.
    os.dup2(2, 1)
    null = os.open(os.devnull, os.O_RDONLY)
    os.dup2(null, 0)
    os.close(null)
    sys.stdout.reconfigure(line_buffering=True)
    log = open(os.dup(2), "w", buffering=1, encoding="utf-8", errors="backslashreplace")
    getpid, write, dumps, leave = os.getpid, os.write, json.dumps, os._exit
    owner = getpid()

    def emit(**event):
        if getpid() != owner:  # A fork that ran on out of a test.
            return
        line = memoryview((dumps(dict(event, token=token)) + "\n").encode("ascii"))
        while line:
            line = line[write(report, line):]

    sys.argv = [test_dir]
    sys.path.insert(0, os.getcwd())
    emit(event="ready")
    try:
        # Modules that cannot be imported come back as tests that fail.
        suite = unittest.TestLoader().discover(os.path.abspath(test_dir))
        tests = list(flatten(suite))
        ids = identify(tests)
        emit(event="discovered", tests=ids)
        if mode == "run":
            suite.run(Result(tests, ids, emit, log))
        emit(event="done")
    except BaseException:
        traceback.print_exc(file=log)
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except Exception:
            pass
    # Neither exit handlers nor threads left behind get another chance.
    leave(0)


if __name__ == "__main__":
    main()
