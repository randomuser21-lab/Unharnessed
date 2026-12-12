from __future__ import annotations

import threading
import time
import types
import unittest
from unittest import mock

from rlm import variables
from rlm.variables import (
    _More,
    _bounded,
    _cap,
    _describe,
    _listed,
    describe,
    lookup,
    preview,
)


class ListedTest(unittest.TestCase):
    def test_only_names_the_agent_made_are_listed(self):
        skip = {"skipme"}
        self.assertFalse(_listed("_private", 1, skip))
        self.assertFalse(_listed("skipme", 1, skip))
        self.assertFalse(_listed(3, 1, skip))  # a non-str key
        self.assertFalse(_listed("mod", types, skip))  # an imported module
        self.assertFalse(_listed("fn", len, skip))  # a C function

        def imported():
            pass

        imported.__module__ = "os"
        self.assertFalse(_listed("imported", imported, skip))

        def made():
            pass

        made.__module__ = "__main__"
        self.assertTrue(_listed("made", made, skip))

        class Made:
            pass

        Made.__module__ = "__main__"
        self.assertTrue(_listed("Made", Made, skip))
        self.assertTrue(_listed("value", object(), skip))

        class _UnharnessedStandIn:
            pass

        self.assertFalse(_listed("skill", _UnharnessedStandIn(), skip))


class DescribeTest(unittest.TestCase):
    def test_short_string_is_a_value_and_a_long_one_is_a_size(self):
        self.assertEqual(_describe("s", "hi")["value"], "'hi'")
        row = _describe("s", "x" * 100)
        self.assertEqual((row["len"], row["unit"]), (100, "chars"))

    def test_a_list_subclass_never_runs_its_len_during_listing(self):
        class ExplodingList(list):
            def __len__(self):
                raise AssertionError("the listing ran __len__")

        row = _describe("l", ExplodingList([1, 2]))
        self.assertEqual(row["type"], "ExplodingList")
        self.assertNotIn("len", row)
        rows = describe({"l": ExplodingList([1, 2])}, set())
        self.assertEqual([r["name"] for r in rows], ["l"])

    def test_a_slow_row_returns_the_rows_already_computed(self):
        real = variables._describe

        def slow(name, value):
            if name == "b":
                time.sleep(1.0)
            return real(name, value)

        with mock.patch.object(variables, "_describe", slow), mock.patch.object(variables, "_DESCRIBE_TIMEOUT", 0.05):
            started = time.monotonic()
            rows = describe({"a": 1, "b": 2, "c": 3}, set())
            self.assertLess(time.monotonic() - started, 0.5)
        self.assertEqual([row["name"] for row in rows], ["a"])


class BoundedTest(unittest.TestCase):
    def test_budget_leaves_a_more_marker(self):
        bounded = _bounded(list(range(10)), [4], 0)
        self.assertEqual(bounded[:4], [0, 1, 2, 3])
        marker = bounded[-1]
        self.assertIsInstance(marker, _More)
        self.assertEqual(marker.count, 6)
        self.assertEqual(repr(marker), "… 6 more")

    def test_depth_limit_collapses_to_one_more(self):
        node = _bounded([[[[[1]]]]], [100], 0)
        for _ in range(4):
            node = node[0]
        self.assertIsInstance(node, _More)
        self.assertIsNone(node.count)
        self.assertEqual(repr(node), "…")

    def test_dict_overflow_is_shown_where_it_was_left_out(self):
        bounded = _bounded({"a": 1, "b": 2, "c": 3}, [2], 0)
        self.assertEqual(bounded["a"], 1)
        marker = next(key for key in bounded if isinstance(key, _More))
        self.assertEqual(marker.count, 1)


class CapTest(unittest.TestCase):
    def test_line_and_char_caps(self):
        text, truncated = _cap("\n".join(str(i) for i in range(60)))
        self.assertEqual(len(text.splitlines()), variables._PREVIEW_LINES)
        self.assertTrue(truncated)

        text, truncated = _cap("x" * (variables._PREVIEW_CHARS + 10))
        self.assertEqual(len(text), variables._PREVIEW_CHARS)
        self.assertTrue(truncated)

        self.assertEqual(_cap("short"), ("short", False))


class RunBoundedTest(unittest.TestCase):
    def setUp(self):
        with variables._ABANDONED_LOCK:
            variables._ABANDONED.clear()

    def tearDown(self):
        with variables._ABANDONED_LOCK:
            variables._ABANDONED.clear()

    def test_a_finished_worker_is_pruned_without_breaking_the_listing(self):
        finished = threading.Thread(target=lambda: None)
        finished.start()
        finished.join()
        with variables._ABANDONED_LOCK:
            variables._ABANDONED.add(finished)
        rows = describe({"a": 1}, set())
        self.assertEqual([row["name"] for row in rows], ["a"])
        self.assertNotIn(finished, variables._ABANDONED)

    def test_the_cap_counts_a_worker_that_is_still_running(self):
        caught = []

        def nested():
            try:
                variables._run_bounded("inner", 1.0, lambda: None)
            except TimeoutError as exc:
                caught.append(exc)

        with mock.patch.object(variables, "_MAX_ABANDONED", 1):
            self.assertFalse(variables._run_bounded("outer", 1.0, nested))
        self.assertEqual(len(caught), 1)


class PreviewTest(unittest.TestCase):
    def test_exact_builtins_are_bounded(self):
        result = preview("a\nb")
        self.assertEqual((result["preview"], result["style"]), ("a\nb", "text"))
        self.assertFalse(result["truncated"])

        result = preview(list(range(1000)))
        self.assertEqual(result["style"], "code")
        self.assertIn("… 600 more", result["preview"])

        result = preview(b"x" * (variables._PREVIEW_CHARS * 2))
        self.assertTrue(result["truncated"])
        self.assertLessEqual(len(result["preview"]), variables._PREVIEW_CHARS)

    def test_a_hanging_repr_gives_up(self):
        class Slow:
            def __repr__(self):
                time.sleep(1.0)
                return "late"

        with mock.patch.object(variables, "_PREVIEW_TIMEOUT", 0.05):
            started = time.monotonic()
            with self.assertRaises(TimeoutError):
                preview(Slow())
            self.assertLess(time.monotonic() - started, 0.5)

    def test_a_broken_repr_is_the_preview_error(self):
        class Broken:
            def __repr__(self):
                raise RuntimeError("boom")

        with self.assertRaises(ValueError) as caught:
            preview(Broken())
        self.assertIn("boom", str(caught.exception))


class LookupTest(unittest.TestCase):
    def test_the_missing_name_is_in_the_key_error(self):
        with self.assertRaises(KeyError) as caught:
            lookup({"kept": 1}, set(), "missing")
        self.assertIn("missing", str(caught.exception))

        with self.assertRaises(KeyError) as caught:
            lookup({"hidden": 1}, {"hidden"}, "hidden")
        self.assertIn("hidden", str(caught.exception))

        self.assertEqual(lookup({"kept": 1}, set(), "kept"), 1)


if __name__ == "__main__":
    unittest.main()
