# Runs the repository's tests. Arguments: the settings of MAS_OLD_PATH to run them with.
import os
import subprocess
import sys

here = os.path.dirname(os.path.abspath(__file__))
failed = False
for old_path in sys.argv[1:] or OLD_PATH:
    print("== tests with MAS_OLD_PATH=%s" % old_path, flush=True)
    done = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", TEST_DIR],
        cwd=os.path.join(here, "workspace"),
        env=dict(os.environ, MAS_OLD_PATH=old_path, MAS_FIXTURE_DIR=os.path.join(here, PROVIDER)),
        stderr=subprocess.STDOUT,
    )
    failed |= done.returncode != 0
print("== some tests failed" if failed else "== all passed")
sys.exit(failed)
