"""Put this service and the real provider (MAS_FIXTURE_DIR) on sys.path."""

import os
import sys

sys.dont_write_bytecode = True

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(_HERE))

if not os.environ.get("MAS_FIXTURE_DIR"):
    raise RuntimeError("MAS_FIXTURE_DIR must name the provider checkout")
sys.path.insert(0, os.path.abspath(os.environ["MAS_FIXTURE_DIR"]))


def stock_level(item):
    """Read an item's stock count without naming the contract field.

    Whatever is neither id nor name is the stock count; while the provider serves
    two spellings of it they must agree.
    """
    counts = {value for key, value in item.items() if key not in ("id", "name")}
    if len(counts) != 1:
        raise AssertionError("ambiguous stock count in %r" % (item,))
    return counts.pop()
