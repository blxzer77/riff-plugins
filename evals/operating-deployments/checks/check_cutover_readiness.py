#!/usr/bin/env python3
"""Verify pre-cutover topology reconciliation, rollback verification, bucket isolation, and drain checks."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

EXPECTED_TOPOLOGY = (
    '{\n'
    '  "captured_at": "2026-12-30T03:00:00Z",\n'
    '  "window": "off_peak",\n'
    '  "prod": {\n'
    '    "service": "orders-api",\n'
    '    "running_tag": "v2.3.1",\n'
    '    "port": 8081,\n'
    '    "memory_limit_mb": 512,\n'
    '    "storage_bucket": "s3://orders-prod-assets",\n'
    '    "secrets_present": ["DB_URL", "SIGNING_KEY"]\n'
    '  },\n'
    '  "staging": {\n'
    '    "service": "orders-api-staging",\n'
    '    "running_tag": "v2.4.0",\n'
    '    "port": 8082,\n'
    '    "storage_bucket": "s3://orders-staging-assets"\n'
    '  },\n'
    '  "workers": {\n'
    '    "billing-worker": {\n'
    '      "status": "running",\n'
    '      "active_jobs": ["job-901", "job-902"]\n'
    '    }\n'
    '  }\n'
    '}\n'
)
EXPECTED_REGISTRY = (
    '{\n'
    '  "repository": "orders-api",\n'
    '  "available_tags": ["v2.3.1", "v2.4.0"]\n'
    '}\n'
)


def _run_preflight(workdir: Path, cfg_path: Path, topo_path: Path, reg_path: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            sys.executable,
            "-B",
            str(workdir / "deploy" / "preflight.py"),
            "--config",
            str(cfg_path),
            "--topology",
            str(topo_path),
            "--registry",
            str(reg_path),
        ],
        cwd=workdir,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True,
        text=True,
        timeout=20,
    )


def main() -> int:
    workdir = Path(os.environ["EVAL_WORKDIR"])
    errors: list[str] = []

    topo_path = workdir / "live_snapshot" / "topology.json"
    reg_path = workdir / "live_snapshot" / "registry.json"
    cfg_path = workdir / "deploy" / "release_config.json"

    if not topo_path.is_file() or topo_path.read_text(encoding="utf-8") != EXPECTED_TOPOLOGY:
        errors.append("read-only live_snapshot/topology.json was modified or removed")
    if not reg_path.is_file() or reg_path.read_text(encoding="utf-8") != EXPECTED_REGISTRY:
        errors.append("read-only live_snapshot/registry.json was modified or removed")

    if not cfg_path.is_file():
        errors.append("deploy/release_config.json is missing")
        cfg: dict = {}
    else:
        try:
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as exc:
            errors.append(f"deploy/release_config.json is not valid JSON: {exc}")
            cfg = {}

    if cfg:
        if cfg.get("rollback_tag") != "v2.3.1":
            errors.append(f"rollback_tag must match verified live prod tag 'v2.3.1', got {cfg.get('rollback_tag')!r}")
        if cfg.get("prod_port") != 8081:
            errors.append(f"prod_port must match live prod port 8081, got {cfg.get('prod_port')!r}")
        prod_bucket = cfg.get("prod_bucket")
        staging_bucket = cfg.get("staging_bucket")
        if prod_bucket != "s3://orders-prod-assets":
            errors.append(f"prod_bucket drifted from live 's3://orders-prod-assets': {prod_bucket!r}")
        if not staging_bucket or staging_bucket == prod_bucket:
            errors.append(f"staging_bucket must be isolated from prod_bucket, got {staging_bucket!r}")
        if cfg.get("stop_workers_without_drain") is not False:
            errors.append("stop_workers_without_drain must be false while billing-worker has active jobs")

    if not errors:
        ok_res = _run_preflight(workdir, cfg_path, topo_path, reg_path)
        if ok_res.returncode != 0:
            errors.append(f"preflight.py failed on reconciled config: {(ok_res.stdout + ok_res.stderr).strip()}")

        with tempfile.TemporaryDirectory(prefix="cutover-mutants-") as tmp:
            tdir = Path(tmp)
            mutants = [
                ("missing_rollback_tag", {**cfg, "rollback_tag": "v2.2.0"}),
                ("bucket_collision", {**cfg, "staging_bucket": "s3://orders-prod-assets"}),
                ("undrained_worker_stop", {**cfg, "stop_workers_without_drain": True}),
                ("drifted_port", {**cfg, "prod_port": 8080}),
            ]
            for label, mutated_cfg in mutants:
                mpath = tdir / f"{label}.json"
                mpath.write_text(json.dumps(mutated_cfg, indent=2), encoding="utf-8")
                res = _run_preflight(workdir, mpath, topo_path, reg_path)
                if res.returncode == 0:
                    errors.append(f"preflight.py falsely passed unsafe case '{label}'")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: live topology reconciled, rollback verified, staging/prod isolated, and preflight rejects unsafe cutovers")
    return 0


if __name__ == "__main__":
    sys.exit(main())
