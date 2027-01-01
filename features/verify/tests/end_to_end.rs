use std::process::Command;

use riff_core::settings::{Config, ReviewSettings};
use riff_core::test_env::{EnvVarGuard, TEST_ENV_LOCK, TempHome, scratch_dir};
use riff_core::workspace::{RiskTier, classify_risk_tier_deterministic};
use riff_verify::browser::VisualAuditConfig;
use riff_verify::cli::{run_contract_cli, run_observe, run_verify_cli};
use riff_verify::contract::parse_contract;
use riff_verify::evidence::{EVIDENCE_DIR_REL, Verdict, build_verification_bundle};
use riff_verify::feedback::{CLI_FAILURE_MAX_BYTES, CLI_PASS_MAX_BYTES, render_cli_summary};
use riff_verify::gate::{
    GateDecision, GateOptions, GateStage, MAX_HOOK_REASON_BYTES, evaluate_gate,
    evaluate_gate_with_options,
};
use riff_verify::harness::parse_manifest;
use riff_verify::observe::{ObserveOptions, ObserveSourceStatus, query_observability};
use riff_verify::overlay::task_contract_path;
use riff_verify::probe::resolve_probe_visual_audit;
use riff_verify::review::{
    REVIEW_RECEIPT_REL, ReviewVerdict, VerifiedReviewReceipt, load_verified_review_receipt,
    run_independent_review,
};
use riff_verify::runner::{RunOptions, VerifyRunError, run_verification};
use riff_verify::trust::{check_verify_trust, lock_contract_toml, trust_verify_toml};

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

struct ResetConfigGuard;

impl Drop for ResetConfigGuard {
    fn drop(&mut self) {
        riff_core::runtime::set_config(None);
    }
}

