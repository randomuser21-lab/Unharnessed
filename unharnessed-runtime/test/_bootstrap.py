"""Test bootstrap: make the checkout's ``src/`` win over an installed ``rlm``.

The kernel venv also carries an ``rlm`` in site-packages; without this prefix
the tests would silently exercise that copy instead of the tree under test.
"""

import os
import sys

_SRC = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src")
if _SRC not in sys.path:
    sys.path.insert(0, _SRC)
