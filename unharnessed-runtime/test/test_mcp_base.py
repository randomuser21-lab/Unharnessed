from __future__ import annotations

import asyncio
import json
import os
import tempfile
import time
import unittest
from contextlib import AsyncExitStack
from pathlib import Path
from unittest import mock

from rlm import mcp_base
from rlm.mcp_base import McpIntegration, McpToolError, NotEnabled


def _run(coro):
    return asyncio.run(coro)


class _FakeSession:
    """Stand-in for an mcp ClientSession with canned tools/results."""

    def __init__(self, tools, result):
        self._tools = tools
        self._result = result
        self.calls = []

    async def list_tools(self):
        Tool = type("Tool", (), {})

        def make(name, desc, schema):
            t = Tool()
            t.name = name
            t.description = desc
            t.inputSchema = schema
            return t

        resp = type("Resp", (), {})()
        resp.tools = [make(*t) for t in self._tools]
        return resp

    async def call_tool(self, name, arguments):
        self.calls.append((name, arguments))
        return self._result


class _Integration(McpIntegration):
    server = "demo"
    url = "https://example.test/mcp"


class McpIntegrationTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.agent_dir = Path(self._tmp.name)
        self.auth_path = self.agent_dir / "auth.json"
        patcher = mock.patch.object(mcp_base, "_agent_dir", return_value=self.agent_dir)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(self._tmp.cleanup)

    def _write_auth(self, cred):
        self.auth_path.write_text(json.dumps({"mcp:demo": cred}))

    def _patch_session(self, session):
        # Replace _open_session so no real network/SDK is needed.
        async def fake_open(self_, stack: AsyncExitStack):
            return session

        return mock.patch.object(_Integration, "_open_session", fake_open)

    def test_not_enabled_without_credentials(self):
        integration = _Integration()
        with self.assertRaises(NotEnabled):
            _run(integration._resolve_token())

    def test_reads_oauth_access_token(self):
        self._write_auth(
            {"type": "oauth", "access": "tok-123", "refresh": "r", "expires": (time.time() + 3600) * 1000}
        )
        self.assertEqual(_run(_Integration()._resolve_token()), "tok-123")

    def test_reads_api_key(self):
        self._write_auth({"type": "api_key", "key": "key-abc"})
        self.assertEqual(_run(_Integration()._resolve_token()), "key-abc")

    def test_api_key_env_indirection_resolved(self):
        self._write_auth({"type": "api_key", "key": "MY_MCP_KEY"})
        with mock.patch.dict("os.environ", {"MY_MCP_KEY": "resolved-secret"}):
            self.assertEqual(_run(_Integration()._resolve_token()), "resolved-secret")

    def test_expired_token_is_not_enabled_without_refresh(self):
        # mcp.refresh was removed: an expired token is simply not enabled,
        # never returned stale and with no host request.
        self._write_auth(
            {"type": "oauth", "access": "stale", "refresh": "r", "expires": (time.time() - 10) * 1000}
        )
        with self.assertRaises(NotEnabled):
            _run(_Integration()._resolve_token())

    def test_bearer_token_env_wins(self):
        class EnvIntegration(_Integration):
            bearer_token_env = "DEMO_MCP_TOKEN"

        with mock.patch.dict("os.environ", {"DEMO_MCP_TOKEN": "env-secret"}):
            self.assertEqual(_run(EnvIntegration()._resolve_token()), "env-secret")

    def test_empty_structured_result_preserved(self):
        for payload in ({}, []):
            result = type("R", (), {"structuredContent": payload, "content": [], "isError": False})()
            self.assertEqual(mcp_base._parse_result(result), payload)

    def test_error_result_raises(self):
        block = type("B", (), {"text": "boom"})()
        result = type("R", (), {"isError": True, "content": [block], "structuredContent": None})()
        with self.assertRaises(McpToolError) as ctx:
            mcp_base._parse_result(result)
        self.assertIn("boom", str(ctx.exception))

    def test_auto_bound_tool_calls_session(self):
        session = _FakeSession(
            tools=[("list_issues", "List issues", {"type": "object"})],
            result=type("R", (), {"structuredContent": {"issues": [1, 2]}})(),
        )
        self._write_auth(
            {"type": "oauth", "access": "t", "refresh": "r", "expires": (time.time() + 3600) * 1000}
        )
        with self._patch_session(session):
            integration = _Integration()
            out = _run(integration.list_issues(team="Eng"))
        self.assertEqual(out, {"issues": [1, 2]})
        self.assertEqual(session.calls, [("list_issues", {"team": "Eng"})])

    def test_snake_case_input_schema_surfaces(self):
        # mcp>=2 Tool objects expose input_schema (pydantic field name), not inputSchema.
        Tool = type("Tool", (), {})
        tool = Tool()
        tool.name = "list_issues"
        tool.description = "List issues"
        tool.input_schema = {"type": "object", "properties": {"team": {"type": "string"}}}
        session = _FakeSession(tools=[], result=None)

        async def list_tools():
            resp = type("Resp", (), {})()
            resp.tools = [tool]
            return resp

        session.list_tools = list_tools
        self._write_auth(
            {"type": "oauth", "access": "t", "refresh": "r", "expires": (time.time() + 3600) * 1000}
        )
        with self._patch_session(session):
            integration = _Integration()
            tools = _run(integration.list_tools())
        self.assertEqual(tools[0]["inputSchema"], tool.input_schema)

    def test_unknown_tool_raises_with_available_list(self):
        session = _FakeSession(tools=[("list_issues", "", {})], result=None)
        self._write_auth(
            {"type": "oauth", "access": "t", "refresh": "r", "expires": (time.time() + 3600) * 1000}
        )
        with self._patch_session(session):
            integration = _Integration()
            with self.assertRaises(AttributeError) as ctx:
                _run(integration.nonexistent_tool())
        self.assertIn("list_issues", str(ctx.exception))

    def test_text_result_parsing(self):
        block = type("B", (), {"text": "hello"})()
        result = type("R", (), {"content": [block], "structuredContent": None})()
        self.assertEqual(mcp_base._parse_result(result), "hello")

    def test_requires_server_attribute(self):
        class Bad(McpIntegration):
            server = ""

        with self.assertRaises(ValueError):
            Bad()

    def _run_open_session_with_transport(self, transport):
        """Drive the real _open_session against a fake transport callable.

        `transport` must declare its real parameters (headers= or http_client=)
        so the signature inspection in _open_session is exercised faithfully.
        """
        self._write_auth(
            {"type": "oauth", "access": "tok-xyz", "refresh": "r", "expires": (time.time() + 3600) * 1000}
        )

        with mock.patch.object(mcp_base, "_resolve_streamable_http", lambda: transport), \
             mock.patch("mcp.ClientSession") as session_cls:
            session = mock.MagicMock()
            session.initialize = mock.AsyncMock()
            session.call_tool = mock.AsyncMock(
                return_value=type("R", (), {"content": [], "structuredContent": None})()
            )
            session_cls.return_value.__aenter__ = mock.AsyncMock(return_value=session)
            session_cls.return_value.__aexit__ = mock.AsyncMock(return_value=False)
            _run(_Integration().call_tool("noop", {}))

    def test_open_session_uses_headers_signature(self):
        # streamablehttp_client(url, headers=...)
        captured = {}

        class _CM:
            async def __aenter__(self_inner):
                return ("read", "write", None)

            async def __aexit__(self_inner, *a):
                return False

        def transport(url, headers=None):
            captured["headers"] = headers
            return _CM()

        self._run_open_session_with_transport(transport)
        self.assertEqual(captured["headers"], {"Authorization": "Bearer tok-xyz"})

    def test_open_session_uses_http_client_signature(self):
        # streamable_http_client(url, *, http_client=...) — must NOT pass headers=
        captured = {}

        class _CM:
            async def __aenter__(self_inner):
                return ("read", "write", None)

            async def __aexit__(self_inner, *a):
                return False

        def transport(url, *, http_client=None):
            captured["http_client"] = http_client
            return _CM()

        self._run_open_session_with_transport(transport)
        self.assertIsNotNone(captured["http_client"])

    def test_http_client_signature_wins_when_both_are_accepted(self):
        # Only the explicit client keeps redirects disabled: prefer it even
        # when this SDK also accepts headers=.
        captured = {}

        class _CM:
            async def __aenter__(self_inner):
                return ("read", "write", None)

            async def __aexit__(self_inner, *a):
                return False

        def transport(url, headers=None, http_client=None):
            captured["headers"] = headers
            captured["http_client"] = http_client
            return _CM()

        self._run_open_session_with_transport(transport)
        self.assertIsNone(captured["headers"])
        client = captured["http_client"]
        self.assertFalse(client.follow_redirects)
        self.assertEqual(client.headers["Authorization"], "Bearer tok-xyz")


