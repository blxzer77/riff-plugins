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
    pub gate_checks: usize,
    pub gate_allowed: usize,
    pub gate_blocked: usize,
    pub gate_circuit_breaks: usize,
    pub top_failed_probes: Vec<(String, usize)>,
    pub top_failure_tags: Vec<(String, usize)>,
    pub recommendations: Vec<String>,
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
    let mut duration_count = 0u64;
    let mut probe_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();

    for ev in &events {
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
                    duration_count += 1;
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
                        report.gate_circuit_breaks += 1;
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
                    | "untracked_verified_files"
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

    report.avg_verify_duration_ms = duration_sum.checked_div(duration_count).unwrap_or(0);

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
            "partial_staging" | "untracked_verified_files" => {
                report.recommendations.push(format!(
                    "Pre-commit gate caught {count} partial-staging attempt(s) (`{tag}`): stage all verified files (`git add -A`) before committing."
                ));
            }
            "test_weakening" => {
                report.recommendations.push(format!(
                    "Anti-weakening guard caught {count} attempt(s) to skip tests or drop assertions (`test_weakening`)."
                ));
            }
            "stop_gate_circuit_breaker" => {
                report.recommendations.push(format!(
                    "Stop-hook circuit-breaker tripped {count} time(s): inspect the top failing probes below for flaky readiness timeouts or missing local dependencies."
                ));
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
        "- Verification runs: **{}** (PASS: {}, FAIL: {}, BLOCKED: {}, avg {} ms)\n",
        report.verify_runs,
        report.verify_passed,
        report.verify_failed,
        report.verify_blocked,
        report.avg_verify_duration_ms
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
