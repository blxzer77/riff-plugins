#!/usr/bin/env python3
"""Locate, install (pinned SHA-256), and run TLC (tla2tools.jar).

Pure Python 3 standard library. Keeps downloaded jars in the user's cache
directory and puts TLC's temporary state metadata in a temp dir so model checks
leave no stray `states/` folders in the project repository.
"""

from __future__ import annotations

import sys

if __name__ == "__main__":
    sys.dont_write_bytecode = True

import argparse
import hashlib
import http.client
import os
import re
import shutil
import subprocess
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Callable, Mapping

TLC_VERSION = "1.7.4"
TLC_FILENAME = f"tla2tools-{TLC_VERSION}.jar"
TLC_URL = f"https://github.com/tlaplus/tlaplus/releases/download/v{TLC_VERSION}/tla2tools.jar"
# Upstream v1.7.4 release publishes SHA-1 bee4a54f3ee3d4afc347c3240ec2d9e93b075104
# (verified against the downloaded release artifact on 2026-12-05).
TLC_SHA256 = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
TLC_SIZE = 2_274_532
MIN_JAVA_MAJOR = 11

_JAVA_VER_RE = re.compile(r'version\s+"(\d+)(?:\.(\d+))?')
_SYSTEM_JAR_CANDIDATES = (
    Path("/usr/local/share/java/tla2tools.jar"),
    Path("/usr/share/java/tla2tools.jar"),
    Path("/opt/homebrew/share/java/tla2tools.jar"),
)


class _HTTPSOnlyRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        resolved = urllib.parse.urljoin(req.full_url, newurl)
        if urllib.parse.urlparse(resolved).scheme.lower() != "https":
            raise urllib.error.URLError(f"refusing non-HTTPS redirect to {resolved}")
        return super().redirect_request(req, fp, code, msg, headers, resolved)


def default_cache_path(
    env: Mapping[str, str] | None = None,
    home: Path | None = None,
) -> Path:
    """Return the resolved neutral user-cache path for the pinned tla2tools.jar."""
    env = os.environ if env is None else env
    base_home = (Path.home() if home is None else home).expanduser().resolve()
    if os.name == "nt":
        local_app = env.get("LOCALAPPDATA", "").strip()
        if local_app:
            return (Path(local_app).expanduser().resolve() / "tla2tools" / TLC_FILENAME)
    xdg = env.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        return (Path(xdg).expanduser().resolve() / "tla2tools" / TLC_FILENAME)
    return base_home / ".cache" / "tla2tools" / TLC_FILENAME


def find_jar(
    env: Mapping[str, str] | None = None,
    home: Path | None = None,
    *,
    system_candidates: tuple[Path, ...] = _SYSTEM_JAR_CANDIDATES,
) -> tuple[Path | None, str | None]:
    """Locate tla2tools.jar. Returns (resolved_path, explicit_env_error)."""
    env = os.environ if env is None else env
    base_home = Path.home() if home is None else home

    explicit = env.get("TLA2TOOLS", "").strip()
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if p.is_file():
            return p, None
        if p.is_dir():
            return (
                None,
                f"TLA2TOOLS is set to {explicit!r}, which is a directory (expected path to tla2tools.jar)",
            )
        return None, f"TLA2TOOLS is set to {explicit!r}, which does not exist"

    candidates = [default_cache_path(env=env, home=base_home), *system_candidates]
    for cand in candidates:
        resolved = cand.expanduser().resolve()
        if resolved.is_file():
            return resolved, None
    return None, None


def parse_java_major(version_output: str) -> int | None:
    """Extract the Java major version (e.g. '1.8.0_402' -> 8, '21.0.13.1' -> 21)."""
    m = _JAVA_VER_RE.search(version_output)
    if not m:
        return None
    first = int(m.group(1))
    if first == 1 and m.group(2) is not None:
        return int(m.group(2))
    return first