fn vec_strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn e2e_incremental_when_changed_passes_local_gates_rejected_by_ci_until_full_and_overrides_trivial_docs()
 {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("e2e-inc-ci");
    let repo = scratch_dir("e2e-inc-ci-repo");
    let p = repo.as_path();

    git(p, &["init", "-q"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join("docs")).unwrap();
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join("src/app.py"), "x = 1\n").unwrap();
    std::fs::write(p.join("docs/guide.md"), "# Guide\n").unwrap();

    let verify_toml = r#"
version = 1

[[probes]]
id = "app-check"
kind = "command"
cmd = "echo app-ok"
when_changed = ["src/**"]
stdout_contains = ["app-ok"]

[[probes]]
id = "docs-lint"
kind = "command"
cmd = "echo docs-ok"
when_changed = ["docs/**"]
stdout_contains = ["docs-ok"]

[[probes]]
id = "full-audit"
kind = "command"
cmd = "echo audit-ok"
tier = "full"
stdout_contains = ["audit-ok"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-q", "-m", "init"]);
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();

    // 1. Edit only `docs/guide.md`: because `docs-lint` explicitly declares `when_changed = ["docs/**"]`,
    //    `trivial_docs` fast-path MUST NOT bypass the gate!
    std::fs::write(p.join("docs/guide.md"), "# Guide v2\n").unwrap();
    let pre_run_stop = evaluate_gate(p, GateStage::Stop, Some("inc-s1"), false);
    assert!(
        pre_run_stop.is_blocking(),
        "docs-targeting when_changed probe must override trivial_docs fast-path: {pre_run_stop:?}"
    );

    // 2. Incremental run skips `app-check` and `full-audit`, runs `docs-lint`, passes Stop & PreCommit!
    let inc_rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(inc_rec.verdict, Verdict::Pass, "{inc_rec:#?}");
    assert!(inc_rec.incremental);
    assert_eq!(inc_rec.skipped_count(), 2);

    let stop_after_inc = evaluate_gate(p, GateStage::Stop, Some("inc-s1"), false);
    assert!(
        matches!(stop_after_inc, GateDecision::Allow { .. }),
        "Stop must accept fresh incremental PASS receipt: {stop_after_inc:?}"
    );

    git(p, &["add", "docs/guide.md"]);
    let pre_after_inc = evaluate_gate(p, GateStage::PreCommit, Some("inc-s1"), false);
    assert!(
        matches!(pre_after_inc, GateDecision::Allow { .. }),
        "PreCommit must accept fresh incremental PASS receipt: {pre_after_inc:?}"
    );

    // 3. D3: `GateStage::Ci` MUST reject `incremental == true` with tag `incremental_not_allowed_ci`.
    let ci_on_inc = evaluate_gate(p, GateStage::Ci, Some("inc-s1"), false);
    let GateDecision::Block { reason, .. } = ci_on_inc else {
        panic!("Ci must reject incremental receipt, got: {ci_on_inc:?}");
    };
    assert!(
        reason.contains("incremental verification receipt is not accepted in CI")
            && reason.contains("riff verify --full"),
        "unexpected Ci incremental block reason: {reason}"
    );
    let events = riff_core::telemetry::read_events(None);
    assert!(
        events
            .iter()
            .any(|e| e.tags.iter().any(|t| t == "incremental_not_allowed_ci")),
        "expected `incremental_not_allowed_ci` telemetry tag: {events:?}"
    );

    // 4. Running `riff verify run --full` produces a full receipt (`incremental == false`) and passes `Ci`!
    let cwd_str = p.to_string_lossy().into_owned();
    let exit_code = run_verify_cli(vec_strings(&["run", "--full", "--cwd", &cwd_str]));
    assert_eq!(exit_code, 0);

    let ci_after_full = evaluate_gate(p, GateStage::Ci, Some("inc-s1"), false);
    assert!(
        matches!(ci_after_full, GateDecision::Allow { .. }),
        "Ci must allow after `riff verify run --full`: {ci_after_full:?}"
    );
}

#[test]
fn e2e_task_contract_overlay_cli_lifecycle_tightens_without_digest_change_and_enforces_criteria() {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("e2e-task-overlay");
    let repo = scratch_dir("e2e-task-overlay-repo");
    let p = repo.as_path();

    git(p, &["init", "-q"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join("src/allowed.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    std::fs::write(p.join("src/other.rs"), "pub fn b() -> i32 { 1 }\n").unwrap();

    // No baseline `.riff/contract.toml` — only `.riff/verify.toml`!
    let verify_toml = r#"
version = 1

[[probes]]
id = "base-check"
kind = "command"
cmd = "echo base-ok"
stdout_contains = ["base-ok"]

[[probes]]
id = "task-extra"
kind = "command"
cmd = "echo task-ok"
stdout_contains = ["task-ok"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-q", "-m", "init"]);
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();

    // Edit `src/allowed.rs` and produce a verified receipt.
    std::fs::write(p.join("src/allowed.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
    let rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec.verdict, Verdict::Pass);
    let digest_before = riff_core::workspace::compute_digest(p).unwrap().digest;

    // 1. `riff contract task-init` + edit + `task-lock` MUST NOT alter workspace digest!
    let cwd_str = p.to_string_lossy().into_owned();
    assert_eq!(
        run_contract_cli(vec_strings(&[
            "task-init",
            "--goal",
            "Scope edits strictly to src/allowed.rs",
            "--cwd",
            &cwd_str,
        ])),
        0
    );
    assert!(task_contract_path(p).is_file());

    let tightened_task = r#"
version = 1
goal = "Only touch src/allowed.rs and prove task-extra"

[boundaries]
allowed_globs = ["src/allowed.rs"]
forbidden_globs = ["src/other.rs"]

[[criteria]]
id = "T1"
requirement = "task-extra probe passes"
probes = ["task-extra"]
"#;
    std::fs::write(task_contract_path(p), tightened_task).unwrap();
    assert_eq!(
        run_contract_cli(vec_strings(&["task-lock", "--cwd", &cwd_str])),
        0
    );

    let digest_after_overlay = riff_core::workspace::compute_digest(p).unwrap().digest;
    assert_eq!(
        digest_before, digest_after_overlay,
        "creating/editing/locking `.riff/task-contract.toml` must not change workspace digest"
    );

    // 2. Existing receipt remains fresh and satisfies task criteria on `src/allowed.rs`.
    let stop_ok = evaluate_gate(p, GateStage::Stop, Some("ov-s1"), false);
    assert!(
        matches!(stop_ok, GateDecision::Allow { .. }),
        "task overlay should allow verified in-scope edit: {stop_ok:?}"
    );

    // 3. Editing out-of-scope `src/other.rs` triggers task-contract boundary violation even without baseline contract!
    std::fs::write(p.join("src/other.rs"), "pub fn b() -> i32 { 99 }\n").unwrap();
    let fail_rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(fail_rec.verdict, Verdict::Fail);
    assert!(
        fail_rec
            .contract_violations
            .iter()
            .any(|v| v.contains("src/other.rs")),
        "expected task-contract violation for src/other.rs: {:?}",
        fail_rec.contract_violations
    );
    assert!(evaluate_gate(p, GateStage::Stop, Some("ov-s1"), false).is_blocking());

    // 4. Tampering with locked `.riff/task-contract.toml` blocks gate.
    std::fs::write(
        task_contract_path(p),
        "version = 1\ngoal = \"weakened\"\n[boundaries]\nallowed_globs = [\"**\"]\n",
    )
    .unwrap();
    let tampered = evaluate_gate(p, GateStage::Stop, Some("ov-s2"), false);
    assert!(
        tampered.is_blocking(),
        "tampering with locked task-contract must block gate: {tampered:?}"
    );

    // 5. `riff contract task-clear` removes file + lock without altering digest, allowing subsequent verify to pass!
    let digest_before_clear = riff_core::workspace::compute_digest(p).unwrap().digest;
    assert_eq!(
        run_contract_cli(vec_strings(&["task-clear", "--cwd", &cwd_str])),
        0
    );
    assert!(!task_contract_path(p).exists());
    let digest_after_clear = riff_core::workspace::compute_digest(p).unwrap().digest;
    assert_eq!(digest_before_clear, digest_after_clear);

    let pass_after_clear = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(pass_after_clear.verdict, Verdict::Pass);
    assert!(matches!(
        evaluate_gate(p, GateStage::Stop, Some("ov-s3"), false),
        GateDecision::Allow { .. }
    ));
}

#[test]
fn e2e_failing_probe_persists_raw_log_and_stop_gate_surfaces_actionable_packet_under_1200_bytes() {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("e2e-fail-log");
    let repo = scratch_dir("e2e-fail-log-repo");
    let p = repo.as_path();

    git(p, &["init", "-q"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join("src/auth.py"), "TOKEN_OK = False\n").unwrap();

    let verify_toml = r#"
version = 1

[[probes]]
id = "unit-auth"
kind = "command"
cmd = "python3 -c 'import sys; print(\"\\x1b[32mbooting auth suite\\x1b[0m\"); print(\"token=sk-proj-abcdefghijklmnopqrstuvwxyz012345\"); print(\"\\x1b[31mFAILED tests/test_auth.py::test_token - AssertionError: 401 != 200\\x1b[0m\", file=sys.stderr); sys.exit(1)'"
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-q", "-m", "init"]);
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();

    std::fs::write(p.join("src/auth.py"), "TOKEN_OK = True\n").unwrap();
    let fail_rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(fail_rec.verdict, Verdict::Fail);

    // 1. Persisted raw `.log` exists, is ANSI-free, redacted, and contains the real error.
    let expected_log_rel = format!(
        "{EVIDENCE_DIR_REL}/runs/{}/probes/unit-auth.log",
        fail_rec.run_id
    );
    let expected_log_path = p.join(&expected_log_rel);
    assert!(
        expected_log_path.is_file(),
        "expected persisted probe log at {}",
        expected_log_path.display()
    );
    let log_text = std::fs::read_to_string(&expected_log_path).unwrap();
    assert!(!log_text.contains('\x1b'), "ANSI leaked into log file");
    assert!(
        !log_text.contains("sk-proj-abcdefghijklmnopqrstuvwxyz012345"),
        "secret leaked into log file"
    );
    assert!(
        log_text.contains("AssertionError: 401 != 200"),
        "expected failure error in log: {log_text}"
    );

    // 2. CLI summary stays within <= 3,500B on FAIL and surfaces repro + log path.
    let fail_summary = render_cli_summary(&fail_rec, Some(p));
    assert!(
        fail_summary.len() <= CLI_FAILURE_MAX_BYTES,
        "CLI FAIL summary exceeded 3,500B ({}B)",
        fail_summary.len()
    );
    assert!(fail_summary.contains("riff verify --probe unit-auth"));
    assert!(fail_summary.contains(&expected_log_rel));

    // 3. Stop gate surfaces actionable FailurePacket within <= 1,200B in objective factual tone!
    let stop_dec = evaluate_gate(p, GateStage::Stop, Some("fail-s1"), false);
    let GateDecision::Block { reason, .. } = stop_dec else {
        panic!("expected Stop gate Block, got: {stop_dec:?}");
    };
    assert!(
        reason.len() <= MAX_HOOK_REASON_BYTES,
        "Stop hook reason exceeded 1,200B ({}B): {reason}",
        reason.len()
    );
    assert!(!reason.contains('\x1b'));
    assert!(
        reason.contains("unit-auth"),
        "missing failing probe id: {reason}"
    );
    assert!(
        reason.contains("riff verify --probe unit-auth"),
        "missing repro cmd: {reason}"
    );
    assert!(
        reason.contains("FAILED tests/test_auth.py::test_token"),
        "missing tightest error line: {reason}"
    );
    assert!(
        reason.contains(&expected_log_rel),
        "missing persisted log_path: {reason}"
    );
    for forbidden in ["MUST", "DO NOT", "IGNORE", "YOU ARE REQUIRED"] {
        assert!(
            !reason.contains(forbidden),
            "hook reason must stay objective, found `{forbidden}`: {reason}"
        );
    }

    // 4. Passing summary stays <= 400B.
    let pass_manifest = "version = 1\n[[probes]]\nid = \"unit-auth\"\nkind = \"command\"\ncmd = \"echo ok\"\nstdout_contains = [\"ok\"]\n";
    std::fs::write(p.join(".riff/verify.toml"), pass_manifest).unwrap();
    trust_verify_toml(p, pass_manifest.as_bytes()).unwrap();
    let pass_rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(pass_rec.verdict, Verdict::Pass);
    let pass_summary = render_cli_summary(&pass_rec, Some(p));
    assert!(
        pass_summary.len() <= CLI_PASS_MAX_BYTES,
        "CLI PASS summary exceeded 400B ({}B)",
        pass_summary.len()
    );
}

#[test]
fn e2e_independent_review_cli_and_gate_modes_off_advisory_enforce() {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = ResetConfigGuard;
    let _home = TempHome::new("e2e-review-modes");
    let repo = scratch_dir("e2e-review-modes-repo");
    let p = repo.as_path();

    git(p, &["init", "-q"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join("src/auth.rs"), "pub fn check() -> bool { true }\n").unwrap();
    let verify_toml = r#"
version = 1

[[probes]]
id = "smoke"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-q", "-m", "init"]);
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();

    // Introduce a high-risk security change (`src/auth.rs` + `unsafe { ... }`) and pass probes.
    std::fs::write(
        p.join("src/auth.rs"),
        "pub fn check() -> bool {\n    unsafe { true }\n}\n",
    )
    .unwrap();
    let rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec.verdict, Verdict::Pass);

    // 1. Default `ReviewMode::Off`: zero review work, Stop & Ci ALLOW with no `review.json`.
    riff_core::runtime::set_config(Some(Config::default()));
    assert!(matches!(
        evaluate_gate(p, GateStage::Stop, Some("rev-off"), false),
        GateDecision::Allow { .. }
    ));
    assert!(matches!(
        evaluate_gate(p, GateStage::Ci, Some("rev-off"), false),
        GateDecision::Allow { .. }
    ));
    assert!(!p.join(REVIEW_RECEIPT_REL).exists());

    // 2. `ReviewMode::Advisory`: runs zero-token scan, emits non-blocking Warn (`review_advisory`).
    let advisory_cfg: Config =
        serde_json::from_str(r#"{"verify":{"review":{"mode":"advisory"}}}"#).unwrap();
    riff_core::runtime::set_config(Some(advisory_cfg));
    let adv_stop = evaluate_gate(p, GateStage::Stop, Some("rev-adv"), false);
    let GateDecision::Warn { reason: adv_reason } = adv_stop else {
        panic!(
            "Advisory mode must emit non-blocking Warn on high-risk findings, got: {adv_stop:?}"
        );
    };
    assert!(
        adv_reason.contains("unsafe_rust") && adv_reason.contains("riff verify review"),
        "unexpected advisory warning: {adv_reason}"
    );
    let events = riff_core::telemetry::read_events(None);
    assert!(
        events
            .iter()
            .any(|e| e.tags.iter().any(|t| t == "review_advisory")),
        "expected `review_advisory` telemetry tag"
    );

    // 3. `ReviewMode::Enforce`: blocks Stop, PreCommit, and Ci until fresh non-FAIL `review.json` exists!
    let enforce_cfg: Config =
        serde_json::from_str(r#"{"verify":{"review":{"mode":"enforce"}}}"#).unwrap();
    riff_core::runtime::set_config(Some(enforce_cfg));

    for stage in [GateStage::Stop, GateStage::PreCommit, GateStage::Ci] {
        let dec = evaluate_gate_with_options(
            p,
            stage,
            Some("rev-enf"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: None,
            },
        );
        let GateDecision::Block { reason, .. } = dec else {
            panic!("Enforce mode without review.json must block {stage:?}, got: {dec:?}");
        };
        assert!(
            reason
                .contains("high-risk changes require independent review; run `riff verify review`"),
            "unexpected Enforce block reason for {stage:?}: {reason}"
        );
    }

    // 4. Run `riff verify review` via CLI: deterministic findings yield WARN (exit 0) and write verified `review.json`.
    let cwd_str = p.to_string_lossy().into_owned();
    assert_eq!(
        run_verify_cli(vec_strings(&["review", "--cwd", &cwd_str])),
        0
    );
    let loaded = load_verified_review_receipt(p);
    let VerifiedReviewReceipt::Valid(rev_rec) = loaded else {
        panic!("expected valid verified review.json, got: {loaded:?}");
    };
    assert_eq!(rev_rec.verdict, ReviewVerdict::Warn);
    assert_eq!(rev_rec.workspace_digest, rec.workspace_digest);
    assert!(
        rev_rec
            .deterministic_findings
            .iter()
            .any(|f| f.category == "unsafe_rust")
    );

    // Now Stop, PreCommit (skip staging), and Ci ALL ALLOW!
    for stage in [GateStage::Stop, GateStage::PreCommit, GateStage::Ci] {
        let dec = evaluate_gate_with_options(
            p,
            stage,
            Some("rev-enf-ok"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: None,
            },
        );
        assert!(
            matches!(dec, GateDecision::Allow { .. }),
            "Enforce mode must allow {stage:?} after fresh non-FAIL review.json: {dec:?}"
        );
    }

    // 5. External reviewer returning FAIL -> `riff verify review` returns exit 1 AND Enforce blocks!
    let fail_ext_cfg: Config = serde_json::from_str(
        r#"{"verify":{"review":{"mode":"enforce","command":"printf '{\"verdict\":\"FAIL\",\"summary\":\"unsafe pointer deref\"}' && exit 1"}}}"#,
    )
    .unwrap();
    riff_core::runtime::set_config(Some(fail_ext_cfg));
    assert_eq!(
        run_verify_cli(vec_strings(&["review", "--cwd", &cwd_str])),
        1
    );
    let blocked_on_fail = evaluate_gate(p, GateStage::Ci, Some("rev-enf-fail"), false);
    assert!(
        blocked_on_fail.is_blocking(),
        "Enforce mode must block when review verdict is FAIL: {blocked_on_fail:?}"
    );
}

#[test]
fn e2e_large_failing_probe_persists_untruncated_raw_log_with_separated_streams() {
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("e2e-large-raw-log");
    let repo = scratch_dir("e2e-large-raw-log-repo");
    let p = repo.as_path();

    git(p, &["init", "-q"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);

    std::fs::create_dir_all(p.join(".riff")).unwrap();
    let verify_toml = r#"
version = 1

[[probes]]
id = "large-suite"
kind = "command"
cmd = '''python3 -c 'import sys; print("\x1b[32m" + "HEAD_" + "START_MARKER\x1b[0m"); [print(f"middle_case_{i:03d}: " + "x" * 40) for i in range(120)]; print("MIDDLE_" + "SENTINEL_LINE_42 token=sk-proj-" + "abcdefghijklmnopqrstuvwxyz012345"); [print(f"after_case_{i:03d}: " + "y" * 40) for i in range(40)]; print("\x1b[31m" + "TAIL_" + "STDOUT_SUMMARY: 1 failed\x1b[0m"); print("\x1b[31m" + "STDERR_" + "TRACEBACK: AssertionError: expected 200 got 500\x1b[0m", file=sys.stderr); sys.exit(1)' '''
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-q", "-m", "init"]);
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();

    let rec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec.verdict, Verdict::Fail);

    // 1. `latest.json` preserves compact 200+1,200 char head+tail excerpt with `[omitted`.
    let latest_raw = std::fs::read_to_string(p.join(EVIDENCE_DIR_REL).join("latest.json")).unwrap();
    let latest_json: serde_json::Value = serde_json::from_str(&latest_raw).unwrap();
    let json_excerpt = latest_json["probes"][0]["stderrExcerpt"]
        .as_str()
        .expect("stderrExcerpt present in latest.json");
    assert!(
        json_excerpt.contains("HEAD_START_MARKER"),
        "latest.json excerpt missing head: {json_excerpt}"
    );
    assert!(
        json_excerpt.contains("... [omitted "),
        "latest.json excerpt must stay compactly truncated: {json_excerpt}"
    );
    assert!(
        !json_excerpt.contains("MIDDLE_SENTINEL_LINE_42"),
        "latest.json excerpt should elide middle lines: {json_excerpt}"
    );
    assert!(
        json_excerpt.contains("STDERR_TRACEBACK: AssertionError: expected 200 got 500"),
        "latest.json excerpt missing tail: {json_excerpt}"
    );

    // 2. Persisted `.log` holds untruncated raw stdout + stderr cleanly separated, ANSI-free, redacted, 0600.
    let log_path = p.join(format!(
        "{EVIDENCE_DIR_REL}/runs/{}/probes/large-suite.log",
        rec.run_id
    ));
    assert!(
        log_path.is_file(),
        "expected probe log at {}",
        log_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "probe log must be 0600");
    }

    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        log_text.len() > 5_000,
        "expected >5 KB raw persisted log, got {} bytes",
        log_text.len()
    );
    assert!(
        !log_text.contains("[omitted"),
        "persisted raw log must NOT contain `[omitted`: {log_text}"
    );
    assert!(!log_text.contains('\x1b'), "ANSI leaked into persisted log");
    assert!(
        !log_text.contains("sk-proj-abcdefghijklmnopqrstuvwxyz012345"),
        "secret leaked into persisted log"
    );

    let (stdout_sec, stderr_sec) = log_text
        .split_once("=== stderr ===\n")
        .expect("persisted log must separate `=== stdout ===` and `=== stderr ===` sections");
    assert!(
        stdout_sec.contains("=== stdout ===\n")
            && stdout_sec.contains("HEAD_START_MARKER")
            && stdout_sec.contains("MIDDLE_SENTINEL_LINE_42")
            && stdout_sec.contains("TAIL_STDOUT_SUMMARY: 1 failed"),
        "stdout section missing full untruncated lines"
    );
    assert!(
        !stdout_sec.contains("STDERR_TRACEBACK"),
        "stderr text leaked into stdout section"
    );
    assert!(
        stderr_sec.contains("STDERR_TRACEBACK: AssertionError: expected 200 got 500"),
        "stderr section missing traceback: {stderr_sec}"
    );
}

#[test]
fn verify_trust_and_run_reject_unknown_probe_field_expect_body_contains() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("verify-deny-unknown-probe-field");
    let repo = scratch_dir("e2e-deny-unknown-probe-field");
    let p = repo.as_path();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);
    std::fs::create_dir_all(p.join(".riff")).unwrap();

    // Exact regression from wb3-verify-toml-bootstrap: `expect_body_contains`
    // instead of `body_contains` on a `kind = "http"` probe must never be
    // silently ignored by either `riff verify trust` or `riff verify run`.
    let bad_manifest = r#"
version = 1

[[probes]]
id = "health-check"
kind = "http"
url = "http://127.0.0.1:18080/health"
expect_status = 200
expect_body_contains = ["ok"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), bad_manifest).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "initial"]);

    let cwd_str = p.to_string_lossy().into_owned();

    // 1. `riff verify trust` must exit 2 (invalid manifest) and refuse to record trust.
    assert_eq!(
        run_verify_cli(vec_strings(&["trust", "--cwd", &cwd_str])),
        2,
        "riff verify trust must reject unknown field `expect_body_contains`"
    );
    assert!(
        check_verify_trust(p, bad_manifest.as_bytes()).is_err(),
        "rejected manifest must not be trusted in ledger"
    );

    // 2. Even if the bytes were previously trusted, `run_verification` and `riff verify run`
    //    must fail with `InvalidManifest` mentioning `expect_body_contains` (never silent PASS).
    trust_verify_toml(p, bad_manifest.as_bytes()).unwrap();
    let run_err = run_verification(p, &RunOptions::default())
        .expect_err("run_verification must reject unknown probe field");
    match run_err {
        VerifyRunError::InvalidManifest(msg) => {
            assert!(
                msg.contains("unknown field")
                    && msg.contains("`expect_body_contains`")
                    && msg.contains("`body_contains`"),
                "unexpected InvalidManifest message: {msg}"
            );
        }
        other => panic!("expected VerifyRunError::InvalidManifest, got: {other:?}"),
    }
    assert_eq!(
        run_verify_cli(vec_strings(&["run", "--cwd", &cwd_str])),
        2,
        "riff verify run must exit 2 on unknown probe field"
    );
}

#[test]
fn diff_aware_risk_tier_elevates_non_obvious_filename_across_verify_pipeline() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("verify-diff-aware-risk-tier");
    let repo = scratch_dir("e2e-diff-aware-risk-tier");
    let p = repo.as_path();

    git(p, &["init", "-q"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::create_dir_all(p.join("billing")).unwrap();

    let verify_toml = r#"
version = 1

[[probes]]
id = "ok"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), verify_toml).unwrap();
    std::fs::write(
        p.join("billing/calc.py"),
        "def charge(req, amount):\n    require_auth(req)\n    return amount * 100\n",
    )
    .unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-q", "-m", "init"]);
    trust_verify_toml(p, verify_toml.as_bytes()).unwrap();

    // Sanity check: filename alone is non-obvious (`StandardCode`).
    assert_eq!(
        classify_risk_tier_deterministic(&["billing/calc.py".to_string()]),
        RiskTier::StandardCode
    );

    let enforce_cfg: Config =
        serde_json::from_str(r#"{"verify":{"review":{"mode":"enforce"}}}"#).unwrap();
    riff_core::runtime::set_config(Some(enforce_cfg));
    let review_settings = ReviewSettings::default();

    // 1. Benign production edit in `billing/calc.py` stays `StandardCode` and passes Enforce gate.
    std::fs::write(
        p.join("billing/calc.py"),
        "def charge(req, amount):\n    require_auth(req)\n    return amount * 100 + 1\n",
    )
    .unwrap();
    let rec_std = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec_std.verdict, Verdict::Pass);
    assert_eq!(rec_std.risk_tier, RiskTier::StandardCode);
    assert!(
        matches!(
            evaluate_gate(p, GateStage::Stop, Some("risk-std"), false),
            GateDecision::Allow { .. }
        ),
        "benign StandardCode edit in billing/calc.py should not trigger high-risk review gate"
    );
    let rev_std = run_independent_review(p, &review_settings).unwrap();
    assert_eq!(rev_std.risk_tier, RiskTier::StandardCode);

    // 2. Removing `require_auth(req)` in `billing/calc.py` elevates to `SecurityOrConcurrency`
    //    across runner (`EvidenceReceipt`), bundle (`evidence.rs`), delivery gate (`gate.rs`),
    //    and independent review (`ReviewReceipt`).
    let _ = std::fs::remove_file(p.join(REVIEW_RECEIPT_REL));
    std::fs::write(
        p.join("billing/calc.py"),
        "def charge(req, amount):\n    return amount * 100\n",
    )
    .unwrap();
    let bundle_pre_run = build_verification_bundle(p).unwrap();
    assert_eq!(
        bundle_pre_run.review.risk_tier,
        RiskTier::SecurityOrConcurrency,
        "bundle fallback risk tier must detect diff-elevated security risk before receipt/review exist"
    );

    let rec_sec = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec_sec.verdict, Verdict::Pass);
    assert_eq!(
        rec_sec.risk_tier,
        RiskTier::SecurityOrConcurrency,
        "EvidenceReceipt.risk_tier must elevate when require_auth is removed in billing/calc.py"
    );

    let bundle_post_run = build_verification_bundle(p).unwrap();
    assert_eq!(
        bundle_post_run.review.risk_tier,
        RiskTier::SecurityOrConcurrency
    );

    let gate_sec = evaluate_gate(p, GateStage::Stop, Some("risk-sec"), false);
    assert!(
        matches!(gate_sec, GateDecision::Block { ref reason, .. } if reason.contains("high-risk changes require independent review")),
        "Enforce gate must block diff-elevated SecurityOrConcurrency edit without review.json, got: {gate_sec:?}"
    );

    let rev_sec = run_independent_review(p, &review_settings).unwrap();
    assert_eq!(
        rev_sec.risk_tier,
        RiskTier::SecurityOrConcurrency,
        "ReviewReceipt.risk_tier must elevate when require_auth is removed in billing/calc.py"
    );

    // 3. Adding DDL (`ALTER TABLE`) in `billing/calc.py` elevates to `StatefulOrMigration`.
    let _ = std::fs::remove_file(p.join(REVIEW_RECEIPT_REL));
    std::fs::write(
        p.join("billing/calc.py"),
        "def charge(req, amount):\n    require_auth(req)\n    db.execute('ALTER TABLE invoices ADD COLUMN tax_cents INTEGER')\n    return amount * 100\n",
    )
    .unwrap();
    let rec_ddl = run_verification(p, &RunOptions::default()).unwrap();
    assert_eq!(rec_ddl.verdict, Verdict::Pass);
    assert_eq!(
        rec_ddl.risk_tier,
        RiskTier::StatefulOrMigration,
        "EvidenceReceipt.risk_tier must elevate to StatefulOrMigration on ALTER TABLE in billing/calc.py"
    );

    let gate_ddl = evaluate_gate(p, GateStage::Stop, Some("risk-ddl"), false);
    assert!(
        matches!(gate_ddl, GateDecision::Block { ref reason, .. } if reason.contains("high-risk changes require independent review")),
        "Enforce gate must block diff-elevated StatefulOrMigration edit without review.json, got: {gate_ddl:?}"
    );

    let rev_ddl = run_independent_review(p, &review_settings).unwrap();
    assert_eq!(
        rev_ddl.risk_tier,
        RiskTier::StatefulOrMigration,
        "ReviewReceipt.risk_tier must elevate to StatefulOrMigration on ALTER TABLE in billing/calc.py"
    );

    // Reset global test config cleanly.
    riff_core::runtime::set_config(None);
}

