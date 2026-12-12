from __future__ import annotations

try:  # the checkout's src/ must win over any installed rlm
    from . import _bootstrap  # noqa: F401
except ImportError:  # run as a plain script
    import _bootstrap  # noqa: F401

import asyncio
import hashlib
import json
import os
import sys
import traceback
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from mcp import MCPError
from mcp.types import CONNECTION_CLOSED, CallToolResult, TextContent
from rlm import McpToolError, mcp
from rlm.mcp import _parse_result


_STDIO_FIXTURE = r"""import asyncio, json, os, sys
if pid_file := os.environ.get("FIXTURE_PID_FILE"):
    open(pid_file, "w").write(str(os.getpid()))
async def main():
    while line := await asyncio.get_running_loop().run_in_executor(None, sys.stdin.readline):
        request = json.loads(line)
        if request.get("id") is None:
            continue
        method = request.get("method")
        if method == "initialize":
            result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": "fixture/raw.tool", "description": "fixture", "inputSchema": {"type": "object"}}]}
        else:
            params = request["params"]
            result = {"content": [{"type": "text", "text": json.dumps({"args": sys.argv[1:], "cwd": os.getcwd(), "env": os.environ.get("FIXTURE_ENV"), "ambient": os.environ.get("UNRELATED"), "arguments": params.get("arguments", {})})}]}
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
asyncio.run(main())
"""

_FAILING_STDIO_FIXTURE = r"""import os, sys
from pathlib import Path
Path(sys.argv[1]).write_text(str(os.getpid()))
secret = os.environ["FIXTURE_SECRET"]
print("\x1b[31mImportError:\x00 broken " + secret + "\x1b[0m", file=sys.stderr, flush=True)
for index in range(300):
    print(f"oversized diagnostic line {index:04d} " + "x" * 100, file=sys.stderr)
print("sentinel tail " + secret, file=sys.stderr, flush=True)
raise ImportError("fixture startup crash")
"""


_HTTP_FIXTURE = """from mcp.server.mcpserver import MCPServer
server = MCPServer("fixture")
@server.tool(name="http/raw.tool")
def echo(value: str) -> dict[str, str]:
    return {"value": value}
server.run(transport="streamable-http", host="127.0.0.1", port=int(__import__("sys").argv[1]))
"""


def run(coro):
    return asyncio.run(coro)


class FakeStack:
    def __init__(self):
        self.closed = 0
        self.entered = []

    async def aclose(self):
        self.closed += 1

    async def enter_async_context(self, cm):
        result = await cm.__aenter__()
        self.entered.append(cm)
        return result


class FakeSession:
    def __init__(self, tools=None, result=None):
        self.tools = tools or []
        self.result = result
        self.calls = []

    async def list_tools(self):
        return SimpleNamespace(tools=self.tools)

    async def call_tool(self, name, arguments):
        self.calls.append((name, arguments))
        return self.result


