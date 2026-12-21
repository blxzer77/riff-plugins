//! Privacy-safe local telemetry aggregation (`riff insights`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use riff_core::state::{peek_json, unix_now};
use riff_core::telemetry::{
    EventKind, TelemetryEvent, read_events_since, workspace_id, workspace_id_for_key,
};
use riff_core::workspace::resolve_workspace_root;

use crate::trust::{TrustLedger, trust_ledger_path};

const SECONDS_PER_DAY: u64 = 86_400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InsightsOptions<'a> {
    pub workspace_cwd: Option<&'a Path>,
    pub days: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInsights {
    pub project: String,
    pub workspace_hash: String,
    pub total_events: usize,
    pub verify_runs: usize,
    pub verify_passed: usize,
    pub verify_failed: usize,
    pub verify_blocked: usize,
    pub avg_verify_duration_ms: u64,
    #[serde(default)]
    pub p50_verify_duration_ms: u64,
    #[serde(default)]
    pub p90_verify_duration_ms: u64,
    pub gate_checks: usize,
    pub gate_allowed: usize,
    pub gate_blocked: usize,
    pub gate_circuit_breaks: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InsightsReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days_filter: Option<u32>,
    pub total_events: usize,
    pub verify_runs: usize,
    pub verify_passed: usize,
    pub verify_failed: usize,
    pub verify_blocked: usize,
    pub avg_verify_duration_ms: u64,
    #[serde(default)]
    pub p50_verify_duration_ms: u64,
    #[serde(default)]
    pub p90_verify_duration_ms: u64,
    pub gate_checks: usize,
    pub gate_allowed: usize,
    pub gate_blocked: usize,
    pub gate_circuit_breaks: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_project: Vec<ProjectInsights>,
    pub top_failed_probes: Vec<(String, usize)>,
    pub top_failure_tags: Vec<(String, usize)>,
    pub recommendations: Vec<String>,
}

