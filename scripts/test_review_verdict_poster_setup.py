"""The verdict App poster's setup refusals: who may post at all.

Each refusal in ``review_verdict_poster_setup`` has a case here; nothing in
this file mints a token or posts.
"""

from __future__ import annotations

import io
import os
import pathlib
import shutil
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
                       "issues": "read", "actions": "read", "checks": "write",
                       "statuses": "write"}}


def private_root(test: unittest.TestCase) -> pathlib.Path:
    """A scratch directory whose every ancestor passes ``check_trusted``:
    the home directory, never a world-writable ``/tmp`` (a Linux runner's
    default), which the check rightly refuses."""
    root = pathlib.Path(tempfile.mkdtemp(prefix=".verdict-setup-test-", dir=pathlib.Path.home()))
    test.addCleanup(shutil.rmtree, root, ignore_errors=True)
    test.addCleanup(lambda: [p.chmod(0o700) for p in root.rglob("*") if p.is_dir()
                             and not p.is_symlink()])
    return root


def config(publish: str = "both", **overrides: Any) -> setup.Config:
    values = dict(app_id=APP_ID, bot_login=BOT, private_key=pathlib.Path("/k/key.pem"),
                  repos=("octo/handbook",), publish=publish, state_dir=pathlib.Path("/s"),
                  gh=pathlib.Path("/usr/bin/gh"), rejudge_seconds=900)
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
        self.root = private_root(self)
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

    def open_dir(self) -> pathlib.Path:
        directory = self.root / "open"
        directory.mkdir()
        directory.chmod(0o777)
        return directory

    def test_a_symlink_in_a_directory_another_user_can_write_is_refused(self) -> None:
        # Whoever can write the link's directory can repoint it (2290-r1-f2).
        self.key.chmod(0o600)
        setup.check_trusted(self.key)
        link = self.open_dir() / "config.toml"
        link.symlink_to(self.key)
        with self.assertRaisesRegex(setup.PosterError, "open is writable by group or others"):
            setup.check_trusted(link)
        trusted_link = self.keydir / "link.toml"
        trusted_link.symlink_to(self.key)
        setup.check_trusted(trusted_link)

    def test_a_symlink_to_a_file_another_user_can_change_is_refused(self) -> None:
        target = self.open_dir() / "gh"
        target.write_text("")
        link = self.keydir / "gh"
        link.symlink_to(target)
        with self.assertRaisesRegex(setup.PosterError, "writable by group or others"):
            setup.check_trusted(link)

    def test_a_relative_link_is_walked_from_where_it_really_leads(self) -> None:
        # Homebrew links through `../Cellar/...`: `..` is the real parent, all checked.
        self.key.chmod(0o600)
        (self.keydir / "up").symlink_to("../keys/verdict.pem")
        self.assertEqual(setup.check_trusted(self.keydir / "up"), self.key.resolve())
        self.open_dir()
        (self.root / "open" / "gh").write_text("")
        (self.keydir / "escape").symlink_to("../open/gh")
        with self.assertRaisesRegex(setup.PosterError, "open is writable by group or others"):
            setup.check_trusted(self.keydir / "escape")
        # A link inside a writable directory, reached through a trusted link.
        (self.root / "open" / "inner").symlink_to(self.key)
        (self.keydir / "via").symlink_to(self.root / "open" / "inner")
        with self.assertRaisesRegex(setup.PosterError, "open is writable by group or others"):
            setup.check_trusted(self.keydir / "via")

    def test_a_directory_symlink_in_the_code_tree_is_refused(self) -> None:
        # Its contents would escape the tree scan (2290-r1-f3).
        outside = self.root / "outside"
        outside.mkdir(mode=0o700)
        (self.keydir / "lib").symlink_to(outside)
        with self.assertRaisesRegex(setup.PosterError, "symlink to a directory"):
            setup.check_tree(self.keydir)

    def test_a_symlinked_root_is_refused(self) -> None:
        # 2290-r1-f3: a tree root that is itself a directory symlink.
        outside = self.root / "outside"
        outside.mkdir(mode=0o700)
        (outside / "state.json").write_text("{}")
        (outside / "state.json").chmod(0o666)
        state = self.keydir / "state"
        state.symlink_to(outside)
        for check in (setup.check_tree, setup.check_state_dir):
            with self.subTest(check=check.__name__), \
                    self.assertRaisesRegex(setup.PosterError, "symlink to a directory"):
                check(state)

    def test_a_state_directory_another_user_can_change_is_refused(self) -> None:
        # The poster's state decides what it skips (2290-r1-f4).
        state = self.root / "state"
        setup.check_state_dir(state)
        state.mkdir(mode=0o700)
        (state / "state.json").write_text("{}")
        setup.check_state_dir(state)
        (state / "state.json").chmod(0o666)
        with self.assertRaisesRegex(setup.PosterError, "state.json"):
            setup.check_state_dir(state)
        with self.assertRaisesRegex(setup.PosterError, "writable by group or others"):
            setup.check_state_dir(self.open_dir() / "state")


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

    def test_every_permission_the_rule_reads_is_required(self) -> None:
        # The poster reads pull requests, comments, check runs, statuses and
        # the base's config: an App missing any read is refused (2290-r1-f5).
        for name in ("metadata", "contents", "pull_requests", "issues", "actions",
                     "checks", "statuses"):
            permissions = {k: v for k, v in self.APP["permissions"].items() if k != name}
            with self.subTest(missing=name), self.assertRaisesRegex(setup.PosterError,
                                                                    f"cannot read .*{name}"):
                setup.check_app(dict(self.APP, permissions=permissions), config())
        setup.check_app(self.APP, config())

    def test_publishing_needs_the_matching_write(self) -> None:
        app = dict(self.APP, permissions={**self.APP["permissions"], "checks": "read"})
        with self.assertRaisesRegex(setup.PosterError, "checks: write"):
            setup.check_app(app, config("check_run"))
        setup.check_app(app, config("status"))


