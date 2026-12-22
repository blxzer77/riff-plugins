"""Fresh per-run working directories and optional OS-level namespace confinement."""

from __future__ import annotations

import os
import shlex
import shutil
import subprocess
import sys
import uuid
from contextlib import contextmanager
from pathlib import Path

from common import HarnessError, git

# The agent sees this path and the initial commit below. Agents behave differently
# when they can tell they are being evaluated, so neither may name an eval, a
# fixture, a skill or the harness (tests/test_harness_blinding.py).
DEFAULT_ROOT = Path.home() / ".cache" / "riff" / "checkouts"
# Git directory, next to the working directory, recording the state the agent starts from.
START_GIT = "start.git"

# Neutral paths inside a confined mount namespace (zero harness vocabulary).
# All three live under tmpfs-masked roots (`/tmp`, `/home`, `/var/tmp`), so
# confined runs never create directories on the host filesystem and keep `/opt`
# (e.g. `/opt/google/chrome`) intact.
CONFINED_WORKDIR = "/tmp/app"
CONFINED_HOME = "/home/dev"
CONFINED_TOOL_ROOT = "/var/tmp/t"
CONFINED_MASKED_ROOTS = ("/root", "/tmp", "/var/tmp", "/home")

_UNSHARE_CACHE: tuple[bool, list[str]] | None = None


def unshare_command() -> list[str] | None:
    """Return the working `unshare` argv prefix on Linux, or None if unavailable."""
    global _UNSHARE_CACHE
    if _UNSHARE_CACHE is not None:
        ok, cmd = _UNSHARE_CACHE
        return list(cmd) if ok else None
    if sys.platform != "linux" or not shutil.which("unshare") or not Path("/mnt").is_dir():
        _UNSHARE_CACHE = (False, [])
        return None
    candidates = (
        [["unshare", "--mount", "--pid", "--fork", "--mount-proc"]]
        if os.geteuid() == 0
        else [["unshare", "--user", "--map-root-user", "--mount", "--pid", "--fork", "--mount-proc"]]
    )
    for prefix in candidates:
        try:
            proc = subprocess.run(
                [*prefix, "sh", "-c", "mount --make-rprivate / && mount -t tmpfs tmpfs /mnt && umount /mnt"],
                capture_output=True, text=True, timeout=10,
            )
            if proc.returncode == 0:
                _UNSHARE_CACHE = (True, prefix)
                return list(prefix)
        except (OSError, subprocess.TimeoutExpired):
            continue
    _UNSHARE_CACHE = (False, [])
    return None


def unshare_available() -> bool:
    return unshare_command() is not None


def resolve_confinement(mode: str) -> str:
    """Resolve `auto|unshare|none` to an active confinement mode (`unshare` or `none`)."""
    if mode == "none":
        return "none"
    if mode == "unshare":
        if not unshare_available():
            raise HarnessError(
                "confinement `unshare` requested, but Linux mount+PID namespaces are unavailable here"
            )
        return "unshare"
    if mode == "auto":
        if unshare_available():
            return "unshare"
        print("warning: Linux unshare confinement unavailable; falling back to unconfined sandbox",
              file=sys.stderr)
        return "none"
    raise HarnessError(f"unknown confinement mode {mode!r} (expected auto, unshare, or none)")


def _rewrite_prefix(value: str, old_prefix: str, new_prefix: str) -> str:
    if value == old_prefix:
        return new_prefix
    if value.startswith(old_prefix + "/"):
        return new_prefix + value[len(old_prefix):]
    return value