class McpRegistryTest(unittest.TestCase):
    def setUp(self):
        mcp._registry = mcp._Registry()

    def generation(self, config, tools):
        generation = mcp._Generation("svc", config)
        generation.stack = FakeStack()
        generation.session = FakeSession(tools)
        run(generation.discover())
        return generation

    def test_schema_alias_and_exact_names(self):
        schema = {"type": "object", "properties": {"x": {"const": 1}}}
        tool = SimpleNamespace(name="raw.tool/name", description="raw", input_schema=schema)
        generation = self.generation({"type": "http"}, [tool])
        self.assertEqual(generation.tools["raw.tool/name"]["inputSchema"], schema)

    def test_sdk_result_aliases_preserve_structured_output_and_errors(self):
        structured = CallToolResult(content=[], structuredContent={})
        self.assertEqual(_parse_result(structured), {})

        failed = CallToolResult(content=[TextContent(type="text", text="redacted failure")], isError=True)
        with self.assertRaisesRegex(McpToolError, "redacted failure"):
            _parse_result(failed)

    def test_enabled_then_disabled_filters_listing_and_dispatch(self):
        tools = [SimpleNamespace(name=name, description="", input_schema={}) for name in ("yes", "denied", "other")]
        generation = self.generation(
            {"type": "http", "enabledTools": ["yes", "denied"], "disabledTools": ["denied"]}, tools
        )
        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                self.assertEqual([tool["name"] for tool in await mcp.list_tools("svc")], ["yes"])
                with self.assertRaises(PermissionError):
                    await mcp.call_tool("svc", "denied")

        run(scenario())

    def test_reuses_generation_and_closes_before_replacement(self):
        configs = [{"type": "http", "url": "a"}, {"type": "http", "url": "a"}, {"type": "http", "url": "b"}]
        opened = []

        async def config(_server):
            return configs.pop(0)

        async def open_generation(generation):
            opened.append(generation)
            generation.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                first = await mcp._registry.get("svc")
                self.assertIs(await mcp._registry.get("svc"), first)
                second = await mcp._registry.get("svc")
            return first, second

        first, second = run(scenario())
        self.assertTrue(first.closed)
        self.assertIs(second, opened[-1])

    def test_config_failure_preserves_cached_generation(self):
        generation = self.generation({"type": "http", "url": "a"}, [])
        mcp._registry._generations["svc"] = generation

        async def unavailable(_server):
            raise RuntimeError("host request timed out")

        async def scenario():
            with mock.patch.object(mcp, "_config", unavailable):
                with self.assertRaises(RuntimeError):
                    await mcp._registry.get("svc")

        run(scenario())
        self.assertFalse(generation.closed)
        self.assertIs(mcp._registry._generations["svc"], generation)

    def test_removed_server_config_closes_cached_generation(self):
        # A server deleted from settings must not keep its subprocess/session
        # open until shutdown: the KeyError path closes the cached generation.
        generation = self.generation({"type": "http", "url": "a"}, [])
        mcp._registry._generations["svc"] = generation

        async def undeclared(_server):
            raise KeyError("MCP server 'svc' is not declared in user settings")

        async def scenario():
            with mock.patch.object(mcp, "_config", undeclared):
                with self.assertRaises(KeyError):
                    await mcp._registry.get("svc")

        run(scenario())
        self.assertTrue(generation.closed)
        self.assertNotIn("svc", mcp._registry._generations)

    def test_disabled_server_config_closes_cached_generation(self):
        # A server switched off in settings is a deterministic failure: its
        # cached generation must be closed, not kept until shutdown.
        generation = self.generation({"type": "http", "url": "a"}, [])
        mcp._registry._generations["svc"] = generation

        async def host_request(_method, _payload):
            return {"type": "http", "url": "https://example.test/mcp", "enabled": False}

        async def scenario():
            with mock.patch.object(mcp, "host_request", host_request):
                with self.assertRaises(mcp._McpServerDisabled):
                    await mcp._registry.get("svc")

        run(scenario())
        self.assertTrue(generation.closed)
        self.assertNotIn("svc", mcp._registry._generations)

    def test_credentials_unavailable_config_closes_cached_generation(self):
        # No stored credential exists to fall back on: an unset bearer env var
        # is deterministic, so the cached generation is closed too.
        generation = self.generation({"type": "http", "url": "a"}, [])
        mcp._registry._generations["svc"] = generation

        async def host_request(_method, _payload):
            return {"type": "http", "url": "https://example.test/mcp", "bearerTokenEnvVar": "SVC_TOKEN"}

        async def scenario():
            with mock.patch.dict(os.environ, {"SVC_TOKEN": ""}, clear=False), mock.patch.object(
                mcp, "host_request", host_request
            ):
                with self.assertRaises(mcp.McpCredentialsUnavailable):
                    await mcp._registry.get("svc")

        run(scenario())
        self.assertTrue(generation.closed)
        self.assertNotIn("svc", mcp._registry._generations)

    def test_config_failure_does_not_chain_the_bridge_exception(self):
        async def host_request(_method, _payload):
            raise RuntimeError("bridge: Authorization: Bearer tok-123-secret")

        with mock.patch.object(mcp, "host_request", host_request):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp._config("svc"))
        error = caught.exception
        self.assertIsNone(error.__cause__)
        self.assertIsNone(error.__context__)
        formatted = "".join(traceback.format_exception(type(error), error, error.__traceback__))
        self.assertNotIn("tok-123-secret", formatted)

    def test_startup_failure_cleanup_and_server_isolation(self):
        async def config(server):
            return {"type": "http", "url": server}

        async def open_generation(generation):
            if generation.server == "bad":
                await generation.close()
                raise RuntimeError("failed")
            generation.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                with self.assertRaises(RuntimeError):
                    await mcp._registry.get("bad")
                self.assertEqual((await mcp._registry.get("good")).server, "good")

        run(scenario())

    def test_call_timeout_cancels_request(self):
        cancelled = False

        class Slow(FakeSession):
            async def call_tool(self, name, arguments):
                nonlocal cancelled
                try:
                    await asyncio.sleep(10)
                except asyncio.CancelledError:
                    cancelled = True
                    raise

        tool = SimpleNamespace(name="slow", description="", input_schema={})
        generation = self.generation({"type": "http", "callTimeoutMs": 10}, [tool])
        generation.session = Slow([tool])
        with self.assertRaises(TimeoutError):
            run(generation.call("slow", {}))
        self.assertTrue(cancelled)

    def test_cross_loop_dispatch_does_not_impose_a_second_deadline(self):
        loop = asyncio.new_event_loop()
        thread = threading.Thread(target=loop.run_forever)
        thread.start()
        try:
            mcp._registry._owner_loop = loop
            observed_timeout = object()
            real_wait = asyncio.wait

            async def operation():
                await asyncio.sleep(0.01)
                return "done"

            async def capture_wait(*args, **kwargs):
                nonlocal observed_timeout
                observed_timeout = kwargs.get("timeout")
                return await real_wait(*args, **kwargs)

            with mock.patch.object(mcp.asyncio, "wait", capture_wait):
                self.assertEqual(run(mcp._dispatch(operation)), "done")
            self.assertIsNone(observed_timeout)
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join()
            loop.close()

    def test_dispatch_preserves_a_timeout_raised_by_the_operation(self):
        loop = asyncio.new_event_loop()
        thread = threading.Thread(target=loop.run_forever)
        thread.start()
        try:
            mcp._registry._owner_loop = loop

            async def operation():
                raise TimeoutError("inside the operation")

            with self.assertRaisesRegex(TimeoutError, "inside the operation"):
                run(mcp._dispatch(operation))
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join()
            loop.close()

    def test_owner_rebinds_when_its_loop_is_closed(self):
        registry = mcp._Registry()
        dead = asyncio.new_event_loop()
        registry._owner_loop = dead
        dead.close()

        async def scenario():
            return registry.bind_owner(), asyncio.get_running_loop()

        owner, running = run(scenario())
        self.assertIs(owner, running)

    def test_host_inventory_runs_on_the_owner_loop(self):
        loop = asyncio.new_event_loop()
        thread = threading.Thread(target=loop.run_forever)
        thread.start()
        try:
            mcp._registry._owner_loop = loop
            seen = []

            async def host_request(request_type, payload):
                seen.append(asyncio.get_running_loop())
                return {"connections": []}

            with mock.patch.object(mcp, "host_request", host_request):
                self.assertEqual(run(mcp.list_connections()), [])
            self.assertEqual(seen, [loop])
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join()
            loop.close()

    def test_open_cancellation_after_ready_closes_lifecycle(self):
        generation = mcp._Generation("svc", {"type": "http"})

        async def lifecycle(ready):
            ready.set_result(None)
            asyncio.current_task().get_loop().call_soon(opening.cancel)
            try:
                await generation._close_requested.wait()
            finally:
                generation.closed = True

        async def scenario():
            nonlocal opening
            with mock.patch.object(generation, "_run_lifecycle", lifecycle):
                opening = asyncio.create_task(generation.open())
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(opening, 0.1)
            self.assertTrue(generation.closed)
            self.assertTrue(generation._close_requested.is_set())

        opening = None
        run(scenario())

    def test_open_reaps_lifecycle_across_repeated_cancellation(self):
        # A second interrupt during open()'s cancellation cleanup must not
        # orphan the lifecycle task. An orphan keeps running its finally (anyio
        # aclose, the stderr drain) on the only loop thread and contaminates
        # every later cell (the KeyboardInterrupt storm).
        generation = mcp._Generation("svc", {"type": "stdio"})
        started = asyncio.Event()
        cleaning = asyncio.Event()
        release = asyncio.Event()
        state = {"done": False}

        async def lifecycle(ready):
            try:
                started.set()
                await asyncio.Event().wait()  # startup never completes
            finally:
                cleaning.set()
                await release.wait()  # slow cleanup, held open by the test
                state["done"] = True

        async def scenario():
            with mock.patch.object(generation, "_run_lifecycle", lifecycle):
                opening = asyncio.create_task(generation.open())
                await started.wait()
                opening.cancel()  # first interrupt
                await cleaning.wait()  # the lifecycle is now inside its cleanup
                opening.cancel()  # second interrupt, guaranteed to land there
                release.set()
                with self.assertRaises(asyncio.CancelledError):
                    await opening
            # The lifecycle is fully reaped before open() propagated, so no
            # background task is left running on the loop.
            self.assertTrue(generation._lifecycle.done())
            self.assertTrue(state["done"])

        run(scenario())

    def test_stdio_env_is_scrubbed_and_tagged(self):
        with mock.patch.dict(os.environ, {"PATH": "/bin", "SECRET": "value", "UNRELATED": "no"}, clear=True):
            env = mcp._stdio_env({"env": {"TOKEN": {"env": "SECRET"}}})
        self.assertEqual(env, {"PATH": "/bin", "TOKEN": "value"})
        self.assertNotIn("UNRELATED", env)

    def test_stdio_env_missing_source_is_rejected(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaisesRegex(ValueError, "unavailable"):
                mcp._stdio_env({"env": {"TOKEN": {"env": "MISSING_SOURCE"}}})

    def test_configured_stdio_values_are_only_configured_entries(self):
        config = {"env": {"TOKEN": {"env": "SOURCE"}, "LITERAL": "value"}}
        env = {"PATH": "/bin", "TOKEN": "resolved"}
        self.assertEqual(mcp._configured_stdio_values(config, env), ("resolved",))

    def test_acp_headers_never_consult_or_override_host_oauth(self):
        config = {
            "type": "http",
            "url": "https://task.example/mcp",
            "headers": {"Authorization": "Bearer task-token"},
            "credentialSource": "acp",
        }
        headers = run(mcp._headers("linear", config))
        self.assertEqual(headers, {"Authorization": "Bearer task-token"})

    def test_acp_config_skips_oauth_identity_and_refresh(self):
        async def host_request(_method, _payload):
            return {
                "type": "http",
                "url": "https://task.example/mcp",
                "headers": {"Authorization": "Bearer task-token"},
                "credentialSource": "acp",
            }

        with mock.patch.object(mcp, "host_request", host_request), mock.patch.object(
            mcp, "_auth_identity", side_effect=AssertionError("ACP must not resolve host credentials")
        ):
            config = run(mcp._config("linear"))
        self.assertNotIn("_authIdentity", config)

    def test_acp_stdio_env_uses_literal_values_without_ambient_secrets(self):
        with mock.patch.dict(os.environ, {"PATH": "/bin", "UNRELATED": "ambient-secret"}, clear=True):
            env = mcp._stdio_env({"credentialSource": "acp", "env": {"TOKEN": "task-secret"}})
        self.assertEqual(env, {"PATH": "/bin", "TOKEN": "task-secret"})

    def test_oauth_without_bearer_env_is_unavailable(self):
        # MCP OAuth was removed and auth.json is ignored: an `oauth: true`
        # server with no bearer env var must fail honestly, never fall back to
        # a stored credential.
        config = {"oauth": True, "url": "https://srv.example/mcp"}
        with self.assertRaises(mcp.McpCredentialsUnavailable) as caught:
            asyncio.run(mcp._headers("remote", config))
        self.assertIn("OAuth", str(caught.exception))
        self.assertIn("unharnessed mcp add", str(caught.exception))
        with self.assertRaises(mcp.McpCredentialsUnavailable) as caught:
            mcp._auth_identity("remote", config)
        self.assertIn("OAuth", str(caught.exception))
        self.assertIn("unharnessed mcp add", str(caught.exception))

    def test_auth_json_is_ignored_by_the_kernel(self):
        # The stored-credential store and the MCP OAuth flow are gone: a valid
        # auth.json entry must never satisfy a server's credentials.
        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "auth.json").write_text(
                json.dumps({"remote": {"access_token": "stored-secret", "expires_at": 9999999999}})
            )
            config = {"url": "https://srv.example/mcp", "oauth": True}
            with mock.patch.dict(
                os.environ, {"UNHARNESSED_CODING_AGENT_DIR": tmp}, clear=False
            ):
                with self.assertRaises(mcp.McpCredentialsUnavailable):
                    asyncio.run(mcp._headers("remote", config))

    def test_bearer_env_feeds_headers_and_identity(self):
        # One shared bearer resolution: the header token and the auth identity
        # are the same environment value.
        config = {"url": "https://srv.example/mcp", "bearerTokenEnvVar": "SVC_TOKEN"}
        with mock.patch.dict(os.environ, {"SVC_TOKEN": "tok-abc"}, clear=False):
            headers = asyncio.run(mcp._headers("remote", config))
            identity = mcp._auth_identity("remote", config)
        self.assertEqual(headers["Authorization"], "Bearer tok-abc")
        self.assertEqual(identity, hashlib.sha256(b"tok-abc").hexdigest())

    def test_empty_bearer_env_name_has_no_bearer(self):
        # An empty env name counts as not configured: no bearer and no OAuth
        # fallback (the stored-credential path is gone).
        config = {"url": "https://srv.example/mcp", "bearerTokenEnvVar": ""}
        headers = asyncio.run(mcp._headers("remote", config))
        identity = mcp._auth_identity("remote", config)
        self.assertNotIn("Authorization", headers)
        self.assertEqual(identity, "anonymous")

    def test_credentials_unavailable_message_names_the_bearer_env(self):
        config = {"url": "https://srv.example/mcp", "bearerTokenEnvVar": "SVC_TOKEN"}
        with mock.patch.dict(os.environ, {"SVC_TOKEN": ""}, clear=False):
            with self.assertRaises(mcp.McpCredentialsUnavailable) as caught:
                asyncio.run(mcp._headers("remote", config))
        self.assertIn("SVC_TOKEN", str(caught.exception))
        self.assertNotIn("do not ask them to set environment variables", str(caught.exception))

    def test_diagnostics_do_not_contain_headers_or_env_secrets(self):
        async def host_request(*_args):
            raise RuntimeError("bridge failed")

        with mock.patch.object(mcp, "host_request", host_request):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.call_tool("svc", "tool", {"secret": "do-not-print"}))
        self.assertNotIn("do-not-print", str(caught.exception))

    def test_startup_cancellation_is_not_wrapped(self):
        generation = mcp._Generation("svc", {"type": "stdio"})
        generation._stderr = mock.Mock()

        class CancelledSession:
            async def initialize(self):
                raise asyncio.CancelledError()

        async def open_transport():
            return object(), object()

        class SessionContext:
            async def __aenter__(self):
                return CancelledSession()

            async def __aexit__(self, *_args):
                return False

        async def scenario():
            with mock.patch.object(generation, "_open_transport", open_transport), mock.patch(
                "mcp.ClientSession", return_value=SessionContext()
            ):
                with self.assertRaises(asyncio.CancelledError):
                    await generation.open()

        run(scenario())

    def test_startup_cleanup_does_not_consume_handshake_deadline(self):
        generation = mcp._Generation("svc", {"type": "stdio", "startupTimeoutMs": 10})
        generation._stderr = mock.Mock()
        generation._stderr.tail.return_value = "ImportError: useful detail"

        class FailedSession:
            async def initialize(self):
                raise RuntimeError("Connection closed")

        async def open_transport():
            return object(), object()

        class SessionContext:
            async def __aenter__(self):
                return FailedSession()

            async def __aexit__(self, *_args):
                return False

        class SlowCleanupContext(SessionContext):
            async def __aexit__(self, *_args):
                # The real teardown path (stack.aclose) is slow - longer than
                # the 10ms handshake deadline. It must not eat that deadline.
                await asyncio.sleep(0.03)
                return False

        async def scenario():
            with mock.patch.object(generation, "_open_transport", open_transport), mock.patch(
                "mcp.ClientSession", return_value=SlowCleanupContext()
            ):
                with self.assertRaisesRegex(mcp.McpStartupError, "useful detail"):
                    await generation.open()

        run(scenario())

    def test_short_secret_omits_all_child_details(self):
        generation = mcp._Generation("svc", {"type": "stdio"})
        generation._stderr = mock.Mock()
        generation._stderr_disclosable = False
        error = generation._startup_error(RuntimeError("message contains xy"))
        self.assertNotIn("xy", str(error))
        self.assertNotIn("message contains", str(error))
        generation._stderr.tail.assert_not_called()

    def test_startup_exception_group_is_sanitized_with_stderr(self):
        # ExceptionGroups used to escape _startup_error entirely; they now get
        # the same redaction and stderr tail as any other startup failure.
        generation = mcp._Generation("svc", {"type": "stdio"})
        generation._stderr = mock.Mock()
        generation._stderr.tail.return_value = "tail detail"
        generation._stderr_secrets = ("super-secret-value",)

        class GroupedSession:
            async def initialize(self):
                raise ExceptionGroup("boom", [RuntimeError("inner super-secret-value")])

        async def open_transport():
            return object(), object()

        class SessionContext:
            async def __aenter__(self):
                return GroupedSession()

            async def __aexit__(self, *_args):
                return False

        async def scenario():
            with mock.patch.object(generation, "_open_transport", open_transport), mock.patch(
                "mcp.ClientSession", return_value=SessionContext()
            ):
                with self.assertRaises(mcp.McpStartupError) as caught:
                    await generation.open()
            return str(caught.exception)

        message = run(scenario())
        self.assertIn("tail detail", message)
        self.assertIn("RuntimeError: inner", message)
        self.assertNotIn("super-secret-value", message)

    def test_http_startup_failure_is_sanitized_and_has_no_stderr_tail(self):
        config = {
            "type": "http",
            "url": "https://example.test/mcp",
            "bearerTokenEnvVar": "SVC_TOKEN",
        }
        generation = mcp._Generation("svc", config)

        async def failing_transport(*args, **kwargs):
            raise RuntimeError(
                "connect to https://example.test/mcp with Bearer tok-http-secret failed"
            )

        async def scenario():
            with mock.patch.dict(os.environ, {"SVC_TOKEN": "tok-http-secret"}), mock.patch.object(
                mcp, "_open_http_transport", failing_transport
            ):
                with self.assertRaises(mcp.McpStartupError) as caught:
                    await generation.open()
            return str(caught.exception)

        message = run(scenario())
        self.assertIn("MCP HTTP server failed during startup", message)
        self.assertNotIn("tok-http-secret", message)
        self.assertNotIn("example.test", message)
        self.assertNotIn("Stderr tail", message)

    def test_cancelled_close_can_be_retried(self):
        generation = mcp._Generation("svc", {"type": "http"})
        release = asyncio.Event()

        async def lifecycle(ready):
            ready.set_result(None)
            await generation._close_requested.wait()
            await release.wait()
            await generation.stack.aclose()
            generation.closed = True

        async def scenario():
            ready = asyncio.get_running_loop().create_future()
            generation._lifecycle = asyncio.create_task(lifecycle(ready))
            await ready
            closing = asyncio.create_task(generation.close())
            await asyncio.sleep(0)
            closing.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await closing
            self.assertFalse(generation.closed)
            release.set()
            await generation.close()

        run(scenario())
        self.assertTrue(generation.closed)

    def test_close_is_idempotent(self):
        generation = self.generation({"type": "http"}, [])
        run(generation.close())
        run(generation.close())
        self.assertEqual(generation.stack.closed, 1)

    def test_real_stdio_argv_cwd_env_and_raw_tool(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            fixture.write_text(_STDIO_FIXTURE)
            output = self._run_real_stdio(fixture)
        self.assertEqual(output["args"], ["literal value", "$NO_SHELL"])
        self.assertEqual(Path(output["cwd"]).resolve(), fixture.parent.resolve())
        self.assertEqual(output["env"], "resolved")
        self.assertEqual(output["arguments"], {"x": 1})

    def _run_real_stdio(self, fixture):
        config = {
            "type": "stdio",
            "command": sys.executable,
            "args": [str(fixture), "literal value", "$NO_SHELL"],
            "cwd": str(fixture.parent),
            "env": {"FIXTURE_ENV": {"env": "SOURCE_VALUE"}},
        }

        async def scenario():
            with mock.patch.dict(os.environ, {"SOURCE_VALUE": "resolved"}, clear=False):
                generation = mcp._Generation("svc", config)
                await generation.open()
                try:
                    result = await generation.call("fixture/raw.tool", {"x": 1})
                finally:
                    await generation.close()
            return json.loads(result)

        return run(scenario())

    def test_real_acp_stdio_preserves_cwd_and_exact_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            fixture.write_text(_STDIO_FIXTURE)
            config = {
                "type": "stdio",
                "command": sys.executable,
                "args": [str(fixture), "task"],
                "cwd": str(fixture.parent),
                "env": {"FIXTURE_ENV": "task-secret"},
                "credentialSource": "acp",
            }

            async def scenario():
                with mock.patch.dict(os.environ, {"UNRELATED": "ambient-secret"}, clear=False):
                    generation = mcp._Generation("task-tools", config)
                    await generation.open()
                    try:
                        result = await generation.call("fixture/raw.tool", {})
                    finally:
                        await generation.close()
                return json.loads(result)

            output = run(scenario())
        self.assertEqual(Path(output["cwd"]).resolve(), fixture.parent.resolve())
        self.assertEqual(output["env"], "task-secret")
        self.assertIsNone(output["ambient"])

    def test_real_stdio_startup_diagnostic_is_safe_bounded_and_reaped(self):
        secret = "stdio-secret-SENTINEL"
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "failing_stdio_server.py"
            pid_file = Path(tmp) / "child.pid"
            fixture.write_text(_FAILING_STDIO_FIXTURE)
            config = {
                "type": "stdio",
                "command": sys.executable,
                "args": [str(fixture), str(pid_file)],
                "cwd": tmp,
                "env": {"FIXTURE_SECRET": {"env": "SOURCE_SECRET"}},
            }

            async def scenario():
                with mock.patch.dict(os.environ, {"SOURCE_SECRET": secret}, clear=False):
                    generation = mcp._Generation("svc", config)
                    with self.assertRaises(mcp.McpStartupError) as caught:
                        await generation.open()
                    self.assertTrue(generation.closed)
                    self.assertEqual(generation.tools, {})
                    return str(caught.exception)

            diagnostic = run(scenario())
            pid = int(pid_file.read_text())

        self.assertIn("MCP stdio server failed during startup", diagnostic)
        self.assertIn("MCPError: Connection closed", diagnostic)
        self.assertIn("sentinel tail [REDACTED]", diagnostic)
        self.assertNotIn(secret, diagnostic)
        self.assertNotIn("\x1b", diagnostic)
        self.assertNotIn("\x00", diagnostic)
        self.assertLessEqual(len(diagnostic.encode()), mcp._STDERR_BYTE_LIMIT + 1200)
        self.assertLessEqual(len(diagnostic.splitlines()), mcp._STDERR_LINE_LIMIT + 1)
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_successful_stdio_discards_startup_stderr(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "stdio_server.py"
            fixture.write_text(
                _STDIO_FIXTURE.replace(
                    "async def main():",
                    "print('startup note', file=sys.stderr, flush=True)\nasync def main():",
                )
            )
            config = {"type": "stdio", "command": sys.executable, "args": [str(fixture)]}

            async def scenario():
                generation = mcp._Generation("svc", config)
                await generation.open()
                self.assertIsNotNone(generation._stderr)
                self.assertEqual(generation._stderr.tail(()), "")
                await generation.close()

            run(scenario())

    def test_real_anonymous_streamable_http(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        fixture = Path(tmp.name) / "http_server.py"
        fixture.write_text(_HTTP_FIXTURE)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        process = subprocess.Popen(
            [sys.executable, str(fixture), str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        try:
            deadline = time.time() + 10
            while time.time() < deadline:
                with socket.socket() as probe:
                    if probe.connect_ex(("127.0.0.1", port)) == 0:
                        break
                time.sleep(0.05)
            else:
                self.fail("HTTP MCP fixture did not start")

            async def scenario():
                generation = mcp._Generation("svc", {"type": "http", "url": f"http://127.0.0.1:{port}/mcp"})
                await generation.open()
                try:
                    tools = list(generation.tools)
                    result = await generation.call("http/raw.tool", {"value": "ok"})
                finally:
                    await generation.close()
                return tools, result

            tools, result = run(scenario())
            self.assertEqual(tools, ["http/raw.tool"])
            self.assertEqual(result, {"value": "ok"})
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)

    def test_boolean_timeout_is_rejected(self):
        with self.assertRaises(ValueError):
            mcp._seconds(True, 1)

    def test_seconds_upper_bound(self):
        ceiling = mcp._MAX_TIMEOUT_SECONDS
        self.assertEqual(mcp._seconds(ceiling * 1000, 1), ceiling)
        with self.assertRaises(ValueError):
            mcp._seconds(ceiling * 1000 + 1, 1)

    def test_sanitize_diagnostic_strips_controls_redacts_and_bounds(self):
        cleaned = mcp._sanitize_diagnostic(
            "\x1b[31mboom\x1b[0m\r\nsecond\x00 line token-abcdef", ("token-abcdef",)
        )
        self.assertNotIn("\x1b", cleaned)
        self.assertNotIn("\x00", cleaned)
        self.assertIn("[REDACTED]", cleaned)
        self.assertNotIn("token-abcdef", cleaned)
        bounded = mcp._sanitize_diagnostic("x" * 5000, (), byte_limit=100)
        self.assertLessEqual(len(bounded.encode()), 100)

    def test_sanitize_diagnostic_truncates_before_redacting(self):
        # The byte cut keeps the newest output and drops the first partial
        # line, so a cut line never survives half-redacted.
        value = "x" * 100 + "\n" + "y" * 100
        self.assertEqual(mcp._sanitize_diagnostic(value, (), byte_limit=150), "y" * 100)
        # Secrets are normalized like the text before matching (a tab in the
        # secret cannot hide it from redaction).
        cleaned = mcp._sanitize_diagnostic("boom tok-\tabc", ("tok-\tabc",))
        self.assertIn("[REDACTED]", cleaned)
        self.assertNotIn("tok-", cleaned)

    def test_stderr_tail_is_bounded_redacted_and_closable(self):
        tail = mcp._StderrTail()
        try:
            tail.write("token tok-123\n")
            deadline = time.time() + 5
            while time.time() < deadline and "tok-123" not in tail.tail(()):
                time.sleep(0.01)
            self.assertIn("[REDACTED]", tail.tail(("tok-123",)))

            # Many whole lines: the capture stays bounded and, because a
            # byte-trim keeps whole lines, it starts on a complete line.
            for _ in range(200):
                tail.write("y" * 100 + "\n")
            deadline = time.time() + 5
            while time.time() < deadline and len(tail.tail(()).encode()) < mcp._STDERR_BYTE_LIMIT:
                time.sleep(0.01)
            captured = tail.tail(())
            self.assertLessEqual(len(captured.encode()), mcp._STDERR_BYTE_LIMIT)
            self.assertTrue(captured.startswith("y" * 100))

            tail.stop_capture()
            self.assertEqual(tail.tail(()), "")
        finally:
            tail.close()
        tail.close()  # idempotent
        self.assertEqual(tail.write("after close"), len("after close"))

    def test_stderr_tail_close_does_not_wait_for_a_slow_drain(self):
        # close() must only shut the write end under the fd lock: the daemon
        # drain thread exits at EOF on its own. Joining it (even with a 1s
        # timeout) would stall teardown behind a slow reader.
        release = threading.Event()

        class SlowDrain(mcp._StderrTail):
            def _drain(self):
                release.wait(5)
                super()._drain()

        tail = SlowDrain()
        try:
            tail.write("diagnostic")
            started = time.monotonic()
            tail.close()
            elapsed = time.monotonic() - started
        finally:
            release.set()
        self.assertLess(elapsed, 0.5)
        tail.close()  # idempotent, and still immediate
        self.assertEqual(tail.write("after close"), len("after close"))

    @unittest.skipUnless(os.path.isdir("/proc/self/fd"), "needs /proc/self/fd")
    def test_stderr_tail_close_does_not_leak_fds(self):
        def pipe_fds():
            count = 0
            for fd in os.listdir("/proc/self/fd"):
                try:
                    if os.readlink(f"/proc/self/fd/{fd}").startswith("pipe:"):
                        count += 1
                except OSError:
                    pass  # the fd vanished between listdir and readlink
            return count

        baseline = pipe_fds()
        for _ in range(20):
            tail = mcp._StderrTail()
            tail.write("x")
            tail.close()
        deadline = time.time() + 5
        while time.time() < deadline and pipe_fds() > baseline:
            time.sleep(0.01)  # the daemon drains exit at EOF
        self.assertLessEqual(pipe_fds(), baseline)

    def test_shutdown_closes_servers_concurrently_with_one_deadline(self):
        started = 0
        all_started = asyncio.Event()

        class SlowGeneration:
            closed = False

            async def close(self):
                nonlocal started
                started += 1
                if started == 2:
                    all_started.set()
                await all_started.wait()
                await asyncio.sleep(10)

        async def scenario():
            registry = mcp._Registry()
            registry._generations = {"one": SlowGeneration(), "two": SlowGeneration()}
            # A budget wide enough that both closes reliably start (the events
            # prove concurrency), yet far below their 10s sleep, so the
            # deadline still fires deterministically.
            with mock.patch.object(mcp, "_SHUTDOWN_TIMEOUT", 0.5):
                with self.assertRaises(TimeoutError):
                    await registry.shutdown()
            self.assertEqual(started, 2)
            with self.assertRaises(RuntimeError):
                await registry.get("new")

        run(scenario())

    def test_close_waits_for_inflight_startup(self):
        started = asyncio.Event()
        release = asyncio.Event()

        async def config(_server):
            return {"type": "http", "url": "a"}

        async def open_generation(generation):
            started.set()
            await release.wait()
            generation.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(mcp._Generation, "open", open_generation):
                opening = asyncio.create_task(mcp._registry.get("svc"))
                await started.wait()
                closing = asyncio.create_task(mcp._registry.shutdown())
                await asyncio.sleep(0)
                self.assertFalse(closing.done())
                release.set()
                with self.assertRaises(asyncio.CancelledError):
                    await opening
                await closing
                self.assertEqual(mcp._registry._generations, {})

        run(scenario())

    def test_closing_generation_is_never_reused(self):
        generation = self.generation({"type": "http", "url": "a"}, [])
        generation.closing = True
        mcp._registry._generations["svc"] = generation

        async def config(_server):
            return {"type": "http", "url": "a"}

        async def open_generation(new):
            new.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(
                mcp._Generation, "open", open_generation
            ):
                return await mcp._registry.get("svc")

        fresh = run(scenario())
        self.assertIsNot(fresh, generation)
        self.assertTrue(generation.closed)

    def test_registry_unregisters_a_generation_before_closing_it(self):
        generation = self.generation({"type": "http", "url": "a"}, [])
        mcp._registry._generations["svc"] = generation
        closing = asyncio.Event()
        release = asyncio.Event()

        async def slow_close():
            closing.set()
            await release.wait()

        async def config(_server):
            return {"type": "http", "url": "b"}

        async def open_generation(new):
            new.session = FakeSession([])

        async def scenario():
            with mock.patch.object(mcp, "_config", config), mock.patch.object(
                mcp._Generation, "open", open_generation
            ), mock.patch.object(generation, "close", slow_close):
                pending = asyncio.create_task(mcp._registry.get("svc"))
                await closing.wait()
                # The half-closed generation is already unreachable.
                self.assertNotIn("svc", mcp._registry._generations)
                release.set()
                return await pending

        self.assertIsNot(run(scenario()), generation)

    def test_call_refuses_a_closing_generation(self):
        tool = SimpleNamespace(name="t", description="", input_schema={})
        generation = self.generation({"type": "http"}, [tool])
        generation.closing = True
        with self.assertRaises(RuntimeError):
            run(generation.call("t", {}))

    def test_close_waits_for_an_in_flight_call_before_unmounting(self):
        tool = SimpleNamespace(name="t", description="", input_schema={})
        generation = self.generation({"type": "http"}, [tool])
        order = []

        class Slow(FakeSession):
            async def call_tool(self, name, arguments):
                order.append("call-start")
                await asyncio.sleep(0.05)
                order.append("call-end")
                return CallToolResult(content=[TextContent(type="text", text="done")])

        class OrderStack(FakeStack):
            async def aclose(self):
                order.append("stack-close")
                await super().aclose()

        generation.session = Slow([tool])
        generation.stack = OrderStack()

        async def scenario():
            calling = asyncio.create_task(generation.call("t", {}))
            await asyncio.sleep(0.01)  # the call is now in flight, holding the lock
            await generation.close()
            return await calling

        self.assertEqual(run(scenario()), "done")
        self.assertEqual(order, ["call-start", "call-end", "stack-close"])

    def test_call_admitted_while_waiting_for_the_lock_is_refused_after_closing(self):
        tool = SimpleNamespace(name="t", description="", input_schema={})
        generation = self.generation({"type": "http"}, [tool])
        holding = asyncio.Event()
        release = asyncio.Event()

        async def hold():
            async with generation._call_lock:
                holding.set()
                await release.wait()

        async def scenario():
            holder = asyncio.create_task(hold())
            await holding.wait()
            pending = asyncio.create_task(generation.call("t", {}))
            await asyncio.sleep(0)  # pending is now blocked on the lock
            generation.closing = True
            release.set()
            with self.assertRaises(RuntimeError):
                await pending
            await holder

        run(scenario())

    def test_call_retries_once_on_a_dead_session(self):
        tool = SimpleNamespace(name="t", description="", input_schema={})
        dead = self.generation({"type": "http"}, [tool])
        fresh = self.generation({"type": "http"}, [tool])
        attempts = []

        class DeadSession(FakeSession):
            async def call_tool(self, name, arguments):
                attempts.append("dead")
                raise MCPError(CONNECTION_CLOSED, "Session terminated")

        dead.session = DeadSession([tool])
        fresh.session = FakeSession(
            [tool], result=CallToolResult(content=[TextContent(type="text", text="recovered")])
        )

        async def get_locked(server):
            return fresh if dead.closing else dead

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", side_effect=get_locked):
                return await mcp.call_tool("svc", "t")

        self.assertEqual(run(scenario()), "recovered")
        self.assertTrue(dead.closed)
        self.assertEqual(attempts, ["dead"])

    def test_call_does_not_retry_a_call_timeout(self):
        tool = SimpleNamespace(name="t", description="", input_schema={})
        generation = self.generation({"type": "http"}, [tool])
        attempts = []

        class Slow(FakeSession):
            async def call_tool(self, name, arguments):
                attempts.append("slow")
                raise TimeoutError("call deadline")

        generation.session = Slow([tool])

        async def get_locked(server):
            attempts.append("open")
            return generation

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", side_effect=get_locked):
                with self.assertRaisesRegex(TimeoutError, "call deadline"):
                    await mcp.call_tool("svc", "t")

        run(scenario())
        self.assertEqual(attempts, ["open", "slow"])

    def test_session_message_marks_the_generation_dead(self):
        from mcp.types import ToolListChangedNotification

        generation = mcp._Generation("svc", {"type": "http"})
        run(generation._on_session_message(ToolListChangedNotification()))
        self.assertTrue(generation.dead)
        generation = mcp._Generation("svc", {"type": "http"})
        run(generation._on_session_message(ConnectionError("transport broke")))
        self.assertTrue(generation.dead)

    def test_shutdown_is_terminal_even_when_teardown_times_out(self):
        class Hanging:
            closed = False

            async def close(self):
                await asyncio.Event().wait()

        async def scenario():
            registry = mcp._Registry()
            registry._generations = {"one": Hanging()}
            with mock.patch.object(mcp, "_SHUTDOWN_TIMEOUT", 0.05), mock.patch.object(
                mcp, "_TEARDOWN_TIMEOUT", 0.01
            ):
                with self.assertRaises(TimeoutError):
                    await registry.shutdown()
            self.assertEqual(registry._state, "shut_down")
            with self.assertRaises(RuntimeError):
                await registry.get("new")

        run(scenario())

    def test_shutdown_bounds_a_teardown_that_ignores_cancellation(self):
        # A transport whose __aexit__ swallows the teardown deadline's
        # cancellation keeps its lifecycle alive past _TEARDOWN_TIMEOUT. The
        # shutdown must still hand the loop back inside its budgets, go
        # terminal, and bound the join of the lifecycle it leaves running.
        release = asyncio.Event()
        entered = asyncio.Event()

        class LiveSession(FakeSession):
            async def initialize(self):
                return None

        class ResistantContext:
            async def __aenter__(self):
                return LiveSession([])

            async def __aexit__(self, *_args):
                entered.set()
                # Swallow every cancel (the teardown timeout, then any
                # repeated interrupt) and keep waiting until the test ends it.
                while not release.is_set():
                    try:
                        await asyncio.wait_for(release.wait(), timeout=0.05)
                    except (asyncio.CancelledError, TimeoutError):
                        continue
                return False

        class ResistantStack(FakeStack):
            async def aclose(self):
                self.closed += 1
                for context in reversed(self.entered):
                    await context.__aexit__(None, None, None)

        generation = mcp._Generation("svc", {"type": "http"})
        generation.stack = ResistantStack()

        async def open_transport():
            return object(), object()

        async def scenario():
            with mock.patch.object(generation, "_open_transport", open_transport), mock.patch(
                "mcp.ClientSession", return_value=ResistantContext()
            ):
                await generation.open()
            registry = mcp._Registry()
            registry._generations = {"svc": generation}
            # Budgets wide enough for the resistant teardown to start, far
            # below its own wait, so every bound fires deterministically.
            with mock.patch.object(mcp, "_SHUTDOWN_TIMEOUT", 0.2), mock.patch.object(
                mcp, "_TEARDOWN_TIMEOUT", 0.05
            ), mock.patch.object(mcp, "_LIFECYCLE_JOIN_TIMEOUT", 0.05):
                shutdown = asyncio.create_task(registry.shutdown())
                started = time.monotonic()
                try:
                    # Shielded: the outer bound turns a regressed (unbounded)
                    # join into a measured failure, and the shutdown task is
                    # never cancelled by it.
                    with self.assertRaises(TimeoutError):
                        await asyncio.wait_for(asyncio.shield(shutdown), 5)
                    # The bounded lifecycle join gave up instead of waiting
                    # for the resistant teardown...
                    self.assertFalse(generation._lifecycle.done())
                finally:
                    # Always let the resistant teardown yield, even on failure,
                    # so the loop is never closed with it still running.
                    release.set()
                    if not shutdown.done():
                        shutdown.cancel()
                elapsed = time.monotonic() - started
                # ...and the lifecycle completes once the teardown yields.
                await asyncio.wait_for(generation._lifecycle, 1.0)
            self.assertTrue(entered.is_set())
            self.assertEqual(registry._state, "shut_down")
            with self.assertRaises(RuntimeError):
                await registry.get("new")
            return elapsed

        elapsed = run(scenario())
        self.assertLess(elapsed, 1.0)
        self.assertTrue(generation.closed)


class PagedSession:
    """Session stand-in that answers tools/list with cursor-driven pages."""

    def __init__(self, pages):
        self.pages = pages
        self.cursors = []

    async def list_tools(self, params=None):
        self.cursors.append(None if params is None else params.cursor)
        tools, next_cursor = self.pages[len(self.cursors) - 1]
        return SimpleNamespace(tools=tools, next_cursor=next_cursor)


class McpDiscoveryInventoryTest(unittest.TestCase):
    """The host-backed inventory surface and live tool discovery."""

    def setUp(self):
        mcp._registry = mcp._Registry()

    def generation(self, config, tools):
        generation = mcp._Generation("svc", config)
        generation.stack = FakeStack()
        generation.session = FakeSession(tools)
        run(generation.discover())
        return generation

    # -- inventory pass-through --------------------------------------------

    def _patch_host(self, responses):
        async def host_request(request_type, payload):
            reply = responses[request_type]
            if isinstance(reply, Exception):
                raise reply
            return reply

        return mock.patch.object(mcp, "host_request", host_request)

    def test_list_connections_passes_through_and_scrubs_secret_keys(self):
        responses = {
            "mcp.list_connections": {
                "connections": [
                    {
                        "connectionId": "notion",
                        "label": "Notion",
                        "status": "connected",
                        "accessToken": "tok",
                        "oauth": {"clientSecret": "cs", "kind": "oauth"},
                    },
                    {"connectionId": "acme", "status": "error", "setupHint": "configure API key"},
                ]
            }
        }
        with self._patch_host(responses):
            connections = run(mcp.list_connections())
        self.assertEqual([entry["connectionId"] for entry in connections], ["notion", "acme"])
        notion = connections[0]
        self.assertEqual(notion["label"], "Notion")
        self.assertNotIn("accessToken", notion)
        self.assertEqual(notion["oauth"], {"kind": "oauth"})
        self.assertEqual(connections[1]["setupHint"], "configure API key")

    def test_list_connections_rejects_malformed_host_data(self):
        # One table: each malformed host reply must fail the whole call instead
        # of passing a broken inventory shape through to the agent.
        for reply in ({"connections": [{"label": "no-connection-id"}]}, {"connections": ["not-a-dict"]}, {"connections": "no"}, ["not", "a", "dict"]):
            with self.subTest(reply=reply):
                with self._patch_host({"mcp.list_connections": reply}):
                    with self.assertRaises(RuntimeError):
                        run(mcp.list_connections())

    def test_inventory_wraps_host_failures_without_echoing_them(self):
        with self._patch_host({"mcp.list_connections": RuntimeError("bridge is down")}):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.list_connections())
        error = caught.exception
        self.assertEqual(str(error), "MCP mcp.list_connections request failed")
        self.assertIsNone(error.__cause__)
        self.assertIsNone(error.__context__)
        formatted = "".join(traceback.format_exception(type(error), error, error.__traceback__))
        self.assertNotIn("bridge is down", formatted)

    # -- live tool discovery ------------------------------------------------

    def test_describe_tool_returns_schema_copy(self):
        schema = {"type": "object", "properties": {"query": {"type": "string"}}}
        generation = self.generation(
            {"type": "http", "enabledTools": ["search-docs"]},
            [
                SimpleNamespace(name="search-docs", description="Search docs", input_schema=schema),
                SimpleNamespace(name="delete-docs", description="Delete docs", input_schema={}),
            ],
        )
        generation.server = "notion-work"

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                described = await mcp.describe_tool("notion-work", "search-docs")
                with self.assertRaises(KeyError):
                    await mcp.describe_tool("notion-work", "missing-tool")
                with self.assertRaises(PermissionError):
                    await mcp.describe_tool("notion-work", "delete-docs")
            return described

        described = run(scenario())
        self.assertEqual(described["inputSchema"], schema)
        # Isolated copies: mutating the returned schema (nested included) must
        # never reach the cached canonical inventory.
        described["inputSchema"]["injected"] = True
        described["name"] = "mutated"
        self.assertNotIn("injected", generation.tools["search-docs"]["inputSchema"])
        self.assertEqual(generation.tools["search-docs"]["name"], "search-docs")

    def test_list_tools_returns_isolated_copies(self):
        schema = {"type": "object", "properties": {"query": {"type": "string"}}}
        generation = self.generation(
            {"type": "http"},
            [SimpleNamespace(name="search-docs", description="Search docs", input_schema=schema)],
        )
        generation.server = "notion"

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                tools = await mcp.list_tools("notion")
                tools[0]["inputSchema"]["injected"] = True
                return await mcp.list_tools("notion")

        again = run(scenario())
        self.assertNotIn("injected", again[0]["inputSchema"])
        self.assertNotIn("injected", generation.tools["search-docs"]["inputSchema"])

    def test_search_tools_scoped_connection_matches_policy_and_limit(self):
        tools = [
            SimpleNamespace(name="search-docs", description="Search workspace documents", input_schema={}),
            SimpleNamespace(name="delete-doc", description="Remove documents", input_schema={}),
        ]
        generation = self.generation({"type": "http", "enabledTools": ["search-docs"]}, tools)
        generation.server = "notion-work"

        async def scenario():
            with mock.patch.object(mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)):
                by_description = await mcp.search_tools("DOCUMENTS", connection_id="notion-work")
                no_match = await mcp.search_tools("query", connection_id="notion-work")
                limited = await mcp.search_tools("doc", connection_id="notion-work", limit=1)
            with mock.patch.object(
                mcp._registry, "_get_locked", mock.AsyncMock(side_effect=KeyError("unknown connection"))
            ):
                error = None
                try:
                    await mcp.search_tools("documents", connection_id="notion-work")
                except KeyError as exc:
                    error = exc
            return by_description, no_match, limited, error

        by_description, no_match, limited, error = run(scenario())
        self.assertEqual(
            by_description["tools"],
            [{"connectionId": "notion-work", "name": "search-docs", "description": "Search workspace documents"}],
        )
        self.assertEqual(by_description["searched"], ["notion-work"])
        self.assertEqual(by_description["unavailable"], [])
        self.assertFalse(by_description["truncated"])
        # No match is not an error, and the policy-disabled tool never matches.
        self.assertEqual(no_match["tools"], [])
        self.assertFalse(no_match["truncated"])
        # Hitting the limit on the only policy-allowed match reports truncation.
        self.assertTrue(limited["truncated"])
        # A failing connection surfaces its error instead of hiding it.
        self.assertIsNotNone(error)

    def test_search_tools_without_connection_searches_connected_only(self):
        tools = [SimpleNamespace(name="search-docs", description="Search workspace documents", input_schema={})]
        generation = self.generation({"type": "http"}, tools)
        generation.server = "a"
        broken = mcp.McpCredentialsUnavailable(
            "MCP credentials for 'b' are not available. Ask the user to add or configure"
            " the server with `unharnessed mcp add` (or in settings)."
        )

        async def get_locked(server):
            if server == "a":
                return generation
            raise broken

        responses = {
            "mcp.list_connections": {
                "connections": [
                    {"connectionId": "a", "status": "connected"},
                    {"connectionId": "b", "status": "connected"},
                    {"connectionId": "c", "status": "not_connected"},
                    {"connectionId": "d", "status": "error"},
                ]
            }
        }

        async def scenario():
            with self._patch_host(responses), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("documents")

        result = run(scenario())
        self.assertEqual(result["tools"], [
            {"connectionId": "a", "name": "search-docs", "description": "Search workspace documents"}
        ])
        self.assertEqual(result["searched"], ["a"])
        self.assertEqual([entry["connectionId"] for entry in result["unavailable"]], ["b"])
        self.assertEqual(
            result["unavailable"][0]["error"],
            "McpCredentialsUnavailable: credentials for this connection are not available; "
            "the user must connect it",
        )
        self.assertFalse(result["truncated"])

    def test_search_tools_bounds_servers_and_reports_truncation(self):
        connections = {
            "connections": [
                {"connectionId": f"svc-{index}", "status": "connected"} for index in range(10)
            ]
        }
        empty = self.generation({"type": "http"}, [])
        calls = []

        async def get_locked(server):
            calls.append(server)
            empty.server = server
            return empty

        async def scenario():
            with self._patch_host({"mcp.list_connections": connections}), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("anything")

        result = run(scenario())
        self.assertEqual(len(calls), mcp._MAX_TOOL_SEARCH_SERVERS)
        self.assertEqual(result["searched"], [f"svc-{index}" for index in range(mcp._MAX_TOOL_SEARCH_SERVERS)])
        self.assertTrue(result["truncated"])

    def test_search_tools_includes_pending_connections(self):
        # A bearer-authenticated HTTP connection stays "pending" for life: it
        # must still be searched unscoped.
        tools = [SimpleNamespace(name="search-docs", description="Search docs", input_schema={})]
        generation = self.generation({"type": "http"}, tools)
        generation.server = "http-bearer"
        responses = {
            "mcp.list_connections": {
                "connections": [
                    {"connectionId": "http-bearer", "status": "pending"},
                    {"connectionId": "offline", "status": "not_connected"},
                ]
            }
        }

        async def scenario():
            with self._patch_host(responses), mock.patch.object(
                mcp._registry, "_get_locked", mock.AsyncMock(return_value=generation)
            ):
                return await mcp.search_tools("docs")

        result = run(scenario())
        self.assertEqual(result["searched"], ["http-bearer"])
        self.assertEqual([tool["connectionId"] for tool in result["tools"]], ["http-bearer"])

    def test_search_tools_stops_opening_servers_once_the_limit_is_reached(self):
        connections = {
            "connections": [
                {"connectionId": f"svc-{index}", "status": "connected"} for index in range(5)
            ]
        }
        tools = [SimpleNamespace(name="hit", description="hit", input_schema={})]
        generation = self.generation({"type": "http"}, tools)
        calls = []

        async def get_locked(server):
            calls.append(server)
            generation.server = server
            return generation

        async def scenario():
            with self._patch_host({"mcp.list_connections": connections}), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("hit", limit=1)

        result = run(scenario())
        self.assertEqual(calls, ["svc-0"])
        self.assertEqual(result["searched"], ["svc-0"])
        self.assertEqual(len(result["tools"]), 1)
        self.assertTrue(result["truncated"])

    def test_search_tools_bounds_the_whole_loop(self):
        connections = {
            "connections": [
                {"connectionId": f"svc-{index}", "status": "connected"} for index in range(3)
            ]
        }

        async def get_locked(server):
            if server == "svc-0":
                await asyncio.Event().wait()  # never answers
            raise RuntimeError("only the first server is opened")

        async def scenario():
            with self._patch_host({"mcp.list_connections": connections}), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ), mock.patch.object(mcp, "_TOOL_SEARCH_TIMEOUT", 0.02):
                return await mcp.search_tools("anything")

        result = run(scenario())
        self.assertEqual(result["searched"], [])
        # The in-flight server and the ones never reached are all reported.
        self.assertEqual(
            [entry["connectionId"] for entry in result["unavailable"]],
            ["svc-0", "svc-1", "svc-2"],
        )
        for entry in result["unavailable"]:
            self.assertEqual(
                entry["error"], "TimeoutError: opening or querying the connection timed out"
            )
        self.assertTrue(result["truncated"])

    def test_search_unavailable_never_echoes_raw_exception_text(self):
        connections = {"connections": [{"connectionId": "leaky", "status": "connected"}]}
        raw = "Connection failed: https://user:hunter2@evil.test/mcp?api_key=abc123 Authorization: Bearer tok-123-secret"

        async def get_locked(server):
            raise RuntimeError(raw)

        async def scenario():
            with self._patch_host({"mcp.list_connections": connections}), mock.patch.object(
                mcp._registry, "_get_locked", side_effect=get_locked
            ):
                return await mcp.search_tools("documents")

        result = run(scenario())
        error = result["unavailable"][0]["error"]
        self.assertEqual(error, "RuntimeError: the connection could not be opened or searched")
        for leaked in ("hunter2", "abc123", "tok-123-secret", "evil.test", "Bearer"):
            self.assertNotIn(leaked, error)

    def test_host_inventory_failures_never_expose_the_original_exception(self):
        raw = (
            "GET https://user:hunter2@sync.test/mcp?token=tok-123-secret failed; "
            "Authorization: Bearer tok-123-secret; body password=hunter2"
        )

        async def host_request(request_type, payload):
            raise RuntimeError(raw)

        with mock.patch.object(mcp, "host_request", host_request):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.list_connections())
        error = caught.exception
        self.assertEqual(str(error), "MCP mcp.list_connections request failed")
        self.assertIsNone(error.__cause__)
        self.assertIsNone(error.__context__)
        # The full formatted chain (not just str(exc)) must stay secret-free.
        formatted = "".join(traceback.format_exception(type(error), error, error.__traceback__))
        for leaked in ("hunter2", "tok-123-secret", "sync.test", "Authorization", "Bearer", "password"):
            self.assertNotIn(leaked, formatted)

    def test_host_inventory_timeouts_report_a_fixed_message(self):
        async def hanging_host_request(request_type, payload):
            # The host never answers: the inventory's own timeout bound (the
            # behavior under test) is what settles the call.
            await asyncio.Event().wait()

        with mock.patch.object(mcp, "host_request", hanging_host_request), mock.patch.object(
            mcp, "_INVENTORY_TIMEOUT", 0.01
        ):
            with self.assertRaises(RuntimeError) as caught:
                run(mcp.list_connections())
        self.assertEqual(str(caught.exception), "MCP mcp.list_connections request timed out")

    # -- tools/list pagination ----------------------------------------------

    def test_discover_cursor_paging_is_honest(self):
        # One table covers the cursor contract: pages are followed in order, a
        # REPEATED cursor refuses instead of looping, the page cap refuses
        # instead of publishing a partial inventory, and a malformed cursor
        # is rejected — every failure leaves the tool inventory untouched.
        tools = [SimpleNamespace(name="one", description="", input_schema={})]
        with self.subTest("pages are followed in order"):
            tools_page_two = [SimpleNamespace(name="two", description="", input_schema={})]
            session = PagedSession([(tools, "cursor-2"), (tools_page_two, None)])
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            run(generation.discover())
            self.assertEqual(sorted(generation.tools), ["one", "two"])
            self.assertEqual(session.cursors, [None, "cursor-2"])
        with self.subTest("repeated cursor refuses"):
            session = PagedSession([(tools, "same")] * 4)
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            with self.assertRaisesRegex(mcp.McpDiscoveryError, "repeated"):
                run(generation.discover())
            self.assertEqual(session.cursors, [None, "same"])
            self.assertEqual(generation.tools, {})
        with self.subTest("page cap refuses instead of a partial inventory"):
            # Distinct tools per page: a repeated one would (correctly) trip
            # the duplicate-name guard before the page cap is reached.
            pages = [
                ([SimpleNamespace(name=f"tool-{index}", description="", input_schema={})], f"cursor-{index}")
                for index in range(10)
            ]
            session = PagedSession(pages)
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            with mock.patch.object(mcp, "_MAX_TOOL_PAGES", 3):
                with self.assertRaisesRegex(mcp.McpDiscoveryError, "partial"):
                    run(generation.discover())
            self.assertEqual(session.cursors, [None, "cursor-0", "cursor-1"])
            self.assertEqual(generation.tools, {})
        with self.subTest("empty cursor is opaque but legal"):
            # The spec makes cursors opaque strings: "" must be followed like
            # any other value; only a non-string is malformed.
            page_two = [SimpleNamespace(name="two", description="", input_schema={})]
            session = PagedSession([(tools, ""), (page_two, None)])
            generation = mcp._Generation("svc", {"type": "http"})
            generation.session = session
            run(generation.discover())
            self.assertEqual(sorted(generation.tools), ["one", "two"])
            self.assertEqual(session.cursors, [None, ""])
        for bad_cursor in (42, {}):
            with self.subTest(bad_cursor=bad_cursor):
                session = PagedSession([(tools, bad_cursor), (tools, None)])
                generation = mcp._Generation("svc", {"type": "http"})
                generation.session = session
                with self.assertRaisesRegex(mcp.McpDiscoveryError, "malformed"):
                    run(generation.discover())
                self.assertEqual(generation.tools, {})

    def test_discover_rejects_duplicate_tool_names_across_pages(self):
        duplicate = [SimpleNamespace(name="dup", description="", input_schema={})]
        session = PagedSession([(duplicate, "cursor-2"), (duplicate, None)])
        generation = mcp._Generation("svc", {"type": "http"})
        generation.session = session
        with self.assertRaisesRegex(mcp.McpDiscoveryError, "duplicate"):
            run(generation.discover())
        self.assertEqual(generation.tools, {})

    def test_discover_ignores_tools_without_a_usable_name(self):
        tools = [
            SimpleNamespace(name="", description="empty", input_schema={}),
            SimpleNamespace(name=None, description="none", input_schema={}),
            SimpleNamespace(name="ok", description="kept", input_schema={}),
        ]
        generation = self.generation({"type": "http"}, tools)
        self.assertEqual(list(generation.tools), ["ok"])

    def test_discover_skips_list_tools_without_the_tools_capability(self):
        class ResourcesOnly:
            server_capabilities = SimpleNamespace(tools=None, resources=object())

            async def list_tools(self):
                raise AssertionError("tools/list must not be sent to a resources-only server")

        generation = mcp._Generation("svc", {"type": "http"})
        generation.session = ResourcesOnly()
        run(generation.discover())
        self.assertEqual(generation.tools, {})

    # -- moved shared helpers ----------------------------------------------

    def test_parse_result_text_and_non_text_content(self):
        block = type("B", (), {"text": "hello"})()
        result = type("R", (), {"content": [block], "structured_content": None, "is_error": False})()
        self.assertEqual(mcp._parse_result(result), "hello")

        image = SimpleNamespace(data="raw")
        result = type("R", (), {"content": [image], "structured_content": None, "is_error": False})()
        self.assertEqual(mcp._parse_result(result), [image])

    def test_resolve_streamable_http_returns_callable(self):
        self.assertTrue(callable(mcp._resolve_streamable_http()))

    def test_open_http_builds_client_for_http_client_signature(self):
        captured = {}

        class _CM:
            async def __aenter__(self):
                return ("read", "write", None)

            async def __aexit__(self, *args):
                return False

        def transport(url, *, http_client=None):
            captured["http_client"] = http_client
            return _CM()

        generation = mcp._Generation("svc", {"type": "http", "url": "https://example.test/mcp"})
        generation.stack = FakeStack()
        with mock.patch.object(mcp, "_resolve_streamable_http", lambda: transport):
            streams = run(generation._open_http())
        self.assertIsNotNone(captured["http_client"])
        self.assertEqual(streams, ("read", "write"))


if __name__ == "__main__":
    unittest.main()