class _AgentDirTest(unittest.TestCase):
    """The kernel resolves the config dir exactly like the host (dirs.rs)."""

    def test_agent_dir_matches_host_expansion(self):
        home = Path.home()
        cases = [
            ("~/custom", home / "custom"),
            ("~", home),
            # Only a leading ~ expands; a relative override stays relative
            # (no resolve() against the kernel's cwd).
            ("relative/dir", Path("relative/dir")),
            ("~someone/dir", Path("~someone/dir")),
        ]
        for raw, expected in cases:
            with self.subTest(raw=raw):
                with mock.patch.dict(os.environ, {"UNHARNESSED_CODING_AGENT_DIR": raw}):
                    self.assertEqual(mcp_base._agent_dir(), expected)
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(mcp_base._agent_dir(), home / ".unharnessed")


class _RequireSecureUrlTest(unittest.TestCase):
    """The https gate protects credentials, not a private-network endpoint.

    The failing case is a user-declared anonymous MCP server on the LAN
    (http://192.168.1.15:8000/mcp): it must open, while a global host must
    stay https-only even when a bearer would be attached.
    """

    def test_private_and_loopback_plain_http_is_allowed(self):
        for url in (
            "http://192.168.1.15:8000/mcp",  # the reported LAN server
            "http://10.0.0.5/mcp",
            "http://172.16.0.1/mcp",
            "http://169.254.169.254/mcp",
            "http://localhost:8000/mcp",
            "http://127.0.0.1:8000/mcp",
            "http://[::1]:8000/mcp",
            "http://[fd12:3456::1]:8000/mcp",
        ):
            with self.subTest(url=url):
                mcp_base._require_secure_url(url)

    def test_public_plain_http_and_unknown_hostnames_are_rejected(self):
        for url in (
            "http://8.8.8.8/mcp",
            "http://93.184.216.34/mcp",
            "http://172.32.0.1/mcp",
            "http://example.com/mcp",
            "http://[2001:4860:4860::8888]/mcp",
            "ftp://192.168.1.15/mcp",
        ):
            with self.subTest(url=url):
                with self.assertRaises(ValueError):
                    mcp_base._require_secure_url(url)

    def test_https_is_always_allowed(self):
        mcp_base._require_secure_url("https://api.example.com/mcp")


if __name__ == "__main__":
    unittest.main()