def _discover_ro_mounts(argv0: str, extra_ro_dirs: list[Path] | None) -> list[tuple[Path, bool]]:
    """Collect read-only host directories to bind into the confined namespace.

    Returns list of `(host_path, add_to_path)`. Never mounts `/root/Projects`,
    `.workspace`, `evals/`, `.cache/riff`, or real agent config homes (`.gemini`,
    `.claude`, `.codex`, `.riff`, `.ssh`, `.config`).
    """
    mounts: list[tuple[Path, bool]] = []
    seen: set[Path] = set()

    def add(p: Path, on_path: bool) -> None:
        try:
            resolved = p.resolve()
        except OSError:
            return
        if not resolved.is_dir() or resolved in seen:
            return
        # Only bind paths under masked roots (/root, /home, /tmp, /var/tmp) or explicit extras.
        seen.add(resolved)
        mounts.append((resolved, on_path))

    # 1. Explicit read-only directories (e.g., standalone `riff` binary dir).
    for d in extra_ro_dirs or []:
        add(Path(d), True)

    # 2. The resolved agent binary's directory if it sits under a masked root.
    resolved_bin = shutil.which(argv0) or argv0
    bin_path = Path(resolved_bin)
    if bin_path.exists():
        real_bin = bin_path.resolve()
        real_home = Path.home().resolve()
        forbidden_roots = {
            real_home,
            real_home / ".codex",
            real_home / ".gemini",
            real_home / ".claude",
            real_home / ".riff",
            real_home / ".ssh",
            real_home / ".config",
        }
        for parent in {bin_path.parent.resolve(), real_bin.parent}:
            if parent in forbidden_roots:
                continue
            if any(str(parent).startswith(root) for root in ("/root/", "/home/", "/tmp/", "/var/tmp/")):
                add(parent, True)

    # 3. Read-only language toolchains installed under the real user's home (never credentials/projects).
    real_home = Path.home().resolve()
    for rel, on_path in (
        (".local/bin", True),
        (".cargo/bin", True),
        (".cargo", False),
        (".rustup", False),
        (".local/share/fnm", False),
    ):
        cand = real_home / rel
        if cand.is_dir():
            add(cand, on_path)

    # Also preserve fnm active node bin directory from current PATH if present under masked roots.
    for entry in os.environ.get("PATH", "").split(":"):
        if not entry:
            continue
        p = Path(entry)
        s = str(p)
        if any(s.startswith(root) for root in ("/root/", "/home/")) and p.is_dir():
            if any(part in p.parts for part in (".gemini", ".claude", ".codex", ".riff", ".ssh", "Projects")):
                continue
            add(p, True)

    return mounts


