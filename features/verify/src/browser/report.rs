//! Structured browser audit report persistence (`browser-report.json` and
//! `browser-report.md`) under `.riff/evidence/runs/<run_id>/`, plus safe
//! exclusive temporary-file atomic writes (`create_new` + `O_NOFOLLOW`).

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use riff_core::home::ensure_private_dir;
use riff_core::redact::redact_text;
use riff_core::state::set_private;
use riff_core::workspace::ensure_no_symlink_components;

use crate::browser::observer::{FailedRequestRecord, HttpErrorRecord, SlowRequestRecord};
use crate::evidence::EVIDENCE_DIR_REL;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteAuditEntry {
    pub route: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_url: Option<String>,
    pub passed: bool,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub console_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_errors: Vec<HttpErrorRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_requests: Vec<FailedRequestRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slow_requests: Vec<SlowRequestRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_slow_requests: Vec<SlowRequestRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visual_findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserProbeReport {
    pub probe_id: String,
    pub kind: String,
    pub profile: String,
    pub passed: bool,
    pub duration_ms: u64,
    #[serde(default)]
    pub total_routes: usize,
    #[serde(default)]
    pub passed_routes: usize,
    #[serde(default)]
    pub failed_routes: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteAuditEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visited_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_steps_completed: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_steps_total: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slow_requests: Vec<SlowRequestRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_slow_requests: Vec<SlowRequestRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visual_findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteCoverageReport {
    pub discovered_count: usize,
    pub covered_count: usize,
    pub ignored_count: usize,
    pub uncovered_routes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAuditReport {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_version: Option<String>,
    pub probes: Vec<BrowserProbeReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_coverage: Option<RouteCoverageReport>,
}

impl BrowserAuditReport {
    pub fn is_empty(&self) -> bool {
        self.probes.is_empty() && self.route_coverage.is_none()
    }

    pub fn redacted(mut self, extra_secrets: &[String]) -> Self {
        let scrub = |s: &str| scrub_text(s, extra_secrets);
        let scrub_cap =
            |s: &str, max_chars: usize| cap_chars(scrub_text(s, extra_secrets), max_chars);
        self.browser_backend = self.browser_backend.as_deref().map(scrub);
        self.browser_version = self.browser_version.as_deref().map(scrub);
        for p in &mut self.probes {
            p.flow_error = p.flow_error.as_deref().map(scrub);
            p.cleanup_error = p.cleanup_error.as_deref().map(scrub);
            p.visited_urls = p.visited_urls.iter().map(|u| scrub(u)).collect();
            p.artifacts = p.artifacts.iter().map(|a| scrub(a)).collect();
            p.visual_findings = p
                .visual_findings
                .iter()
                .map(|f| scrub_cap(f, 512))
                .collect();
            for sr in &mut p.slow_requests {
                sr.url = scrub_cap(&sr.url, 512);
            }
            for sr in &mut p.top_slow_requests {
                sr.url = scrub_cap(&sr.url, 512);
            }
            for r in &mut p.routes {
                r.route = scrub(&r.route);
                r.url = scrub(&r.url);
                r.landed_url = r.landed_url.as_deref().map(scrub);
                r.failures = r.failures.iter().map(|f| scrub_cap(f, 512)).collect();
                r.console_errors = r.console_errors.iter().map(|c| scrub_cap(c, 512)).collect();
                r.visual_findings = r
                    .visual_findings
                    .iter()
                    .map(|f| scrub_cap(f, 512))
                    .collect();
                for h in &mut r.http_errors {
                    h.url = scrub_cap(&h.url, 512);
                }
                for fr in &mut r.failed_requests {
                    fr.url = scrub_cap(&fr.url, 512);
                    fr.error_text = scrub_cap(&fr.error_text, 256);
                }
                for sr in &mut r.slow_requests {
                    sr.url = scrub_cap(&sr.url, 512);
                }
                for sr in &mut r.top_slow_requests {
                    sr.url = scrub_cap(&sr.url, 512);
                }
                r.screenshot = r.screenshot.as_deref().map(scrub);
            }
        }
        if let Some(ref mut cov) = self.route_coverage {
            cov.uncovered_routes = cov.uncovered_routes.iter().map(|r| scrub(r)).collect();
        }
        self
    }

    pub fn render_markdown(&self) -> String {
        let total_routes: usize = self.probes.iter().map(|p| p.total_routes).sum();
        let passed_routes: usize = self.probes.iter().map(|p| p.passed_routes).sum();
        let failed_routes: usize = self.probes.iter().map(|p| p.failed_routes).sum();
        let passed_probes = self.probes.iter().filter(|p| p.passed).count();
        let total_probes = self.probes.len();

        let mut md = String::new();
        let _ = writeln!(
            md,
            "# Browser Verification Audit Report (`{}`)\n",
            self.run_id
        );
        if let Some(ref backend) = self.browser_backend {
            match self.browser_version.as_deref() {
                Some(ver) if !ver.is_empty() => {
                    let _ = writeln!(md, "- Browser engine: **`{backend}`** (`{ver}`)");
                }
                _ => {
                    let _ = writeln!(md, "- Browser engine: **`{backend}`**");
                }
            }
        }
        let _ = writeln!(
            md,
            "- Probes: **{passed_probes}/{total_probes} passed**\n\
             - Swept routes: **{passed_routes}/{total_routes} passed** ({failed_routes} failed)"
        );
        if let Some(ref cov) = self.route_coverage {
            let _ = writeln!(
                md,
                "- Route coverage guard: **{} discovered**, **{} covered**, **{} ignored**, **{} uncovered**",
                cov.discovered_count,
                cov.covered_count,
                cov.ignored_count,
                cov.uncovered_routes.len()
            );
            if !cov.uncovered_routes.is_empty() {
                let _ = writeln!(
                    md,
                    "  - Uncovered routes: `{}`",
                    cov.uncovered_routes.join("`, `")
                );
            }
        }
        md.push('\n');

        let _ = writeln!(md, "## Probe Summary\n");
        let _ = writeln!(
            md,
            "| Probe | Kind | Profile | Result | Routes / Steps | Duration |"
        );
        let _ = writeln!(md, "|---|---|---|---|---|---|");
        for p in &self.probes {
            let result = if p.passed { "PASS" } else { "FAIL" };
            let scope = if p.total_routes > 0 {
                format!("{}/{} routes", p.passed_routes, p.total_routes)
            } else if let (Some(c), Some(t)) = (p.flow_steps_completed, p.flow_steps_total) {
                format!("{c}/{t} steps")
            } else {
                "-".into()
            };
            let _ = writeln!(
                md,
                "| `{}` | `{}` | `{}` | {} | {} | {}ms |",
                p.probe_id, p.kind, p.profile, result, scope, p.duration_ms
            );
        }
        md.push('\n');

        let mut any_failure = false;
        for p in &self.probes {
            if p.passed && p.cleanup_error.is_none() {
                continue;
            }
            if !any_failure {
                let _ = writeln!(md, "## Failures\n");
                any_failure = true;
            }
            let _ = writeln!(
                md,
                "### `{}` (`{}` / `{}`)\n",
                p.probe_id, p.kind, p.profile
            );
            if let Some(ref err) = p.flow_error {
                let _ = writeln!(md, "- Flow error: {err}");
            }
            if let Some(ref cerr) = p.cleanup_error {
                let _ = writeln!(md, "- Cleanup error: {cerr}");
            }
            if p.routes.is_empty() {
                for vf in &p.visual_findings {
                    let _ = writeln!(md, "- Visual finding: {vf}");
                }
                for sr in &p.slow_requests {
                    let status_s = sr
                        .status
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".into());
                    let _ = writeln!(
                        md,
                        "- Slow request: `{} {}` (status `{status_s}`, {}ms)",
                        sr.method, sr.url, sr.duration_ms
                    );
                }
            }
            for r in p.routes.iter().filter(|r| !r.passed) {
                let _ = writeln!(
                    md,
                    "- Route `{}` (`{}`, {}ms):",
                    r.route, r.url, r.duration_ms
                );
                for f in &r.failures {
                    let _ = writeln!(md, "  - {f}");
                }
                if let Some(ref shot) = r.screenshot {
                    let _ = writeln!(md, "  - Screenshot: `{shot}`");
                }
            }
            md.push('\n');
        }

        // Visual & UX findings summary (if any probe or route produced visual findings).
        let mut visual_rows: Vec<(&str, &str, &str)> = Vec::new();
        for p in &self.probes {
            if p.routes.is_empty() {
                for vf in &p.visual_findings {
                    visual_rows.push((p.probe_id.as_str(), "-", vf.as_str()));
                }
            } else {
                for r in &p.routes {
                    for vf in &r.visual_findings {
                        visual_rows.push((p.probe_id.as_str(), r.route.as_str(), vf.as_str()));
                    }
                }
            }
        }
        if !visual_rows.is_empty() {
            let _ = writeln!(md, "## Visual & UX Findings\n");
            for (probe_id, scope, finding) in visual_rows {
                if scope == "-" {
                    let _ = writeln!(md, "- `{probe_id}`: {finding}");
                } else {
                    let _ = writeln!(md, "- `{probe_id}` (`{scope}`): {finding}");
                }
            }
            md.push('\n');
        }

        // Network waterfall summary (threshold-breaching slow requests + top slowest requests).
        let mut slow_rows: Vec<(&str, &str, &SlowRequestRecord, bool)> = Vec::new();
        for p in &self.probes {
            if p.routes.is_empty() {
                for sr in &p.slow_requests {
                    slow_rows.push((p.probe_id.as_str(), "-", sr, true));
                }
                for sr in &p.top_slow_requests {
                    if !p.slow_requests.contains(sr) {
                        slow_rows.push((p.probe_id.as_str(), "-", sr, false));
                    }
                }
            } else {
                for r in &p.routes {
                    for sr in &r.slow_requests {
                        slow_rows.push((p.probe_id.as_str(), r.route.as_str(), sr, true));
                    }
                    for sr in &r.top_slow_requests {
                        if !r.slow_requests.contains(sr) {
                            slow_rows.push((p.probe_id.as_str(), r.route.as_str(), sr, false));
                        }
                    }
                }
            }
        }
        if !slow_rows.is_empty() {
            slow_rows.sort_by(|a, b| {
                b.3.cmp(&a.3)
                    .then_with(|| b.2.duration_ms.cmp(&a.2.duration_ms))
                    .then_with(|| a.2.url.cmp(&b.2.url))
            });
            slow_rows.truncate(20);
            let _ = writeln!(md, "## Network Waterfall (Slowest Requests)\n");
            let _ = writeln!(
                md,
                "| Probe | Scope | Method | Status | Duration | Budget | URL |"
            );
            let _ = writeln!(md, "|---|---|---|---|---|---|---|");
            for (probe_id, scope, sr, exceeded) in slow_rows {
                let status_s = sr
                    .status
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into());
                let budget_s = if exceeded { "EXCEEDED" } else { "ok" };
                let _ = writeln!(
                    md,
                    "| `{probe_id}` | `{scope}` | `{}` | `{status_s}` | {}ms | {budget_s} | `{}` |",
                    sr.method, sr.duration_ms, sr.url
                );
            }
            md.push('\n');
        }

        let all_shots: Vec<(&str, &str)> = self
            .probes
            .iter()
            .flat_map(|p| {
                p.artifacts
                    .iter()
                    .map(move |a| (p.probe_id.as_str(), a.as_str()))
            })
            .collect();
        if !all_shots.is_empty() {
            let _ = writeln!(md, "## Captured Screenshots\n");
            for (probe_id, path) in all_shots {
                let _ = writeln!(md, "- `{probe_id}`: `{path}`");
            }
        }
        md
    }
}

fn cap_chars(s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}

pub fn scrub_text(input: &str, extra_secrets: &[String]) -> String {
    let mut out = redact_text(input);
    for secret in extra_secrets {
        if secret.len() < 4 {
            continue;
        }
        let mut variants: Vec<String> = Vec::with_capacity(5);
        variants.push(secret.clone());

        // C2: Include exact WHATWG URL path & query serializations produced by
        // `url::Url` / Chrome `location.href` (preserving `/` and reserved URL
        // chars while percent-encoding spaces, quotes, and non-ASCII bytes).
        if let Ok(path_url) = url::Url::parse(&format!("http://x/{secret}")) {
            let enc = path_url.path().trim_start_matches('/').to_string();
            if enc.len() >= 4 && !variants.contains(&enc) {
                variants.push(enc);
            }
        }
        if let Ok(query_url) = url::Url::parse(&format!("http://x/?q={secret}"))
            && let Some(raw_q) = query_url.query()
            && let Some(enc) = raw_q.strip_prefix("q=")
            && enc.len() >= 4
            && !variants.iter().any(|v| v == enc)
        {
            variants.push(enc.to_string());
        }

        // Also include form-urlencoded (`+`) and strict RFC 3986 `%20` forms.
        let form_enc: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
        if form_enc.len() >= 4 && !variants.contains(&form_enc) {
            variants.push(form_enc.clone());
        }
        let pct20_enc = form_enc.replace('+', "%20");
        if pct20_enc.len() >= 4 && !variants.contains(&pct20_enc) {
            variants.push(pct20_enc);
        }

        for variant in variants {
            if out.contains(variant.as_str()) {
                out = out.replace(variant.as_str(), "[REDACTED]");
            }
        }
    }
    out
}

/// Persists `browser-report.json` and `browser-report.md` under
/// `.riff/evidence/runs/<run_id>/`, returning `(json_rel, md_rel)`.
pub fn persist_browser_report(
    workspace_root: &Path,
    report: &BrowserAuditReport,
    extra_secrets: &[String],
) -> Result<(String, String), String> {
    let clean = report.clone().redacted(extra_secrets);
    let json_rel = format!(
        "{EVIDENCE_DIR_REL}/runs/{}/browser-report.json",
        clean.run_id
    );
    let md_rel = format!("{EVIDENCE_DIR_REL}/runs/{}/browser-report.md", clean.run_id);

    let json_path = ensure_no_symlink_components(workspace_root, Path::new(&json_rel))?;
    let md_path = ensure_no_symlink_components(workspace_root, Path::new(&md_rel))?;
    if let Some(parent) = json_path.parent() {
        ensure_private_dir(parent)
            .map_err(|e| format!("cannot create report dir {}: {e}", parent.display()))?;
    }

    let json_bytes =
        serde_json::to_vec_pretty(&clean).map_err(|e| format!("serialize browser report: {e}"))?;
    write_private_file_atomic(&json_path, &json_bytes)?;

    let md_text = clean.render_markdown();
    write_private_file_atomic(&md_path, md_text.as_bytes())?;

    Ok((json_rel, md_rel))
}

/// Atomically writes `bytes` to `dest` via an exclusively created (`create_new`,
/// `O_NOFOLLOW` on Unix) randomly-named temporary file in the same directory so
/// concurrent writers never collide and pre-planted symlinks are never followed.
pub fn write_private_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("destination `{}` has no parent directory", dest.display()))?;
    let base_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("artifact");
    let tmp = parent.join(format!(
        ".{base_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }

    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("create temp file {}: {e}", tmp.display()))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write temp file {}: {e}", tmp.display()));
    }
    drop(file);
    set_private(&tmp);

    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("commit {}: {e}", dest.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_redacts_and_renders_slow_requests_and_visual_findings() {
        let report = BrowserAuditReport {
            run_id: "run-vis-1".into(),
            browser_backend: Some("headless".into()),
            browser_version: Some("132.0".into()),
            probes: vec![BrowserProbeReport {
                probe_id: "sweep-3d".into(),
                kind: "browser_sweep".into(),
                profile: "anonymous".into(),
                passed: false,
                duration_ms: 820,
                total_routes: 1,
                passed_routes: 0,
                failed_routes: 1,
                routes: vec![RouteAuditEntry {
                    route: "/studio".into(),
                    url: "http://127.0.0.1:3000/studio".into(),
                    landed_url: Some("http://127.0.0.1:3000/studio".into()),
                    passed: false,
                    duration_ms: 780,
                    failures: vec![
                        "ui_overlap: button#a overlaps button#b (intersection 24x16px)".into(),
                        "slow_request: GET http://127.0.0.1:3000/mesh.glb?k=TOPSECRET99 took 420ms (max 150ms)".into(),
                    ],
                    console_errors: Vec::new(),
                    http_errors: Vec::new(),
                    failed_requests: Vec::new(),
                    slow_requests: vec![SlowRequestRecord {
                        url: "http://127.0.0.1:3000/mesh.glb?k=TOPSECRET99".into(),
                        method: "GET".into(),
                        status: Some(200),
                        duration_ms: 420,
                    }],
                    top_slow_requests: vec![
                        SlowRequestRecord {
                            url: "http://127.0.0.1:3000/mesh.glb?k=TOPSECRET99".into(),
                            method: "GET".into(),
                            status: Some(200),
                            duration_ms: 420,
                        },
                        SlowRequestRecord {
                            url: "http://127.0.0.1:3000/app.js".into(),
                            method: "GET".into(),
                            status: Some(200),
                            duration_ms: 45,
                        },
                    ],
                    visual_findings: vec![
                        "ui_overlap: button#a overlaps button#b (intersection 24x16px) TOPSECRET99"
                            .into(),
                    ],
                    screenshot: None,
                }],
                visited_urls: Vec::new(),
                flow_steps_completed: None,
                flow_steps_total: None,
                flow_error: None,
                cleanup_error: None,
                slow_requests: vec![SlowRequestRecord {
                    url: "http://127.0.0.1:3000/mesh.glb?k=TOPSECRET99".into(),
                    method: "GET".into(),
                    status: Some(200),
                    duration_ms: 420,
                }],
                top_slow_requests: vec![SlowRequestRecord {
                    url: "http://127.0.0.1:3000/mesh.glb?k=TOPSECRET99".into(),
                    method: "GET".into(),
                    status: Some(200),
                    duration_ms: 420,
                }],
                visual_findings: vec![
                    "[/studio] ui_overlap: button#a overlaps button#b TOPSECRET99".into(),
                ],
                artifacts: Vec::new(),
            }],
            route_coverage: None,
        };

        let clean = report.redacted(&["TOPSECRET99".into()]);
        let json = serde_json::to_string_pretty(&clean).unwrap();
        assert!(
            !json.contains("TOPSECRET99"),
            "secret leaked in JSON: {json}"
        );
        assert!(json.contains("\"slowRequests\""), "{json}");
        assert!(json.contains("\"topSlowRequests\""), "{json}");
        assert!(json.contains("\"visualFindings\""), "{json}");

        let md = clean.render_markdown();
        assert!(!md.contains("TOPSECRET99"), "secret leaked in MD: {md}");
        assert!(md.contains("## Visual & UX Findings"), "{md}");
        assert!(
            md.contains("## Network Waterfall (Slowest Requests)"),
            "{md}"
        );
        assert!(md.contains("420ms"), "{md}");
        assert!(md.contains("EXCEEDED"), "{md}");
        assert!(md.contains("/app.js"), "{md}");
    }
}
