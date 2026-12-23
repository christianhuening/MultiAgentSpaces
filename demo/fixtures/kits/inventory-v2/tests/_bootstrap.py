"""Put the provider under test (MAS_FIXTURE_DIR) on sys.path."""

import os
import sys

sys.dont_write_bytecode = True

if not os.environ.get("MAS_FIXTURE_DIR"):
    raise RuntimeError("MAS_FIXTURE_DIR must name the provider checkout")
sys.path.insert(0, os.path.abspath(os.environ["MAS_FIXTURE_DIR"]))