fn percentile_ms(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (sorted.len() * pct).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn path_basename(raw_path: &str) -> Option<String> {
    Path::new(raw_path)
        .file_name()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolves `workspaceHash` -> human-readable project basename from
/// `$RIFF_HOME/state/trusted_harnesses.json`.
///
/// Prefers keys whose path matches their canonical path so renamed symlinks
/// (e.g. `old-name -> new-name`) do not shadow the active directory name while
/// still keeping legacy pre-rename hashes resolvable.
fn load_ledger_project_names() -> BTreeMap<String, String> {
    let ledger: TrustLedger = peek_json(&trust_ledger_path());
    let mut names: BTreeMap<String, String> = BTreeMap::new();

    // Pass 1: register exact literal-key hashes (matches historical hashes even
    // if the directory was later moved/symlinked) and canonical hashes for
    // non-symlink paths.
    for path_key in ledger.workspaces.keys() {
        let Some(base) = path_basename(path_key) else {
            continue;
        };
        let literal_hash = workspace_id_for_key(path_key);
        let canonical_hash = workspace_id(Path::new(path_key));
        names.insert(literal_hash.clone(), base.clone());
        if canonical_hash == literal_hash {
            names.insert(canonical_hash, base);
        }
    }

    // Pass 2: fill in canonical hashes only if not already claimed by a
    // canonical (non-symlink) entry.
    for path_key in ledger.workspaces.keys() {
        let Some(base) = path_basename(path_key) else {
            continue;
        };
        let canonical_hash = workspace_id(Path::new(path_key));
        names.entry(canonical_hash).or_insert(base);
    }

    names
}

#[derive(Default)]
struct ProjectAccumulator {
    latest_event_name: Option<String>,
    total_events: usize,
    verify_runs: usize,
    verify_passed: usize,
    verify_failed: usize,
    verify_blocked: usize,
    duration_sum: u64,
    durations: Vec<u64>,
    gate_checks: usize,
    gate_allowed: usize,
    gate_blocked: usize,
    gate_circuit_breaks: usize,
}

impl ProjectAccumulator {
    fn record(&mut self, ev: &TelemetryEvent, is_cb_repeat: bool) {
        self.total_events += 1;
        if let Some(ref name) = ev.workspace_name
            && !name.trim().is_empty()
        {
            self.latest_event_name = Some(name.trim().to_string());
        }
        match ev.kind {
            EventKind::VerifyRun => {
                self.verify_runs += 1;
                match ev.verdict.as_str() {
                    "PASS" => self.verify_passed += 1,
                    "BLOCKED" => self.verify_blocked += 1,
                    _ => self.verify_failed += 1,
                }
                if let Some(d) = ev.duration_ms {
                    self.duration_sum = self.duration_sum.saturating_add(d);
                    self.durations.push(d);
                }
            }
            EventKind::GateCheck => {
                self.gate_checks += 1;
                match ev.verdict.as_str() {
                    "ALLOW" => self.gate_allowed += 1,
                    "DEGRADED_ALLOW" if !is_cb_repeat => self.gate_circuit_breaks += 1,
                    "BLOCK" => self.gate_blocked += 1,
                    _ => {}
                }
            }
            EventKind::ContractCheck | EventKind::DoctorRun => {}
        }
    }

    fn finish(mut self, project: String, workspace_hash: String) -> ProjectInsights {
        self.durations.sort_unstable();
        let avg = self
            .duration_sum
            .checked_div(self.durations.len() as u64)
            .unwrap_or(0);
        let p50 = percentile_ms(&self.durations, 50);
        let p90 = percentile_ms(&self.durations, 90);
        ProjectInsights {
            project,
            workspace_hash,
            total_events: self.total_events,
            verify_runs: self.verify_runs,
            verify_passed: self.verify_passed,
            verify_failed: self.verify_failed,
            verify_blocked: self.verify_blocked,
            avg_verify_duration_ms: avg,
            p50_verify_duration_ms: p50,
            p90_verify_duration_ms: p90,
            gate_checks: self.gate_checks,
            gate_allowed: self.gate_allowed,
            gate_blocked: self.gate_blocked,
            gate_circuit_breaks: self.gate_circuit_breaks,
        }
    }
}

pub fn build_insights(workspace_cwd: Option<&Path>) -> InsightsReport {
    build_insights_with_options(&InsightsOptions {
        workspace_cwd,
        days: None,
    })
}

pub fn build_insights_with_options(opts: &InsightsOptions<'_>) -> InsightsReport {
    build_insights_at(opts, unix_now())
}

pub fn build_insights_at(opts: &InsightsOptions<'_>, now_unix: u64) -> InsightsReport {
    let ws_filter = opts
        .workspace_cwd
        .map(|p| workspace_id(&resolve_workspace_root(p)));
    let since_unix = opts
        .days
        .map(|d| now_unix.saturating_sub(u64::from(d).saturating_mul(SECONDS_PER_DAY)));
    let events = read_events_since(ws_filter.as_deref(), since_unix);
    let ledger_names = load_ledger_project_names();

    let mut report = InsightsReport {
        workspace_filter: ws_filter,
        days_filter: opts.days,
        total_events: events.len(),
        ..Default::default()
    };

    let mut duration_sum = 0u64;
    let mut durations = Vec::new();
    let mut probe_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_project: BTreeMap<String, ProjectAccumulator> = BTreeMap::new();
    let mut cb_stale_or_missing = 0usize;
    let mut cb_probe_failure = 0usize;
    let mut cb_other = 0usize;

    for ev in &events {
        let is_cb_repeat = ev.tags.iter().any(|t| t == "circuit_breaker_repeat");
        per_project
            .entry(ev.workspace_hash.clone())
            .or_default()
            .record(ev, is_cb_repeat);

        match ev.kind {
            EventKind::VerifyRun => {
                report.verify_runs += 1;
                match ev.verdict.as_str() {
                    "PASS" => report.verify_passed += 1,
                    "BLOCKED" => report.verify_blocked += 1,
                    _ => report.verify_failed += 1,
                }
                if let Some(d) = ev.duration_ms {
                    duration_sum = duration_sum.saturating_add(d);
                    durations.push(d);
                }
                for item in &ev.failed_items {
                    *probe_counts.entry(item.clone()).or_insert(0) += 1;
                }
            }
            EventKind::GateCheck => {
                report.gate_checks += 1;
                match ev.verdict.as_str() {
                    "ALLOW" => report.gate_allowed += 1,
                    "DEGRADED_ALLOW" => {
                        if !is_cb_repeat {
                            report.gate_circuit_breaks += 1;
                            let has_verdict_fail = ev
                                .tags
                                .iter()
                                .any(|t| t == "verdict_fail" || t == "verdict_blocked");
                            let has_stale_or_missing = ev
                                .tags
                                .iter()
                                .any(|t| t == "stale_evidence" || t == "missing_evidence");
                            if has_verdict_fail {
                                cb_probe_failure += 1;
                            } else if has_stale_or_missing {
                                cb_stale_or_missing += 1;
                            } else {
                                cb_other += 1;
                            }
                        }
                    }
                    "BLOCK" => report.gate_blocked += 1,
                    _ => {}
                }
            }
            EventKind::ContractCheck | EventKind::DoctorRun => {}
        }

        for tag in &ev.tags {
            if matches!(
                tag.as_str(),
                "stale_evidence"
                    | "missing_evidence"
                    | "partial_staging"
                    | "test_weakening"
                    | "contract_violation"
                    | "tampered_evidence"
                    | "harness_trust_violation"
                    | "stop_gate_circuit_breaker"
            ) {
                *tag_counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }
    }

    durations.sort_unstable();
    report.avg_verify_duration_ms = duration_sum
        .checked_div(durations.len() as u64)
        .unwrap_or(0);
    report.p50_verify_duration_ms = percentile_ms(&durations, 50);
    report.p90_verify_duration_ms = percentile_ms(&durations, 90);

    // Resolve human-readable project names and disambiguate colliding basenames.
    let resolved_names: Vec<(String, String)> = per_project
        .iter()
        .map(|(ws_hash, acc)| {
            let base = acc
                .latest_event_name
                .clone()
                .or_else(|| ledger_names.get(ws_hash).cloned())
                .unwrap_or_else(|| ws_hash.clone());
            (ws_hash.clone(), base)
        })
        .collect();
    let mut name_freq: BTreeMap<String, usize> = BTreeMap::new();
    for (_, name) in &resolved_names {
        *name_freq.entry(name.clone()).or_insert(0) += 1;
    }

    let mut by_project: Vec<ProjectInsights> = per_project
        .into_iter()
        .map(|(ws_hash, acc)| {
            let base = acc
                .latest_event_name
                .clone()
                .or_else(|| ledger_names.get(&ws_hash).cloned())
                .unwrap_or_else(|| ws_hash.clone());
            let label = if name_freq.get(&base).copied().unwrap_or(0) > 1 && base != ws_hash {
                let short: String = ws_hash.chars().take(11).collect();
                format!("{base} ({short})")
            } else {
                base
            };
            acc.finish(label, ws_hash)
        })
        .collect();
    by_project.sort_by(|a, b| {
        b.total_events
            .cmp(&a.total_events)
            .then_with(|| a.project.cmp(&b.project))
            .then_with(|| a.workspace_hash.cmp(&b.workspace_hash))
    });
    report.by_project = by_project;

    let mut failed_probes: Vec<(String, usize)> = probe_counts.into_iter().collect();
    failed_probes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    failed_probes.truncate(10);
    report.top_failed_probes = failed_probes;

    let mut tags: Vec<(String, usize)> = tag_counts.into_iter().collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    report.top_failure_tags = tags;

    // Generate concrete recommendations from empirical patterns.
    for (tag, count) in &report.top_failure_tags {
        if *count == 0 {
            continue;
        }
        match tag.as_str() {
            "stale_evidence" | "missing_evidence" => {
                report.recommendations.push(format!(
                    "Delivery gate intercepted {count} unverified/stale delivery attempt(s) (`{tag}`): keep host Stop + Git pre-commit hooks enabled."
                ));
            }
            "partial_staging" => {
                report.recommendations.push(format!(
                    "Pre-commit gate caught {count} same-file partial-staging (`MM`) attempt(s): stage the verified file's hunks explicitly (`git add <file>`) or stash unstaged edits and re-run `riff verify` without sweeping unrelated dirty files."
                ));
            }
            "test_weakening" => {
                report.recommendations.push(format!(
                    "Anti-weakening guard caught {count} attempt(s) to skip tests or drop assertions (`test_weakening`)."
                ));
            }
            "stop_gate_circuit_breaker" => {
                let rec = if cb_stale_or_missing > 0 && cb_probe_failure == 0 && cb_other == 0 {
                    format!(
                        "Stop-hook circuit-breaker tripped {count} time(s) due to `stale_evidence`/`missing_evidence` (not failing probes): ensure session mutation hooks (`PostToolUse`/`UserPromptSubmit`) are wired via `riff setup --global` and run `riff verify` after editing tracked files."
                    )
                } else if cb_probe_failure > 0 && cb_stale_or_missing == 0 && cb_other == 0 {
                    format!(
                        "Stop-hook circuit-breaker tripped {count} time(s) on failing verification runs: inspect the top failing probes below for flaky readiness timeouts or missing local dependencies."
                    )
                } else {
                    format!(
                        "Stop-hook circuit-breaker tripped {count} time(s) ({cb_stale_or_missing} `stale_evidence`/missing, {cb_probe_failure} failing verification, {cb_other} contract/trust): check session mutation hook wiring (`riff setup --global`) and top failing probes below."
                    )
                };
                report.recommendations.push(rec);
            }
            _ => {}
        }
    }

    report
}

pub fn render_insights_markdown(report: &InsightsReport) -> String {
    if report.total_events == 0 {
        return match report.days_filter {
            Some(days) => format!(
                "No local verification or gate telemetry recorded in the last {days} day(s) (run `riff verify`).\n"
            ),
            None => {
                "No local verification or gate telemetry recorded yet (run `riff verify`).\n".into()
            }
        };
    }
    let mut out = String::from("# riff Verification & Delivery Gate Insights\n\n");
    if let Some(days) = report.days_filter {
        out.push_str(&format!("- Window: last **{days} day(s)**\n"));
    }
    if let Some(ref ws) = report.workspace_filter {
        if let Some(first) = report.by_project.first()
            && first.project != *ws
        {
            out.push_str(&format!("- Project: **{}** (`{ws}`)\n", first.project));
        } else {
            out.push_str(&format!("- Workspace: `{ws}`\n"));
        }
    }
    out.push_str(&format!(
        "- Verification runs: **{}** (PASS: {}, FAIL: {}, BLOCKED: {}, avg {} ms, p50 {} ms, p90 {} ms)\n",
        report.verify_runs,
        report.verify_passed,
        report.verify_failed,
        report.verify_blocked,
        report.avg_verify_duration_ms,
        report.p50_verify_duration_ms,
        report.p90_verify_duration_ms
    ));
    out.push_str(&format!(
        "- Delivery gate checks: **{}** (ALLOW: {}, BLOCK: {}, circuit-breaker trips: {})\n",
        report.gate_checks, report.gate_allowed, report.gate_blocked, report.gate_circuit_breaks
    ));

    if report.workspace_filter.is_none() && !report.by_project.is_empty() {
        out.push_str("\n## By Project\n");
        out.push_str(
            "| Project | Events | Verify (P/F/B) | Verify p50 / p90 | Gate (Allow/Block/CB) |\n",
        );
        out.push_str("|---|---:|---|---|---|\n");
        for proj in &report.by_project {
            let latency = if proj.verify_runs > 0 {
                format!(
                    "{} ms / {} ms",
                    proj.p50_verify_duration_ms, proj.p90_verify_duration_ms
                )
            } else {
                "-".into()
            };
            out.push_str(&format!(
                "| `{}` | {} | {} ({}/{}/{}) | {} | {} ({}/{}/{}) |\n",
                proj.project,
                proj.total_events,
                proj.verify_runs,
                proj.verify_passed,
                proj.verify_failed,
                proj.verify_blocked,
                latency,
                proj.gate_checks,
                proj.gate_allowed,
                proj.gate_blocked,
                proj.gate_circuit_breaks
            ));
        }
    }

    if !report.top_failed_probes.is_empty() {
        out.push_str("\n## Top Failing Probes\n");
        for (probe, count) in &report.top_failed_probes {
            out.push_str(&format!("- `{probe}`: {count} failure(s)\n"));
        }
    }

    if !report.top_failure_tags.is_empty() {
        out.push_str("\n## Intercepted Failure Classes\n");
        for (tag, count) in &report.top_failure_tags {
            out.push_str(&format!("- `{tag}`: {count}\n"));
        }
    }

    if !report.recommendations.is_empty() {
        out.push_str("\n## Recommendations\n");
        for rec in &report.recommendations {
            out.push_str(&format!("- {rec}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::trust_verify_toml;
    use riff_core::telemetry::{TelemetryEvent, record_event};
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    fn sample_event(
        ts: u64,
        kind: EventKind,
        ws_hash: &str,
        ws_name: Option<&str>,
        verdict: &str,
        duration_ms: Option<u64>,
    ) -> TelemetryEvent {
        TelemetryEvent {
            timestamp_unix: ts,
            kind,
            workspace_hash: ws_hash.into(),
            workspace_name: ws_name.map(str::to_string),
            workspace_digest: Some("ws-sha256:aaa".into()),
            session_id: Some("s-1".into()),
            verdict: verdict.into(),
            failed_items: Vec::new(),
            tags: Vec::new(),
            duration_ms,
            note: None,
        }
    }

    #[test]
    fn insights_never_advises_git_add_all_and_distinguishes_partial_staging_from_stale_circuit_breakers()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("insights-repro");

        let mut e1 = sample_event(
            1_700_000_001,
            EventKind::GateCheck,
            "ws-test",
            None,
            "BLOCK",
            None,
        );
        e1.tags = vec!["partial_staging".into(), "stage:pre-commit".into()];
        record_event(e1);

        let mut e2 = sample_event(
            1_700_000_002,
            EventKind::GateCheck,
            "ws-test",
            None,
            "DEGRADED_ALLOW",
            None,
        );
        e2.tags = vec![
            "stale_evidence".into(),
            "stop_gate_circuit_breaker".into(),
            "stage:stop".into(),
        ];
        record_event(e2);

        let report = build_insights(None);
        let md = render_insights_markdown(&report);
        assert!(
            !md.contains("git add -A"),
            "insights must never recommend `git add -A`: {md}"
        );
        assert!(
            report
                .recommendations
                .iter()
                .any(|r| r.contains("MM") && r.contains("partial-staging")),
            "expected MM partial-staging guidance: {:?}",
            report.recommendations
        );
        assert!(
            report
                .recommendations
                .iter()
                .any(|r| r.contains("circuit-breaker") && r.contains("stale_evidence")),
            "expected stale_evidence circuit-breaker diagnosis: {:?}",
            report.recommendations
        );
    }

    #[test]
    fn insights_computes_p50_p90_and_ignores_circuit_breaker_repeat_inflation() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("insights-p50-p90");

        // 10 runs with durations 100..=1000 ms (unsorted arrival order).
        for (i, ms) in [900, 100, 500, 300, 1000, 200, 700, 400, 800, 600]
            .into_iter()
            .enumerate()
        {
            record_event(sample_event(
                1_700_000_100 + i as u64,
                EventKind::VerifyRun,
                "ws-lat",
                Some("lat-app"),
                "PASS",
                Some(ms),
            ));
        }

        // First circuit-breaker trip + 2 repeats for the same digest.
        let mut cb = sample_event(
            1_700_000_200,
            EventKind::GateCheck,
            "ws-lat",
            Some("lat-app"),
            "DEGRADED_ALLOW",
            None,
        );
        cb.tags = vec![
            "verdict_fail".into(),
            "stop_gate_circuit_breaker".into(),
            "stage:stop".into(),
        ];
        record_event(cb);
        for offset in 1..=2 {
            let mut rep = sample_event(
                1_700_000_200 + offset,
                EventKind::GateCheck,
                "ws-lat",
                Some("lat-app"),
                "DEGRADED_ALLOW",
                None,
            );
            rep.tags = vec!["circuit_breaker_repeat".into(), "stage:stop".into()];
            record_event(rep);
        }

        let report = build_insights(None);
        assert_eq!(report.verify_runs, 10);
        assert_eq!(report.avg_verify_duration_ms, 550);
        assert_eq!(report.p50_verify_duration_ms, 500);
        assert_eq!(report.p90_verify_duration_ms, 900);
        assert_eq!(
            report.gate_circuit_breaks, 1,
            "circuit_breaker_repeat must not inflate gate_circuit_breaks"
        );
        let md = render_insights_markdown(&report);
        assert!(md.contains("p50 500 ms"), "{md}");
        assert!(md.contains("p90 900 ms"), "{md}");
    }

    #[test]
    fn insights_days_window_includes_exact_cutoff_and_excludes_older_events() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("insights-days-window");

        let now: u64 = 1_800_000_000;
        let cutoff_1d = now - SECONDS_PER_DAY;
        let cutoff_7d = now - 7 * SECONDS_PER_DAY;

        // 1 second before 1-day boundary -> excluded by --days 1, included by --days 7
        record_event(sample_event(
            cutoff_1d - 1,
            EventKind::VerifyRun,
            "ws-old",
            Some("old-proj"),
            "FAIL",
            Some(500),
        ));
        // Exactly on 1-day boundary -> included by --days 1
        record_event(sample_event(
            cutoff_1d,
            EventKind::VerifyRun,
            "ws-new",
            Some("new-proj"),
            "PASS",
            Some(200),
        ));
        // 1 second before 7-day boundary -> excluded by --days 7
        record_event(sample_event(
            cutoff_7d - 1,
            EventKind::GateCheck,
            "ws-ancient",
            Some("ancient-proj"),
            "BLOCK",
            None,
        ));

        let r1 = build_insights_at(
            &InsightsOptions {
                workspace_cwd: None,
                days: Some(1),
            },
            now,
        );
        assert_eq!(r1.days_filter, Some(1));
        assert_eq!(r1.total_events, 1);
        assert_eq!(r1.verify_passed, 1);
        assert_eq!(r1.verify_failed, 0);
        assert_eq!(r1.by_project.len(), 1);
        assert_eq!(r1.by_project[0].project, "new-proj");
        let md1 = render_insights_markdown(&r1);
        assert!(md1.contains("Window: last **1 day(s)**"), "{md1}");

        let r7 = build_insights_at(
            &InsightsOptions {
                workspace_cwd: None,
                days: Some(7),
            },
            now,
        );
        assert_eq!(r7.total_events, 2);
        assert_eq!(r7.gate_blocked, 0);

        // Empty window renders window-specific message.
        let r_empty = build_insights_at(
            &InsightsOptions {
                workspace_cwd: None,
                days: Some(1),
            },
            now + 10 * SECONDS_PER_DAY,
        );
        assert_eq!(r_empty.total_events, 0);
        let md_empty = render_insights_markdown(&r_empty);
        assert!(md_empty.contains("in the last 1 day(s)"), "{md_empty}");
    }

    #[test]
    fn insights_aggregates_by_project_with_ledger_backfill_and_collision_disambiguation() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("insights-by-project");

        // Register a trusted workspace in the ledger so historical events without
        // `workspaceName` still resolve to its directory basename.
        let ws_a_parent = scratch_dir("insights-proj-a");
        let ws_a = ws_a_parent.join("alpha-service");
        std::fs::create_dir_all(ws_a.join(".riff")).unwrap();
        trust_verify_toml(&ws_a, b"version = 1\n").unwrap();
        let hash_a = workspace_id(&ws_a);

        // Two distinct workspaces that share the same basename "shared-app".
        let ws_dup1 = scratch_dir("insights-dup1").join("shared-app");
        let ws_dup2 = scratch_dir("insights-dup2").join("shared-app");
        std::fs::create_dir_all(&ws_dup1).unwrap();
        std::fs::create_dir_all(&ws_dup2).unwrap();
        let hash_dup1 = workspace_id(&ws_dup1);
        let hash_dup2 = workspace_id(&ws_dup2);

        // alpha-service: 3 events (legacy without workspaceName) -> sorted first
        for (i, ms) in [100, 300].into_iter().enumerate() {
            record_event(sample_event(
                1_800_000_000 + i as u64,
                EventKind::VerifyRun,
                &hash_a,
                None,
                "PASS",
                Some(ms),
            ));
        }
        record_event(sample_event(
            1_800_000_010,
            EventKind::GateCheck,
            &hash_a,
            None,
            "ALLOW",
            None,
        ));

        // Two colliding "shared-app" workspaces + one completely unknown hash
        record_event(sample_event(
            1_800_000_020,
            EventKind::VerifyRun,
            &hash_dup1,
            Some("shared-app"),
            "FAIL",
            Some(420),
        ));
        record_event(sample_event(
            1_800_000_021,
            EventKind::GateCheck,
            &hash_dup2,
            Some("shared-app"),
            "BLOCK",
            None,
        ));
        record_event(sample_event(
            1_800_000_022,
            EventKind::GateCheck,
            "ws-unknown123456",
            None,
            "ALLOW",
            None,
        ));

        let report = build_insights_at(
            &InsightsOptions {
                workspace_cwd: None,
                days: None,
            },
            1_800_000_100,
        );
        assert_eq!(report.by_project.len(), 4);
        assert_eq!(report.by_project[0].project, "alpha-service");
        assert_eq!(report.by_project[0].total_events, 3);
        assert_eq!(report.by_project[0].verify_runs, 2);
        assert_eq!(report.by_project[0].p50_verify_duration_ms, 100);
        assert_eq!(report.by_project[0].p90_verify_duration_ms, 300);
        assert_eq!(report.by_project[0].gate_allowed, 1);

        let dup_labels: Vec<&str> = report
            .by_project
            .iter()
            .filter(|p| p.project.starts_with("shared-app"))
            .map(|p| p.project.as_str())
            .collect();
        assert_eq!(dup_labels.len(), 2);
        assert!(
            dup_labels
                .iter()
                .all(|l| l.contains("(ws-") && l.ends_with(')')),
            "colliding basenames should include short workspace hash: {dup_labels:?}"
        );
        assert!(
            report
                .by_project
                .iter()
                .any(|p| p.project == "ws-unknown123456"),
            "unknown hash must fall back to workspace_hash"
        );

        let md = render_insights_markdown(&report);
        assert!(md.contains("## By Project"), "{md}");
        assert!(md.contains("| `alpha-service` | 3 | 2 (2/0/0) |"), "{md}");
    }
}
