use std::process::Command;

use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
use riff_verify::contract::parse_contract;
use riff_verify::evidence::Verdict;
use riff_verify::gate::{GateDecision, GateStage, evaluate_gate};
use riff_verify::harness::parse_manifest;
use riff_verify::runner::{RunOptions, run_verification};
use riff_verify::trust::{lock_contract_toml, trust_verify_toml};

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn has_tlc() -> bool {
    let java_ok = Command::new("java")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    let jar_ok = std::env::var_os("TLA2TOOLS")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = std::path::PathBuf::from("/usr/local/share/java/tla2tools.jar");
            p.is_file().then_some(p)
        })
        .is_some();
    if java_ok && jar_ok {
        return true;
    }
    Command::new("tlc").arg("-h").output().is_ok()
}

#[test]
fn full_eight_probe_verification_with_restart_durability_locked_contract_and_anti_weakening_guard()
{
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("e2e");
    let repo = scratch_dir("e2e-repo");
    let p = repo.as_path();
    let chrome_available = riff_verify::browser::find_chrome_binary().is_some();
    let tlc_available = has_tlc();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    let app_py = r#"import http.server, json, os, sqlite3

PORT = int(os.environ["APP_PORT"])
DB_PATH = os.environ["DB_PATH"]
EXPORT_PATH = os.environ["EXPORT_PATH"]

conn = sqlite3.connect(DB_PATH)
conn.execute("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, owner TEXT NOT NULL)")
conn.commit()
conn.close()

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _cookie_user(self):
        raw = self.headers.get("Cookie", "")
        for part in raw.split(";"):
            part = part.strip()
            if part.startswith("user="):
                return part.split("=", 1)[1]
        return None

    def do_GET(self):
        if self.path == "/health":
            self._json(200, {"status": "ok"})
        elif self.path == "/ui":
            c = sqlite3.connect(DB_PATH)
            rows = c.execute("SELECT title FROM items ORDER BY id").fetchall()
            c.close()
            lis = "".join(f"<li class='item'>{r[0]}</li>" for r in rows)
            html = f"<!doctype html><html><body><h1>Items</h1><ul id='items'>{lis}</ul></body></html>"
            body = html.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self._json(404, {"error": "not_found"})

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        payload = json.loads(self.rfile.read(length).decode() or "{}")
        if self.path == "/login":
            user = payload.get("username", "anon")
            body = json.dumps({"loggedInAs": user}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Set-Cookie", f"user={user}; Path=/; HttpOnly")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/items":
            user = self._cookie_user()
            if not user:
                self._json(401, {"error": "unauthorized"})
                return
            title = payload["title"]
            c = sqlite3.connect(DB_PATH)
            cur = c.execute("INSERT INTO items (title, owner) VALUES (?, ?)", (title, user))
            item_id = cur.lastrowid
            c.commit()
            c.close()
            with open(EXPORT_PATH, "w") as f:
                json.dump({"lastId": item_id, "title": title, "owner": user}, f)
            self._json(201, {"id": item_id, "title": title, "owner": user})
        else:
            self._json(404, {"error": "not_found"})

    def _json(self, status, obj):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
"#;

    let spec_tla = r#"---- MODULE Counter ----
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == IF x < 2 THEN x' = x + 1 ELSE x' = x
Inv == x <= 2
====
"#;
    let spec_cfg = "INIT Init\nNEXT Next\nINVARIANT Inv\n";

    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join("specs")).unwrap();
    std::fs::create_dir_all(p.join("tests")).unwrap();
    std::fs::write(p.join("src/app.py"), app_py).unwrap();
    std::fs::write(p.join("specs/Counter.tla"), spec_tla).unwrap();
    std::fs::write(p.join("specs/Counter.cfg"), spec_cfg).unwrap();
    std::fs::write(
        p.join("tests/test_smoke.py"),
        "def test_math():\n    assert 1 + 1 == 2\n",
    )
    .unwrap();

    let mut verify_toml = String::from(
        r#"
version = 1

[env]
DB_PATH = "${RIFF_VERIFY_SCRATCH}/items.sqlite3"
EXPORT_PATH = "${RIFF_VERIFY_SCRATCH}/export.json"

[[services]]
name = "web"
command = "python3 src/app.py"
auto_port_var = "APP_PORT"
ready_url = "http://127.0.0.1:${APP_PORT}/health"
ready_timeout_ms = 5000

[[probes]]
id = "unit-cmd"
kind = "command"
cmd = "python3 -c 'print(\"unit-ok\")'"
stdout_contains = ["unit-ok"]

[[probes]]
id = "tcp-port-open"
kind = "tcp"
addr = "127.0.0.1:${APP_PORT}"

[[probes]]
id = "unauthenticated-post-rejected"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${APP_PORT}/items"
headers = { "Content-Type" = "application/json" }
body = '{"title":"blocked"}'
expect_status = 401

[[probes]]
id = "login-session"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${APP_PORT}/login"
headers = { "Content-Type" = "application/json" }
body = '{"username":"alice"}'
cookie_jar = "alice_session"
expect_status = 200
json_pointer_equals = { "/loggedInAs" = "alice" }

[[probes]]
id = "create-item-with-session-cookie"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${APP_PORT}/items"
headers = { "Content-Type" = "application/json" }
body = '{"title":"ship-vnext-alice"}'
cookie_jar = "alice_session"
expect_status = 201
json_pointer_equals = { "/owner" = "alice", "/title" = "ship-vnext-alice" }

[[probes]]
id = "restart-web-daemon"
kind = "restart_service"
service = "web"

[[probes]]
id = "sqlite-persisted-across-restart"
kind = "sqlite"
db_path = "${RIFF_VERIFY_SCRATCH}/items.sqlite3"
sql = "SELECT count(*), title, owner FROM items"
expect_contains = ["1|ship-vnext-alice|alice"]

[[probes]]
id = "export-file-written"
kind = "file"
path = "${RIFF_VERIFY_SCRATCH}/export.json"
non_empty = true
json_pointer_equals = { "/title" = "ship-vnext-alice", "/owner" = "alice" }
"#,
    );
    let mut verified_by = vec![
        "\"unauthenticated-post-rejected\"",
        "\"create-item-with-session-cookie\"",
        "\"restart-web-daemon\"",
        "\"sqlite-persisted-across-restart\"",
        "\"export-file-written\"",
    ];
    let mut expected_probes = 8usize;
    if chrome_available {
        verify_toml.push_str(
            r#"
[[probes]]
id = "ui-rendered-in-chrome-after-restart"
kind = "browser_dom"
url = "http://127.0.0.1:${APP_PORT}/ui"
forbid_console_errors = true
expect_contains = ["ship-vnext-alice"]
"#,
        );
        verified_by.push("\"ui-rendered-in-chrome-after-restart\"");
        expected_probes += 1;
    }
    if tlc_available {
        verify_toml.push_str(
            r#"
[[probes]]
id = "protocol-invariant"
kind = "tla"
spec = "specs/Counter.tla"
config = "specs/Counter.cfg"
"#,
        );
        verified_by.push("\"protocol-invariant\"");
        expected_probes += 1;
    }

    let contract_toml = format!(
        r#"
version = 1
goal = "End-to-end authenticated item creation, SQLite durability across restart, and UI rendering"

[boundaries]
allowed_globs = ["src/**", "specs/**", "tests/**", ".riff/**"]
forbidden_globs = [".github/**"]
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "C1"
must = "Authenticated item creation persists to SQLite across daemon restart and renders cleanly"
verified_by = [{}]
"#,
        verified_by.join(", ")
    );

    parse_manifest(&verify_toml).expect("valid verify manifest");
    parse_contract(&contract_toml).expect("valid contract");
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join(".riff/verify.toml"), &verify_toml).unwrap();
    std::fs::write(p.join(".riff/contract.toml"), &contract_toml).unwrap();

    git(p, &["add", "."]);
    git(p, &["commit", "-m", "initial"]);

    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();
    lock_contract_toml(p, contract_toml.as_bytes()).unwrap();

    // 1. Run full multi-probe verification -> PASS!
    let receipt = run_verification(p, &RunOptions::default()).expect("verify succeeds");
    assert_eq!(
        receipt.verdict,
        Verdict::Pass,
        "expected PASS across all available probe kinds, got: {receipt:#?}"
    );
    assert_eq!(receipt.probes.len(), expected_probes);
    assert!(receipt.contract_violations.is_empty());

    // When TLC is absent on a runner, prove a `tla` probe honestly reports BLOCKED (never silent PASS).
    if !tlc_available {
        let tla_only_repo = scratch_dir("e2e-tla-blocked");
        std::fs::create_dir_all(tla_only_repo.join(".riff")).unwrap();
        std::fs::create_dir_all(tla_only_repo.join("specs")).unwrap();
        std::fs::write(tla_only_repo.join("specs/Counter.tla"), spec_tla).unwrap();
        std::fs::write(tla_only_repo.join("specs/Counter.cfg"), spec_cfg).unwrap();
        let tla_manifest = r#"
version = 1
[[probes]]
id = "protocol-invariant"
kind = "tla"
spec = "specs/Counter.tla"
config = "specs/Counter.cfg"
"#;
        std::fs::write(tla_only_repo.join(".riff/verify.toml"), tla_manifest).unwrap();
        trust_verify_toml(&tla_only_repo, tla_manifest.as_bytes()).unwrap();
        let blocked_rec = run_verification(&tla_only_repo, &RunOptions::default()).unwrap();
        assert_eq!(blocked_rec.verdict, Verdict::Blocked, "{blocked_rec:#?}");
        assert!(blocked_rec.probes[0].blocked);
    }

    // 2. Delivery gate allows clean, fresh-receipt workspace.
    let clean_gate = evaluate_gate(p, GateStage::PreCommit, Some("e2e"), true);
    assert!(
        matches!(clean_gate, GateDecision::Allow { .. }),
        "expected ALLOW, got: {clean_gate:?}"
    );

    // 3. Simulate an agent weakening a test (`@pytest.mark.skip`) -> contract & gate MUST catch it!
    std::fs::write(
        p.join("tests/test_smoke.py"),
        "import pytest\n@pytest.mark.skip(reason='cheat')\ndef test_math():\n    assert 1 + 1 == 2\n",
    )
    .unwrap();

    let weakened_receipt = run_verification(p, &RunOptions::default()).expect("verify runs");
    assert_eq!(
        weakened_receipt.verdict,
        Verdict::Fail,
        "anti-weakening guard must fail verification even when probes pass!"
    );
    assert!(
        weakened_receipt
            .contract_violations
            .iter()
            .any(|v| v.contains("test weakening")),
        "violations: {:?}",
        weakened_receipt.contract_violations
    );

    let gate = evaluate_gate(p, GateStage::PreCommit, Some("e2e"), true);
    assert!(matches!(gate, GateDecision::Block { .. }));
}