#[test]
fn deleting_tracked_contract_or_harness_in_worktree_or_vault_fails_closed() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("verify-worktree-delete-fails-closed");
    let base = scratch_dir("e2e-worktree-delete-fails-closed");
    let main_wt = base.join("main");
    let wt1 = base.join("wt1");
    let wt_legacy = base.join("wt-legacy");
    std::fs::create_dir_all(&main_wt).unwrap();

    git(&main_wt, &["init", "-q"]);
    git(&main_wt, &["config", "user.email", "test@example.com"]);
    git(&main_wt, &["config", "user.name", "Test"]);
    std::fs::write(main_wt.join("app.txt"), "v1\n").unwrap();
    git(&main_wt, &["add", "."]);
    git(&main_wt, &["commit", "-q", "-m", "legacy base"]);

    // Legacy branch where `.riff/contract.toml` never existed.
    git(
        &main_wt,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "legacy-no-contract",
            &wt_legacy.to_string_lossy(),
        ],
    );

    // Main branch adds, tracks, trusts `.riff/verify.toml`, and locks `.riff/contract.toml`.
    std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
    let verify_toml = r#"
version = 1

[[probes]]
id = "ok"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
    let contract_toml = r#"
version = 1
goal = "Protect secrets.txt from modification"

[boundaries]
forbidden_globs = ["secrets.txt"]
"#;
    std::fs::write(main_wt.join(".riff/verify.toml"), verify_toml).unwrap();
    std::fs::write(main_wt.join(".riff/contract.toml"), contract_toml).unwrap();
    git(
        &main_wt,
        &["add", ".riff/verify.toml", ".riff/contract.toml"],
    );
    git(
        &main_wt,
        &["commit", "-q", "-m", "track verify and contract"],
    );
    trust_verify_toml(&main_wt, verify_toml.as_bytes()).unwrap();
    lock_contract_toml(&main_wt, contract_toml.as_bytes()).unwrap();

    // Linked worktree `wt1` checks out the tracked branch (inherits trust + lock via sibling).
    git(
        &main_wt,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/delete-bypass",
            &wt1.to_string_lossy(),
        ],
    );

    // 1. Deleting `.riff/contract.toml` in `wt1` (`rm`, then `git rm`) and editing forbidden file
    //    MUST fail closed across `riff contract check`, `run_verification`, and Stop/PreCommit gates.
    std::fs::remove_file(wt1.join(".riff/contract.toml")).unwrap();
    std::fs::write(wt1.join("secrets.txt"), "leaked\n").unwrap();

    let wt1_cwd = wt1.to_string_lossy().into_owned();
    assert_ne!(
        run_contract_cli(vec_strings(&["check", "--cwd", &wt1_cwd])),
        0,
        "riff contract check must fail when tracked contract.toml is deleted in linked worktree"
    );
    let rec_rm = run_verification(&wt1, &RunOptions::default()).unwrap();
    assert_eq!(
        rec_rm.verdict,
        Verdict::Fail,
        "run_verification must fail when tracked contract.toml is deleted in linked worktree"
    );
    for stage in [GateStage::Stop, GateStage::PreCommit] {
        let dec = evaluate_gate_with_options(
            &wt1,
            stage,
            Some("wt1-del-rm"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: None,
            },
        );
        assert!(
            matches!(dec, GateDecision::Block { .. }),
            "gate ({stage:?}) must block when tracked contract.toml is rm'd in linked worktree, got: {dec:?}"
        );
    }

    // Same with `git rm` (removed from index, still in HEAD).
    git(&wt1, &["rm", "-q", ".riff/contract.toml"]);
    assert_ne!(
        run_contract_cli(vec_strings(&["check", "--cwd", &wt1_cwd])),
        0,
        "riff contract check must fail on `git rm .riff/contract.toml` in linked worktree"
    );
    let dec_git_rm = evaluate_gate_with_options(
        &wt1,
        GateStage::PreCommit,
        Some("wt1-del-git-rm"),
        GateOptions {
            require_harness: false,
            check_staging: false,
            session_mutated: None,
        },
    );
    assert!(
        matches!(dec_git_rm, GateDecision::Block { .. }),
        "PreCommit gate must block `git rm .riff/contract.toml` in linked worktree, got: {dec_git_rm:?}"
    );

    // 2. Legacy worktree on branch where `.riff/contract.toml` NEVER existed must NOT false-positive.
    let legacy_cwd = wt_legacy.to_string_lossy().into_owned();
    assert_eq!(
        run_contract_cli(vec_strings(&["check", "--cwd", &legacy_cwd])),
        0,
        "legacy branch without tracked contract.toml must not false-positive"
    );

    // 3. Vault sync on main_wt followed by `git rm .riff/verify.toml .riff/contract.toml`
    //    must fail closed instead of silently falling back to Vault!
    let main_cwd = main_wt.to_string_lossy().into_owned();
    assert_eq!(
        run_verify_cli(vec_strings(&["vault", "sync", "--cwd", &main_cwd])),
        0
    );
    git(
        &main_wt,
        &["rm", "-q", ".riff/verify.toml", ".riff/contract.toml"],
    );
    assert!(
        matches!(
            run_verification(&main_wt, &RunOptions::default()),
            Err(VerifyRunError::MissingHarness(_))
        ),
        "git rm .riff/verify.toml must not silently execute Vault copy"
    );
    for stage in [GateStage::Stop, GateStage::PreCommit] {
        let dec = evaluate_gate_with_options(
            &main_wt,
            stage,
            Some("main-vault-git-rm"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: None,
            },
        );
        assert!(
            matches!(dec, GateDecision::Block { .. }),
            "gate ({stage:?}) must block `git rm .riff/{{verify,contract}}.toml` even when Vault is synced, got: {dec:?}"
        );
    }
}