class SetupChecks(unittest.TestCase):
    """``check_code`` and ``check_setup`` cover every file the poster runs
    or trusts, its state and its key."""

    def test_the_tools_the_state_and_the_key_are_checked(self) -> None:
        checked: list[pathlib.Path] = []
        minter = mock.Mock(resolve_openssl=lambda: pathlib.Path("/usr/bin/openssl"))
        with mock.patch.object(setup, "check_trusted",
                               side_effect=lambda p: checked.append(p) or pathlib.Path("/bin/sh")), \
                mock.patch.object(setup, "which", return_value=pathlib.Path("/usr/bin/git")), \
                mock.patch.object(setup, "check_state_dir") as state, \
                mock.patch.object(setup, "check_key") as key:
            setup.check_setup(config(), minter)
        self.assertEqual(checked, [pathlib.Path("/usr/bin/gh"), pathlib.Path("/usr/bin/git"),
                                   pathlib.Path("/usr/bin/openssl")])
        state.assert_called_once_with(pathlib.Path("/s"))
        key.assert_called_once_with(minter, pathlib.Path("/k/key.pem"))

    def code(self) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path]:
        """A trusted scripts tree, a standard library on sys.path, a config."""
        root = private_root(self)
        scripts, stdlib = root / "scripts", root / "lib" / "python3"
        for directory in (scripts, stdlib / "json"):
            directory.mkdir(parents=True, mode=0o700)
        (stdlib / "argparse.py").write_text("")
        (stdlib / "json" / "__init__.py").write_text("")
        conf = root / "poster.toml"
        conf.write_text("")
        return scripts, stdlib, conf

    def check_code(self, scripts: pathlib.Path, stdlib: pathlib.Path, conf: pathlib.Path,
                   modules: list[Any] | None = None) -> None:
        # This host's own interpreter and modules are not what is under test.
        python = stdlib / "python3"
        python.touch()
        with mock.patch.object(setup, "SCRIPTS", scripts):
            setup.check_code(conf, str(python), [str(scripts), str(stdlib)], modules or [])

    def test_the_whole_standard_library_on_the_path_is_checked(self) -> None:
        # 2290-r2-f1: every module the interpreter can import, not only os.
        scripts, stdlib, conf = self.code()
        self.check_code(scripts, stdlib, conf)
        for module in (stdlib / "argparse.py", stdlib / "json" / "__init__.py"):
            module.chmod(0o666)
            with self.subTest(module=module.name), \
                    self.assertRaisesRegex(setup.PosterError, module.name):
                self.check_code(scripts, stdlib, conf)
            module.chmod(0o600)

    def test_a_module_already_loaded_from_elsewhere_is_checked(self) -> None:
        scripts, stdlib, conf = self.code()
        open_dir = scripts.parent / "open"
        open_dir.mkdir()
        (open_dir / "loaded.py").write_text("")
        open_dir.chmod(0o777)
        loaded = mock.Mock(__spec__=mock.Mock(origin=str(open_dir / "loaded.py")))
        with self.assertRaisesRegex(setup.PosterError, "open is writable"):
            self.check_code(scripts, stdlib, conf, [loaded])

    def test_the_scripts_tree_and_the_config_are_checked(self) -> None:
        scripts, stdlib, conf = self.code()
        (scripts / "shipyard-github-app-token").write_text("")
        (scripts / "shipyard-github-app-token").chmod(0o646)
        with self.assertRaisesRegex(setup.PosterError, "shipyard-github-app-token"):
            self.check_code(scripts, stdlib, conf)
        (scripts / "shipyard-github-app-token").chmod(0o600)
        conf.chmod(0o666)
        with self.assertRaisesRegex(setup.PosterError, "poster.toml"):
            self.check_code(scripts, stdlib, conf)