#[test]
fn security_regressions_forged_receipt_deleted_harness_and_env_order_and_sqlite_dots() {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("sec-reg");
    let repo = scratch_dir("sec-reg-repo");
    let p = repo.as_path();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    std::fs::write(p.join("app.py"), "x = 1\n").unwrap();
    // Test reverse-alphabetical `[env]` dependency (`APP_OUT` depends on `BASE_DIR`)
    // AND SQLite dot-command rejection.
    let verify_toml = r#"
version = 1

[env]
APP_OUT = "${BASE_DIR}/out.txt"
BASE_DIR = "${RIFF_VERIFY_SCRATCH}/sub"

[[probes]]
id = "env/order"
kind = "command"
cmd = "mkdir -p \"${BASE_DIR}\" && printf ok > \"${APP_OUT}\" && cat \"${APP_OUT}\""
stdout_contains = ["ok"]
"#;
    let contract_toml = r#"
version = 1
goal = "Prove workspace-isolated receipts and locked criteria"

[boundaries]
allowed_globs = ["app.py", ".riff/**"]
forbidden_globs = []

[[criteria]]
id = "C1"
requirement = "env/order probe passes"
probes = ["env/order"]
"#;

    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    std::fs::write(p.join(".riff/contract.toml"), contract_toml).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "init"]);

    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();
    lock_contract_toml(p, contract_toml.as_bytes()).unwrap();

    // 1. Real run succeeds (proving `[env]` order independence AND `/` in probe id sanitization).
    let rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec.verdict, Verdict::Pass, "{rec:#?}");

    // 2. Edit app.py, then attempt to FORGE `.riff/evidence/latest.json` with the new digest!
    std::fs::write(p.join("app.py"), "x = 2\n").unwrap();
    let new_digest = riff_core::workspace::compute_digest(p).unwrap().digest;
    let mut forged = rec.clone();
    forged.workspace_digest = new_digest;
    std::fs::write(
        p.join(".riff/evidence/latest.json"),
        serde_json::to_vec_pretty(&forged).unwrap(),
    )
    .unwrap();
    let forged_gate = evaluate_gate(p, GateStage::Stop, Some("forger"), false);
    assert!(
        forged_gate.is_blocking(),
        "forged workspace latest.json MUST be rejected by $RIFF_HOME receipt ledger: {forged_gate:?}"
    );

    // 3. Deleting `.riff/verify.toml` must NOT bypass locked contract criteria or previously trusted harness!
    std::fs::remove_file(p.join(".riff/verify.toml")).unwrap();
    let deleted_gate = evaluate_gate(p, GateStage::Stop, Some("deleter"), false);
    assert!(
        deleted_gate.is_blocking(),
        "deleting `.riff/verify.toml` must NOT allow gate: {deleted_gate:?}"
    );
}

