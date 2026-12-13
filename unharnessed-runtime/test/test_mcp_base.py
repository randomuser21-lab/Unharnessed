from __future__ import annotations

try:  # the checkout's src/ must win over any installed rlm
    from . import _bootstrap  # noqa: F401
except ImportError:  # run as a plain script
    import _bootstrap  # noqa: F401

import asyncio
import json
import os
import tempfile
import unittest
from contextlib import AsyncExitStack
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from rlm import mcp_base
from rlm.mcp_base import McpDiscoveryError, McpIntegration, McpToolError, NotEnabled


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
            t.input_schema = schema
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


class _PagedSession:
    """Session stand-in that answers tools/list with cursor-driven pages."""

    def __init__(self, pages):
        self.pages = pages
        self.cursors = []

    async def list_tools(self, params=None):
        self.cursors.append(None if params is None else params.cursor)
        tools, next_cursor = self.pages[len(self.cursors) - 1]
        return SimpleNamespace(tools=tools, next_cursor=next_cursor)


class McpIntegrationTest(unittest.TestCase):
    def _use_env_token(self, token="tok-xyz"):
        # The env var is the only credential source: arm one on the shared
        # integration class for the duration of the test.
        env_patch = mock.patch.dict("os.environ", {"DEMO_MCP_TOKEN": token})
        env_patch.start()
        self.addCleanup(env_patch.stop)
        class_patch = mock.patch.object(_Integration, "bearer_token_env", "DEMO_MCP_TOKEN")
        class_patch.start()
        self.addCleanup(class_patch.stop)

    def _patch_session(self, session):
        # Replace _open_session so no real network/SDK is needed.
        async def fake_open(self_, stack: AsyncExitStack):
            return session

        return mock.patch.object(_Integration, "_open_session", fake_open)

    def test_not_enabled_without_credentials(self):
        integration = _Integration()
        with self.assertRaises(NotEnabled):
            _run(integration._resolve_token())

    def test_bearer_token_env_wins(self):
        class EnvIntegration(_Integration):
            bearer_token_env = "DEMO_MCP_TOKEN"

        with mock.patch.dict("os.environ", {"DEMO_MCP_TOKEN": "env-secret"}):
            self.assertEqual(_run(EnvIntegration()._resolve_token()), "env-secret")

    def test_auth_json_is_ignored(self):
        # The stored-credential store is gone: a valid auth.json entry must
        # never stand in for the bearer environment variable.
        class EnvIntegration(_Integration):
            bearer_token_env = "DEMO_MCP_TOKEN"

        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "auth.json").write_text(
                json.dumps({"demo": {"access_token": "stored-secret", "expires_at": 9999999999}})
            )
            with mock.patch.dict(
                "os.environ",
                {"UNHARNESSED_CODING_AGENT_DIR": tmp, "DEMO_MCP_TOKEN": ""},
            ):
                with self.assertRaises(NotEnabled):
                    _run(EnvIntegration()._resolve_token())

    def test_bearer_headers_replaces_any_authorization_casing(self):
        headers = mcp_base._bearer_headers(
            {"authorization": "Bearer stale", "AUTHORIZATION": "old", "X-A": "1"}, "tok"
        )
        self.assertEqual(headers, {"X-A": "1", "Authorization": "Bearer tok"})

    def test_empty_structured_result_preserved(self):
        for payload in ({}, []):
            result = type("R", (), {"structured_content": payload, "content": [], "is_error": False})()
            self.assertEqual(mcp_base._parse_result(result), payload)

    def test_error_result_raises(self):
        block = type("B", (), {"text": "boom"})()
        result = type("R", (), {"is_error": True, "content": [block], "structured_content": None})()
        with self.assertRaises(McpToolError) as ctx:
            mcp_base._parse_result(result)
        self.assertIn("boom", str(ctx.exception))

    def test_auto_bound_tool_calls_session(self):
        session = _FakeSession(
            tools=[("list_issues", "List issues", {"type": "object"})],
            result=type("R", (), {"structured_content": {"issues": [1, 2]}})(),
        )
        self._use_env_token()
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
        self._use_env_token()
        with self._patch_session(session):
            integration = _Integration()
            tools = _run(integration.list_tools())
        self.assertEqual(tools[0]["inputSchema"], tool.input_schema)

    def test_unknown_tool_raises_with_available_list(self):
        session = _FakeSession(tools=[("list_issues", "", {})], result=None)
        self._use_env_token()
        with self._patch_session(session):
            integration = _Integration()
            with self.assertRaises(AttributeError) as ctx:
                _run(integration.nonexistent_tool())
        self.assertIn("list_issues", str(ctx.exception))

    def test_text_result_parsing(self):
        block = type("B", (), {"text": "hello"})()
        result = type("R", (), {"content": [block], "structured_content": None})()
        self.assertEqual(mcp_base._parse_result(result), "hello")

    def test_ensure_tools_follows_pagination_and_rejects_a_repeated_cursor(self):
        one = SimpleNamespace(name="one", input_schema={})
        two = SimpleNamespace(name="two", input_schema={})
        with self._patch_session(_PagedSession([([one], "cursor-2"), ([two], None)])):
            tools = _run(_Integration().list_tools())
        self.assertEqual([tool["name"] for tool in tools], ["one", "two"])

        session = _PagedSession([([one], "same"), ([two], "same")])
        with self._patch_session(session):
            with self.assertRaisesRegex(McpDiscoveryError, "repeated"):
                _run(_Integration().list_tools())
        self.assertEqual(session.cursors, [None, "same"])

    def test_ensure_tools_rejects_duplicate_tool_names(self):
        duplicate = SimpleNamespace(name="dup", input_schema={})
        with self._patch_session(_PagedSession([([duplicate], "cursor-2"), ([duplicate], None)])):
            with self.assertRaisesRegex(McpDiscoveryError, "duplicate"):
                _run(_Integration().list_tools())

    def test_ensure_tools_ignores_tools_without_a_usable_name(self):
        tools = [
            SimpleNamespace(name="", input_schema={}),
            SimpleNamespace(name=None, input_schema={}),
            SimpleNamespace(name="ok", input_schema={}),
        ]
        with self._patch_session(_PagedSession([(tools, None)])):
            listed = _run(_Integration().list_tools())
        self.assertEqual([tool["name"] for tool in listed], ["ok"])

    def test_ensure_tools_skips_list_tools_without_the_tools_capability(self):
        class ResourcesOnly(_PagedSession):
            server_capabilities = SimpleNamespace(tools=None, resources=object())

            async def list_tools(self, params=None):
                raise AssertionError("tools/list must not be sent to a resources-only server")

        with self._patch_session(ResourcesOnly([])):
            self.assertEqual(_run(_Integration().list_tools()), [])

    def test_mixed_content_result_is_not_lossy(self):
        text = type("B", (), {"text": "hello"})()
        image = SimpleNamespace(data="raw")
        result = type("R", (), {"content": [text, image], "structured_content": None})()
        parsed = mcp_base._parse_result(result)
        self.assertEqual(parsed, [text, image])

    def test_error_result_joins_text_and_structured_content(self):
        block = type("B", (), {"text": "boom"})()
        result = type(
            "R", (), {"content": [block], "structured_content": {"code": 1}, "is_error": True}
        )()
        with self.assertRaises(McpToolError) as ctx:
            mcp_base._parse_result(result)
        self.assertIn("boom", str(ctx.exception))
        self.assertIn('"code": 1', str(ctx.exception))

    def test_requires_server_attribute(self):
        class Bad(McpIntegration):
            server = ""

        with self.assertRaises(ValueError):
            Bad()

    def _run_open_session_with_transport(self, transport):
        """Drive the real _open_session against a fake transport callable.

        `transport` must declare its real parameters (http_client=) so the
        transport wiring in _open_session is exercised faithfully.
        """
        self._use_env_token()

        with mock.patch.object(mcp_base, "_resolve_streamable_http", lambda: transport), \
             mock.patch("mcp.ClientSession") as session_cls:
            session = mock.MagicMock()
            session.initialize = mock.AsyncMock()
            session.call_tool = mock.AsyncMock(
                return_value=type("R", (), {"content": [], "structured_content": None})()
            )
            session_cls.return_value.__aenter__ = mock.AsyncMock(return_value=session)
            session_cls.return_value.__aexit__ = mock.AsyncMock(return_value=False)
            _run(_Integration().call_tool("noop", {}))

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
        client = captured["http_client"]
        self.assertIsNotNone(client)
        # The bearer is really attached to the client, not just resolved.
        self.assertEqual(client.headers["authorization"], "Bearer tok-xyz")
        # An ambient proxy/CA environment must not route the bearer.
        self.assertFalse(client.trust_env)

    def test_tool_row_keeps_optional_metadata(self):
        annotations = SimpleNamespace(
            model_dump=lambda **kwargs: {"readOnlyHint": True},
        )
        tool = SimpleNamespace(
            name="t",
            description="d",
            input_schema={"type": "object"},
            output_schema={"type": "object", "properties": {"ok": {"type": "boolean"}}},
            title="Title",
            annotations=annotations,
        )
        row = mcp_base._tool_row(tool)
        self.assertEqual(row["outputSchema"], tool.output_schema)
        self.assertEqual(row["title"], "Title")
        self.assertEqual(row["annotations"], {"readOnlyHint": True})
        # Absent metadata is omitted, not filled with None.
        plain = mcp_base._tool_row(SimpleNamespace(name="p", description="", input_schema={}))
        self.assertEqual(set(plain), {"name", "description", "inputSchema"})

    def test_tool_description_and_schema_are_bounded(self):
        huge_description = "d" * (mcp_base._MAX_DESCRIPTION_BYTES + 10)
        tool = SimpleNamespace(name="t", description=huge_description, input_schema={})
        row = mcp_base._tool_row(tool)
        self.assertIn(mcp_base._TRUNCATION_MARKER, row["description"])
        self.assertLessEqual(len(row["description"].encode()), mcp_base._MAX_DESCRIPTION_BYTES)

        oversized_schema = {"type": "object", "blob": "x" * (mcp_base._MAX_SCHEMA_BYTES + 1)}
        session = _PagedSession([([SimpleNamespace(name="t", input_schema=oversized_schema)], None)])
        with self._patch_session(session):
            with self.assertRaisesRegex(McpDiscoveryError, "schema larger than"):
                _run(_Integration().list_tools())

    def test_too_many_tools_is_refused(self):
        tools = [SimpleNamespace(name=f"t{index}", input_schema={}) for index in range(3)]
        session = _PagedSession([(tools, None)])
        with self._patch_session(session), mock.patch.object(mcp_base, "_MAX_TOOL_COUNT", 2):
            with self.assertRaisesRegex(McpDiscoveryError, "more than 2 tools"):
                _run(_Integration().list_tools())

    def test_parse_result_is_bounded_and_empty_content_is_none(self):
        empty = type("R", (), {"content": [], "structured_content": None, "is_error": False})()
        self.assertIsNone(mcp_base._parse_result(empty))

        huge = "x" * (mcp_base._MAX_RESULT_BYTES + 100)
        block = type("B", (), {"text": huge})()
        result = type("R", (), {"content": [block], "structured_content": None, "is_error": False})()
        parsed = mcp_base._parse_result(result)
        self.assertIn(mcp_base._TRUNCATION_MARKER, parsed)
        self.assertLessEqual(len(parsed.encode()), mcp_base._MAX_RESULT_BYTES)

        structured = {"blob": huge}
        result = type(
            "R", (), {"content": [], "structured_content": structured, "is_error": False}
        )()
        bounded = mcp_base._parse_result(result)
        self.assertIsInstance(bounded, str)
        self.assertLessEqual(len(bounded.encode()), mcp_base._MAX_RESULT_BYTES)

    def test_structured_and_non_text_content_are_both_returned(self):
        structured = {"ok": True}
        image = SimpleNamespace(data="raw")
        result = type(
            "R", (), {"content": [image], "structured_content": structured, "is_error": False}
        )()
        self.assertEqual(
            mcp_base._parse_result(result),
            {"structuredContent": structured, "content": [image]},
        )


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

    def test_embedded_credentials_are_rejected_without_echoing_the_url(self):
        for url in (
            "https://user:s3cret-pw@host/mcp",
            "https://user@host/mcp",
        ):
            with self.subTest(url=url):
                with self.assertRaises(ValueError) as ctx:
                    mcp_base._require_secure_url(url)
                message = str(ctx.exception)
                self.assertNotIn("s3cret-pw", message)
                self.assertNotIn(url, message)
                self.assertIn("must not embed credentials", message)

    def test_credential_free_urls_still_follow_the_scheme_rule(self):
        mcp_base._require_secure_url("https://host/mcp")
        mcp_base._require_secure_url("http://127.0.0.1")


if __name__ == "__main__":
    unittest.main()
