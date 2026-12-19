//! Privacy-safe local telemetry aggregation (`riff insights`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use riff_core::telemetry::{EventKind, read_events, workspace_id};
use riff_core::workspace::resolve_workspace_root;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InsightsReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_filter: Option<String>,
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

pub fn build_insights(workspace_cwd: Option<&Path>) -> InsightsReport {
    let ws_filter = workspace_cwd.map(|p| workspace_id(&resolve_workspace_root(p)));
    let events = read_events(ws_filter.as_deref());

    let mut report = InsightsReport {
        workspace_filter: ws_filter,
        total_events: events.len(),
        ..Default::default()
    };

    let mut duration_sum = 0u64;
    let mut durations = Vec::new();
    let mut probe_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut cb_stale_or_missing = 0usize;
    let mut cb_probe_failure = 0usize;
    let mut cb_other = 0usize;

    for ev in &events {
        let is_cb_repeat = ev.tags.iter().any(|t| t == "circuit_breaker_repeat");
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
        return "No local verification or gate telemetry recorded yet (run `riff verify`).\n"
            .into();
    }
    let mut out = String::from("# riff Verification & Delivery Gate Insights\n\n");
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
    use riff_core::telemetry::{TelemetryEvent, record_event};
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome};

    #[test]
    fn insights_never_advises_git_add_all_and_distinguishes_partial_staging_from_stale_circuit_breakers()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("insights-repro");

        record_event(TelemetryEvent {
            timestamp_unix: 1_700_000_001,
            kind: EventKind::GateCheck,
            workspace_hash: "ws-test".into(),
            workspace_digest: Some("ws-sha256:aaa".into()),
            session_id: Some("s-1".into()),
            verdict: "BLOCK".into(),
            failed_items: Vec::new(),
            tags: vec!["partial_staging".into(), "stage:pre-commit".into()],
            duration_ms: None,
            note: None,
        });
        record_event(TelemetryEvent {
            timestamp_unix: 1_700_000_002,
            kind: EventKind::GateCheck,
            workspace_hash: "ws-test".into(),
            workspace_digest: Some("ws-sha256:bbb".into()),
            session_id: Some("s-1".into()),
            verdict: "DEGRADED_ALLOW".into(),
            failed_items: Vec::new(),
            tags: vec![
                "stale_evidence".into(),
                "stop_gate_circuit_breaker".into(),
                "stage:stop".into(),
            ],
            duration_ms: None,
            note: None,
        });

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
            record_event(TelemetryEvent {
                timestamp_unix: 1_700_000_100 + i as u64,
                kind: EventKind::VerifyRun,
                workspace_hash: "ws-lat".into(),
                workspace_digest: Some("ws-sha256:lat".into()),
                session_id: Some("s-lat".into()),
                verdict: "PASS".into(),
                failed_items: Vec::new(),
                tags: Vec::new(),
                duration_ms: Some(ms),
                note: None,
            });
        }

        // First circuit-breaker trip + 2 repeats for the same digest.
        record_event(TelemetryEvent {
            timestamp_unix: 1_700_000_200,
            kind: EventKind::GateCheck,
            workspace_hash: "ws-lat".into(),
            workspace_digest: Some("ws-sha256:lat".into()),
            session_id: Some("s-lat".into()),
            verdict: "DEGRADED_ALLOW".into(),
            failed_items: Vec::new(),
            tags: vec![
                "verdict_fail".into(),
                "stop_gate_circuit_breaker".into(),
                "stage:stop".into(),
            ],
            duration_ms: None,
            note: None,
        });
        for offset in 1..=2 {
            record_event(TelemetryEvent {
                timestamp_unix: 1_700_000_200 + offset,
                kind: EventKind::GateCheck,
                workspace_hash: "ws-lat".into(),
                workspace_digest: Some("ws-sha256:lat".into()),
                session_id: Some("s-lat".into()),
                verdict: "DEGRADED_ALLOW".into(),
                failed_items: Vec::new(),
                tags: vec!["circuit_breaker_repeat".into(), "stage:stop".into()],
                duration_ms: None,
                note: None,
            });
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
}
