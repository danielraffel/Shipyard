"""The verdict App poster's setup refusals: who may post at all.

Each refusal in ``review_verdict_poster_setup`` has a case here; nothing in
this file mints a token or posts.
"""

from __future__ import annotations

import io
import os
import pathlib
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from typing import Any
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import review_verdict_poster_setup as setup  # noqa: E402

MINTER = setup.load_module("shipyard_github_app_token_test", setup.MINTER_SCRIPT)
APP_ID = 4242
BOT = "fleet-review-verdict[bot]"
APP = {"id": APP_ID, "slug": "fleet-review-verdict",
       "permissions": {"metadata": "read", "contents": "read", "pull_requests": "read",
                       "issues": "read", "checks": "write", "statuses": "write"}}


def config(publish: str = "both", **overrides: Any) -> setup.Config:
    values = dict(app_id=APP_ID, bot_login=BOT, private_key=pathlib.Path("/k/key.pem"),
                  repos=("octo/handbook",), publish=publish, state_dir=pathlib.Path("/s"),
                  gh=pathlib.Path("/usr/bin/gh"), rejudge_seconds=900,
                  api_url="https://api.github.com")
    values.update(overrides)
    return setup.Config(**values)


class ConfigRefusals(unittest.TestCase):
    def write(self, body: str) -> pathlib.Path:
        handle = tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False)
        handle.write(body)
        handle.close()
        self.addCleanup(os.unlink, handle.name)
        return pathlib.Path(handle.name)

    def body(self, app_id: int, extra: str = "") -> str:
        return (f'[review_verdict_poster]\napp_id = {app_id}\nbot_login = "{BOT}"\n'
                'private_key = "/k/key.pem"\nrepos = ["octo/handbook"]\n'
                f'state_dir = "/s"\ngh = "/usr/bin/gh"\n{extra}')

    def test_the_pull_request_app_and_github_actions_are_refused(self) -> None:
        for app_id in (3878000, 15368):
            with self.subTest(app_id=app_id), self.assertRaisesRegex(setup.PosterError,
                                                                     "dedicated verdict App"):
                setup.load_config(self.write(self.body(app_id)))

    def test_a_dedicated_app_loads_and_defaults_to_check_runs(self) -> None:
        loaded = setup.load_config(self.write(self.body(APP_ID)))
        self.assertEqual((loaded.app_id, loaded.publish), (APP_ID, "check_run"))

    def test_unknown_keys_and_relative_paths_are_refused(self) -> None:
        with self.assertRaisesRegex(setup.PosterError, "unknown keys"):
            setup.load_config(self.write(self.body(APP_ID, "rerun_actions = true\n")))
        with self.assertRaisesRegex(setup.PosterError, "absolute"):
            setup.load_config(self.write(self.body(APP_ID).replace('"/k/key.pem"', '"key.pem"')))


class KeyAndCodeOwnership(unittest.TestCase):
    def setUp(self) -> None:
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(lambda: [p.chmod(0o700) for p in self.root.rglob("*") if p.is_dir()])
        self.keydir = self.root / "keys"
        self.keydir.mkdir(mode=0o700)
        self.key = self.keydir / "verdict.pem"
        self.key.write_text("not a real key\n")

    def test_a_0644_key_is_refused(self) -> None:
        self.key.chmod(0o644)
        with self.assertRaisesRegex(setup.PosterError, "0600"):
            setup.check_key(MINTER, self.key)

    def test_a_0600_key_in_an_open_directory_is_refused(self) -> None:
        self.key.chmod(0o600)
        self.keydir.chmod(0o755)
        with self.assertRaisesRegex(setup.PosterError, "0700"):
            setup.check_key(MINTER, self.key)

    def test_a_0600_key_in_a_0700_directory_passes(self) -> None:
        self.key.chmod(0o600)
        setup.check_key(MINTER, self.key)

    def test_code_another_user_could_change_is_refused(self) -> None:
        self.key.chmod(0o600)
        self.key.chmod(0o664)
        with self.assertRaisesRegex(setup.PosterError, "writable by group or others"):
            setup.check_trusted(self.key)
        self.key.chmod(0o600)
        # Owned by this user, which is neither root nor the user it runs as.
        with self.assertRaisesRegex(setup.PosterError, "not root or this user"):
            setup.check_trusted(self.key, uid=os.geteuid() + 1)

    def test_any_file_in_the_code_tree_another_user_could_change_is_refused(self) -> None:
        self.key.chmod(0o600)
        setup.check_tree(self.keydir)
        (self.keydir / "loaded_later.py").write_text("")
        (self.keydir / "loaded_later.py").chmod(0o646)
        with self.assertRaisesRegex(setup.PosterError, "loaded_later.py"):
            setup.check_tree(self.keydir)