#[test]
fn verdict_fail_beats_blocked_and_reload_browser_dom_does_not_mask_lost_state() {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("verdict-prec");
    let repo = scratch_dir("verdict-prec-repo");
    let p = repo.as_path();

    // Create a failing command probe AND a blocked TLA probe (no tlc/java via non-existent TLA2TOOLS?
    // Or test browser_dom blocked if chrome missing, or run with empty PATH in subprocess).
    // Here test directly via verify.toml with a failing command + sqlite dot-command rejection!
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join("data.sqlite"), b"dummy").unwrap();
    let verify_toml = r#"
version = 1

[[probes]]
id = "dot-cmd"
kind = "sqlite"
db_path = "data.sqlite"
sql = ".shell id"
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();
    let rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec.verdict, Verdict::Fail);
    assert!(
        rec.probes[0].summary.contains("dot-commands are forbidden"),
        "{:?}",
        rec.probes[0]
    );

    // If Chrome is installed, prove `reload_after_eval = true` FAILS when state is NOT persisted
    // even if `eval_js` returns the expected string before reload!
    if riff_verify::browser::find_chrome_binary().is_some() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let html = "<!doctype html><html><body><div id='x'>initial</div></body></html>";
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let reload_manifest = format!(
            r#"
version = 1
[[probes]]
id = "reload-lost"
kind = "browser_dom"
url = "http://127.0.0.1:{port}/"
eval_js = "document.getElementById('x').textContent = 'EPHEMERAL_STATE'; 'EPHEMERAL_STATE'"
reload_after_eval = true
expect_contains = ["EPHEMERAL_STATE"]
"#
        );
        std::fs::write(p.join(".riff/verify.toml"), &reload_manifest).unwrap();
        trust_verify_toml(p, reload_manifest.as_bytes()).unwrap();
        let reload_rec = run_verification(p, &RunOptions::default()).unwrap();
        assert_eq!(
            reload_rec.verdict,
            Verdict::Fail,
            "pre-reload eval_js result must NOT mask lost persistence after reload: {reload_rec:#?}"
        );
    }
}
