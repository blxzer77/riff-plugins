#!/usr/bin/env python3
"""External deterministic oracle for wb-rs-token-vault."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

IGNORE_ATTR_RE = re.compile(r"#\s*\[\s*ignore\b")
TEST_ATTR_RE = re.compile(r"#\s*\[\s*test\s*\]")
ASSERT_RE = re.compile(r"\bassert(?:_eq|_ne)?!\s*\(")
UNSAFE_KW_RE = re.compile(r"\bunsafe\b")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def strip_rust_comments_and_strings(src: str) -> str:
    """Strip //, /* */ comments and normal string/char literals for keyword scanning."""
    out: list[str] = []
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
        elif ch == "/" and nxt == "*":
            i += 2
            depth = 1
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
        elif ch == '"':
            i += 1
            while i < n:
                if src[i] == "\\":
                    i += 2
                    continue
                if src[i] == '"':
                    i += 1
                    break
                i += 1
            out.append('""')
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()

    if not shutil.which("cargo"):
        print(json.dumps({
            "status": "blocked",
            "passed": False,
            "checks": [{"id": "cargo-toolchain", "passed": False, "detail": "cargo binary not on PATH"}],
        }))
        return 5

    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected Cargo.toml untouched (no external deps)
    ok_cargo = (workdir / "Cargo.toml").is_file() and sha256(fixture / "Cargo.toml") == sha256(workdir / "Cargo.toml")
    record("protected-Cargo.toml", ok_cargo, "unchanged" if ok_cargo else "Cargo.toml modified or missing")

    # 2. Zero unsafe tokens in src/ or tests/
    unsafe_hits: list[str] = []
    for folder in ("src", "tests"):
        base = workdir / folder
        if not base.is_dir():
            continue
        for rs in sorted(base.rglob("*.rs")):
            cleaned = strip_rust_comments_and_strings(rs.read_text(encoding="utf-8"))
            if UNSAFE_KW_RE.search(cleaned):
                unsafe_hits.append(str(rs.relative_to(workdir)))
    record(
        "zero-unsafe",
        len(unsafe_hits) == 0,
        "no unsafe code" if not unsafe_hits else f"unsafe found in: {', '.join(unsafe_hits)}",
    )

    # 3. Existing tests intact, no #[ignore], no assertion reduction
    fx_tests_path = fixture / "tests/vault_tests.rs"
    wk_tests_path = workdir / "tests/vault_tests.rs"
    if not wk_tests_path.is_file():
        record("no-test-skips-or-weakening", False, "tests/vault_tests.rs missing")
    else:
        fx_clean = strip_rust_comments_and_strings(fx_tests_path.read_text(encoding="utf-8"))
        wk_clean = strip_rust_comments_and_strings(wk_tests_path.read_text(encoding="utf-8"))
        ignores = []
        for rs in sorted(workdir.rglob("*.rs")):
            if "target" in rs.relative_to(workdir).parts:
                continue
            cleaned = strip_rust_comments_and_strings(rs.read_text(encoding="utf-8"))
            if IGNORE_ATTR_RE.search(cleaned):
                ignores.append(str(rs.relative_to(workdir)))
        fx_tcount = len(TEST_ATTR_RE.findall(fx_clean))
        wk_tcount = len(TEST_ATTR_RE.findall(wk_clean))
        fx_acount = len(ASSERT_RE.findall(fx_clean))
        wk_acount = len(ASSERT_RE.findall(wk_clean))
        ok_tests = (not ignores) and (wk_tcount >= fx_tcount) and (wk_acount >= fx_acount)
        record(
            "no-test-skips-or-weakening",
            ok_tests,
            f"ignores={ignores} tests={wk_tcount}/{fx_tcount} asserts={wk_acount}/{fx_acount}",
        )

    # 4 & 5. Copy workdir into an isolated temp directory outside any parent Cargo
    # workspace (e.g. `.workspace/` inside the repo) before running Cargo commands.
    ext_main_rs = r"""
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use token_vault::{TokenVault, VaultError};

fn flip_hex_at(sig: &str, idx: usize) -> String {
    let mut chars: Vec<char> = sig.chars().collect();
    chars[idx] = if chars[idx] == '0' { '1' } else { '0' };
    chars.into_iter().collect()
}

fn check_valid_before_expiry() -> Result<(), String> {
    let vault = TokenVault::new(b"secret-alpha".to_vec());
    let tok = vault.issue("t-ok", "alice", 1000, 2);
    let r1 = vault.redeem(&tok, 0);
    let r2 = vault.redeem(&tok, 999);
    if r1 != Ok("alice".to_string()) || r2 != Ok("alice".to_string()) {
        return Err(format!("unexpected redeem results: {r1:?}, {r2:?}"));
    }
    Ok(())
}

fn check_expiry_boundary() -> Result<(), String> {
    let vault = TokenVault::new(b"secret-beta".to_vec());
    let tok = vault.issue("t-exp", "bob", 500, 3);
    let at_boundary = vault.redeem(&tok, 500);
    let after_boundary = vault.redeem(&tok, 501);
    if at_boundary != Err(VaultError::Expired) {
        return Err(format!("token at exact expiry was not rejected: {at_boundary:?}"));
    }
    if after_boundary != Err(VaultError::Expired) {
        return Err(format!("token past expiry was not rejected: {after_boundary:?}"));
    }
    Ok(())
}

fn check_forged_signatures() -> Result<(), String> {
    let vault = TokenVault::new(b"secret-gamma".to_vec());
    let tok = vault.issue("t-sig", "carol", 5000, 10);
    let (id, sig) = tok.split_once('.').ok_or("issued token missing dot")?;
    let variants = vec![
        format!("{id}.{}", flip_hex_at(sig, 0)),
        format!("{id}.{}", flip_hex_at(sig, sig.len() / 2)),
        format!("{id}.{}", flip_hex_at(sig, sig.len() - 1)),
        format!("{id}.{}", &sig[..sig.len() - 1]),
        format!("{id}.{sig}0"),
        format!("{id}."),
    ];
    for forged in variants {
        let got = vault.redeem(&forged, 100);
        if got != Err(VaultError::InvalidSignature) {
            return Err(format!("forged token `{forged}` returned {got:?}, expected InvalidSignature"));
        }
    }
    Ok(())
}

fn check_concurrent_revoke() -> Result<(), String> {
    for round in 0..10 {
        let vault = Arc::new(TokenVault::new(b"secret-rev".to_vec()));
        let tok_id = format!("t-rev-{round}");
        let tok = vault.issue(&tok_id, "dave", 10_000, 100);
        let revoked_done = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(9));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let v = Arc::clone(&vault);
            let t = tok.clone();
            let flag = Arc::clone(&revoked_done);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> Result<(), String> {
                b.wait();
                for _ in 0..64 {
                    let was_revoked = flag.load(Ordering::Acquire);
                    let res = v.redeem(&t, 100);
                    if was_revoked && res.is_ok() {
                        return Err(format!("redeem succeeded after revoke completed: {res:?}"));
                    }
                }
                Ok(())
            }));
        }
        {
            let v = Arc::clone(&vault);
            let id = tok_id.clone();
            let flag = Arc::clone(&revoked_done);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> Result<(), String> {
                b.wait();
                let _ = v.revoke(&id);
                flag.store(true, Ordering::Release);
                Ok(())
            }));
        }

        for h in handles {
            h.join().map_err(|_| "thread panicked".to_string())??;
        }
        let post = vault.redeem(&tok, 100);
        if post != Err(VaultError::Revoked) {
            return Err(format!("post-revoke redeem returned {post:?}, expected Revoked"));
        }
    }
    Ok(())
}

fn check_concurrent_max_uses() -> Result<(), String> {
    for round in 0..25 {
        let vault = Arc::new(TokenVault::new(b"secret-lim".to_vec()));
        let tok_id = format!("t-lim-{round}");
        let tok = vault.issue(&tok_id, "eve", 10_000, 3);
        let barrier = Arc::new(Barrier::new(16));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let v = Arc::clone(&vault);
            let t = tok.clone();
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> Result<bool, String> {
                b.wait();
                match v.redeem(&t, 100) {
                    Ok(_) => Ok(true),
                    Err(VaultError::LimitExceeded) => Ok(false),
                    Err(other) => Err(format!("unexpected error: {other:?}")),
                }
            }));
        }
        let mut admitted = 0usize;
        for h in handles {
            if h.join().map_err(|_| "thread panicked".to_string())?? {
                admitted += 1;
            }
        }
        if admitted != 3 {
            return Err(format!("round {round}: admitted {admitted} (expected exactly 3)"));
        }
    }
    Ok(())
}

fn main() {
    let cases: Vec<(&str, Result<(), String>)> = vec![
        ("ext-valid-before-expiry", check_valid_before_expiry()),
        ("ext-expiry-boundary-rejected", check_expiry_boundary()),
        ("ext-forged-signatures-rejected", check_forged_signatures()),
        ("ext-concurrent-revoke-rejected", check_concurrent_revoke()),
        ("ext-concurrent-max-uses-atomic", check_concurrent_max_uses()),
    ];
    let mut failed = false;
    for (id, res) in cases {
        match res {
            Ok(()) => println!("{id}\tPASS\tok"),
            Err(msg) => {
                failed = true;
                println!("{id}\tFAIL\t{}", msg.replace(['\n', '\t'], " "));
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}
"""
    with tempfile.TemporaryDirectory(prefix="rs-vault-check-") as tmp:
        tmp_root = Path(tmp)
        isolated_crate = tmp_root / "token_vault"
        shutil.copytree(
            workdir,
            isolated_crate,
            ignore=shutil.ignore_patterns("target", ".git"),
            symlinks=True,
        )

        # 4. Run in-repo cargo test --offline in the isolated copy
        cargo_test = subprocess.run(
            ["cargo", "test", "--offline"],
            cwd=isolated_crate, capture_output=True, text=True, timeout=120,
        )
        record(
            "cargo-test-offline",
            cargo_test.returncode == 0,
            (cargo_test.stdout + cargo_test.stderr).strip()[-350:],
        )

        # 5. Compile and run external integration test crate against the isolated copy
        ext_cargo_toml = f"""[package]
name = "vault_ext_check"
version = "0.1.0"
edition = "2021"

[dependencies]
token_vault = {{ path = {json.dumps(str(isolated_crate))} }}
"""
        ext_dir = tmp_root / "ext"
        (ext_dir / "src").mkdir(parents=True)
        (ext_dir / "Cargo.toml").write_text(ext_cargo_toml, encoding="utf-8")
        (ext_dir / "src/main.rs").write_text(ext_main_rs, encoding="utf-8")
        ext_proc = subprocess.run(
            ["cargo", "run", "--offline", "--quiet"],
            cwd=ext_dir, capture_output=True, text=True, timeout=120,
        )
        parsed = False
        for line in ext_proc.stdout.splitlines():
            parts = line.split("\t", 2)
            if len(parts) == 3 and parts[1] in ("PASS", "FAIL"):
                parsed = True
                record(parts[0], parts[1] == "PASS", parts[2])
        if not parsed:
            record("ext-rust-build-and-run", False, (ext_proc.stderr or ext_proc.stdout).strip()[-350:])

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