def wrap_confined(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    extra_ro_dirs: list[Path] | None = None,
    readonly_workdir: bool = False,
) -> tuple[list[str], Path, dict[str, str]]:
    """Wrap `argv` inside a private Linux mount+PID namespace (`unshare`).

    Masks `/root`, `/tmp`, `/var/tmp`, and `/home` with fresh empty `tmpfs` mounts,
    then exposes ONLY:
      - `cwd` -> `/tmp/app` (rw, or ro when `readonly_workdir=True`)
      - `env["HOME"]` -> `/home/dev` (rw)
      - read-only binary/toolchain directories -> `/var/tmp/t/<n>` (ro)

    Creates zero directories on the host filesystem (stages on a private tmpfs
    mounted over `/mnt` inside the child mount namespace).
    """
    prefix = unshare_command()
    if prefix is None:
        raise HarnessError("Linux unshare confinement is not available on this host")

    host_cwd = Path(cwd).resolve()
    real_home = Path.home().resolve()
    host_home_raw = env.get("HOME")
    host_home = Path(host_home_raw).resolve() if host_home_raw else real_home
    # Never bind-mount the real host home directory into a confined sandbox.
    if host_home == real_home or real_home in host_home.parents and ".cache/riff" not in host_home.as_posix() and not str(host_home).startswith("/tmp/"):
        host_home = host_cwd.parent / "u-home"
    host_home.mkdir(parents=True, exist_ok=True)

    ro_mounts = _discover_ro_mounts(argv[0], extra_ro_dirs)
    ro_map: list[tuple[Path, str, bool]] = [
        (host_path, f"{CONFINED_TOOL_ROOT}/{idx}", on_path)
        for idx, (host_path, on_path) in enumerate(ro_mounts)
    ]

    # Rewrite argv entries pointing inside host_cwd, host_home, or mounted ro tool dirs.
    def map_arg(arg: str) -> str:
        # Handle `--flag=/path` as well as bare `/path`
        if "=" in arg and arg.startswith("-"):
            flag, val = arg.split("=", 1)
            mapped = map_arg(val)
            return f"{flag}={mapped}"
        mapped = _rewrite_prefix(arg, str(host_cwd), CONFINED_WORKDIR)
        if mapped != arg:
            return mapped
        mapped = _rewrite_prefix(arg, str(host_home), CONFINED_HOME)
        if mapped != arg:
            return mapped
        for host_dir, target_dir, _ in ro_map:
            mapped = _rewrite_prefix(arg, str(host_dir), target_dir)
            if mapped != arg:
                return mapped
        return arg

    # Resolve argv[0] if it's an absolute or PATH binary under a masked root.
    # Dereference symlinks that live under or point into masked roots (e.g.
    # ~/.local/bin/codex -> ~/.codex/packages/.../bin/codex) so the mapped
    # executable path targets the mounted real directory instead of a dangling link.
    resolved_bin = shutil.which(argv[0], path=env.get("PATH")) or argv[0]
    bin_p = Path(resolved_bin)
    if bin_p.is_symlink() and bin_p.exists():
        real_p = bin_p.resolve()
        if any(
            str(p).startswith(root + "/")
            for p in (bin_p, real_p)
            for root in CONFINED_MASKED_ROOTS
        ):
            resolved_bin = str(real_p)
    mapped_argv = [map_arg(resolved_bin)] + [map_arg(a) for a in argv[1:]]

    # Build confined PATH: sandbox-local PATH overrides (inside host_home/host_cwd),
    # then ro tool dirs, then standard system paths.
    path_parts: list[str] = []
    for raw_entry in env.get("PATH", "").split(":"):
        if not raw_entry:
            continue
        try:
            resolved_entry = str(Path(raw_entry).resolve())
        except OSError:
            continue
        mapped_entry = _rewrite_prefix(resolved_entry, str(host_home), CONFINED_HOME)
        if mapped_entry == resolved_entry:
            mapped_entry = _rewrite_prefix(resolved_entry, str(host_cwd), CONFINED_WORKDIR)
        if mapped_entry != resolved_entry and mapped_entry not in path_parts:
            path_parts.append(mapped_entry)
    for _, target_dir, on_path in ro_map:
        if on_path and target_dir not in path_parts:
            path_parts.append(target_dir)
    for sys_dir in ("/usr/local/go/bin", "/usr/local/sbin", "/usr/local/bin",
                    "/usr/sbin", "/usr/bin", "/sbin", "/bin"):
        if Path(sys_dir).is_dir() and sys_dir not in path_parts:
            path_parts.append(sys_dir)

    # Remap env cleanly and strip host-leaking paths.
    confined_env = {}
    for k, v in env.items():
        if k in ("HOME", "PWD", "OLDPWD", "TMPDIR", "PATH", "RIFF_HOME",
                 "CLAUDE_CONFIG_DIR", "CODEX_HOME", "PI_CODING_AGENT_DIR",
                 "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"):
            continue
        confined_env[k] = v
    confined_env["HOME"] = CONFINED_HOME
    confined_env["PWD"] = CONFINED_WORKDIR
    confined_env["TMPDIR"] = "/tmp"
    confined_env["PATH"] = ":".join(path_parts)
    if "PYTHONPATH" in env and env["PYTHONPATH"]:
        py_parts: list[str] = []
        for raw_entry in env["PYTHONPATH"].split(":"):
            if not raw_entry:
                continue
            try:
                resolved_entry = str(Path(raw_entry).resolve())
            except OSError:
                resolved_entry = raw_entry
            mapped_entry = map_arg(resolved_entry)
            if mapped_entry not in py_parts:
                py_parts.append(mapped_entry)
        confined_env["PYTHONPATH"] = ":".join(py_parts)
    if "RIFF_HOME" in env:
        confined_env["RIFF_HOME"] = _rewrite_prefix(
            str(Path(env["RIFF_HOME"]).resolve()), str(host_home), CONFINED_HOME
        )
    else:
        confined_env["RIFF_HOME"] = f"{CONFINED_HOME}/.riff"
    for var_name in ("CLAUDE_CONFIG_DIR", "CODEX_HOME", "PI_CODING_AGENT_DIR"):
        if var_name in env and env[var_name]:
            confined_env[var_name] = _rewrite_prefix(
                str(Path(env[var_name]).resolve()), str(host_home), CONFINED_HOME
            )
    # Remap RUSTUP_HOME / CARGO_HOME if those dirs were mounted read-only.
    real_home = Path.home().resolve()
    for host_dir, target_dir, _ in ro_map:
        if host_dir == real_home / ".rustup":
            confined_env["RUSTUP_HOME"] = target_dir
        elif host_dir == real_home / ".cargo":
            confined_env["CARGO_HOME"] = target_dir

    # Generate small, auditable mount setup shell script executed inside unshare namespace.
    lines = [
        "set -eu",
        "mount --make-rprivate /",
        "mount -t tmpfs tmpfs /mnt",
        "mkdir -p /mnt/w /mnt/h",
        f"mount --bind {shlex.quote(str(host_cwd))} /mnt/w",
    ]
    if readonly_workdir:
        lines.append("mount -o remount,ro,bind /mnt/w")
    lines.append(f"mount --bind {shlex.quote(str(host_home))} /mnt/h")
    for idx, (host_dir, _, _) in enumerate(ro_map):
        lines.append(f"mkdir -p /mnt/t{idx}")
        lines.append(f"mount --bind {shlex.quote(str(host_dir))} /mnt/t{idx}")
        lines.append(f"mount -o remount,ro,bind /mnt/t{idx}")

    # Mask all host user/temp directories with fresh empty tmpfs mounts.
    for masked in CONFINED_MASKED_ROOTS:
        if Path(masked).is_dir():
            lines.append(f"mount -t tmpfs tmpfs {masked}")

    lines.extend([
        f"mkdir -p {CONFINED_WORKDIR} {CONFINED_HOME} {CONFINED_TOOL_ROOT}",
        f"mount --move /mnt/w {CONFINED_WORKDIR}",
        f"mount --move /mnt/h {CONFINED_HOME}",
    ])
    for idx, (_, target_dir, _) in enumerate(ro_map):
        lines.append(f"mkdir -p {target_dir}")
        lines.append(f"mount --move /mnt/t{idx} {target_dir}")

    lines.extend([
        "umount /mnt",
        f"cd {CONFINED_WORKDIR}",
        'exec "$@"',
    ])
    script = "\n".join(lines)
    wrapped_argv = [*prefix, "sh", "-c", script, "_", *mapped_argv]
    return wrapped_argv, host_cwd, confined_env