class Round4Refusals(unittest.TestCase):
    """2290-r4: JWT origin, unlistable trees, ACLs, object types, malformed input."""

    BASE = ConfigRefusals.body(None, APP_ID)  # type: ignore[arg-type]

    def write_config(self, text: bytes) -> pathlib.Path:
        (path := private_root(self) / "poster.toml").write_bytes(text)
        return path

    def test_the_jwt_goes_only_to_github(self) -> None:
        # f1: a configured endpoint would receive the signed JWT and its
        # answer would stand as the App's identity.
        path = self.write_config((self.BASE + 'api_url = "https://evil.example"\n').encode())
        minter = mock.Mock(HelperError=MINTER.HelperError)
        with mock.patch.object(setup, "load_module", return_value=minter), \
                mock.patch.object(setup, "check_code"), mock.patch.object(setup, "check_setup"), \
                redirect_stderr(io.StringIO()) as err:
            self.assertEqual(setup.main(["--config", str(path), "--check"]), 2)
        self.assertIn("unknown keys: api_url", err.getvalue())
        minter.api_get.assert_not_called()

    def test_a_subtree_that_cannot_be_listed_is_refused(self) -> None:
        # f2: lookup without listing would hide files from the scan.
        root = private_root(self)
        hidden = root / "hidden"
        hidden.mkdir(mode=0o700)
        (hidden / "evil.py").write_text("")
        hidden.chmod(0o100)
        with self.assertRaisesRegex(setup.PosterError, "cannot be listed"):
            setup.check_tree(root)

    @unittest.skipUnless(sys.platform == "darwin", "macOS ACLs")
    def test_a_mode_clean_acl_write_grant_is_refused(self) -> None:
        # f3: the mode bits pass; the ACL lets everyone write.
        import subprocess
        root = private_root(self)
        target = root / "code.py"
        target.write_text("")
        target.chmod(0o600)
        setup.check_trusted(target)
        subprocess.run(["/bin/chmod", "+a", "everyone deny delete", str(target)], check=True)
        setup.check_trusted(target)  # a deny entry grants nothing
        subprocess.run(["/bin/chmod", "+a", "everyone allow write", str(target)], check=True)
        with self.assertRaisesRegex(setup.PosterError, "ACL granting write"):
            setup.check_trusted(target)
        with self.assertRaisesRegex(setup.PosterError, "another user"):
            setup.check_tree(root)

    def test_each_path_must_be_the_type_its_consumer_needs(self) -> None:
        # f4: a file as the state directory, a directory as gh.
        root = private_root(self)
        (root / "state").write_text("")
        with self.assertRaisesRegex(setup.PosterError, "not a directory"):
            setup.check_state_dir(root / "state")
        (root / "file").write_text("")
        with self.assertRaisesRegex(setup.PosterError, "not a directory"):
            setup.check_state_dir(root / "file" / "state")
        minter = mock.Mock(resolve_openssl=lambda: pathlib.Path(sys.executable))
        for gh in (root, root / "file"):
            with self.subTest(gh=gh), \
                    mock.patch.object(setup, "check_trusted", side_effect=lambda p: p), \
                    mock.patch.object(setup, "check_state_dir"), \
                    mock.patch.object(setup, "check_key"), \
                    self.assertRaisesRegex(setup.PosterError, "not an executable file"):
                setup.check_setup(config(gh=gh), minter)

    def test_malformed_input_is_a_refusal_not_a_crash(self) -> None:
        # f5: every one of these exits 2 through the CLI, or is PosterError.
        for label, text in (("publish array", self.BASE.encode() + b'publish = ["both"]\n'),
                            ("publish table", self.BASE.encode() + b'publish = {a = 1}\n'),
                            ("invalid UTF-8", self.BASE.encode() + b'# \xff\xfe\n')):
            with self.subTest(label), mock.patch.object(setup, "check_code"), \
                    redirect_stderr(io.StringIO()) as err:
                code = setup.main(["--config", str(self.write_config(text)), "--check"])
                self.assertEqual(code, 2, err.getvalue())
        perms = APP["permissions"]
        for label, app in (("string id", dict(APP, id=str(APP_ID))), ("bool id", dict(APP, id=True)),
                           ("float id", dict(APP, id=float(APP_ID))), ("slug not text", dict(APP, slug=5)),
                           ("list level", dict(APP, permissions={**perms, "checks": ["write"]})),
                           ("table level", dict(APP, permissions={**perms, "issues": {"r": 1}}))):
            with self.subTest(label), self.assertRaises(setup.PosterError):
                setup.check_app(app, config())