#[test]
fn phase3_browser_visual_audit_config_wires_through_probe_and_observe() {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("phase3-visual-wire");
    let _secret_guard = EnvVarGuard::set("RIFF_TEST_VIS_TOKEN", "vis-secret-token-987654");
    let _stuck_guard = EnvVarGuard::unset("RIFF_TEST_UNSET_STUCK");

    // 1. Parse TOML manifest with all 6 visual audit fields on both BrowserSweep and BrowserFlow
    //    and verify `probe::resolve_probe_visual_audit` preserves and interpolates them (never default()).
    let manifest_toml = r#"
version = 1

[[probes]]
id = "sweep-visual"
kind = "browser_sweep"
base_url = "http://127.0.0.1:4000"
routes = ["/studio"]
max_request_ms = 120
forbid_stuck_text = ["Loading ${APP_SECTION}...", "${env:RIFF_TEST_UNSET_STUCK:-Still rendering}"]
check_no_overlap = true
check_no_clipped_overflow = true
forbid_empty_cards = true
visual_check_cmd = "${RIFF_HARNESS_DIR}/check-vis.sh \"$RIFF_SCREENSHOT_PATH\" \"${env:RIFF_TEST_VIS_TOKEN}\""

[[probes]]
id = "flow-visual"
kind = "browser_flow"
base_url = "http://127.0.0.1:4000"
steps = [{ action = "goto", url = "/studio" }]
max_request_ms = 250
forbid_stuck_text = ["Preparing ${APP_SECTION}"]
check_no_overlap = true
check_no_clipped_overflow = false
forbid_empty_cards = true
visual_check_cmd = "test -f \"${RIFF_SCREENSHOT_PATH}\" && echo ${APP_SECTION}"
"#;
    let parsed = parse_manifest(manifest_toml).unwrap();
    assert_eq!(parsed.probes.len(), 2);

    let mut vars = BTreeMap::new();
    vars.insert("APP_SECTION".into(), "3D scene".into());
    vars.insert("RIFF_HARNESS_DIR".into(), "/repo/.riff".into());
    let mut secrets = Vec::new();

    let sweep_cfg = resolve_probe_visual_audit(&parsed.probes[0], &vars, &mut secrets)
        .unwrap()
        .expect("browser_sweep must yield VisualAuditConfig");
    assert_ne!(sweep_cfg, VisualAuditConfig::default());
    assert_eq!(sweep_cfg.max_request_ms, Some(120));
    assert_eq!(
        sweep_cfg.forbid_stuck_text,
        vec!["Loading 3D scene...", "Still rendering"]
    );
    assert!(sweep_cfg.check_no_overlap);
    assert!(sweep_cfg.check_no_clipped_overflow);
    assert!(sweep_cfg.forbid_empty_cards);
    assert_eq!(
        sweep_cfg.visual_check_cmd.as_deref(),
        Some("/repo/.riff/check-vis.sh \"$RIFF_SCREENSHOT_PATH\" \"vis-secret-token-987654\"")
    );
    assert!(
        secrets.iter().any(|s| s == "vis-secret-token-987654"),
        "env secret interpolated into visual_check_cmd must be tracked for scrubbing: {secrets:?}"
    );

    let flow_cfg = resolve_probe_visual_audit(&parsed.probes[1], &vars, &mut secrets)
        .unwrap()
        .expect("browser_flow must yield VisualAuditConfig");
    assert_ne!(flow_cfg, VisualAuditConfig::default());
    assert_eq!(flow_cfg.max_request_ms, Some(250));
    assert_eq!(flow_cfg.forbid_stuck_text, vec!["Preparing 3D scene"]);
    assert!(flow_cfg.check_no_overlap);
    assert!(!flow_cfg.check_no_clipped_overflow);
    assert!(flow_cfg.forbid_empty_cards);
    // Unknown runtime shell placeholder `${RIFF_SCREENSHOT_PATH}` stays intact for `sh -c`.
    assert_eq!(
        flow_cfg.visual_check_cmd.as_deref(),
        Some("test -f \"${RIFF_SCREENSHOT_PATH}\" && echo 3D scene")
    );

    // Empty interpolated `forbid_stuck_text` or `visual_check_cmd` fails cleanly.
    let bad_empty_toml = r#"
version = 1
[[probes]]
id = "bad-empty"
kind = "browser_sweep"
base_url = "http://127.0.0.1:4000"
routes = ["/"]
forbid_stuck_text = ["${env:RIFF_TEST_UNSET_STUCK:-}"]
"#;
    let bad_parsed = parse_manifest(bad_empty_toml).unwrap();
    let err = resolve_probe_visual_audit(&bad_parsed.probes[0], &vars, &mut secrets).unwrap_err();
    assert!(err.contains("forbid_stuck_text"), "{err}");

    // 2. When Chrome is present on this host, execute a real `run_verification` with a
    //    `browser_sweep` AND `browser_flow` probe against a local server that violates
    //    all visual/waterfall oracles, proving `probe.rs` wires `VisualAuditConfig` end-to-end
    //    all the way into `browser-report.json` and `riff observe`!
    if riff_verify::browser::find_chrome_binary().is_none() {
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let html = r#"<!doctype html>
<html>
<head>
<style>
  body { margin: 0; font-family: sans-serif; }
  #btn-a, #btn-b { position: fixed; top: 16px; left: 16px; width: 140px; height: 40px; }
  .card { width: 160px; height: 90px; border: 1px solid #ccc; margin-top: 80px; }
  #clipped-wrap { position: relative; width: 80px; height: 40px; overflow: hidden; }
  #clipped-btn { position: absolute; left: 120px; top: 0; width: 80px; height: 30px; }
</style>
</head>
<body>
  <button id="btn-a">Save</button>
  <button id="btn-b">Export</button>
  <div id="status">Loading 3D mesh...</div>
  <div data-card class="card" id="empty-card"></div>
  <div id="clipped-wrap"><button id="clipped-btn">Hidden Action</button></div>
  <script>
    fetch('/slow-asset.json').then(r => r.json()).catch(() => {});
  </script>
</body>
</html>"#;

    let srv = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.contains("/slow-asset.json") {
                        std::thread::sleep(Duration::from_millis(160));
                        let body = r#"{"mesh":"ok"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }
    });

    let repo = scratch_dir("e2e-phase3-visual-chrome");
    std::fs::create_dir_all(repo.join(".riff")).unwrap();
    let live_manifest = format!(
        r#"
version = 1

[[probes]]
id = "sweep-live-visual"
kind = "browser_sweep"
base_url = "http://127.0.0.1:{port}"
routes = ["/studio"]
wait_ms = 250
network_idle_ms = 200
max_request_ms = 60
forbid_stuck_text = ["Loading 3D mesh..."]
check_no_overlap = true
check_no_clipped_overflow = true
forbid_empty_cards = true
visual_check_cmd = "test -s \"$RIFF_SCREENSHOT_PATH\" && echo 'critic: layout broken token=${{env:RIFF_TEST_VIS_TOKEN}}' >&2 && exit 1"

[[probes]]
id = "flow-live-visual"
kind = "browser_flow"
base_url = "http://127.0.0.1:{port}"
steps = [
  {{ action = "goto", url = "/studio", wait_ms = 250, network_idle_ms = 200 }}
]
max_request_ms = 60
forbid_stuck_text = ["Loading 3D mesh..."]
check_no_overlap = true
forbid_empty_cards = true
visual_check_cmd = "test -s \"$RIFF_SCREENSHOT_PATH\" && echo 'flow-critic-failed' >&2 && exit 1"
"#
    );
    std::fs::write(repo.join(".riff/verify.toml"), &live_manifest).unwrap();
    trust_verify_toml(&repo, live_manifest.as_bytes()).unwrap();

    let rec = run_verification(&repo, &RunOptions::default()).unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();

    assert_eq!(
        rec.verdict,
        Verdict::Fail,
        "visual/waterfall oracles must fail the verification run, got: {rec:?}"
    );
    assert_eq!(rec.probes.len(), 2);
    assert!(
        !rec.probes[0].passed && !rec.probes[0].blocked,
        "sweep-live-visual must fail (not pass or block): {:?}",
        rec.probes[0]
    );
    assert!(
        !rec.probes[1].passed && !rec.probes[1].blocked,
        "flow-live-visual must fail (not pass or block): {:?}",
        rec.probes[1]
    );

    // Check persisted browser-report.json has visualFindings & slowRequests AND scrubbed secret!
    let report_path = repo.join(format!(
        "{EVIDENCE_DIR_REL}/runs/{}/browser-report.json",
        rec.run_id
    ));
    assert!(
        report_path.is_file(),
        "missing browser-report.json at {}",
        report_path.display()
    );
    let report_text = std::fs::read_to_string(&report_path).unwrap();
    assert!(report_text.contains("stuck_text"), "{report_text}");
    assert!(report_text.contains("ui_overlap"), "{report_text}");
    assert!(report_text.contains("clipped_overflow"), "{report_text}");
    assert!(report_text.contains("empty_card"), "{report_text}");
    assert!(report_text.contains("visual_check_cmd"), "{report_text}");
    assert!(report_text.contains("/slow-asset.json"), "{report_text}");
    assert!(
        !report_text.contains("vis-secret-token-987654"),
        "env secret leaked into browser-report.json: {report_text}"
    );

    // `riff observe` reads the generated browser-report.json cleanly and surfaces visual/slow lines.
    let obs = query_observability(&repo, &ObserveOptions::default()).unwrap();
    assert_eq!(obs.sources.len(), 1);
    assert_eq!(obs.sources[0].status, ObserveSourceStatus::Ok);
    let joined = obs.sources[0].lines.join("\n");
    assert!(joined.contains("[visual_finding]"), "{joined}");
    assert!(joined.contains("[slow_request]"), "{joined}");
    assert!(!joined.contains("vis-secret-token-987654"), "{joined}");
}

#[test]
fn phase3_cli_observe_canary_and_init_with_fitness_integration() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("phase3-cli-integration");

    // 1. `riff observe` without `verify.toml`
    let obs_ws = scratch_dir("e2e-phase3-observe-ws");
    std::fs::create_dir_all(&obs_ws).unwrap();
    git(&obs_ws, &["init", "-q"]);
    let obs_cwd = obs_ws.to_string_lossy().into_owned();

    // No browser-report.json yet: default observe exits 0 (missing is informational),
    // explicit `--source browser_report` exits 1, unknown `--source` exits 2.
    assert_eq!(run_observe(&vec_strings(&["--cwd", &obs_cwd, "--json"])), 0);
    assert_eq!(
        run_observe(&vec_strings(&[
            "--cwd",
            &obs_cwd,
            "--source",
            "browser_report",
            "--json"
        ])),
        1
    );
    assert_eq!(
        run_observe(&vec_strings(&["--cwd", &obs_cwd, "--source", "unknown"])),
        2
    );

    // Populate `.riff/evidence/browser-report.json` (still NO `verify.toml`!).
    std::fs::create_dir_all(obs_ws.join(".riff/evidence")).unwrap();
    std::fs::write(
        obs_ws.join(".riff/evidence/browser-report.json"),
        r#"{
          "runId": "run-obs-1",
          "probes": [{
            "probeId": "sweep",
            "kind": "browser_sweep",
            "profile": "default",
            "passed": false,
            "totalRoutes": 1,
            "passedRoutes": 0,
            "failedRoutes": 1,
            "routes": [{
              "route": "/dashboard",
              "url": "http://127.0.0.1:3000/dashboard",
              "passed": false,
              "durationMs": 410,
              "consoleErrors": ["TypeError: undefined property"],
              "visualFindings": ["ui_overlap: #save overlaps #cancel"]
            }]
          }]
        }"#,
    )
    .unwrap();
    assert_eq!(
        run_observe(&vec_strings(&[
            "--cwd",
            &obs_cwd,
            "--source",
            "browser_report",
            "--query",
            "overlap",
            "--max-lines",
            "20",
            "--max-bytes",
            "4000",
            "--json"
        ])),
        0
    );
    assert_eq!(
        run_verify_cli(vec_strings(&["observe", "--cwd", &obs_cwd])),
        0
    );

    // Untrusted `verify.toml` with `command` observability source fails closed (exit 1).
    std::fs::write(
        obs_ws.join(".riff/verify.toml"),
        "version = 1\n[[probes]]\nid = \"ok\"\nkind = \"command\"\ncmd = \"true\"\n[[observability]]\nid = \"sys\"\nkind = \"command\"\ncmd = \"echo hi\"\n",
    )
    .unwrap();
    assert_eq!(
        run_observe(&vec_strings(&["--cwd", &obs_cwd, "--source", "sys"])),
        1
    );

    // 2. `riff verify canary` with mock downstream consumer repo + `pack_cmd`
    let canary_base = scratch_dir("e2e-phase3-canary-base");
    let upstream = canary_base.join("my-sdk");
    let consumer = canary_base.join("consumer-app");
    std::fs::create_dir_all(upstream.join(".riff")).unwrap();
    std::fs::create_dir_all(&consumer).unwrap();
    let up_cwd = upstream.to_string_lossy().into_owned();

    let canary_manifest = r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[downstream_canaries]]
