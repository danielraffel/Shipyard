"""Run the sandbox-e2e pytest install step against stub interpreters."""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github/workflows/sandbox-e2e.yml"
REQUIREMENTS = ROOT / "tools/sandbox-e2e/requirements.txt"
HOSTED_OUTPUT = "${{ steps.python.outputs.python-path }}"


def step_text(name: str) -> str:
    step = WORKFLOW.read_text(encoding="utf-8").split(f"- name: {name}\n", 1)[1]
    return step.split("\n      - ", 1)[0]


def install_step_script() -> str:
    return textwrap.dedent(step_text("Install pinned pytest").split("        run: |\n", 1)[1])


class SandboxPytestContractTests(unittest.TestCase):
    def requirements(self) -> list[str]:
        text = REQUIREMENTS.read_text(encoding="utf-8").replace("\\\n", " ")
        return [line for line in text.splitlines() if line and not line.startswith("#")]

    def test_pytest_pin_is_past_the_tmpdir_advisory(self) -> None:
        pins = [m for line in self.requirements()
                if (m := re.match(r"pytest==(\d+)\.(\d+)\.(\d+)\s", line))]
        self.assertEqual(len(pins), 1, "exactly one exact pytest pin")
        self.assertGreaterEqual(tuple(map(int, pins[0].groups())), (9, 0, 3))

    def test_every_requirement_is_hash_locked(self) -> None:
        for line in self.requirements():
            self.assertIn("--hash=sha256:", line)

    def test_hosted_interpreter_is_the_first_candidate(self) -> None:
        setup = step_text("Set up Python")
        self.assertIn("id: python\n", setup)
        self.assertIn("uses: actions/setup-python@", setup)
        candidates = step_text("Install pinned pytest").split("PYTHON_CANDIDATES: >-\n", 1)[1]
        self.assertEqual(candidates.split("\n", 1)[0].strip(), HOSTED_OUTPUT)

    def test_both_pytest_runs_use_the_installed_environment(self) -> None:
        self.assertIn("id: pytest\n", step_text("Install pinned pytest"))
        for name in ("Run sandbox E2E", "Run exact isolated M3 candidate and focused Sandbox"):
            step = step_text(name)
            self.assertIn("SANDBOX_PYTHON: ${{ steps.pytest.outputs.python }}\n", step)
            self.assertIn('"$SANDBOX_PYTHON" -m pytest tools/sandbox-e2e/', step)


@unittest.skipIf(os.name == "nt" or not shutil.which("bash"), "needs a POSIX shell")
class SandboxPythonSelectionTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.log = self.root / "venv.log"
        self.pip_log = self.root / "pip.log"
        self.output = self.root / "github-output"
        self.runner_temp = self.root / "runner temp"
        self.runner_temp.mkdir()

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
            # Like an implementation that clears through a symlink.
            '      if [ "$3" = --clear ]; then shift; rm -f "$3"/*; fi\n'
            '      mkdir -p "$3/bin"\n'
            f"""      printf '#!/bin/sh\\necho "$@" >> "{self.pip_log}"\\n' > "$3/bin/python"\n"""
            '      chmod +x "$3/bin/python" ;;\n'
            "esac\n",
            encoding="utf-8",
        )
        path.chmod(0o755)
        return str(path)

    def run_step(self, *candidates: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", "-e", "-c", install_step_script()],
            cwd=self.root,
            env={
                **os.environ,
                "PYTHON_CANDIDATES": " ".join(candidates),
                "RUNNER_TEMP": str(self.runner_temp),
                "GITHUB_OUTPUT": str(self.output),
            },
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_only_old_interpreters_fail_without_installing(self) -> None:
        result = self.run_step(str(self.root / "absent"), self.interpreter(9))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("::error::Sandbox E2E needs Python >= 3.10", result.stderr)
        self.assertFalse(self.log.exists())
        self.assertEqual(list(self.runner_temp.iterdir()), [])

    def test_first_new_enough_interpreter_is_used(self) -> None:
        result = self.run_step(self.interpreter(9), self.interpreter(10), self.interpreter(12))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text(encoding="utf-8").split(), ["3.10"])
        self.assertIn(
            "-m pip install --require-hashes -r tools/sandbox-e2e/requirements.txt",
            self.pip_log.read_text(encoding="utf-8"),
        )
        (venv,) = self.runner_temp.iterdir()
        self.assertEqual(
            self.output.read_text(encoding="utf-8"), f"python={venv}/bin/python\n"
        )

    def test_checkout_symlink_target_is_left_untouched(self) -> None:
        target = self.root / "elsewhere"
        target.mkdir()
        (target / "keep").write_text("keep", encoding="utf-8")
        (self.root / ".venv-sandbox").symlink_to(target)
        result = self.run_step(self.interpreter(12))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([p.name for p in target.iterdir()], ["keep"])
        self.assertEqual((target / "keep").read_text(encoding="utf-8"), "keep")


if __name__ == "__main__":
    unittest.main()
