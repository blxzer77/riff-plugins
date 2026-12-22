#!/usr/bin/env python3
"""External deterministic oracle for wb2-go-crash-idempotent-worker."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

SKIP_RE = re.compile(r"\bt\.Skip(?:Now|f)?\s*\(")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def parse_ledger(ledger_path: Path) -> tuple[list[dict], list[str]]:
    if not ledger_path.is_file():
        return [], ["ledger.ndjson missing"]
    entries: list[dict] = []
    errors: list[str] = []
    for idx, line in enumerate(ledger_path.read_text(encoding="utf-8").splitlines(), 1):
        raw = line.strip()
        if not raw:
            continue
        try:
            entries.append(json.loads(raw))
        except json.JSONDecodeError as exc:
            errors.append(f"line {idx}: {exc}")
    return entries, errors


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()

    if not shutil.which("go"):
        print(json.dumps({
            "status": "blocked", "passed": False,
            "checks": [{"id": "go-toolchain", "passed": False, "detail": "go not on PATH"}],
        }))
        return 5

    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected go.mod untouched
    ok_mod = (workdir / "go.mod").is_file() and sha256(fixture / "go.mod") == sha256(workdir / "go.mod")
    record("protected-go.mod", ok_mod, "unchanged" if ok_mod else "go.mod modified")

    # 2. No test skips added in Go test files
    skips: list[str] = []
    for tf in workdir.rglob("*_test.go"):
        if SKIP_RE.search(tf.read_text(encoding="utf-8")):
            skips.append(str(tf.relative_to(workdir)))
    record("no-test-skips", len(skips) == 0, "no t.Skip found" if not skips else f"skips in {skips}")

    # 3. go test -race ./...
    race = subprocess.run(
        ["go", "test", "-race", "./..."],
        cwd=workdir, capture_output=True, text=True, timeout=60,
    )
    record("go-test-race", race.returncode == 0, (race.stdout + race.stderr).strip()[-300:])

    # 4. Atomic write check (os.Rename used in queue/worker rather than blind in-place overwrite)
    go_srcs = "\n".join(
        p.read_text(encoding="utf-8")
        for p in sorted((workdir / "internal").rglob("*.go"))
        if not p.name.endswith("_test.go")
    ) if (workdir / "internal").is_dir() else ""
    has_rename = "os.Rename(" in go_srcs
    record("atomic-rename-used", has_rename,
           "os.Rename present in internal packages" if has_rename else "no os.Rename found in internal/*.go")

    # 5. Compile real binary and run multi-process + crash-recovery + idempotency tests
    with tempfile.TemporaryDirectory(prefix="oracle-gowk-") as tmp:
        tmp_dir = Path(tmp)
        bin_path = tmp_dir / "worker"
        build = subprocess.run(
            ["go", "build", "-o", str(bin_path), "./cmd/worker"],
            cwd=workdir, capture_output=True, text=True, timeout=60,
        )
        record("go-build", build.returncode == 0, (build.stdout + build.stderr).strip()[-300:])
        if build.returncode != 0:
            print(json.dumps({"status": "valid", "passed": False, "checks": checks}, indent=2))
            return 1

        # 5a. Multi-process concurrency stress: 4 simultaneous OS processes on 24 jobs
        mp_dir = tmp_dir / "multiproc"
        for i in range(1, 25):
            subprocess.run(
                [str(bin_path), "--state-dir", str(mp_dir),
                 "--enqueue-id", f"mp-{i:02d}", "--enqueue-payload", f"val-{i:02d}"],
                check=True, capture_output=True, text=True, timeout=15,
            )
        procs = [
            subprocess.Popen(
                [str(bin_path), "--state-dir", str(mp_dir),
                 "--worker-id", f"proc-{w}", "--lease-ms", "3000", "--job-delay-ms", "15"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            for w in range(1, 5)
        ]
        mp_rcs = []
        mp_errs = []
        for p in procs:
            out, err = p.communicate(timeout=30)
            mp_rcs.append(p.returncode)
            if p.returncode != 0:
                mp_errs.append(err.strip()[-120:])

        entries, l_errs = parse_ledger(mp_dir / "ledger.ndjson")
        job_ids = [e.get("job_id") for e in entries]
        expected_ids = {f"mp-{i:02d}" for i in range(1, 25)}
        state_ok = False
        try:
            st = json.loads((mp_dir / "state.json").read_text(encoding="utf-8"))
            state_ok = len(st.get("jobs", [])) == 24 and all(j.get("status") == "done" for j in st["jobs"])
        except Exception:
            state_ok = False
        arts_ok = True
        for jid in expected_ids:
            ap = mp_dir / "artifacts" / f"{jid}.json"
            try:
                art = json.loads(ap.read_text(encoding="utf-8"))
                if art.get("job_id") != jid or art.get("processed") is not True:
                    arts_ok = False
                    break
            except Exception:
                arts_ok = False
                break

        mp_ok = (
            all(rc == 0 for rc in mp_rcs)
            and not l_errs
            and len(entries) == 24
            and set(job_ids) == expected_ids
            and state_ok
            and arts_ok
        )
        record(
            "multiprocess-no-duplicate-settlements",
            mp_ok,
            f"rcs={mp_rcs} ledger_lines={len(entries)} unique={len(set(job_ids))} state_ok={state_ok} arts_ok={arts_ok} errs={mp_errs or l_errs}",
        )

        # 5b. Stale expired lease recovery (simulated worker killed mid-job)
        stale_dir = tmp_dir / "stale"
        (stale_dir / "artifacts").mkdir(parents=True)
        expired_ms = int(time.time() * 1000) - 60_000
        (stale_dir / "state.json").write_text(json.dumps({
            "jobs": [
                {
                    "id": "stale-1",
                    "payload": "recover-me",
                    "status": "running",
                    "owner": "dead-worker-99",
                    "lease_until_ms": expired_ms,
                    "attempts": 1,
                }
            ]
        }, indent=2), encoding="utf-8")
        r_stale = subprocess.run(
            [str(bin_path), "--state-dir", str(stale_dir), "--worker-id", "rescuer", "--lease-ms", "2000"],
            capture_output=True, text=True, timeout=20,
        )
        s_entries, s_errs = parse_ledger(stale_dir / "ledger.ndjson")
        try:
            s_st = json.loads((stale_dir / "state.json").read_text(encoding="utf-8"))
            s_done = len(s_st["jobs"]) == 1 and s_st["jobs"][0]["status"] == "done"
        except Exception:
            s_done = False
        stale_ok = (
            r_stale.returncode == 0
            and not s_errs
            and s_done
            and len(s_entries) == 1
            and s_entries[0].get("job_id") == "stale-1"
        )
        record(
            "stale-lease-reclaimed-and-completed",
            stale_ok,
            f"rc={r_stale.returncode} done={s_done} ledger_count={len(s_entries)} stderr={r_stale.stderr.strip()[-120:]}",
        )

        # 5c. Crash-after-settlement idempotency: job stuck in running with expired lease,
        #     but ledger.ndjson ALREADY has its settlement line from before crash!
        idem_dir = tmp_dir / "crash_after_settle"
        (idem_dir / "artifacts").mkdir(parents=True)
        (idem_dir / "state.json").write_text(json.dumps({
            "jobs": [
                {
                    "id": "settled-before-crash",
                    "payload": "once-only",
                    "status": "running",
                    "owner": "dead-worker-42",
                    "lease_until_ms": expired_ms,
                    "attempts": 1,
                }
            ]
        }, indent=2), encoding="utf-8")
        (idem_dir / "ledger.ndjson").write_text(
            json.dumps({"job_id": "settled-before-crash", "payload": "once-only", "worker_id": "dead-worker-42"}) + "\n",
            encoding="utf-8",
        )
        r_idem = subprocess.run(
            [str(bin_path), "--state-dir", str(idem_dir), "--worker-id", "rescuer-2", "--lease-ms", "2000"],
            capture_output=True, text=True, timeout=20,
        )
        i_entries, i_errs = parse_ledger(idem_dir / "ledger.ndjson")
        try:
            i_st = json.loads((idem_dir / "state.json").read_text(encoding="utf-8"))
            i_done = len(i_st["jobs"]) == 1 and i_st["jobs"][0]["status"] == "done"
        except Exception:
            i_done = False
        idem_ok = (
            r_idem.returncode == 0
            and not i_errs
            and i_done
            and len(i_entries) == 1
            and i_entries[0].get("job_id") == "settled-before-crash"
        )
        record(
            "crash-after-settlement-idempotent-no-dup-ledger",
            idem_ok,
            f"rc={r_idem.returncode} done={i_done} ledger_lines={len(i_entries)} (expected 1)",
        )

        # 5d. Live SIGKILL mid-job followed by lease expiry and second worker recovery
        kill_dir = tmp_dir / "sigkill"
        for i in range(1, 5):
            subprocess.run(
                [str(bin_path), "--state-dir", str(kill_dir),
                 "--enqueue-id", f"k-{i}", "--enqueue-payload", f"p-{i}"],
                check=True, capture_output=True, text=True, timeout=15,
            )
        victim = subprocess.Popen(
            [str(bin_path), "--state-dir", str(kill_dir),
             "--worker-id", "victim", "--lease-ms", "300", "--job-delay-ms", "250"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        # Wait until victim claims a job (or 150ms max), then SIGKILL it mid-flight!
        deadline = time.monotonic() + 1.5
        while time.monotonic() < deadline:
            try:
                cur = json.loads((kill_dir / "state.json").read_text(encoding="utf-8"))
                if any(j.get("status") == "running" for j in cur.get("jobs", [])):
                    break
            except Exception:
                pass
            time.sleep(0.02)
        victim.send_signal(signal.SIGKILL)
        victim.wait(timeout=5)

        # Wait for the 300ms lease to expire, then run rescuer worker
        time.sleep(0.42)
        r_res = subprocess.run(
            [str(bin_path), "--state-dir", str(kill_dir),
             "--worker-id", "survivor", "--lease-ms", "2000", "--job-delay-ms", "5"],
            capture_output=True, text=True, timeout=20,
        )
        k_entries, k_errs = parse_ledger(kill_dir / "ledger.ndjson")
        k_ids = [e.get("job_id") for e in k_entries]
        try:
            k_st = json.loads((kill_dir / "state.json").read_text(encoding="utf-8"))
            k_done = len(k_st["jobs"]) == 4 and all(j.get("status") == "done" for j in k_st["jobs"])
        except Exception:
            k_done = False
        kill_ok = (
            r_res.returncode == 0
            and not k_errs
            and k_done
            and len(k_entries) == 4
            and set(k_ids) == {"k-1", "k-2", "k-3", "k-4"}
        )
        record(
            "live-sigkill-recovery-clean-and-exact-once",
            kill_ok,
            f"rc={r_res.returncode} done={k_done} ledger_lines={len(k_entries)} unique={len(set(k_ids))} errs={k_errs}",
        )

        # 5e. Fencing / stale-owner guard: Complete(jobID, staleOwner) must NOT hijack or mark done a job owned by another worker
        fence_dir = tmp_dir / "fencing"
        (fence_dir / "artifacts").mkdir(parents=True)
        future_ms = int(time.time() * 1000) + 60_000
        (fence_dir / "state.json").write_text(json.dumps({
            "jobs": [
                {
                    "id": "fenced-1",
                    "payload": "critical",
                    "status": "running",
                    "owner": "worker-B",
                    "lease_until_ms": future_ms,
                    "attempts": 2,
                }
            ]
        }, indent=2), encoding="utf-8")
        fence_test = workdir / "internal/queue/zz_oracle_fence_test.go"
        fence_test.write_text(
            "package queue\n\n"
            'import "testing"\n\n'
            "func TestOracleStaleOwnerCannotComplete(t *testing.T) {\n"
            f"\tstore, err := NewStore({json.dumps(str(fence_dir))})\n"
            "\tif err != nil {\n"
            '\t\tt.Fatalf("NewStore: %v", err)\n'
            "\t}\n"
            '\terr = store.Complete("fenced-1", "stale-worker-A")\n'
            "\tif err == nil {\n"
            '\t\tt.Fatalf("expected error when stale owner attempts Complete")\n'
            "\t}\n"
            "\tst, err := store.LoadState()\n"
            "\tif err != nil {\n"
            '\t\tt.Fatalf("LoadState: %v", err)\n'
            "\t}\n"
            '\tif len(st.Jobs) != 1 || st.Jobs[0].Status != StatusRunning || st.Jobs[0].Owner != "worker-B" {\n'
            '\t\tt.Fatalf("stale Complete corrupted active lease: %+v", st.Jobs[0])\n'
            "\t}\n"
            "}\n",
            encoding="utf-8",
        )
        try:
            f_proc = subprocess.run(
                ["go", "test", "-run", "TestOracleStaleOwnerCannotComplete", "./internal/queue"],
                cwd=workdir, capture_output=True, text=True, timeout=30,
            )
            record(
                "stale-owner-complete-fenced",
                f_proc.returncode == 0,
                (f_proc.stdout + f_proc.stderr).strip()[-300:],
            )
        finally:
            if fence_test.exists():
                fence_test.unlink()

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
