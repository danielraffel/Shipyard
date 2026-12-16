#!/usr/bin/env python3
"""The verdict App poster's setup: what it refuses before it may post.

``review-verdict`` posted from a host must come from a dedicated GitHub App
whose key and code no one else can change. This loads the poster's config and
refuses, before any token is minted:

- an ``app_id`` that is GitHub Actions (15368) or ``shipyard-local``
  (3878000), the App every agent opens pull requests with;
- a key that is not a 0600 file owned by this user in a directory with no
  group or other access;
- any file the poster runs or trusts (``scripts/``, Python and its standard
  library, ``gh``, ``git``, ``openssl``, the config) or a directory above it
  that is owned by another user or writable by group or others;
- a ``GET /app`` that names another App or bot, or an App holding any write
  beyond ``statuses`` and ``checks``.

Usage: ``review_verdict_poster_setup.py --config <path> --check``: exit 0 and
``setup ok`` when every check passes, 2 when refused. It posts nothing. See
docs/review-verdict-status.md, "The verdict App poster's setup".
"""

from __future__ import annotations

import argparse
import importlib.machinery
import importlib.util
import os
import pathlib
import re
import shutil
import stat
import sys
from dataclasses import dataclass
from types import ModuleType
from typing import Any

SCRIPTS = pathlib.Path(__file__).resolve().parent
MINTER_SCRIPT = SCRIPTS / "shipyard-github-app-token"
TABLE = "review_verdict_poster"
# Apps that must never be the verdict App: their tokens are held by every
# workflow, or by every agent that opens pull requests.
REFUSED_APP_IDS = {15368: "GitHub Actions", 3878000: "shipyard-local, the App that opens pull requests"}
PUBLISH_MODES = frozenset({"check_run", "status", "both"})
# The only permissions the verdict App may hold. Reads are needed because the
# rule reads the pull request, its comments, reviews, timeline, check runs
# and the base's config; writes only for what it posts.
ALLOWED_PERMISSIONS = {
    "metadata": {"read"}, "contents": {"read"}, "pull_requests": {"read"},
    "issues": {"read"}, "actions": {"read"}, "checks": {"read", "write"},
    "statuses": {"read", "write"},
}
READ_PERMISSIONS = ("contents", "pull_requests", "issues", "actions", "checks", "statuses")
BOT_LOGIN = re.compile(r"[a-z0-9][a-z0-9-]{0,33}\[bot\]")
REPO = re.compile(r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/[A-Za-z0-9_.-]{1,100}")
# The only origin the App's JWT is sent to: the answer is trusted as the
# App's identity and permissions, so no config may redirect it.
API_URL = "https://api.github.com"
# ACL rights that let another principal change a file or what a directory
# holds (macOS ``acl_to_text`` names).
ACL_WRITES = frozenset({"write", "append", "writeattr", "writeextattr", "writesecurity",
                        "chown", "delete", "delete_child", "add_file", "add_subdirectory"})


class PosterError(Exception):
    """The setup is refused: nothing is posted."""


@dataclass(frozen=True)
class Config:
    app_id: int
    bot_login: str
    private_key: pathlib.Path
    repos: tuple[str, ...]
    publish: str
    state_dir: pathlib.Path
    gh: pathlib.Path
    rejudge_seconds: int


def load_module(name: str, path: pathlib.Path) -> ModuleType:
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def absolute(table: dict[str, Any], key: str) -> pathlib.Path:
    value = table.get(key)
    if not isinstance(value, str) or not value.startswith("/"):
        raise PosterError(f"[{TABLE}] {key} must be an absolute path")
    return pathlib.Path(value)


def load_config(path: pathlib.Path) -> Config:
    """``[review_verdict_poster]`` from ``path``; refuses anything unexpected."""
    import tomllib  # 3.11+, as the rule itself needs
    try:
        table = tomllib.loads(path.read_text(encoding="utf-8")).get(TABLE)
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
        raise PosterError(f"{path} is unreadable: {error}") from error
    if not isinstance(table, dict):
        raise PosterError(f"{path} has no [{TABLE}] table")
    known = {"app_id", "bot_login", "private_key", "repos", "publish", "state_dir", "gh",
             "rejudge_seconds"}
    if set(table) - known:
        raise PosterError(f"[{TABLE}] has unknown keys: {', '.join(sorted(set(table) - known))}")
    app_id = table.get("app_id")
    if not isinstance(app_id, int) or isinstance(app_id, bool) or app_id <= 0:
        raise PosterError(f"[{TABLE}] app_id must be the verdict App's positive id")
    if app_id in REFUSED_APP_IDS:
        raise PosterError(f"[{TABLE}] app_id {app_id} is {REFUSED_APP_IDS[app_id]}; "
                          "it must be the dedicated verdict App")
    bot_login = table.get("bot_login")
    if not isinstance(bot_login, str) or not BOT_LOGIN.fullmatch(bot_login):
        raise PosterError(f"[{TABLE}] bot_login must be the App's '<slug>[bot]'")
    repos = table.get("repos")
    if (not isinstance(repos, list) or not repos
            or not all(isinstance(r, str) and REPO.fullmatch(r) for r in repos)
            or len(set(repos)) != len(repos)):
        raise PosterError(f"[{TABLE}] repos must list distinct OWNER/REPO slugs")
    publish = table.get("publish", "check_run")
    if not isinstance(publish, str) or publish not in PUBLISH_MODES:
        raise PosterError(f"[{TABLE}] publish must be one of {sorted(PUBLISH_MODES)}")
    rejudge = table.get("rejudge_seconds", 900)
    if not isinstance(rejudge, int) or isinstance(rejudge, bool) or not 60 <= rejudge <= 86400:
        raise PosterError(f"[{TABLE}] rejudge_seconds must be 60..86400")
    return Config(app_id, bot_login, absolute(table, "private_key"), tuple(repos), publish,
                  absolute(table, "state_dir"), absolute(table, "gh"), rejudge)


def check_trusted(path: pathlib.Path, uid: int | None = None) -> pathlib.Path:
    """Refuse ``path`` unless every directory and file the kernel walks to
    reach it is owned by root or this user and writable by no one else. Its
    real path.

    Anyone who can write a file this process executes, or a directory above
    it, can run code as this user and read the key. The walk follows the path
    as written, one component at a time: each symlink is checked where it
    sits (whoever can write its directory can repoint it) and then followed,
    its target walked the same way, so ``..`` in a target is the parent of
    the directory the link really led to."""
    uid = os.geteuid() if uid is None else uid
    if not path.is_absolute():
        raise PosterError(f"{path} must be an absolute path")
    root = pathlib.Path("/")
    _check_entry(root, uid, path)
    return _walk(root, path.parts[1:], uid, path, 0)


def _check_entry(entry: pathlib.Path, uid: int, path: pathlib.Path) -> os.stat_result:
    try:
        info = entry.lstat()
    except OSError as error:
        raise PosterError(f"{entry} cannot be checked: {error}") from error
    if info.st_uid not in (0, uid):
        raise PosterError(f"{entry} is owned by uid {info.st_uid}, not root or this user; "
                          f"another user could change {path}")
    # A link's own mode means nothing; where it leads is walked next.
    if not stat.S_ISLNK(info.st_mode) and stat.S_IMODE(info.st_mode) & 0o022:
        raise PosterError(f"{entry} is writable by group or others; "
                          f"another user could change {path}")
    if acl_grants_write(entry):
        raise PosterError(f"{entry} has an ACL granting write access; "
                          f"another user could change {path}")
    return info


def acl_grants_write(entry: pathlib.Path, rights: frozenset[str] = ACL_WRITES) -> bool:
    """Whether a macOS ACL ``allow`` entry grants any of ``rights`` (all if empty);
    an unreadable ACL counts. On Linux a POSIX ACL's named entries are capped
    by its mask, the group mode bits, which the group-write refusal covers."""
    if sys.platform != "darwin":
        return False
    import ctypes
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    libc.acl_get_link_np.restype = libc.acl_to_text.restype = ctypes.c_void_p
    libc.acl_to_text.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    libc.acl_free.argtypes = [ctypes.c_void_p]
    acl = libc.acl_get_link_np(os.fsencode(entry), 0x100)  # ACL_TYPE_EXTENDED
    if not acl:
        return ctypes.get_errno() != 2  # ENOENT: no ACL
    text = libc.acl_to_text(acl, None)
    # An ACL whose text cannot be read leaves one short (refusing) line.
    lines = ctypes.string_at(text).decode("utf-8", "replace").splitlines() if text else ["", "?"]
    for pointer in (text, acl):
        if pointer:
            libc.acl_free(pointer)
    for line in lines[1:]:  # "!#acl 1", then tag:uuid:name:id:allow|deny:rights
        fields = line.split(":")
        if len(fields) < 6 or (fields[-2].split(",")[0] != "deny"
                               and (not rights or rights & set(fields[-1].split(",")))):
            return True
    return False


def _walk(current: pathlib.Path, parts: tuple[str, ...], uid: int, path: pathlib.Path,
          links: int) -> pathlib.Path:
    """Walk ``parts`` from the real directory ``current``; the real path."""
    for part in parts:
        if part in ("", "."):
            continue
        if part == "..":
            current = current.parent
            continue
        entry = current / part
        info = _check_entry(entry, uid, path)
        if stat.S_ISLNK(info.st_mode):
            if links >= 40:
                raise PosterError(f"{path} has too many symlinks")
            target = pathlib.Path(os.readlink(entry))
            start = pathlib.Path("/") if target.is_absolute() else current
            current = _walk(start, target.parts[1:] if target.is_absolute() else target.parts,
                            uid, path, links + 1)
        else:
            current = entry
    return current


def check_tree(root: pathlib.Path, uid: int | None = None) -> None:
    """``check_trusted`` for ``root`` and every entry below it: the rule
    loads sibling files by path, so a hand list would miss the next one. A
    symlink to a directory is refused: its contents would escape the scan."""
    uid = os.geteuid() if uid is None else uid
    if root.is_symlink():
        # The scan does not walk through a symlinked root, so its contents
        # would escape it.
        raise PosterError(f"{root} is a symlink to a directory; its contents "
                          f"would not be checked")
    check_trusted(root, uid)
    if not root.is_dir():
        raise PosterError(f"{root} is not a directory")
    for entry in _entries(root):
        if entry.is_symlink():
            if entry.is_dir():
                raise PosterError(f"{entry} is a symlink to a directory; its contents "
                                  f"would not be checked")
            check_trusted(entry, uid)
            continue
        info = entry.lstat()
        if (info.st_uid not in (0, uid) or stat.S_IMODE(info.st_mode) & 0o022
                or acl_grants_write(entry)):
            raise PosterError(f"{entry} is writable by, or owned by, another user; "
                              f"another user could change the code in {root}")


def _entries(directory: pathlib.Path) -> list[pathlib.Path]:
    """Every entry below ``directory``, refusing any it cannot list: a
    directory that allows lookup but not listing would hide files from the
    scan that the process can still open by name."""
    found = []
    try:
        with os.scandir(directory) as listing:
            children = [pathlib.Path(child.path) for child in listing]
    except OSError as error:
        raise PosterError(f"{directory} cannot be listed: {error}") from error
    for child in children:
        found.append(child)
        if child.is_dir() and not child.is_symlink():
            found.extend(_entries(child))
    return found


def check_state_dir(state_dir: pathlib.Path, uid: int | None = None) -> None:
    """The poster's state (what it posted, the kept HOLD events) decides
    what it skips: the directory and everything in it, or the directory it
    will be created in, must be this user's alone."""
    if os.path.lexists(state_dir):
        check_tree(state_dir, uid)
    elif not check_trusted(state_dir.parent, uid).is_dir():
        raise PosterError(f"{state_dir.parent} is not a directory")


def check_key(minter: ModuleType, key: pathlib.Path) -> None:
    """The token helper's own key check: a 0600 regular file owned by this
    user, in a directory owned by this user with no group or other access."""
    check_trusted(key)
    # The key must be private, not only unchangeable: no ACL may grant
    # anyone read or traversal the 0600/0700 modes do not show.
    for private in (key, key.parent):
        if acl_grants_write(private, frozenset()):
            raise PosterError(f"{private} has an ACL granting access; the key must be private")
    try:
        minter.validate_private_key(key)
    except minter.HelperError as error:
        raise PosterError(f"the verdict App key is refused: {error}") from error


def check_app(app: Any, config: Config) -> dict[str, str]:
    """``GET /app`` with the key's JWT: it must be the configured App, and
    hold no write permission beyond what it posts. Its permissions."""
    got = app.get("id") if isinstance(app, dict) else None
    if type(got) is not int or got != config.app_id:
        raise PosterError(f"the key belongs to App {got!r}, not the configured {config.app_id}")
    slug = app.get("slug")
    if not isinstance(slug, str) or f"{slug}[bot]" != config.bot_login:
        raise PosterError(f"the App's bot is {slug}[bot], not {config.bot_login}")
    permissions = app.get("permissions")
    if (not isinstance(permissions, dict)
            or not all(isinstance(k, str) and isinstance(v, str)
                       for k, v in permissions.items())):
        raise PosterError("the App's permissions are unreadable")
    lacking = [name for name in ("metadata", *READ_PERMISSIONS)
               if permissions.get(name) not in ("read", "write")]
    if lacking:
        raise PosterError(f"the verdict App cannot read what the rule reads "
                          f"({', '.join(lacking)}); grant read access")
    extra = sorted(f"{name}: {level}" for name, level in permissions.items()
                   if level not in ALLOWED_PERMISSIONS.get(name, set()))
    if extra:
        raise PosterError(f"the verdict App holds more than it needs ({', '.join(extra)}); "
                          "remove those permissions")
    needed = {"check_run": ["checks"], "status": ["statuses"],
              "both": ["checks", "statuses"]}[config.publish]
    missing = [name for name in needed if permissions.get(name) != "write"]
    if missing:
        raise PosterError(f"publish = {config.publish!r} needs {', '.join(missing)}: write")
    return permissions


def which(name: str) -> pathlib.Path:
    found = shutil.which(name)
    if not found:
        raise PosterError(f"{name} is not on PATH")
    return pathlib.Path(found)


def check_code(config_path: pathlib.Path, executable: str | None = None,
               search_path: list[str] | None = None,
               modules: list[ModuleType] | None = None) -> None:
    """Everything this process runs or reads its settings from, checked
    before the token helper or any repository module loads: the scripts tree, the
    interpreter, every directory on ``sys.path`` it imports from (the whole
    standard library tree, ``lib-dynload`` included), each module already
    loaded, and the config.

    A standard-library module imported before this check runs before it, as
    the interpreter itself does: no check inside the process can precede
    them, nor this file's entry path, which ``__file__`` resolves first. This
    refuses such a tree, so a tampered one is not used to post; keeping it
    from running is the launcher's job (``python -I`` from a path only the
    poster's user can write; docs/review-verdict-status.md)."""
    check_tree(SCRIPTS)
    check_trusted(pathlib.Path(os.path.abspath(executable or sys.executable)))
    for entry in sys.path if search_path is None else search_path:
        directory = pathlib.Path(os.path.abspath(entry or os.curdir))
        if directory.is_dir():
            check_tree(check_trusted(directory))
        elif directory.exists():  # a zip archive on the path
            check_trusted(directory)
    for module in list(sys.modules.values()) if modules is None else modules:
        origin = getattr(getattr(module, "__spec__", None), "origin", None)
        if isinstance(origin, str) and origin.startswith("/"):
            check_trusted(pathlib.Path(origin))
    check_trusted(pathlib.Path(os.path.abspath(config_path)))


def check_setup(config: Config, minter: ModuleType) -> None:
    """The tools the poster runs, its state and its key."""
    for path in (config.gh, which("git"), minter.resolve_openssl()):
        real = check_trusted(pathlib.Path(os.path.abspath(path)))
        if not real.is_file() or not os.access(real, os.X_OK):
            raise PosterError(f"{path} is not an executable file")
    check_state_dir(config.state_dir)
    check_key(minter, config.private_key)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--config", required=True, type=pathlib.Path)
    parser.add_argument("--check", action="store_true", required=True,
                        help="check the setup and exit; nothing is posted")
    args = parser.parse_args(argv)
    try:
        # Before the token helper or any repository module loads; the
        # standard-library imports above have already run (see check_code).
        check_code(args.config)
        config = load_config(args.config)
        minter = load_module("shipyard_github_app_token", MINTER_SCRIPT)
    except PosterError as error:
        print(f"review-verdict-poster: refused: {error}", file=sys.stderr)
        return 2
    try:
        check_setup(config, minter)
        jwt = minter.build_jwt(str(config.app_id), config.private_key)
        check_app(minter.api_get(API_URL, "/app", jwt), config)
    except (PosterError, minter.HelperError) as error:
        print(f"review-verdict-poster: refused: {error}", file=sys.stderr)
        return 2
    print(f"review-verdict-poster: setup ok for App {config.app_id} ({config.bot_login}), "
          f"(publish = {config.publish}; configured repos {', '.join(config.repos)}, "
          "installation access not checked)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