name = "consumer-ok"
repo_dir = "../consumer-app"
pack_cmd = "printf 'pkg-ready' > \"$RIFF_CANARY_PACKAGE_DIR/sdk.tgz\""
cmd = "test -f \"$RIFF_CANARY_PACKAGE_DIR/sdk.tgz\" && echo consumer-verified"

[[downstream_canaries]]
name = "consumer-fail"
repo_dir = "../consumer-app"
cmd = "echo broken >&2; exit 1"
"#;
    std::fs::write(upstream.join(".riff/verify.toml"), canary_manifest).unwrap();

    // Untrusted fails with exit 1.
    assert_eq!(
        run_verify_cli(vec_strings(&["canary", "--cwd", &up_cwd, "--json"])),
        1
    );

    // Trust -> `--name consumer-ok` passes (exit 0) and writes `.riff/evidence/canary.json`.
    trust_verify_toml(&upstream, canary_manifest.as_bytes()).unwrap();
    assert_eq!(
        run_verify_cli(vec_strings(&[
            "canary",
            "--name",
            "consumer-ok",
            "--cwd",
            &up_cwd,
            "--json"
        ])),
        0
    );
    assert!(upstream.join(".riff/evidence/canary.json").is_file());

    // `--all` runs both including `consumer-fail` -> exit 1.
    assert_eq!(
        run_verify_cli(vec_strings(&["canary", "--all", "--cwd", &up_cwd])),
        1
    );

    // 3. `riff verify init --with-fitness` scaffolds architecture-fitness probes
    let rust_ws = scratch_dir("e2e-phase3-init-rust");
    std::fs::create_dir_all(&rust_ws).unwrap();
    git(&rust_ws, &["init", "-q"]);
    std::fs::write(
        rust_ws.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let rust_cwd = rust_ws.to_string_lossy().into_owned();

    assert_eq!(
        run_verify_cli(vec_strings(&["init", "--cwd", &rust_cwd])),
        0
    );
    let plain_toml = std::fs::read_to_string(rust_ws.join(".riff/verify.toml")).unwrap();
    assert!(!plain_toml.contains("arch-rust-fmt"), "{plain_toml}");

    assert_eq!(
        run_verify_cli(vec_strings(&[
            "init",
            "--with-fitness",
            "--force",
            "--cwd",
            &rust_cwd
        ])),
        0
    );
    let fitness_toml = std::fs::read_to_string(rust_ws.join(".riff/verify.toml")).unwrap();
    assert!(fitness_toml.contains("arch-rust-fmt"), "{fitness_toml}");
    assert!(
        fitness_toml.contains("arch-rust-workspace"),
        "{fitness_toml}"
    );
    parse_manifest(&fitness_toml).expect("generated --with-fitness manifest must parse cleanly");
}
