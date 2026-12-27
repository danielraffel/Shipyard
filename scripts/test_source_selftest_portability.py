#!/usr/bin/env python3
"""Regression tests for the portability source selftest's safety checks."""

from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import source_selftest_portability as selftest


class SourceSelftestPortabilityTests(unittest.TestCase):
    def test_inline_cfg_test_module_is_exempt(self):
        with tempfile.TemporaryDirectory(dir=selftest.ROOT.parent) as directory:
            path = Path(directory) / "sample.rs"
            path.write_text(
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    const FIXTURE: &str = \"Generous-Corp/pulp\";\n"
                "}\n"
                "const RUNTIME: &str = \"Generous-Corp/pulp\";\n"
            )
            lines = selftest.inline_test_lines(path)
        self.assertIn(3, lines)
        self.assertNotIn(5, lines)

    def test_cfg_test_function_does_not_exempt_following_runtime_module(self):
        with tempfile.TemporaryDirectory(dir=selftest.ROOT.parent) as directory:
            path = Path(directory) / "sample.rs"
            path.write_text(
                "#[cfg(test)]\n"
                "fn fixture() { }\n"
                "mod runtime {\n"
                "    const RUNTIME: &str = \"Generous-Corp/pulp\";\n"
                "}\n"
            )
            lines = selftest.inline_test_lines(path)
        self.assertNotIn(4, lines)

    @patch.object(selftest.subprocess, "run")
    def test_git_diff_failure_is_not_a_pass(self, run):
        run.return_value = subprocess.CompletedProcess(
            args=["git", "diff"], returncode=128, stdout="", stderr="fatal: no origin/main"
        )
        self.assertEqual(selftest.main(), 2)


if __name__ == "__main__":
    unittest.main()
