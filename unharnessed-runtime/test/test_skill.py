from __future__ import annotations

import sys
import types
import unittest
from unittest import mock

from rlm import skill


class RunCliTest(unittest.IsolatedAsyncioTestCase):
    async def test_a_sync_result_is_printed(self):
        with mock.patch.object(skill.tyro, "cli", return_value=42), mock.patch("builtins.print") as printed:
            await skill.run_cli(lambda: 42, prog="p")
        printed.assert_called_once_with(42)

    async def test_none_prints_nothing(self):
        with mock.patch.object(skill.tyro, "cli", return_value=None), mock.patch("builtins.print") as printed:
            await skill.run_cli(lambda: None, prog="p")
        printed.assert_not_called()

    async def test_an_awaitable_result_is_awaited(self):
        async def value():
            return "done"

        def fake_cli(func, prog=None):
            return value()

        with mock.patch.object(skill.tyro, "cli", side_effect=fake_cli), mock.patch("builtins.print") as printed:
            await skill.run_cli(lambda: None, prog="p")
        printed.assert_called_once_with("done")


class CliTest(unittest.TestCase):
    def _argv(self, prog):
        return mock.patch.object(sys, "argv", [f"/usr/bin/{prog}"])

    def test_missing_skill_module_names_the_console_script(self):
        with self._argv("definitely_missing_skill_module"):
            with self.assertRaises(RuntimeError) as caught:
                skill.cli()
        self.assertIn("definitely_missing_skill_module", str(caught.exception))

    def test_a_missing_dependency_is_not_blamed_on_the_console_script(self):
        error = ImportError("No module named 'dep'", name="dep")
        with self._argv("any_skill"), mock.patch("builtins.__import__", side_effect=error):
            with self.assertRaises(ImportError) as caught:
                skill.cli()
        self.assertIs(caught.exception, error)

    def test_a_module_without_run_is_refused(self):
        module = types.ModuleType("myskill")
        with self._argv("myskill"), mock.patch.dict(sys.modules, {"myskill": module}):
            with self.assertRaises(RuntimeError) as caught:
                skill.cli()
        self.assertIn("run()", str(caught.exception))

    def test_a_skill_runs_through_the_cli(self):
        def run():
            pass

        module = types.ModuleType("myskill")
        module.run = run
        with self._argv("myskill"), mock.patch.dict(sys.modules, {"myskill": module}), mock.patch.object(
            skill.tyro, "cli", return_value=None
        ) as parsed:
            skill.cli()
        parsed.assert_called_once_with(run, prog="myskill")


if __name__ == "__main__":
    unittest.main()
