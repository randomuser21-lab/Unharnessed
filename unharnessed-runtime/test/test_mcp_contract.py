"""Rust<->Python MCP wire contract.

Loads the same fixture as ``crates/uh-core/tests/mcp_contract.rs`` and checks
the Python kernel readers against it, so a shape or policy that drifts on one
side fails one of the two suites.
"""

import json
import os
import unittest
from pathlib import Path
from unittest import mock

from rlm import mcp, mcp_base

FIXTURE_PATH = (
    Path(__file__).resolve().parents[2]
    / "crates"
    / "uh-core"
    / "tests"
    / "fixtures"
    / "mcp_contract.json"
)
FIXTURE = json.loads(FIXTURE_PATH.read_text(encoding="utf-8"))


class McpContractTest(unittest.TestCase):
    def test_timeouts_are_milliseconds(self):
        http = FIXTURE["mcp_server_configs"]["http"]
        self.assertEqual(mcp._seconds(http["startupTimeoutMs"], 60.0), 5.0)
        self.assertEqual(mcp._seconds(http["callTimeoutMs"], 60.0), 1.5)
        self.assertEqual(mcp._seconds(None, 60.0), 60.0)

    def test_generation_tool_filters(self):
        http = FIXTURE["mcp_server_configs"]["http"]
        generation = mcp._Generation("contract", http)
        self.assertTrue(generation.allows("search"))
        self.assertTrue(generation.allows("fetch"))
        self.assertFalse(generation.allows("delete"))
        self.assertFalse(generation.allows("unlisted"))

    def test_stdio_env_references_resolve_from_os_environ(self):
        stdio = FIXTURE["mcp_server_configs"]["stdio"]
        with mock.patch.dict(os.environ, {"SRC": "source-value"}, clear=False):
            env = mcp._stdio_env(stdio)
        self.assertEqual(env["TOKEN"], "source-value")

    def test_acp_stdio_env_is_literal(self):
        # The daemon stamps `credentialSource: "acp"` when it hands an ACP
        # session server to the kernel; the transport fields are the fixture's.
        acp_stdio = dict(FIXTURE["acp_mcp_server_configs"]["stdio"])
        acp_stdio["credentialSource"] = "acp"
        env = mcp._stdio_env(acp_stdio)
        self.assertEqual(env["LITERAL"], "literal-value")

    def test_connection_view_is_a_kernel_inventory_entry(self):
        # The host's connection rows cross the kernel as inventory entries:
        # the dispatch id must survive the defensive sanitizer unchanged.
        view = FIXTURE["connection_view"]
        sanitized = mcp._sanitize_inventory_entry(view)
        self.assertEqual(sanitized["connectionId"], view["connectionId"])

    def test_urls_match_the_kernel_rule(self):
        for case in FIXTURE["urls"]:
            with self.subTest(url=case["url"]):
                if case["kernel_ok"]:
                    mcp_base._require_secure_url(case["url"])
                else:
                    with self.assertRaises(ValueError):
                        mcp_base._require_secure_url(case["url"])


if __name__ == "__main__":
    unittest.main()
