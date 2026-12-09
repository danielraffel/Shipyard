from __future__ import annotations

import importlib.util
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = pathlib.Path(__file__).parent.parent
STAMPER = ROOT / "scripts" / "ghapp_verdict_session_stamp.py"
spec = importlib.util.spec_from_file_location("stamp", STAMPER)
assert spec and spec.loader
stamp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stamp)


class IdentityStampTests(unittest.TestCase):
    def test_repair_claim_comment_gets_identity_marker(self) -> None:
        with mock.patch.dict(
            os.environ,
            {"CLAUDE_CODE_SESSION_ID": "session-1", "SHIPYARD_AGENT_ID": "agent-1"},
            clear=True,
        ):
            args = stamp.rewrite(["pr", "comment", "7", "--body", "repair-claim: lane until 2099-01-01T00:00Z"])
        body = args[-1]
        self.assertIn("<!-- shipyard-identity: agent=agent-1 session=session-1", body)
        self.assertIn("provider=claude -->", body)

    def test_stamper_failure_is_nonzero(self) -> None:
        result = subprocess.run(
            [sys.executable, str(STAMPER), "pr", "comment", "7", "--body-file", "/missing/body"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("identity stamp refused", result.stderr)
        # The refusal is also the stamper's answer, which ghapp enforces.
        self.assertTrue(result.stdout.startswith("SHIPYARD-STAMP-REFUSE\0"), result.stdout)

    def test_commit_hook_adds_identity_and_leaves_unattributed_message_alone(self) -> None:
        hook = ROOT / ".githooks" / "prepare-commit-msg"
        with tempfile.TemporaryDirectory() as directory:
            message = pathlib.Path(directory) / "message"
            message.write_text("Subject\n\nCo-Authored-By: Codex <noreply@openai.com>\n")
            env = os.environ.copy()
            for name in ("SHIPYARD_STAMP_SESSION_ID", "CLAUDE_CODE_SESSION_ID",
                         "CODEX_COMPANION_SESSION_ID", "CODEX_THREAD_ID", "CODEX_SESSION_ID",
                         "SHIPYARD_AGENT_ID", "SHIPYARD_PROVIDER"):
                env.pop(name, None)
            env.update({"SHIPYARD_STAMP_SESSION_ID": " \t", "CLAUDE_CODE_SESSION_ID": " ",
                        "CODEX_THREAD_ID": "session-1", "SHIPYARD_AGENT_ID": "agent-1"})
            subprocess.run([str(hook), str(message)], env=env, check=True)
            text = message.read_text()
            self.assertIn("Agent-Identity: agent=agent-1 session=session-1", text)
            self.assertIn("provider=codex", text)
            self.assertTrue(text.rstrip().endswith("Co-Authored-By: Codex <noreply@openai.com>"))

            plain = pathlib.Path(directory) / "plain"
            plain.write_text("Subject\n")
            subprocess.run([str(hook), str(plain)], env={k: v for k, v in env.items()
                                                           if k not in {"CODEX_THREAD_ID", "SHIPYARD_AGENT_ID"}}, check=True)
            self.assertNotIn("Agent-Identity:", plain.read_text())

    def test_commit_hook_trims_agent_and_fallback_provider_like_the_stamper(self) -> None:
        hook = ROOT / ".githooks" / "prepare-commit-msg"
        with tempfile.TemporaryDirectory() as directory:
            message = pathlib.Path(directory) / "message"
            message.write_text("Subject\n")
            env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                   "SHIPYARD_STAMP_SESSION_ID": " session-1 ",
                   "SHIPYARD_AGENT_ID": " agent-1 ", "SHIPYARD_PROVIDER": " codex "}
            subprocess.run([str(hook), str(message)], env=env, check=True)
            self.assertIn("Agent-Identity: agent=agent-1 session=session-1 ", message.read_text())
            self.assertIn("provider=codex", message.read_text())

    def test_commit_hook_replaces_an_older_identity_and_skips_an_unreadable_value(self) -> None:
        hook = ROOT / ".githooks" / "prepare-commit-msg"
        env = os.environ.copy()
        for name in ("SHIPYARD_STAMP_SESSION_ID", "CLAUDE_CODE_SESSION_ID",
                     "CODEX_COMPANION_SESSION_ID", "CODEX_THREAD_ID", "CODEX_SESSION_ID",
                     "SHIPYARD_AGENT_ID", "SHIPYARD_PROVIDER"):
            env.pop(name, None)
        with tempfile.TemporaryDirectory() as directory:
            message = pathlib.Path(directory) / "message"
            long_session = "s" * 129
            for session in ("session-1", long_session):
                env.update({"CLAUDE_CODE_SESSION_ID": session, "SHIPYARD_AGENT_ID": "agent-1"})
                if not message.exists():
                    message.write_text("Subject\n")
                subprocess.run([str(hook), str(message)], env=env, check=True)
            text = message.read_text()
            self.assertEqual(text.count("Agent-Identity:"), 1, text)
            self.assertIn(f"session={long_session} ", text)
            bad = pathlib.Path(directory) / "bad"
            bad.write_text("Subject\n")
            env.update({"SHIPYARD_AGENT_ID": "agent one"})
            subprocess.run([str(hook), str(bad)], env=env, check=True)
            self.assertNotIn("Agent-Identity:", bad.read_text())


if __name__ == "__main__":
    unittest.main()
