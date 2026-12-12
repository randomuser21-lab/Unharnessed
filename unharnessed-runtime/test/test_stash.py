from __future__ import annotations

import unittest
from unittest import mock

from rlm import stash


def _host(reply):
    return mock.patch("rlm.host_request", new=mock.AsyncMock(return_value=reply))


class StashTest(unittest.IsolatedAsyncioTestCase):
    async def test_put_returns_the_tombstone(self):
        with _host({"placeholder": "[stashed]"}) as host:
            self.assertEqual(await stash.put("b1", "content"), "[stashed]")
        host.assert_awaited_once_with("scratchpad.put", {"key": "b1", "content": "content"})

    async def test_put_refuses_a_malformed_reply(self):
        for reply in ({}, {"placeholder": 3}, None):
            with self.subTest(reply=reply), _host(reply):
                with self.assertRaises(RuntimeError) as caught:
                    await stash.put("b1", "content")
                self.assertIn("scratchpad.put", str(caught.exception))

    async def test_get_round_trip_and_missing_key(self):
        with _host({"found": True, "content": "bytes"}):
            self.assertEqual(await stash.get("b1"), "bytes")
        with _host({"found": False}):
            with self.assertRaises(KeyError):
                await stash.get("b1")

    async def test_get_refuses_a_malformed_reply(self):
        for reply in ({}, {"found": "yes"}, {"found": True}, None):
            with self.subTest(reply=reply), _host(reply):
                with self.assertRaises(RuntimeError) as caught:
                    await stash.get("b1")
                self.assertIn("scratchpad.get", str(caught.exception))

    async def test_find_returns_hits(self):
        hits = [{"key": "b1", "chars": 3, "snippet": "abc"}]
        with _host({"hits": hits}) as host:
            self.assertEqual(await stash.find("abc"), hits)
        host.assert_awaited_once_with("scratchpad.find", {"query": "abc"})

    async def test_find_refuses_a_malformed_reply(self):
        for reply in ({}, {"hits": "nope"}, {"hits": [1]}, None):
            with self.subTest(reply=reply), _host(reply):
                with self.assertRaises(RuntimeError) as caught:
                    await stash.find("abc")
                self.assertIn("scratchpad.find", str(caught.exception))

    async def test_lone_surrogates_are_refused_before_the_bridge(self):
        host = mock.AsyncMock()
        with mock.patch("rlm.host_request", new=host):
            with self.assertRaises(ValueError):
                await stash.put("b\ud800", "content")
            with self.assertRaises(ValueError):
                await stash.put("b1", "content\ud800")
            with self.assertRaises(ValueError):
                await stash.get("b\ud800")
            with self.assertRaises(ValueError):
                await stash.find("que\udfff")
        host.assert_not_awaited()

    async def test_arguments_are_checked(self):
        with self.assertRaises(TypeError):
            await stash.put("", "x")
        with self.assertRaises(TypeError):
            await stash.put("k", b"x")
        with self.assertRaises(TypeError):
            await stash.find(3)


if __name__ == "__main__":
    unittest.main()
