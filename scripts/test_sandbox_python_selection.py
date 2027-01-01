"""Run the sandbox-e2e pytest install step against stub interpreters."""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

WORKFLOW = Path(__file__).resolve().parent.parent / ".github/workflows/sandbox-e2e.yml"


def install_step_script() -> str:
    step = WORKFLOW.read_text(encoding="utf-8").split("- name: Install pinned pytest\n", 1)[1]
    step = step.split("\n      - ", 1)[0]
    return textwrap.dedent(step.split("        run: |\n", 1)[1])


@unittest.skipIf(os.name == "nt" or not shutil.which("bash"), "needs a POSIX shell")
class SandboxPythonSelectionTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.log = self.root / "venv.log"

    def interpreter(self, minor: int) -> str:
        """A stub that evaluates the step's version check as Python 3.<minor>."""
        path = self.root / f"python3.{minor}"
        path.write_text(
            "#!/bin/sh\n"
            'case "$1" in\n'
            f'  -c) exec "{sys.executable}" -c '
            f"'import sys; sys.version_info = (3, {minor}, 0); exec(sys.argv[1])' \"$2\" ;;\n"
            f"  --version) echo Python 3.{minor}.0 ;;\n"
            f'  -m) echo 3.{minor} >> "{self.log}"\n'
            "      mkdir -p .venv-sandbox/bin\n"
            "      printf '#!/bin/sh\\n' > .venv-sandbox/bin/python\n"
            "      chmod +x .venv-sandbox/bin/python ;;\n"
            "esac\n",
            encoding="utf-8",
        )
        path.chmod(0o755)
        return str(path)

    def run_step(self, *candidates: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", "-e", "-c", install_step_script()],
            cwd=self.root,
            env={**os.environ, "PYTHON_CANDIDATES": " ".join(candidates)},
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_only_old_interpreters_fail_without_installing(self) -> None:
        result = self.run_step(str(self.root / "absent"), self.interpreter(9))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("::error::Sandbox E2E needs Python >= 3.10", result.stderr)
        self.assertFalse(self.log.exists())
        self.assertFalse((self.root / ".venv-sandbox").exists())

    def test_first_new_enough_interpreter_is_used(self) -> None:
        result = self.run_step(self.interpreter(9), self.interpreter(10), self.interpreter(12))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text(encoding="utf-8").split(), ["3.10"])


if __name__ == "__main__":
    unittest.main()
