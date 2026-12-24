# Runs the repository's tests. Arguments: the settings of MAS_OLD_PATH to run them with.
# Exits with 0 if all passed, with 5 if there was no test to run, and with 1 otherwise.
import os
import subprocess
import sys

# Like "python3 -m unittest discover -s", which up to Python 3.11 calls it a success if there
# are no tests, and in every version but a few if all are skipped.
RUN = """
import os, sys, unittest

class Result(unittest.TextTestResult):
    passed = 0

    def addSuccess(self, test):
        super().addSuccess(test)
        Result.passed += 1

    def addExpectedFailure(self, test, err):
        super().addExpectedFailure(test, err)
        Result.passed += 1

class Runner(unittest.TextTestRunner):
    resultclass = Result

sys.path[0] = os.getcwd()
argv = ["unittest", "discover", "-s", sys.argv[1]]
result = unittest.main(None, argv=argv, testRunner=Runner, exit=False).result
sys.exit(1 if not result.wasSuccessful() else 0 if Result.passed else 5)
"""

here = os.path.dirname(os.path.abspath(__file__))
ended = set()
for old_path in sys.argv[1:] or OLD_PATH:
    print("== tests with MAS_OLD_PATH=%s" % old_path, flush=True)
    done = subprocess.run(
        [sys.executable, "-B", "-c", RUN, TEST_DIR],
        cwd=os.path.join(here, "workspace"),
        env=dict(os.environ, MAS_OLD_PATH=old_path, MAS_FIXTURE_DIR=os.path.join(here, PROVIDER)),
        stderr=subprocess.STDOUT,
    )
    ended.add(done.returncode)
if ended == {0}:
    print("== all passed")
elif ended <= {0, 5}:
    print("== nothing was tested: there are no tests, or all were skipped")
    sys.exit(5)
else:
    print("== some tests failed")
    sys.exit(1)