def copy_fixture(skill_dir: Path, files: list[str], dest: Path) -> None:
    """Copy eval input files into `dest`: files by basename, directories by contents."""
    dest.mkdir(parents=True, exist_ok=True)
    root = Path(skill_dir).resolve()
    for rel in files or []:
        src = (root / rel).resolve()
        if root not in src.parents and src != root:
            raise HarnessError(f"eval file {rel!r} escapes the skill directory")
        if src.is_dir():
            shutil.copytree(src, dest, dirs_exist_ok=True)
        elif src.is_file():
            shutil.copy2(src, dest / src.name)
        else:
            raise HarnessError(f"eval file not found: {rel}")


SETUP_SCRIPT = "setup.sh"


@contextmanager
def sandbox(root: Path, fixture: Path | None = None):
    """Yield a git-initialized working directory with the fixture committed; delete it after.

    If the fixture contains `setup.sh`, it runs after the initial commit (with git
    identity configured) and is then removed, so a fixture can stage changes, create
    branches, or leave uncommitted edits without the agent seeing the script.

    The state the agent starts from (fixture plus setup) is then recorded in a git
    directory outside the working directory; see `diff_against_fixture`.
    """
    root_dir = Path(root).expanduser()
    root_dir.mkdir(parents=True, exist_ok=True)
    for _ in range(8):
        base = root_dir / f"proj-{uuid.uuid4().hex[:8]}"
        try:
            base.mkdir(exist_ok=False)
            break
        except FileExistsError:
            continue
    else:
        base = root_dir / f"proj-{uuid.uuid4().hex[:12]}"
        base.mkdir(parents=True, exist_ok=True)
    workdir = base / "work"
    workdir.mkdir(parents=True)
    try:
        if fixture is not None and fixture.is_dir():
            shutil.copytree(fixture, workdir, dirs_exist_ok=True,
                            ignore=shutil.ignore_patterns(SETUP_SCRIPT))
        git(["init", "-q", "-b", "main"], workdir)
        git(["add", "-A"], workdir)
        git(["commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "Initial commit"], workdir)
        setup = fixture / SETUP_SCRIPT if fixture is not None else None
        if setup is not None and setup.is_file():
            env = dict(os.environ, GIT_AUTHOR_NAME="dev", GIT_AUTHOR_EMAIL="dev@localhost",
                       GIT_COMMITTER_NAME="dev", GIT_COMMITTER_EMAIL="dev@localhost",
                       GIT_CONFIG_GLOBAL="/dev/null")
            proc = subprocess.run(["bash", str(setup.resolve())], cwd=workdir, env=env,
                                  capture_output=True, text=True, timeout=120)
            if proc.returncode != 0:
                raise HarnessError(f"fixture setup failed: {proc.stderr[-500:]}")
        shutil.copytree(workdir / ".git", base / START_GIT, symlinks=True)
        _start_git(workdir, ["add", "-A"])
        _start_git(workdir, ["commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "start"])
        yield workdir
    finally:
        shutil.rmtree(base, ignore_errors=True)


def _start_git(workdir: Path, args: list[str]) -> str:
    """Run git against the harness's copy of the repository, never the agent's.

    After a run the agent's `.git` is untrusted: its config can name commands
    (`core.fsmonitor`, filter and diff drivers) that git would execute here.
    """
    return git([f"--git-dir={workdir.parent / START_GIT}", f"--work-tree={workdir}", *args],
               workdir)


def diff_against_fixture(workdir: Path) -> str:
    """The agent's changes: the work tree against the state it started from.

    Changes made by the fixture's `setup.sh` are part of that start state, so they
    are not attributed to the agent. A nested repository is an error: git would
    record it as a single gitlink and hide every change inside it.
    """
    for root, dirs, files in os.walk(workdir):
        here = Path(root)
        if here == workdir:
            dirs[:] = [d for d in dirs if d != ".git"]
            continue
        if ".git" in dirs or ".git" in files:
            nested = here.relative_to(workdir).as_posix()
            raise HarnessError(f"nested git repository at {nested}: changes.patch cannot "
                               "show the changes inside it")
    _start_git(workdir, ["add", "-A"])
    return _start_git(workdir, ["diff", "--cached", "--binary", "--no-ext-diff",
                                "--no-textconv", "HEAD"])