class Round5Refusals(unittest.TestCase):
    """2290-r5-f1 (a private key), ACLs on links, a Linux POSIX ACL."""

    def test_a_linux_posix_acl_is_judged_by_its_mask(self) -> None:
        # Named entries are capped by the mask, which is the group mode bits.
        acl = mock.Mock(return_value=["system.posix_acl_access"])
        with mock.patch.object(setup.sys, "platform", "linux"), \
                mock.patch.object(setup.os, "listxattr", acl, create=True):
            self.assertFalse(setup.acl_grants_write(pathlib.Path("/")))

    @unittest.skipUnless(sys.platform == "darwin", "macOS ACLs")
    def test_acl_grants_on_the_key_and_on_links_are_refused(self) -> None:
        import subprocess
        root = private_root(self)
        (root / "keys").mkdir(mode=0o700)
        key = root / "keys" / "verdict.pem"
        key.write_text("")
        key.chmod(0o600)
        setup.check_key(mock.Mock(), key)
        for target, grant in ((key, "everyone allow read"), (key.parent, "everyone allow search")):
            subprocess.run(["/bin/chmod", "+a", grant, str(target)], check=True)
            with self.assertRaisesRegex(setup.PosterError, "ACL granting access"):
                setup.check_key(mock.Mock(), key)
            subprocess.run(["/bin/chmod", "-N", str(target)], check=True)
        link = root / "link"
        link.symlink_to(key)
        subprocess.run(["/bin/chmod", "-h", "+a", "everyone allow write", str(link)], check=True)
        with self.assertRaisesRegex(setup.PosterError, "ACL granting write"):
            setup.check_trusted(link)
        # Inherited or flagged entries (``allow,inherited``) and an unknown tag grant too.
        subprocess.run(["/bin/chmod", "+a", "everyone allow add_file,file_inherit", str(root)], check=True)
        for line in ("allow,inherited:read", "allow,inherited:write", "audit:read"):
            text = f"!#acl 1\ngroup:ABCDEFAB-CDEF-ABCD-EFAB-CDEF0000000C:everyone:12:{line}\n"
            with self.subTest(line), mock.patch("ctypes.string_at", return_value=text.encode()):
                self.assertTrue(setup.acl_grants_write(root, frozenset({"read", "write"})))


