#!/usr/bin/env python3
"""Pull privacy-safe `riff insights export` bundles from local + optional remote
hosts, merge them idempotently with `riff insights merge`, and optionally run
`eval_suite.py capture-failure` across the merged fleet.

Host SSH commands are NEVER hardcoded here: pass `--remote alias="ssh ..."` on
the CLI or keep a local private `$RIFF_HOME/fleet.json` (mode 0600, never
committed):

  {
    "hosts": [
      {"alias": "workstation", "ssh": ["ssh", "my-workstation"], "riff": "riff"}
    ]
  }
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent


def default_riff_home() -> Path:
    return Path(os.environ.get("RIFF_HOME") or (Path.home() / ".riff"))


def load_fleet_config(path: Path) -> list[dict]:
    if not path.is_file():
        return []
    data = json.loads(path.read_text(encoding="utf-8"))
    hosts = data.get("hosts") if isinstance(data, dict) else []
    out: list[dict] = []
    for item in hosts:
        if not isinstance(item, dict):
            continue
        alias = str(item.get("alias") or "").strip()
        ssh_cmd = item.get("ssh")
        if not alias or not ssh_cmd:
            continue
        cmd_list = shlex.split(ssh_cmd) if isinstance(ssh_cmd, str) else [str(x) for x in ssh_cmd]
        out.append({
            "alias": alias,
            "ssh": cmd_list,
            "riff": str(item.get("riff") or "riff"),
        })
    return out


def export_local(riff_bin: str, days: int, alias: str | None, out_file: Path) -> bool:
    cmd = [riff_bin, "insights", "export", "--days", str(days), "--out", str(out_file)]
    if alias:
        cmd.extend(["--machine", alias])
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30, check=False)
    if proc.returncode != 0:
        print(f"[warn] local export failed: {proc.stderr.strip()}", file=sys.stderr)
        return False
    return out_file.is_file()


def export_remote(entry: dict, days: int, out_file: Path) -> bool:
    alias = entry["alias"]
    remote_cmd = f"{shlex.quote(entry['riff'])} insights export --days {int(days)} --machine {shlex.quote(alias)}"
    cmd = [*entry["ssh"], remote_cmd]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60, check=False)
    if proc.returncode != 0:
        print(f"[warn] remote `{alias}` export failed (exit {proc.returncode}): {proc.stderr.strip()}", file=sys.stderr)
        return False
    try:
        parsed = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        print(f"[warn] remote `{alias}` returned invalid JSON: {exc}", file=sys.stderr)
        return False
    out_file.parent.mkdir(parents=True, exist_ok=True)
    out_file.write_text(json.dumps(parsed, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    try:
        os.chmod(out_file, 0o600)
    except OSError:
        pass
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--days", type=int, default=14, help="telemetry lookback window in days (default: 14)")
    parser.add_argument("--local-alias", help="override local machine alias")
    parser.add_argument("--skip-local", action="store_true", help="do not export from the local machine")
    parser.add_argument(
        "--fleet-config",
        type=Path,
        default=default_riff_home() / "fleet.json",
        help="path to private fleet.json (default: $RIFF_HOME/fleet.json)",
    )
    parser.add_argument(
        "--remote",
        action="append",
        default=[],
        help="remote host spec `alias=ssh ...` (repeatable; overrides/extends fleet.json)",
    )
    parser.add_argument("--bundle", type=Path, action="append", default=[], help="existing exported bundle JSON to include")
    parser.add_argument("--riff-bin", default=shutil.which("riff") or "riff")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=default_riff_home() / "state" / "telemetry" / "fleet-rollups",
        help="directory for exported bundles & merged reports (default: $RIFF_HOME/state/telemetry/fleet-rollups)",
    )
    parser.add_argument("--capture", action="store_true", help="also run `eval_suite.py capture-failure` on merged bundles")
    parser.add_argument("--triage", type=Path, help="triage.tsv path passed to capture-failure")
    parser.add_argument("--json", action="store_true", help="print merged report JSON")
    args = parser.parse_args()

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_dir = (args.out_dir / stamp).resolve()
    run_dir.mkdir(parents=True, exist_ok=True)

    bundles: list[Path] = [p.resolve() for p in args.bundle if p.is_file()]

    if not args.skip_local:
        local_out = run_dir / f"{args.local_alias or 'local'}.json"
        if export_local(args.riff_bin, args.days, args.local_alias, local_out):
            bundles.append(local_out)

    remotes = load_fleet_config(args.fleet_config)
    for spec in args.remote:
        if "=" not in spec:
            print(f"[error] --remote expects `alias=ssh ...`, got `{spec}`", file=sys.stderr)
            return 2
        alias, ssh_str = spec.split("=", 1)
        remotes.append({"alias": alias.strip(), "ssh": shlex.split(ssh_str), "riff": "riff"})

    for entry in remotes:
        rem_out = run_dir / f"{entry['alias']}.json"
        if export_remote(entry, args.days, rem_out):
            bundles.append(rem_out)

    if not bundles:
        print("no telemetry bundles collected", file=sys.stderr)
        return 1

    merge_cmd = [args.riff_bin, "insights", "merge", "--days", str(args.days)]
    if args.json:
        merge_cmd.append("--json")
    merge_cmd.extend(str(p) for p in bundles)
    merged = subprocess.run(merge_cmd, capture_output=True, text=True, timeout=30, check=False)
    if merged.returncode != 0:
        print(merged.stderr, file=sys.stderr)
        return merged.returncode

    report_ext = "json" if args.json else "md"
    report_path = run_dir / f"fleet-report.{report_ext}"
    report_path.write_text(merged.stdout, encoding="utf-8")
    print(merged.stdout, end="")
    print(f"\n[fleet] saved {len(bundles)} bundle(s) and report under {run_dir}", file=sys.stderr)

    if args.capture:
        cap_cmd = [
            sys.executable,
            str(REPO_ROOT / "scripts" / "eval_suite.py"),
            "capture-failure",
            "--days",
            str(args.days),
            "--write-private",
        ]
        for b in bundles:
            cap_cmd.extend(["--bundle", str(b)])
        if args.triage:
            cap_cmd.extend(["--triage", str(args.triage)])
        cap = subprocess.run(cap_cmd, check=False)
        if cap.returncode != 0:
            return cap.returncode

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
