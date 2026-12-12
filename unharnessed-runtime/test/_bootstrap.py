"""Test bootstrap: make the checkout's ``src/`` win over an installed ``rlm``.

The kernel venv also carries an ``rlm`` in site-packages; without this prefix
the tests would silently exercise that copy instead of the tree under test.
"""

import importlib.util
import os
import sys

_SRC = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src")

# Unconditional: an editable ``.pth`` may have appended the same ``src`` at the
# END of sys.path, where it loses to any installed rlm. Membership alone is not
# enough, and a later duplicate must not shadow the front entry.
sys.path[:] = [_SRC] + [entry for entry in sys.path if entry != _SRC]

_spec = importlib.util.find_spec("rlm")
_origin = os.path.abspath(_spec.origin) if _spec and _spec.origin else ""
if not _origin or os.path.commonpath([_origin, _SRC]) != _SRC:
    raise RuntimeError(
        f"test bootstrap failed: rlm resolves to {_origin!r}, not the checkout at {_SRC!r}"
    )