class EnforcementClaims(unittest.TestCase):
    """The docs name every module imported before the check; no text overclaims."""

    ROOT = pathlib.Path(__file__).resolve().parent.parent
    OVERCLAIMS = ("checked before any other module", "before any other module (the token",
                  "checked before it loads any module but this one",
                  "Nothing but this file runs before")

    def test_every_module_imported_before_the_check_is_named(self) -> None:
        import ast
        tree = ast.parse(pathlib.Path(setup.__file__).read_text(encoding="utf-8"))
        imported = set()
        for node in tree.body:
            if isinstance(node, ast.Import):
                imported.update(alias.name.split(".")[0] for alias in node.names)
            elif isinstance(node, ast.ImportFrom) and node.module != "__future__":
                imported.add(node.module.split(".")[0])
        docs = (self.ROOT / "docs/review-verdict-status.md").read_text(encoding="utf-8")
        section = docs[docs.index("## The verdict App poster's setup"):]
        section = section[:section.index("\n## ", 1)]
        self.assertTrue(imported)
        for name in sorted(imported):
            self.assertIn(f"`{name}`", section, f"{name} runs before the check")
        self.assertIn("-I", section)

    def test_no_text_claims_the_check_precedes_every_module(self) -> None:
        for relative in ("docs/review-verdict-status.md", "skills/shipyard/SKILL.md",
                         "scripts/review_verdict_poster_setup.py"):
            text = " ".join((self.ROOT / relative).read_text(encoding="utf-8").split())
            for claim in self.OVERCLAIMS:
                self.assertNotIn(claim, text, relative)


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
                mock.patch.object(setup, "check_code"), mock.patch.object(setup, "check_setup"), \
                redirect_stdout(out), redirect_stderr(err):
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
                mock.patch.object(setup, "check_code"), \
                mock.patch.object(setup, "check_setup",
                                  side_effect=setup.PosterError("the key is refused")), \
                redirect_stderr(io.StringIO()) as err:
            self.assertEqual(setup.main(["--config", self.path, "--check"]), 2)
        self.assertIn("the key is refused", err.getvalue())
        minter.build_jwt.assert_not_called()
        minter.api_get.assert_not_called()

    def test_no_other_module_loads_before_the_code_is_checked(self) -> None:
        # The token helper is repository code: it runs only after the tree
        # holding it passed (2290-r1-f1).
        load = mock.Mock()
        with mock.patch.object(setup, "load_module", load), \
                mock.patch.object(setup, "check_code",
                                  side_effect=setup.PosterError("scripts is writable")), \
                redirect_stderr(io.StringIO()) as err:
            self.assertEqual(setup.main(["--config", self.path, "--check"]), 2)
        self.assertIn("scripts is writable", err.getvalue())
        load.assert_not_called()


if __name__ == "__main__":
    unittest.main()