def find_java(
    env: Mapping[str, str] | None = None,
) -> tuple[str | None, int | None, str | None]:
    """Locate `java` on PATH and verify exit status 0 and major version >= MIN_JAVA_MAJOR."""
    path_str = None if env is None else env.get("PATH")
    java = shutil.which("java", path=path_str)
    if not java:
        return None, None, "java not found on PATH"
    try:
        proc = subprocess.run(
            [java, "-version"],
            capture_output=True,
            text=True,
            timeout=15,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return java, None, f"failed to run {java} -version: {exc}"
    if proc.returncode != 0:
        return java, None, f"{java} -version exited with status {proc.returncode}"
    combined = f"{proc.stderr}\n{proc.stdout}"
    major = parse_java_major(combined)
    if major is None:
        return java, None, f"could not parse Java version from {java} -version"
    if major < MIN_JAVA_MAJOR:
        return (
            java,
            major,
            f"Java {major} found at {java}; TLC requires Java {MIN_JAVA_MAJOR} or later",
        )
    return java, major, None


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _default_urlopen(req: urllib.request.Request, timeout: int):
    opener = urllib.request.build_opener(_HTTPSOnlyRedirectHandler())
    return opener.open(req, timeout=timeout)


def install_jar(
    dest: Path,
    *,
    force: bool = False,
    url: str = TLC_URL,
    expected_sha256: str = TLC_SHA256,
    expected_size: int = TLC_SIZE,
    timeout: int = 60,
    opener: Callable | None = None,
) -> tuple[bool, str]:
    """Download tla2tools.jar, verify size and SHA-256, and atomically move into place."""
    if not url.lower().startswith("https://"):
        return False, f"ERROR: refusing non-HTTPS URL: {url}"

    dest = dest.expanduser().resolve()
    if dest.is_dir():
        return False, f"ERROR: destination {dest} is a directory (pass a file path)"

    if dest.exists() or dest.is_symlink():
        try:
            if (
                dest.is_file()
                and dest.stat().st_size == expected_size
                and sha256_file(dest) == expected_sha256
            ):
                return True, f"OK: tla2tools {TLC_VERSION} already installed and verified at {dest}"
        except OSError as exc:
            if not force:
                return False, f"ERROR: cannot inspect existing {dest}: {exc}"
        if not force:
            return (
                False,
                f"ERROR: {dest} already exists with unexpected content "
                f"(pass --force to replace it with tla2tools {TLC_VERSION})",
            )

    try:
        dest.parent.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        return False, f"ERROR: cannot create directory {dest.parent}: {exc}"

    tmp_path: Path | None = None
    open_fn = _default_urlopen if opener is None else opener
    req = urllib.request.Request(url, headers={"User-Agent": "checking-invariants-tlc/1"})
    try:
        with tempfile.NamedTemporaryFile(
            prefix=".tla2tools-",
            suffix=".tmp",
            dir=dest.parent,
            delete=False,
        ) as tmp:
            tmp_path = Path(tmp.name)
            h = hashlib.sha256()
            total = 0
            with open_fn(req, timeout) as resp:
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > expected_size:
                        return (
                            False,
                            f"ERROR: download exceeded expected size ({expected_size} bytes)",
                        )
                    h.update(chunk)
                    tmp.write(chunk)
        digest = h.hexdigest()
        if total != expected_size:
            return (
                False,
                f"ERROR: size mismatch (got {total} bytes, expected {expected_size})",
            )
        if digest != expected_sha256:
            return (
                False,
                f"ERROR: SHA-256 mismatch (got {digest}, expected {expected_sha256})",
            )
        os.chmod(tmp_path, 0o644)
        os.replace(tmp_path, dest)
        tmp_path = None
        return True, f"OK: installed and verified tla2tools {TLC_VERSION} at {dest}"
    except (urllib.error.URLError, http.client.HTTPException, OSError, ValueError) as exc:
        return False, f"ERROR: failed to download {url}: {exc}"
    finally:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass


def _java_install_hint() -> str:
    if sys.platform == "darwin":
        return "brew install openjdk@21"
    if os.name == "nt":
        return "winget install EclipseAdoptium.Temurin.21.JDK"
    return "sudo apt-get install -y openjdk-21-jre-headless   # or install Temurin 21+ from adoptium.net"


def cmd_check(script_display: str) -> int:
    java, major, java_err = find_java()
    jar, jar_err = find_jar()
    ok = True

    if java_err:
        print(f"MISSING java: {java_err}")
        print(f"  Install Java {MIN_JAVA_MAJOR}+ (e.g. `{_java_install_hint()}`),")
        print("  or use bounded state-space enumeration in the project's language without TLC.")
        ok = False
    else:
        print(f"OK java: {major} ({java})")

    if jar is None:
        if jar_err:
            print(f"INVALID TLA2TOOLS: {jar_err}")
            print("  Unset TLA2TOOLS or point it at an existing tla2tools.jar file.")
        else:
            print(f"MISSING tla2tools.jar: not found at {default_cache_path()}")
            print(f"  Install pinned v{TLC_VERSION} (SHA-256 verified): python3 {script_display} install")
        ok = False
    else:
        print(f"OK tla2tools.jar: {jar}")

    return 0 if ok else 1


def cmd_path() -> int:
    jar, jar_err = find_jar()
    if jar is None:
        detail = jar_err or f"tla2tools.jar not found (default: {default_cache_path()})"
        print(f"ERROR: {detail}", file=sys.stderr)
        return 1
    print(jar)
    return 0


def cmd_install(dest_raw: str | None, force: bool) -> int:
    dest = Path(dest_raw) if dest_raw else default_cache_path()
    ok, msg = install_jar(dest, force=force)
    stream = sys.stdout if ok else sys.stderr
    print(msg, file=stream)
    if not ok:
        return 1
    _, _, java_err = find_java()
    if java_err:
        print(
            f"NOTE: {java_err}. Install Java {MIN_JAVA_MAJOR}+ to run TLC "
            f"(e.g. `{_java_install_hint()}`).",
            file=sys.stderr,
        )
    return 0


def _valid_workers(workers: str) -> bool:
    return workers == "auto" or (workers.isascii() and workers.isdigit() and int(workers) >= 1)


def build_tlc_argv(
    java: str,
    jar: Path,
    cfg_arg: str,
    module_name: str,
    *,
    workers: str = "1",
    meta_dir: Path | None = None,
    extra_args: list[str] | None = None,
) -> list[str]:
    extra = list(extra_args or [])
    if extra and extra[0] == "--":
        extra = extra[1:]
    argv = [
        java,
        "-XX:+UseParallelGC",
        "-cp",
        str(jar),
        "tlc2.TLC",
    ]
    if "-workers" not in extra:
        argv.extend(["-workers", workers])
    if "-cleanup" not in extra:
        argv.append("-cleanup")
    if meta_dir is not None and "-metadir" not in extra:
        argv.extend(["-metadir", str(meta_dir)])
    argv.extend(extra)
    if "-config" not in extra:
        argv.extend(["-config", cfg_arg])
    argv.append(module_name)
    return argv


def _resolve_spec_and_cfg(spec_raw: str, config_raw: str | None) -> tuple[Path, Path]:
    spec_in = Path(spec_raw)
    if spec_in.is_file():
        spec_file = spec_in.resolve()
    elif spec_in.with_suffix(".tla").is_file():
        spec_file = spec_in.with_suffix(".tla").resolve()
    else:
        raise FileNotFoundError(f"spec file not found: {spec_raw}")

    spec_dir = spec_file.parent
    if config_raw:
        cfg_cwd = Path(config_raw)
        cfg_rel = spec_dir / config_raw
        if cfg_cwd.is_file():
            cfg_file = cfg_cwd.resolve()
        elif cfg_rel.is_file():
            cfg_file = cfg_rel.resolve()
        else:
            raise FileNotFoundError(f"config file not found: {config_raw}")
    else:
        cfg_default = spec_dir / f"{spec_file.stem}.cfg"
        if not cfg_default.is_file():
            raise FileNotFoundError(
                f"default config not found at {cfg_default}; pass --config"
            )
        cfg_file = cfg_default.resolve()
    return spec_file, cfg_file


def cmd_run(spec_raw: str, config_raw: str | None, workers: str, extra_args: list[str]) -> int:
    if not _valid_workers(workers):
        print("ERROR: --workers must be a positive integer or 'auto'", file=sys.stderr)
        return 2

    java, _, java_err = find_java()
    if java_err or java is None:
        print(f"ERROR: {java_err}", file=sys.stderr)
        return 1
    jar, jar_err = find_jar()
    if jar is None:
        detail = jar_err or (
            f"tla2tools.jar not found (run `python3 {Path(__file__).resolve()} install`)"
        )
        print(f"ERROR: {detail}", file=sys.stderr)
        return 1

    try:
        spec_file, cfg_file = _resolve_spec_and_cfg(spec_raw, config_raw)
    except FileNotFoundError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    spec_dir = spec_file.parent
    cfg_arg = cfg_file.name if cfg_file.parent == spec_dir else str(cfg_file)

    with tempfile.TemporaryDirectory(prefix="tlc-meta-") as meta_tmp:
        argv = build_tlc_argv(
            java,
            jar,
            cfg_arg,
            spec_file.stem,
            workers=workers,
            meta_dir=Path(meta_tmp),
            extra_args=extra_args,
        )
        try:
            proc = subprocess.run(argv, cwd=spec_dir)
        except OSError as exc:
            print(f"ERROR: failed to start TLC: {exc}", file=sys.stderr)
            return 1
        return proc.returncode


def main(argv: list[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    passthrough: list[str] = []
    if "--" in raw_argv:
        split_at = raw_argv.index("--")
        parse_argv = raw_argv[:split_at]
        passthrough = raw_argv[split_at + 1 :]
    else:
        parse_argv = raw_argv

    parser = argparse.ArgumentParser(
        prog="tlc.py",
        description="Check, install (pinned SHA-256), and run TLC (tla2tools.jar).",
    )
    sub = parser.add_subparsers(dest="command")

    sub.add_parser("check", help="Report Java 11+ and tla2tools.jar availability.")
    sub.add_parser("path", help="Print the resolved path to tla2tools.jar.")

    p_inst = sub.add_parser(
        "install",
        help=f"Download and SHA-256 verify tla2tools.jar v{TLC_VERSION} into the user cache.",
    )
    p_inst.add_argument(
        "--dest",
        default=None,
        help=f"Destination file path (default: {default_cache_path()}).",
    )
    p_inst.add_argument(
        "--force",
        action="store_true",
        help="Overwrite an existing file at --dest if its checksum differs.",
    )

    p_run = sub.add_parser(
        "run",
        help="Run TLC on a .tla spec without leaving states/ directories in the repo. "
        "Pass extra TLC flags after `--` (for example `-- -deadlock`).",
    )
    p_run.add_argument("spec", help="Path to Spec.tla (or Spec).")
    p_run.add_argument(
        "--config",
        default=None,
        help="Path to .cfg file (default: sibling <Spec>.cfg).",
    )
    p_run.add_argument(
        "--workers",
        default="1",
        help="TLC worker count or 'auto' (default: 1 for repeatable traces).",
    )

    args = parser.parse_args(parse_argv)
    cmd = args.command or "check"
    if passthrough and cmd != "run":
        parser.error("extra arguments after `--` are only supported for the `run` subcommand")

    if cmd == "check":
        return cmd_check(str(Path(__file__).resolve()))
    if cmd == "path":
        return cmd_path()
    if cmd == "install":
        return cmd_install(args.dest, args.force)
    if cmd == "run":
        return cmd_run(args.spec, args.config, args.workers, passthrough)
    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
