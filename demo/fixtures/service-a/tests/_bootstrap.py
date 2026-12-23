"""Put the provider under test (MAS_FIXTURE_DIR, else this checkout) on sys.path."""

import os
import sys

sys.dont_write_bytecode = True

_HERE = os.path.dirname(os.path.abspath(__file__))
_PROVIDER = os.environ.get("MAS_FIXTURE_DIR") or os.path.dirname(_HERE)
sys.path.insert(0, os.path.abspath(_PROVIDER))