class AppBinding(unittest.TestCase):
    """Only the configured App, holding nothing it does not need, may post."""

    APP = APP

    def test_a_key_of_another_app_is_refused(self) -> None:
        for other in (3878000, 15368, APP_ID + 1):
            with self.subTest(app=other), self.assertRaisesRegex(setup.PosterError,
                                                                 "not the configured"):
                setup.check_app(dict(self.APP, id=other), config())

    def test_another_bot_login_is_refused(self) -> None:
        with self.assertRaisesRegex(setup.PosterError, "bot is shipyard-local"):
            setup.check_app(dict(self.APP, slug="shipyard-local"), config())

    def test_a_write_permission_beyond_statuses_and_checks_is_refused(self) -> None:
        for extra in ({"contents": "write"}, {"pull_requests": "write"}, {"actions": "write"},
                      {"administration": "read"}):
            app = dict(self.APP, permissions={**self.APP["permissions"], **extra})
            with self.subTest(extra=extra), self.assertRaisesRegex(setup.PosterError,
                                                                   "more than it needs"):
                setup.check_app(app, config())

    def test_publishing_needs_the_matching_write(self) -> None:
        app = dict(self.APP, permissions={**self.APP["permissions"], "checks": "read"})
        with self.assertRaisesRegex(setup.PosterError, "checks: write"):
            setup.check_app(app, config("check_run"))
        setup.check_app(app, config("status"))


class SetupChecks(unittest.TestCase):
    """``check_setup`` covers every file the poster runs or trusts."""

    def test_every_trusted_path_and_the_key_are_checked(self) -> None:
        checked: list[pathlib.Path] = []
        minter = mock.Mock(resolve_openssl=lambda: pathlib.Path("/usr/bin/openssl"))
        conf = pathlib.Path("/c/poster.toml")
        with mock.patch.object(setup, "check_tree") as tree, \
                mock.patch.object(setup, "check_trusted", side_effect=checked.append), \
                mock.patch.object(setup, "which", return_value=pathlib.Path("/usr/bin/git")), \
                mock.patch.object(setup, "check_key") as key:
            setup.check_setup(config(), conf, minter)
        tree.assert_called_once_with(setup.SCRIPTS)
        self.assertEqual(checked, [pathlib.Path(sys.executable), pathlib.Path(os.__file__),
                                   pathlib.Path("/usr/bin/gh"), pathlib.Path("/usr/bin/git"),
                                   pathlib.Path("/usr/bin/openssl"), conf])
        key.assert_called_once_with(minter, pathlib.Path("/k/key.pem"))


class CheckEntryPoint(unittest.TestCase):
    """``--check`` exits 2 on any refusal and 0 only after ``GET /app``."""

    def setUp(self) -> None:
        handle = tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False)
        handle.write(f'[review_verdict_poster]\napp_id = {APP_ID}\nbot_login = "{BOT}"\n'
                     'private_key = "/k/key.pem"\nrepos = ["octo/handbook"]\n'
                     'publish = "both"\nstate_dir = "/s"\ngh = "/usr/bin/gh"\n')
        handle.close()
        self.addCleanup(os.unlink, handle.name)
        self.path = handle.name

    def check(self, app: Any) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        minter = mock.Mock(HelperError=MINTER.HelperError, build_jwt=lambda *_: "jwt",
                           api_get=mock.Mock(return_value=app))
        with mock.patch.object(setup, "load_module", return_value=minter), \
                mock.patch.object(setup, "check_setup"), redirect_stdout(out), redirect_stderr(err):
            code = setup.main(["--config", self.path, "--check"])
        minter.api_get.assert_called_once_with("https://api.github.com", "/app", "jwt")
        return code, out.getvalue(), err.getvalue()

    def test_the_configured_app_passes(self) -> None:
        code, out, _ = self.check(APP)
        self.assertEqual(code, 0)
        self.assertIn(f"setup ok for App {APP_ID}", out)

    def test_a_refused_app_exits_2_and_says_why(self) -> None:
        code, out, err = self.check(dict(APP, permissions={**APP["permissions"],
                                                           "contents": "write"}))
        self.assertEqual((code, out), (2, ""))
        self.assertIn("refused: the verdict App holds more than it needs", err)

    def test_a_refused_setup_exits_2_before_any_token(self) -> None:
        minter = mock.Mock(HelperError=MINTER.HelperError)
        with mock.patch.object(setup, "load_module", return_value=minter), \
                mock.patch.object(setup, "check_setup",
                                  side_effect=setup.PosterError("the key is refused")), \
                redirect_stderr(io.StringIO()) as err:
            self.assertEqual(setup.main(["--config", self.path, "--check"]), 2)
        self.assertIn("the key is refused", err.getvalue())
        minter.build_jwt.assert_not_called()
        minter.api_get.assert_not_called()


if __name__ == "__main__":
    unittest.main()
