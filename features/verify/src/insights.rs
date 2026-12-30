//! Privacy-safe local telemetry aggregation, multi-machine export, and
//! idempotent bundle merge (`riff insights`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use riff_core::decision::log::{DecisionSummary, summarize_decisions};
use riff_core::state::{peek_json, unix_now};
use riff_core::telemetry::{
    EventKind, TelemetryEvent, read_events_since, resolve_machine_id, sanitize_machine_label,
    workspace_id, workspace_id_for_key,
};
use riff_core::workspace::resolve_workspace_root;

use crate::trust::{TrustLedger, trust_ledger_path};

const SECONDS_PER_DAY: u64 = 86_400;

/// Canonical bundled skill catalog used to surface unactivated ("cold") skills
/// when real-session turn telemetry is present.
pub const KNOWN_RIFF_SKILLS: &[&str] = &[
    "authoring-skills",
    "building-llm-applications",
    "checking-invariants",
    "creating-verification-harnesses",
    "debugging-failures",
    "designing-modules",
    "evaluating-skills",
    "evolving-data-schemas",
    "explaining-codebases",
    "fanning-out-work",
    "framing-acceptance-contracts",
    "landing-changes",
    "measuring-performance",
    "operating-deployments",
    "reviewing-code",
    "reviewing-designs",
    "searching-the-web",
    "selecting-technologies",
    "verifying-changes",
    "writing-adrs",
    "writing-tests",
    "writing-typescript",
];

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
    #[serde(default)]
    pub tracked_turns: usize,
    #[serde(default)]
    pub high_rework_turns: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TurnHealthInsights {
    pub tracked_turns: usize,
    pub mutated_turns: usize,
    pub turns_with_verify: usize,
    pub first_pass_verify_turns: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_pass_verify_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_verify_attempts_per_turn: Option<f64>,
    pub high_rework_turns: usize,
    pub p50_turn_duration_ms: u64,
    pub p90_turn_duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_skills_per_turn: Option<f64>,
    pub total_ref_reads: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SkillInsights {
    pub skill: String,
    pub turns: usize,
    pub primary_turns: usize,
    pub secondary_turns: usize,
    pub ref_reads: usize,
    pub verify_turns: usize,
    pub first_pass_verify_turns: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MachineInsights {
    pub machine: String,
    pub total_events: usize,
    pub tracked_turns: usize,
    pub verify_runs: usize,
    pub gate_blocks: usize,
    pub skill_reads: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostModelInsights {
    pub host: String,
    pub model: String,
    pub tracked_turns: usize,
    pub verify_runs: usize,
    pub first_pass_verify_turns: usize,
    pub gate_blocks: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_skills_per_turn: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReviewInsights {
    pub review_runs: usize,
    pub review_passed: usize,
    pub review_warned: usize,
    pub review_failed: usize,
    pub findings_open: usize,
    pub findings_resolved: usize,
    pub findings_dismissed: usize,
    pub findings_wontfix: usize,
    /// `resolved / (resolved + open + dismissed)` when findings ledger data exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_rate: Option<f64>,
    /// `review_passed / review_runs` when review runs exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_rate: Option<f64>,
}

impl ReviewInsights {
    pub fn is_empty(&self) -> bool {
        self.review_runs == 0
            && self.findings_open == 0
            && self.findings_resolved == 0
            && self.findings_dismissed == 0
            && self.findings_wontfix == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub contract_checks: usize,
    #[serde(default)]
    pub contract_passed: usize,
    #[serde(default)]
    pub contract_failed: usize,
    #[serde(default, skip_serializing_if = "ReviewInsights::is_empty")]
    pub review: ReviewInsights,
    #[serde(default)]
    pub skill_read_events: usize,
    #[serde(default)]
    pub turn_health: TurnHealthInsights,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_usage: Vec<SkillInsights>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cold_skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_machine: Vec<MachineInsights>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_host_model: Vec<HostModelInsights>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_project: Vec<ProjectInsights>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_decisions: Option<DecisionSummary>,
    pub top_failed_probes: Vec<(String, usize)>,
    pub top_failure_tags: Vec<(String, usize)>,
    pub recommendations: Vec<String>,
}

/// Portable privacy-safe telemetry bundle produced by `riff insights export`
/// and consumed by `riff insights merge` / `eval_suite.py capture-failure`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryBundle {
    pub kind: String,
    pub schema_version: u32,
    pub machine: String,
    pub riff_version: String,
    pub exported_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days_filter: Option<u32>,
    #[serde(default)]
    pub events: Vec<TelemetryEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_summary: Option<DecisionSummary>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeStats {
    pub bundles_read: usize,
    pub raw_events: usize,
    pub unique_events: usize,
    pub duplicates_dropped: usize,
    pub machines: Vec<String>,
}

fn percentile_ms(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (sorted.len() * pct).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn path_basename(raw_path: &str) -> Option<String> {
    Path::new(raw_path)
        .file_name()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolves `workspaceHash` -> human-readable project basename from
/// `$RIFF_HOME/state/trusted_harnesses.json`.
fn load_ledger_project_names() -> BTreeMap<String, String> {
    let ledger: TrustLedger = peek_json(&trust_ledger_path());
    let mut names: BTreeMap<String, String> = BTreeMap::new();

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
    tracked_turns: usize,
    high_rework_turns: usize,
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
            EventKind::TurnSummary => {
                self.tracked_turns += 1;
                if let Some(ref m) = ev.metrics
                    && (m.verify_fails >= 2 || m.gate_blocks >= 2)
                {
                    self.high_rework_turns += 1;
                }
            }
            EventKind::ContractCheck
            | EventKind::ReviewRun
            | EventKind::DoctorRun
            | EventKind::SkillRead
            | EventKind::Unknown => {}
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
            tracked_turns: self.tracked_turns,
            high_rework_turns: self.high_rework_turns,
        }
    }
}

#[derive(Default)]
struct SkillAccumulator {
    turns: usize,
    primary_turns: usize,
    secondary_turns: usize,
    ref_reads: usize,
    verify_turns: usize,
    first_pass_verify_turns: usize,
}

#[derive(Default)]
struct HostModelAccumulator {
    tracked_turns: usize,
    event_verify_runs: usize,
    turn_verify_runs: usize,
    first_pass_verify_turns: usize,
    event_gate_blocks: usize,
    turn_gate_blocks: usize,
    skills_sum: usize,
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
    let web_decisions = if ws_filter.is_none() {
        let summary = summarize_decisions(since_unix);
        (!summary.is_empty()).then_some(summary)
    } else {
        None
    };

    aggregate_events(&events, ws_filter, opts.days, &ledger_names, web_decisions)
}

/// Builds a portable privacy-safe telemetry bundle from local `$RIFF_HOME` state.
pub fn export_telemetry_bundle(
    days: Option<u32>,
    machine_override: Option<&str>,
    workspace_cwd: Option<&Path>,
) -> TelemetryBundle {
    export_telemetry_bundle_at(days, machine_override, workspace_cwd, unix_now())
}

pub fn export_telemetry_bundle_at(
    days: Option<u32>,
    machine_override: Option<&str>,
    workspace_cwd: Option<&Path>,
    now_unix: u64,
) -> TelemetryBundle {
    let machine = machine_override
        .and_then(sanitize_machine_label)
        .unwrap_or_else(resolve_machine_id);
    let ws_filter = workspace_cwd.map(|p| workspace_id(&resolve_workspace_root(p)));
    let since_unix =
        days.map(|d| now_unix.saturating_sub(u64::from(d).saturating_mul(SECONDS_PER_DAY)));

    let events: Vec<TelemetryEvent> = read_events_since(ws_filter.as_deref(), since_unix)
        .into_iter()
        .map(|mut ev| {
            if ev.machine_id.is_none() {
                ev.machine_id = Some(machine.clone());
            }
            ev.redacted()
        })
        .collect();

    let decision_summary = if ws_filter.is_none() {
        let s = summarize_decisions(since_unix);
        (!s.is_empty()).then_some(s)
    } else {
        None
    };

    TelemetryBundle {
        kind: "riff-telemetry-bundle".into(),
        schema_version: 1,
        machine,
        riff_version: env!("CARGO_PKG_VERSION").into(),
        exported_at: Utc::now().to_rfc3339(),
        days_filter: days,
        events,
        decision_summary,
    }
}

/// Idempotently merges multiple machine telemetry bundles into one unified
/// [`InsightsReport`], deduplicating events by `eventId` (or legacy content hash)
/// and keeping the newest `DecisionSummary` per machine.
pub fn merge_telemetry_bundles(
    bundles: &[TelemetryBundle],
    days: Option<u32>,
    now_unix: u64,
) -> (InsightsReport, MergeStats) {
    let since_unix =
        days.map(|d| now_unix.saturating_sub(u64::from(d).saturating_mul(SECONDS_PER_DAY)));
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut merged_events: Vec<TelemetryEvent> = Vec::new();
    let mut machines: BTreeSet<String> = BTreeSet::new();
    let mut raw_events = 0usize;
    let mut latest_decision_by_machine: BTreeMap<String, (String, DecisionSummary)> =
        BTreeMap::new();

    for bundle in bundles {
        let b_machine = sanitize_machine_label(&bundle.machine).unwrap_or_else(|| "local".into());
        machines.insert(b_machine.clone());
        if let Some(ref ds) = bundle.decision_summary
            && !ds.is_empty()
        {
            let replace = match latest_decision_by_machine.get(&b_machine) {
                None => true,
                Some((prev_ts, _)) => bundle.exported_at >= *prev_ts,
            };
            if replace {
                latest_decision_by_machine
                    .insert(b_machine.clone(), (bundle.exported_at.clone(), ds.clone()));
            }
        }

        for ev in &bundle.events {
            if let Some(cutoff) = since_unix
                && ev.timestamp_unix < cutoff
            {
                continue;
            }
            raw_events += 1;
            let mut normalized = ev.clone();
            if normalized.machine_id.is_none() {
                normalized.machine_id = Some(b_machine.clone());
            }
            let normalized = normalized.redacted();
            let key = normalized.canonical_dedup_key();
            if seen_keys.insert(key) {
                merged_events.push(normalized);
            }
        }
    }

    let merged_decisions = if latest_decision_by_machine.is_empty() {
        None
    } else {
        let merged =
            DecisionSummary::merge_all(latest_decision_by_machine.values().map(|(_, s)| s));
        (!merged.is_empty()).then_some(merged)
    };

    let ledger_names = load_ledger_project_names();
    let report = aggregate_events(&merged_events, None, days, &ledger_names, merged_decisions);
    let stats = MergeStats {
        bundles_read: bundles.len(),
        raw_events,
        unique_events: merged_events.len(),
        duplicates_dropped: raw_events.saturating_sub(merged_events.len()),
        machines: machines.into_iter().collect(),
    };
    (report, stats)
}

fn aggregate_events(
    events: &[TelemetryEvent],
    workspace_filter: Option<String>,
    days_filter: Option<u32>,
    ledger_names: &BTreeMap<String, String>,
    web_decisions: Option<DecisionSummary>,
) -> InsightsReport {
    let mut report = InsightsReport {
        workspace_filter,
        days_filter,
        total_events: events.len(),
        web_decisions,
        ..Default::default()
    };

    let mut duration_sum = 0u64;
    let mut durations = Vec::new();
    let mut turn_durations = Vec::new();
    let mut probe_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_project: BTreeMap<String, ProjectAccumulator> = BTreeMap::new();
    let mut per_skill: BTreeMap<String, SkillAccumulator> = BTreeMap::new();
    let mut per_machine: BTreeMap<String, MachineInsights> = BTreeMap::new();
    let mut per_host_model: BTreeMap<(String, String), HostModelAccumulator> = BTreeMap::new();
    let mut cb_stale_or_missing = 0usize;
    let mut cb_probe_failure = 0usize;
    let mut cb_other = 0usize;
    let mut turn_skills_sum = 0usize;
    let mut turn_verify_attempts_sum = 0usize;
    let mut saw_turn_summary = false;

    // Pre-index `VerifyRun` events sharing `(machine_id, workspace_hash, turn_id)`
    // with `TurnSummary` events so historical / Antigravity turns where
    // `TurnSummary.metrics.verify_runs == 0` backfill `first_pass_verify` from the
    // earliest linked `VerifyRun` outcome (without double-counting across turns).
    #[derive(Clone, Debug)]
    struct LinkedVerifyInfo {
        run_count: usize,
        fail_count: usize,
        earliest_ts: u64,
        earliest_idx: usize,
        earliest_passed: bool,
    }
    type TurnLinkKey = (Option<String>, String, String);
    let mut turn_summary_indices_by_key: BTreeMap<TurnLinkKey, Vec<usize>> = BTreeMap::new();
    let mut verify_indices_by_key: BTreeMap<TurnLinkKey, Vec<usize>> = BTreeMap::new();
    for (idx, ev) in events.iter().enumerate() {
        let Some(turn_id) = ev
            .turn_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let key = (
            ev.machine_id.clone(),
            ev.workspace_hash.clone(),
            turn_id.to_string(),
        );
        match ev.kind {
            EventKind::TurnSummary => turn_summary_indices_by_key
                .entry(key)
                .or_default()
                .push(idx),
            EventKind::VerifyRun => verify_indices_by_key.entry(key).or_default().push(idx),
            _ => {}
        }
    }
    let mut linked_verify_for_turn_idx: BTreeMap<usize, LinkedVerifyInfo> = BTreeMap::new();
    for (key, verify_indices) in verify_indices_by_key {
        let Some(ts_indices) = turn_summary_indices_by_key.get(&key) else {
            continue;
        };
        let mut sorted_ts = ts_indices.clone();
        if sorted_ts.len() > 1 {
            sorted_ts.sort_by_key(|&i| (events[i].timestamp_unix, i));
        }
        for vi in verify_indices {
            let v_ev = &events[vi];
            let target_ti = sorted_ts
                .iter()
                .copied()
                .find(|&ti| (events[ti].timestamp_unix, ti) >= (v_ev.timestamp_unix, vi));
            let Some(ti) = target_ti else {
                continue;
            };
            let passed = v_ev.verdict == "PASS";
            linked_verify_for_turn_idx
                .entry(ti)
                .and_modify(|info| {
                    info.run_count += 1;
                    if !passed {
                        info.fail_count += 1;
                    }
                    if (v_ev.timestamp_unix, vi) < (info.earliest_ts, info.earliest_idx) {
                        info.earliest_ts = v_ev.timestamp_unix;
                        info.earliest_idx = vi;
                        info.earliest_passed = passed;
                    }
                })
                .or_insert(LinkedVerifyInfo {
                    run_count: 1,
                    fail_count: usize::from(!passed),
                    earliest_ts: v_ev.timestamp_unix,
                    earliest_idx: vi,
                    earliest_passed: passed,
                });
        }
    }

    for (ev_idx, ev) in events.iter().enumerate() {
        let is_cb_repeat = ev.tags.iter().any(|t| t == "circuit_breaker_repeat");
        per_project
            .entry(ev.workspace_hash.clone())
            .or_default()
            .record(ev, is_cb_repeat);

        if let Some(ref machine) = ev.machine_id
            && !machine.trim().is_empty()
        {
            let m = per_machine
                .entry(machine.clone())
                .or_insert_with(|| MachineInsights {
                    machine: machine.clone(),
                    ..Default::default()
                });
            m.total_events += 1;
            match ev.kind {
                EventKind::VerifyRun => m.verify_runs += 1,
                EventKind::GateCheck if ev.verdict == "BLOCK" => m.gate_blocks += 1,
                EventKind::SkillRead => m.skill_reads += 1,
                EventKind::TurnSummary => m.tracked_turns += 1,
                _ => {}
            }
        }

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
                if let Some(host) = ev.host.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let model = ev
                        .model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    per_host_model
                        .entry((host.to_string(), model.to_string()))
                        .or_default()
                        .event_verify_runs += 1;
                }
            }
            EventKind::GateCheck => {
                report.gate_checks += 1;
                match ev.verdict.as_str() {
                    "ALLOW" => report.gate_allowed += 1,
                    "DEGRADED_ALLOW" => {
                        if !is_cb_repeat {
                            report.gate_circuit_breaks += 1;
                            let has_integrity_breach = ev.tags.iter().any(|t| {
                                matches!(
                                    t.as_str(),
                                    "contract_violation"
                                        | "harness_trust_violation"
                                        | "tampered_evidence"
                                        | "test_weakening"
                                )
                            });
                            let has_probe_or_criteria_fail = ev.tags.iter().any(|t| {
                                t == "verdict_fail"
                                    || t == "verdict_blocked"
                                    || (t == "criteria_unmet" && !has_integrity_breach)
                            });
                            let has_stale_or_missing = ev
                                .tags
                                .iter()
                                .any(|t| t == "stale_evidence" || t == "missing_evidence");
                            if has_probe_or_criteria_fail {
                                cb_probe_failure += 1;
                            } else if has_stale_or_missing {
                                cb_stale_or_missing += 1;
                            } else {
                                cb_other += 1;
                            }
                        }
                    }
                    "BLOCK" => {
                        report.gate_blocked += 1;
                        if let Some(host) =
                            ev.host.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        {
                            let model = ev
                                .model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("unknown");
                            per_host_model
                                .entry((host.to_string(), model.to_string()))
                                .or_default()
                                .event_gate_blocks += 1;
                        }
                    }
                    _ => {}
                }
            }
            EventKind::ContractCheck => {
                report.contract_checks += 1;
                if ev.verdict == "PASS" {
                    report.contract_passed += 1;
                } else {
                    report.contract_failed += 1;
                }
            }
            EventKind::ReviewRun => {
                report.review.review_runs += 1;
                match ev.verdict.as_str() {
                    "PASS" => report.review.review_passed += 1,
                    "WARN" => report.review.review_warned += 1,
                    _ => report.review.review_failed += 1,
                }
                if let Some(ref rm) = ev.review_metrics {
                    report.review.findings_open += rm.open_findings as usize;
                    report.review.findings_resolved += rm.resolved_findings as usize;
                    report.review.findings_dismissed += rm.dismissed_findings as usize;
                    report.review.findings_wontfix += rm.wontfix_findings as usize;
                }
            }
            EventKind::SkillRead => {
                report.skill_read_events += 1;
                let is_ref = ev.tags.iter().any(|t| t.starts_with("ref:"));
                for skill in &ev.skills {
                    let acc = per_skill.entry(skill.clone()).or_default();
                    if is_ref {
                        acc.ref_reads += 1;
                    }
                }
            }
            EventKind::TurnSummary => {
                saw_turn_summary = true;
                report.turn_health.tracked_turns += 1;
                if let Some(d) = ev.duration_ms {
                    turn_durations.push(d);
                }
                let metrics = ev.metrics.as_ref();
                let mutated = metrics.is_some_and(|m| m.mutated_workspace);
                if mutated {
                    report.turn_health.mutated_turns += 1;
                }
                let mut verify_runs = metrics.map_or(0, |m| m.verify_runs as usize);
                let mut verify_fails = metrics.map_or(0, |m| m.verify_fails as usize);
                let gate_blocks = metrics.map_or(0, |m| m.gate_blocks as usize);
                let mut first_pass = metrics.and_then(|m| m.first_pass_verify);
                if verify_runs == 0
                    && let Some(linked) = linked_verify_for_turn_idx.get(&ev_idx)
                {
                    verify_runs = linked.run_count;
                    verify_fails = verify_fails.max(linked.fail_count);
                    if first_pass.is_none() {
                        first_pass = Some(linked.earliest_passed);
                    }
                }
                let ref_reads = metrics.map_or(0, |m| m.ref_reads as usize);
                report.turn_health.total_ref_reads += ref_reads;

                if verify_runs > 0 {
                    report.turn_health.turns_with_verify += 1;
                    turn_verify_attempts_sum += verify_runs;
                    if first_pass == Some(true) {
                        report.turn_health.first_pass_verify_turns += 1;
                    }
                }
                if verify_fails >= 2 || gate_blocks >= 2 {
                    report.turn_health.high_rework_turns += 1;
                }

                let skill_count = ev.skills.len();
                turn_skills_sum += skill_count;
                for (idx, skill) in ev.skills.iter().enumerate() {
                    let acc = per_skill.entry(skill.clone()).or_default();
                    acc.turns += 1;
                    if idx == 0 {
                        acc.primary_turns += 1;
                    } else {
                        acc.secondary_turns += 1;
                    }
                    if verify_runs > 0 {
                        acc.verify_turns += 1;
                        if first_pass == Some(true) {
                            acc.first_pass_verify_turns += 1;
                        }
                    }
                }
                // Count per-skill references from `skill_ref:<skill>:<file>` tags when
                // SkillRead events were disabled or absent (e.g. external hosts).
                if report.skill_read_events == 0 {
                    for tag in &ev.tags {
                        if let Some(rest) = tag.strip_prefix("skill_ref:")
                            && let Some((sk, _)) = rest.split_once(':')
                            && let Some(acc) = per_skill.get_mut(sk)
                        {
                            acc.ref_reads += 1;
                        }
                    }
                }

                let host = ev
                    .host
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_string();
                let model = ev
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_string();
                let hm = per_host_model.entry((host, model)).or_default();
                hm.tracked_turns += 1;
                hm.skills_sum += skill_count;
                hm.turn_verify_runs += verify_runs;
                hm.turn_gate_blocks += gate_blocks;
                if first_pass == Some(true) {
                    hm.first_pass_verify_turns += 1;
                }
            }
            EventKind::DoctorRun | EventKind::Unknown => {}
        }

        // Only count failure tags from non-TurnSummary events to avoid double-counting
        // tags already emitted by GateCheck / VerifyRun.
        if ev.kind != EventKind::TurnSummary {
            for tag in &ev.tags {
                if matches!(
                    tag.as_str(),
                    "stale_evidence"
                        | "missing_evidence"
                        | "partial_staging"
                        | "test_weakening"
                        | "contract_violation"
                        | "criteria_unmet"
                        | "tampered_evidence"
                        | "harness_trust_violation"
                        | "stop_gate_circuit_breaker"
                ) {
                    *tag_counts.entry(tag.clone()).or_insert(0) += 1;
                }
            }
        }
    }

    durations.sort_unstable();
    report.avg_verify_duration_ms = duration_sum
        .checked_div(durations.len() as u64)
        .unwrap_or(0);
    report.p50_verify_duration_ms = percentile_ms(&durations, 50);
    report.p90_verify_duration_ms = percentile_ms(&durations, 90);

    turn_durations.sort_unstable();
    report.turn_health.p50_turn_duration_ms = percentile_ms(&turn_durations, 50);
    report.turn_health.p90_turn_duration_ms = percentile_ms(&turn_durations, 90);
    if report.turn_health.tracked_turns > 0 {
        report.turn_health.avg_skills_per_turn = Some(round2(
            turn_skills_sum as f64 / report.turn_health.tracked_turns as f64,
        ));
    }
    if report.turn_health.turns_with_verify > 0 {
        report.turn_health.first_pass_verify_rate = Some(round2(
            report.turn_health.first_pass_verify_turns as f64
                / report.turn_health.turns_with_verify as f64,
        ));
        report.turn_health.avg_verify_attempts_per_turn = Some(round2(
            turn_verify_attempts_sum as f64 / report.turn_health.turns_with_verify as f64,
        ));
    }

    if report.review.review_runs > 0 {
        report.review.pass_rate = Some(round2(
            report.review.review_passed as f64 / report.review.review_runs as f64,
        ));
    }
    let review_denom = report.review.findings_resolved
        + report.review.findings_open
        + report.review.findings_dismissed;
    if review_denom > 0 {
        report.review.resolution_rate = Some(round2(
            report.review.findings_resolved as f64 / review_denom as f64,
        ));
    }

    // Backfill skill turn counts from standalone `SkillRead` events if no `TurnSummary` existed.
    if !saw_turn_summary && report.skill_read_events > 0 {
        for ev in events.iter().filter(|e| e.kind == EventKind::SkillRead) {
            let is_ref = ev.tags.iter().any(|t| t.starts_with("ref:"));
            let is_primary = ev.tags.iter().any(|t| t == "role:primary");
            if is_ref {
                continue;
            }
            for sk in &ev.skills {
                let acc = per_skill.entry(sk.clone()).or_default();
                acc.turns += 1;
                if is_primary {
                    acc.primary_turns += 1;
                } else {
                    acc.secondary_turns += 1;
                }
            }
        }
    }

    let mut skill_usage: Vec<SkillInsights> = per_skill
        .into_iter()
        .map(|(skill, acc)| SkillInsights {
            skill,
            turns: acc.turns,
            primary_turns: acc.primary_turns,
            secondary_turns: acc.secondary_turns,
            ref_reads: acc.ref_reads,
            verify_turns: acc.verify_turns,
            first_pass_verify_turns: acc.first_pass_verify_turns,
        })
        .collect();
    skill_usage.sort_by(|a, b| {
        b.turns
            .cmp(&a.turns)
            .then_with(|| b.ref_reads.cmp(&a.ref_reads))
            .then_with(|| a.skill.cmp(&b.skill))
    });
    if report.turn_health.tracked_turns > 0 || report.skill_read_events > 0 {
        let seen_skills: BTreeSet<&str> = skill_usage.iter().map(|s| s.skill.as_str()).collect();
        report.cold_skills = KNOWN_RIFF_SKILLS
            .iter()
            .filter(|s| !seen_skills.contains(**s))
            .map(|s| (*s).to_string())
            .collect();
    }
    report.skill_usage = skill_usage;

    let mut by_machine: Vec<MachineInsights> = per_machine.into_values().collect();
    by_machine.sort_by(|a, b| {
        b.total_events
            .cmp(&a.total_events)
            .then_with(|| a.machine.cmp(&b.machine))
    });
    report.by_machine = by_machine;

    let mut by_host_model: Vec<HostModelInsights> = per_host_model
        .into_iter()
        .map(|((host, model), acc)| HostModelInsights {
            host,
            model,
            tracked_turns: acc.tracked_turns,
            verify_runs: acc.event_verify_runs.max(acc.turn_verify_runs),
            first_pass_verify_turns: acc.first_pass_verify_turns,
            gate_blocks: acc.event_gate_blocks.max(acc.turn_gate_blocks),
            avg_skills_per_turn: (acc.tracked_turns > 0)
                .then(|| round2(acc.skills_sum as f64 / acc.tracked_turns as f64)),
        })
        .collect();
    by_host_model.sort_by(|a, b| {
        b.tracked_turns
            .cmp(&a.tracked_turns)
            .then_with(|| b.verify_runs.cmp(&a.verify_runs))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.model.cmp(&b.model))
    });
    report.by_host_model = by_host_model;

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
            "contract_violation" => {
                report.recommendations.push(format!(
                    "Contract guard intercepted {count} boundary/integrity violation(s) (`contract_violation`): review `.riff/contract.toml` file-scope globs, lock integrity, and receipt validity."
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

    if report.turn_health.tracked_turns >= 3
        && let Some(avg_sk) = report.turn_health.avg_skills_per_turn
        && avg_sk > 2.5
    {
        report.recommendations.push(format!(
            "High average skill fan-out ({avg_sk:.2} skills/turn across {} tracked turns): verify Primary-Skill-First prompt discipline (`riff prompt install`).",
            report.turn_health.tracked_turns
        ));
    }
    if report.turn_health.high_rework_turns > 0 {
        report.recommendations.push(format!(
            "Observed {} high-rework turn(s) (>=2 verify failures or >=2 gate blocks): run `eval_suite.py capture-failure` to harvest regression candidates.",
            report.turn_health.high_rework_turns
        ));
    }

    report
}

pub fn render_insights_markdown(report: &InsightsReport) -> String {
    if report.total_events == 0 && report.web_decisions.is_none() {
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
    if report.contract_checks > 0 {
        out.push_str(&format!(
            "- Contract checks: **{}** (PASS: {}, FAIL: {})\n",
            report.contract_checks, report.contract_passed, report.contract_failed
        ));
    }
    if !report.review.is_empty() {
        let rev = &report.review;
        let pass_pct = rev
            .pass_rate
            .map(|r| format!("{:.0}%", r * 100.0))
            .unwrap_or_else(|| "-".into());
        if let Some(res_rate) = rev.resolution_rate {
            out.push_str(&format!(
                "- Independent reviews: **{}** (PASS: {}, WARN: {}, FAIL: {}, pass rate: {}; review resolution rate: **{:.0}%** — {} resolved, {} open, {} dismissed, {} wontfix)\n",
                rev.review_runs,
                rev.review_passed,
                rev.review_warned,
                rev.review_failed,
                pass_pct,
                res_rate * 100.0,
                rev.findings_resolved,
                rev.findings_open,
                rev.findings_dismissed,
                rev.findings_wontfix
            ));
        } else {
            out.push_str(&format!(
                "- Independent reviews: **{}** (PASS: {}, WARN: {}, FAIL: {}, approval/pass rate: **{}**)\n",
                rev.review_runs, rev.review_passed, rev.review_warned, rev.review_failed, pass_pct
            ));
        }
    }

    if report.turn_health.tracked_turns > 0 {
        let th = &report.turn_health;
        let fp_str = match th.first_pass_verify_rate {
            Some(rate) => format!(
                "{}/{} ({:.0}%)",
                th.first_pass_verify_turns,
                th.turns_with_verify,
                rate * 100.0
            ),
            None => "-".into(),
        };
        let avg_sk = th
            .avg_skills_per_turn
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "-".into());
        out.push_str(&format!(
            "- Tracked turns: **{}** (mutated: {}, first-pass verify: {}, high-rework: {}, avg skills/turn: {}, ref reads: {}, wall p50/p90: {} ms / {} ms)\n",
            th.tracked_turns,
            th.mutated_turns,
            fp_str,
            th.high_rework_turns,
            avg_sk,
            th.total_ref_reads,
            th.p50_turn_duration_ms,
            th.p90_turn_duration_ms
        ));
    }

    if !report.skill_usage.is_empty() {
        out.push_str("\n## Skill Activation\n");
        out.push_str("| Skill | Turns | Primary | Secondary | Ref Reads | First-Pass Verify |\n");
        out.push_str("|---|---:|---:|---:|---:|---:|\n");
        for sk in &report.skill_usage {
            let fp = if sk.verify_turns > 0 {
                format!("{}/{}", sk.first_pass_verify_turns, sk.verify_turns)
            } else {
                "-".into()
            };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} |\n",
                sk.skill, sk.turns, sk.primary_turns, sk.secondary_turns, sk.ref_reads, fp
            ));
        }
        if !report.cold_skills.is_empty() {
            out.push_str(&format!(
                "\n- Unactivated catalog skills ({}): {}\n",
                report.cold_skills.len(),
                report
                    .cold_skills
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }

    if report.by_machine.len() > 1 {
        out.push_str("\n## By Machine\n");
        out.push_str("| Machine | Events | Turns | Verify Runs | Gate Blocks | Skill Reads |\n");
        out.push_str("|---|---:|---:|---:|---:|---:|\n");
        for m in &report.by_machine {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} |\n",
                m.machine,
                m.total_events,
                m.tracked_turns,
                m.verify_runs,
                m.gate_blocks,
                m.skill_reads
            ));
        }
    }

    if !report.by_host_model.is_empty() {
        out.push_str("\n## By Host & Model\n");
        out.push_str(
            "| Host | Model | Turns | Verify Runs | First-Pass | Gate Blocks | Avg Skills/Turn |\n",
        );
        out.push_str("|---|---|---:|---:|---:|---:|---:|\n");
        for hm in &report.by_host_model {
            let avg = hm
                .avg_skills_per_turn
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "-".into());
            out.push_str(&format!(
                "| `{}` | `{}` | {} | {} | {} | {} | {} |\n",
                hm.host,
                hm.model,
                hm.tracked_turns,
                hm.verify_runs,
                hm.first_pass_verify_turns,
                hm.gate_blocks,
                avg
            ));
        }
    }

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

    if let Some(ref web) = report.web_decisions
        && !web.is_empty()
    {
        out.push_str("\n## Web Decision Provider\n");
        out.push_str(&format!(
            "- Decisions: **{}** (answered: {}, shadow: {}, fallback: {}, probes used: {}/{})\n",
            web.total_samples, web.answered, web.shadow, web.fallback, web.used_probes, web.probes
        ));
        for pt in &web.by_point {
            out.push_str(&format!(
                "  - `{}`: n={}, answered={}, shadow={}, fallback={}, p50={} ms, p95={} ms\n",
                pt.point,
                pt.samples,
                pt.answered,
                pt.shadow,
                pt.fallback,
                pt.p50_latency_ms,
                pt.p95_latency_ms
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
    use riff_core::telemetry::{TelemetryEvent, TurnMetrics, record_event};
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
            duration_ms,
            ..Default::default()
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

        record_event(sample_event(
            cutoff_1d - 1,
            EventKind::VerifyRun,
            "ws-old",
            Some("old-proj"),
            "FAIL",
            Some(500),
        ));
        record_event(sample_event(
            cutoff_1d,
            EventKind::VerifyRun,
            "ws-new",
            Some("new-proj"),
            "PASS",
            Some(200),
        ));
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

        let ws_a_parent = scratch_dir("insights-proj-a");
        let ws_a = ws_a_parent.join("alpha-service");
        std::fs::create_dir_all(ws_a.join(".riff")).unwrap();
        trust_verify_toml(&ws_a, b"version = 1\n").unwrap();
        let hash_a = workspace_id(&ws_a);

        let ws_dup1 = scratch_dir("insights-dup1").join("shared-app");
        let ws_dup2 = scratch_dir("insights-dup2").join("shared-app");
        std::fs::create_dir_all(&ws_dup1).unwrap();
        std::fs::create_dir_all(&ws_dup2).unwrap();
        let hash_dup1 = workspace_id(&ws_dup1);
        let hash_dup2 = workspace_id(&ws_dup2);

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
        assert_eq!(report.by_project[0].verify_runs, 2);
        assert!(
            report
                .by_project
                .iter()
                .filter(|p| p.project.starts_with("shared-app (ws-"))
                .count()
                == 2
        );
        assert!(
            report
                .by_project
                .iter()
                .any(|p| p.project == "ws-unknown123456")
        );
    }

    #[test]
    fn insights_aggregates_turn_health_skills_host_model_and_idempotent_multi_machine_merge() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("insights-v2-merge");

        let mut t1 = sample_event(
            1_800_000_001,
            EventKind::TurnSummary,
            "ws-app",
            Some("baydeer-sdk"),
            "PASS",
            Some(12_000),
        );
        t1.event_id = Some("ev-a1".into());
        t1.machine_id = Some("nyan-dev".into());
        t1.host = Some("antigravity".into());
        t1.model = Some("gemini-4-neon-medium".into());
        t1.skills = vec!["debugging-failures".into(), "writing-tests".into()];
        t1.metrics = Some(TurnMetrics {
            mutated_workspace: true,
            skill_reads: 2,
            ref_reads: 1,
            write_ops: 3,
            verify_runs: 1,
            verify_fails: 0,
            first_pass_verify: Some(true),
            ..Default::default()
        });

        let mut t2 = sample_event(
            1_800_000_050,
            EventKind::TurnSummary,
            "ws-app",
            Some("baydeer-sdk"),
            "PASS",
            Some(45_000),
        );
        t2.event_id = Some("ev-b1".into());
        t2.machine_id = Some("corp-pc".into());
        t2.host = Some("codex".into());
        t2.model = Some("gpt-6.3-astra".into());
        t2.skills = vec!["debugging-failures".into()];
        t2.metrics = Some(TurnMetrics {
            mutated_workspace: true,
            skill_reads: 1,
            ref_reads: 0,
            write_ops: 2,
            verify_runs: 3,
            verify_fails: 2,
            first_pass_verify: Some(false),
            gate_blocks: 1,
            ..Default::default()
        });

        // Legacy pre-v0.5 event without event_id (should still dedup by content hash).
        let legacy = sample_event(
            1_800_000_010,
            EventKind::VerifyRun,
            "ws-app",
            Some("baydeer-sdk"),
            "PASS",
            Some(500),
        );

        let b_dev = TelemetryBundle {
            kind: "riff-telemetry-bundle".into(),
            schema_version: 1,
            machine: "nyan-dev".into(),
            riff_version: "0.5.0".into(),
            exported_at: "2026-12-23T06:00:00Z".into(),
            days_filter: Some(30),
            events: vec![t1.clone(), legacy.clone()],
            decision_summary: None,
        };
        let b_corp = TelemetryBundle {
            kind: "riff-telemetry-bundle".into(),
            schema_version: 1,
            machine: "corp-pc".into(),
            riff_version: "0.5.0".into(),
            exported_at: "2026-12-23T06:05:00Z".into(),
            days_filter: Some(30),
            events: vec![t2.clone()],
            decision_summary: None,
        };

        // Pass `b_dev` TWICE to prove merge deduplication is strictly idempotent.
        let (report, stats) =
            merge_telemetry_bundles(&[b_dev.clone(), b_dev, b_corp], None, 1_800_000_100);

        assert_eq!(stats.bundles_read, 3);
        assert_eq!(stats.raw_events, 5);
        assert_eq!(stats.unique_events, 3);
        assert_eq!(stats.duplicates_dropped, 2);
        assert_eq!(report.turn_health.tracked_turns, 2);
        assert_eq!(report.turn_health.first_pass_verify_turns, 1);
        assert_eq!(report.turn_health.first_pass_verify_rate, Some(0.5));
        assert_eq!(report.turn_health.high_rework_turns, 1);
        assert_eq!(report.turn_health.avg_skills_per_turn, Some(1.5));
        assert_eq!(report.by_machine.len(), 2);
        assert_eq!(report.by_host_model.len(), 2);
        assert_eq!(report.by_host_model[0].host, "codex");
        assert_eq!(report.by_host_model[0].model, "gpt-6.3-astra");
        assert_eq!(report.by_host_model[0].tracked_turns, 1);
        assert_eq!(report.by_host_model[0].verify_runs, 3);
        assert_eq!(report.by_host_model[0].first_pass_verify_turns, 0);
        assert_eq!(report.by_host_model[0].gate_blocks, 1);
        assert_eq!(report.by_host_model[1].host, "antigravity");
        assert_eq!(report.by_host_model[1].model, "gemini-4-neon-medium");
        assert_eq!(report.by_host_model[1].tracked_turns, 1);
        assert_eq!(report.by_host_model[1].verify_runs, 1);
        assert_eq!(report.by_host_model[1].first_pass_verify_turns, 1);
        assert_eq!(report.by_host_model[1].gate_blocks, 0);
        assert_eq!(report.skill_usage[0].skill, "debugging-failures");
        assert_eq!(report.skill_usage[0].primary_turns, 2);
        assert_eq!(report.cold_skills.len(), KNOWN_RIFF_SKILLS.len() - 2);

        let md = render_insights_markdown(&report);
        assert!(md.contains("## Skill Activation"), "{md}");
        assert!(md.contains("## By Machine"), "{md}");
        assert!(md.contains("## By Host & Model"), "{md}");
        assert!(md.contains("high-rework"), "{md}");
    }

    #[test]
    fn insights_by_host_model_reconciles_turn_summary_and_verify_events_without_double_counting() {
        let mut events = Vec::new();

        // 1. Historical Pi telemetry: TurnSummary carries verify_runs=1 (3x) and gate_blocks=1 (1x),
        //    while the underlying VerifyRun / GateCheck events lack `host`/`model`.
        for i in 0..3u64 {
            let mut ts = sample_event(
                1_800_000_000 + i,
                EventKind::TurnSummary,
                "ws-pi",
                Some("baydeer-sdk"),
                "PASS",
                Some(10_000),
            );
            ts.host = Some("pi".into());
            ts.model = Some("tokenflow/gpt-6.3-astra".into());
            ts.metrics = Some(TurnMetrics {
                mutated_workspace: true,
                verify_runs: 1,
                first_pass_verify: Some(true),
                gate_blocks: if i == 0 { 1 } else { 0 },
                ..Default::default()
            });
            events.push(ts);

            events.push(sample_event(
                1_800_000_010 + i,
                EventKind::VerifyRun,
                "ws-pi",
                Some("baydeer-sdk"),
                "PASS",
                Some(300),
            ));
        }
        events.push(sample_event(
            1_800_000_020,
            EventKind::GateCheck,
            "ws-pi",
            Some("baydeer-sdk"),
            "BLOCK",
            None,
        ));

        // 2. Future attributed telemetry: BOTH attributed VerifyRun/GateCheck AND matching
        //    TurnSummary metrics exist for the same (host, model) -> must NOT double-count.
        for i in 0..3u64 {
            let mut vr = sample_event(
                1_800_000_100 + i,
                EventKind::VerifyRun,
                "ws-codex",
                Some("riff-plugins"),
                if i == 0 { "FAIL" } else { "PASS" },
                Some(400),
            );
            vr.host = Some("codex".into());
            vr.model = Some("gpt-6.3-astra".into());
            events.push(vr);
        }
        for i in 0..2u64 {
            let mut gb = sample_event(
                1_800_000_110 + i,
                EventKind::GateCheck,
                "ws-codex",
                Some("riff-plugins"),
                "BLOCK",
                None,
            );
            gb.host = Some("codex".into());
            gb.model = Some("gpt-6.3-astra".into());
            events.push(gb);
        }
        for (i, (runs, fails, first_pass)) in [(2u32, 1u32, false), (1u32, 0u32, true)]
            .into_iter()
            .enumerate()
        {
            let mut ts = sample_event(
                1_800_000_120 + i as u64,
                EventKind::TurnSummary,
                "ws-codex",
                Some("riff-plugins"),
                "PASS",
                Some(15_000),
            );
            ts.host = Some("codex".into());
            ts.model = Some("gpt-6.3-astra".into());
            ts.metrics = Some(TurnMetrics {
                mutated_workspace: true,
                verify_runs: runs,
                verify_fails: fails,
                first_pass_verify: Some(first_pass),
                gate_blocks: 1,
                ..Default::default()
            });
            events.push(ts);
        }

        // 3. Standalone attributed VerifyRun & GateCheck with NO TurnSummary.
        for i in 0..2u64 {
            let mut vr = sample_event(
                1_800_000_200 + i,
                EventKind::VerifyRun,
                "ws-cc",
                Some("demo"),
                "PASS",
                Some(250),
            );
            vr.host = Some("claude-code".into());
            vr.model = Some("claude-sonnet-4".into());
            events.push(vr);
        }
        let mut cc_gb = sample_event(
            1_800_000_210,
            EventKind::GateCheck,
            "ws-cc",
            Some("demo"),
            "BLOCK",
            None,
        );
        cc_gb.host = Some("claude-code".into());
        cc_gb.model = Some("claude-sonnet-4".into());
        events.push(cc_gb);

        let report = aggregate_events(&events, None, Some(7), &BTreeMap::new(), None);
        assert_eq!(report.by_host_model.len(), 3);

        // Sorted by tracked_turns desc: pi (3), codex (2), claude-code (0).
        let pi = &report.by_host_model[0];
        assert_eq!(pi.host, "pi");
        assert_eq!(pi.model, "tokenflow/gpt-6.3-astra");
        assert_eq!(pi.tracked_turns, 3);
        assert_eq!(pi.verify_runs, 3);
        assert_eq!(pi.first_pass_verify_turns, 3);
        assert_eq!(pi.gate_blocks, 1);

        let codex = &report.by_host_model[1];
        assert_eq!(codex.host, "codex");
        assert_eq!(codex.model, "gpt-6.3-astra");
        assert_eq!(codex.tracked_turns, 2);
        assert_eq!(codex.verify_runs, 3, "must not double-count paired runs");
        assert_eq!(codex.first_pass_verify_turns, 1);
        assert_eq!(codex.gate_blocks, 2, "must not double-count paired blocks");

        let cc = &report.by_host_model[2];
        assert_eq!(cc.host, "claude-code");
        assert_eq!(cc.model, "claude-sonnet-4");
        assert_eq!(cc.tracked_turns, 0);
        assert_eq!(cc.verify_runs, 2);
        assert_eq!(cc.first_pass_verify_turns, 0);
        assert_eq!(cc.gate_blocks, 1);
        assert_eq!(cc.avg_skills_per_turn, None);
    }

    #[test]
    fn insights_separates_criteria_unmet_from_contract_violation_in_tags_recommendations_and_circuit_breaker()
     {
        let mut criteria_only_events = Vec::new();
        for i in 0..3u64 {
            let mut vr = sample_event(
                1_800_000_000 + i,
                EventKind::VerifyRun,
                "ws-crit",
                Some("demo-app"),
                "FAIL",
                Some(250),
            );
            vr.failed_items = vec!["unit-tests".into()];
            vr.tags = vec!["risk:standard_code".into(), "criteria_unmet".into()];
            criteria_only_events.push(vr);
        }
        // Circuit-breaker caused solely by unmet criteria (even without `verdict_fail`)
        // must classify as failing verification, NOT contract/trust tampering.
        let mut cb_crit = sample_event(
            1_800_000_010,
            EventKind::GateCheck,
            "ws-crit",
            Some("demo-app"),
            "DEGRADED_ALLOW",
            None,
        );
        cb_crit.tags = vec![
            "criteria_unmet".into(),
            "stop_gate_circuit_breaker".into(),
            "stage:stop".into(),
        ];
        criteria_only_events.push(cb_crit);

        let r_crit = aggregate_events(&criteria_only_events, None, Some(7), &BTreeMap::new(), None);
        assert!(
            r_crit
                .top_failure_tags
                .contains(&("criteria_unmet".into(), 4)),
            "{:?}",
            r_crit.top_failure_tags
        );
        assert!(
            !r_crit
                .top_failure_tags
                .iter()
                .any(|(tag, _)| tag == "contract_violation"),
            "{:?}",
            r_crit.top_failure_tags
        );
        assert!(
            !r_crit
                .recommendations
                .iter()
                .any(|rec| rec.contains("contract_violation") || rec.contains("contract/trust")),
            "criteria_unmet must not be misclassified as contract violation/tampering: {:?}",
            r_crit.recommendations
        );
        assert!(
            r_crit
                .recommendations
                .iter()
                .any(|rec| rec.contains("failing verification runs")),
            "criteria_unmet circuit-breaker should classify under failing verification: {:?}",
            r_crit.recommendations
        );

        // Now add genuine `contract_violation` events and verify both tags are tracked separately.
        let mut mixed_events = criteria_only_events;
        let mut gv = sample_event(
            1_800_000_020,
            EventKind::GateCheck,
            "ws-crit",
            Some("demo-app"),
            "BLOCK",
            None,
        );
        gv.tags = vec!["contract_violation".into(), "stage:stop".into()];
        mixed_events.push(gv);

        let mut cv = sample_event(
            1_800_000_021,
            EventKind::ContractCheck,
            "ws-crit",
            Some("demo-app"),
            "FAIL",
            None,
        );
        cv.tags = vec!["contract_violation".into()];
        mixed_events.push(cv);

        let r_mixed = aggregate_events(&mixed_events, None, Some(7), &BTreeMap::new(), None);
        assert!(
            r_mixed
                .top_failure_tags
                .contains(&("criteria_unmet".into(), 4)),
            "{:?}",
            r_mixed.top_failure_tags
        );
        assert!(
            r_mixed
                .top_failure_tags
                .contains(&("contract_violation".into(), 2)),
            "{:?}",
            r_mixed.top_failure_tags
        );
        assert!(
            r_mixed
                .recommendations
                .iter()
                .any(|rec| rec.contains("boundary/integrity violation(s) (`contract_violation`)")),
            "{:?}",
            r_mixed.recommendations
        );
        let md = render_insights_markdown(&r_mixed);
        assert!(md.contains("- `criteria_unmet`: 4"), "{md}");
        assert!(md.contains("- `contract_violation`: 2"), "{md}");
    }

    #[test]
    fn turn_summary_with_zero_verify_runs_backfills_first_pass_from_linked_verify_run_events() {
        use riff_core::telemetry::TurnMetrics;

        // Turn 1 (Antigravity historical): TurnSummary recorded verify_runs=0, first_pass=None,
        // while a linked VerifyRun sharing turn_id="ag-t1" PASSED on the first attempt.
        let mut vr1 = sample_event(
            1_800_000_010,
            EventKind::VerifyRun,
            "ws-ag",
            Some("demo"),
            "PASS",
            Some(120),
        );
        vr1.host = Some("antigravity".into());
        vr1.model = Some("gemini-4-neon".into());
        vr1.turn_id = Some("ag-t1".into());

        let mut ts1 = sample_event(
            1_800_000_020,
            EventKind::TurnSummary,
            "ws-ag",
            Some("demo"),
            "NO_VERIFY",
            Some(5_000),
        );
        ts1.host = Some("antigravity".into());
        ts1.model = Some("gemini-4-neon".into());
        ts1.turn_id = Some("ag-t1".into());
        ts1.skills = vec!["verifying-changes".into()];
        ts1.metrics = Some(TurnMetrics {
            mutated_workspace: true,
            verify_runs: 0,
            verify_fails: 0,
            first_pass_verify: None,
            ..Default::default()
        });

        // Turn 2: earliest linked VerifyRun FAILED, second PASSED -> first_pass_verify must be false!
        let mut vr2_fail = sample_event(
            1_800_000_100,
            EventKind::VerifyRun,
            "ws-ag",
            Some("demo"),
            "FAIL",
            Some(80),
        );
        vr2_fail.host = Some("antigravity".into());
        vr2_fail.model = Some("gemini-4-neon".into());
        vr2_fail.turn_id = Some("ag-t2".into());

        let mut vr2_pass = sample_event(
            1_800_000_110,
            EventKind::VerifyRun,
            "ws-ag",
            Some("demo"),
            "PASS",
            Some(90),
        );
        vr2_pass.host = Some("antigravity".into());
        vr2_pass.model = Some("gemini-4-neon".into());
        vr2_pass.turn_id = Some("ag-t2".into());

        let mut ts2 = sample_event(
            1_800_000_120,
            EventKind::TurnSummary,
            "ws-ag",
            Some("demo"),
            "NO_VERIFY",
            Some(7_000),
        );
        ts2.host = Some("antigravity".into());
        ts2.model = Some("gemini-4-neon".into());
        ts2.turn_id = Some("ag-t2".into());
        ts2.skills = vec!["verifying-changes".into()];
        ts2.metrics = Some(TurnMetrics {
            mutated_workspace: true,
            verify_runs: 0,
            verify_fails: 0,
            first_pass_verify: None,
            ..Default::default()
        });

        // Turn 3: already recorded verify_runs=1, first_pass=Some(true) -> must NOT be double-counted.
        let mut vr3 = sample_event(
            1_800_000_200,
            EventKind::VerifyRun,
            "ws-ag",
            Some("demo"),
            "PASS",
            Some(50),
        );
        vr3.host = Some("antigravity".into());
        vr3.model = Some("gemini-4-neon".into());
        vr3.turn_id = Some("ag-t3".into());

        let mut ts3 = sample_event(
            1_800_000_210,
            EventKind::TurnSummary,
            "ws-ag",
            Some("demo"),
            "PASS",
            Some(3_000),
        );
        ts3.host = Some("antigravity".into());
        ts3.model = Some("gemini-4-neon".into());
        ts3.turn_id = Some("ag-t3".into());
        ts3.metrics = Some(TurnMetrics {
            mutated_workspace: true,
            verify_runs: 1,
            verify_fails: 0,
            first_pass_verify: Some(true),
            ..Default::default()
        });

        let events = vec![vr1, ts1, vr2_pass, vr2_fail, ts2, vr3, ts3];
        let report = aggregate_events(&events, None, None, &BTreeMap::new(), None);

        assert_eq!(report.turn_health.tracked_turns, 3);
        assert_eq!(report.turn_health.turns_with_verify, 3);
        assert_eq!(report.turn_health.first_pass_verify_turns, 2);
        assert_eq!(report.turn_health.first_pass_verify_rate, Some(0.67));

        let sk = report
            .skill_usage
            .iter()
            .find(|s| s.skill == "verifying-changes")
            .expect("skill row");
        assert_eq!(sk.verify_turns, 2);
        assert_eq!(sk.first_pass_verify_turns, 1);

        let hm = report
            .by_host_model
            .iter()
            .find(|h| h.host == "antigravity" && h.model == "gemini-4-neon")
            .expect("host/model row");
        assert_eq!(hm.tracked_turns, 3);
        assert_eq!(hm.verify_runs, 4);
        assert_eq!(hm.first_pass_verify_turns, 2);
    }

    #[test]
    fn shared_turn_id_partitions_by_timestamp_and_same_second_sequence_without_grace_bleed() {
        use riff_core::telemetry::TurnMetrics;

        // Antigravity reuses `conversationId` as `turn_id` across consecutive turns.
        // Turn 1 settles at t=1000 (no verify); Turn 2 runs VerifyRun FAIL at t=1002
        // (within the old 5s grace window!) and settles at t=1004;
        // Turn 3 and Turn 4 occur in the EXACT same second t=1010:
        //   vr3 (PASS, idx=4) -> ts3 (idx=5) -> vr4 (FAIL, idx=6) -> ts4 (idx=7).
        let mk_vr = |ts: u64, verdict: &str| {
            let mut ev = sample_event(
                ts,
                EventKind::VerifyRun,
                "ws-conv",
                Some("demo"),
                verdict,
                Some(50),
            );
            ev.host = Some("antigravity".into());
            ev.model = Some("gemini-4-neon".into());
            ev.turn_id = Some("shared-conv-id".into());
            ev
        };
        let mk_ts = |ts: u64, skill: &str, verify_runs: u32, first_pass: Option<bool>| {
            let mut ev = sample_event(
                ts,
                EventKind::TurnSummary,
                "ws-conv",
                Some("demo"),
                "NO_VERIFY",
                Some(1000),
            );
            ev.host = Some("antigravity".into());
            ev.model = Some("gemini-4-neon".into());
            ev.turn_id = Some("shared-conv-id".into());
            ev.skills = vec![skill.into()];
            ev.metrics = Some(TurnMetrics {
                mutated_workspace: true,
                verify_runs,
                verify_fails: 0,
                first_pass_verify: first_pass,
                ..Default::default()
            });
            ev
        };

        let events = vec![
            mk_ts(1_800_001_000, "turn-one-skill", 0, None), // idx 0: Turn 1 (no verify!)
            mk_vr(1_800_001_002, "FAIL"),                    // idx 1: Turn 2 (2s after Turn 1)
            mk_ts(1_800_001_004, "turn-two-skill", 0, None), // idx 2: Turn 2
            mk_vr(1_800_001_010, "PASS"),                    // idx 3: Turn 3 (same-second)
            mk_ts(1_800_001_010, "turn-three-skill", 0, None), // idx 4: Turn 3
            mk_vr(1_800_001_010, "FAIL"),                    // idx 5: Turn 4 (same-second)
            mk_ts(1_800_001_010, "turn-four-skill", 0, None), // idx 6: Turn 4
            mk_vr(1_800_001_012, "PASS"), // idx 7: post-turn orphan (no TurnSummary)
        ];

        let report = aggregate_events(&events, None, None, &BTreeMap::new(), None);
        assert_eq!(report.turn_health.tracked_turns, 4);
        assert_eq!(report.turn_health.turns_with_verify, 3);
        assert_eq!(report.turn_health.first_pass_verify_turns, 1);

        let skill = |name: &str| {
            report
                .skill_usage
                .iter()
                .find(|s| s.skill == name)
                .unwrap_or_else(|| panic!("missing skill {name}"))
        };
        assert_eq!(
            skill("turn-one-skill").verify_turns,
            0,
            "Turn 2's VerifyRun 2s later must NEVER bleed back into finished Turn 1"
        );
        assert_eq!(skill("turn-two-skill").verify_turns, 1);
        assert_eq!(skill("turn-two-skill").first_pass_verify_turns, 0);
        assert_eq!(skill("turn-three-skill").verify_turns, 1);
        assert_eq!(skill("turn-three-skill").first_pass_verify_turns, 1);
        assert_eq!(skill("turn-four-skill").verify_turns, 1);
        assert_eq!(skill("turn-four-skill").first_pass_verify_turns, 0);
    }

    #[test]
    fn insights_computes_review_resolution_rate_and_includes_operating_deployments_sorted() {
        use riff_core::telemetry::ReviewMetrics;

        // KNOWN_RIFF_SKILLS must remain strictly sorted and contain `operating-deployments`.
        assert!(KNOWN_RIFF_SKILLS.contains(&"operating-deployments"));
        for pair in KNOWN_RIFF_SKILLS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "KNOWN_RIFF_SKILLS out of order: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }

        let mut r1 = sample_event(
            1_800_000_001,
            EventKind::ReviewRun,
            "ws-rev",
            Some("rev-app"),
            "WARN",
            Some(120),
        );
        r1.review_metrics = Some(ReviewMetrics {
            open_findings: 1,
            resolved_findings: 2,
            dismissed_findings: 1,
            wontfix_findings: 1,
            deterministic_findings: 1,
            external_findings: 0,
        });
        let mut r2 = sample_event(
            1_800_000_002,
            EventKind::ReviewRun,
            "ws-rev",
            Some("rev-app"),
            "PASS",
            Some(80),
        );
        r2.review_metrics = Some(ReviewMetrics {
            open_findings: 0,
            resolved_findings: 1,
            dismissed_findings: 0,
            wontfix_findings: 0,
            deterministic_findings: 0,
            external_findings: 0,
        });

        // resolved = 3, open = 1, dismissed = 1 -> 3 / 5 = 0.60; pass_rate = 1 / 2 = 0.50.
        let report = aggregate_events(&[r1, r2], None, None, &BTreeMap::new(), None);
        assert_eq!(report.review.review_runs, 2);
        assert_eq!(report.review.review_passed, 1);
        assert_eq!(report.review.review_warned, 1);
        assert_eq!(report.review.findings_resolved, 3);
        assert_eq!(report.review.findings_open, 1);
        assert_eq!(report.review.findings_dismissed, 1);
        assert_eq!(report.review.findings_wontfix, 1);
        assert_eq!(report.review.resolution_rate, Some(0.6));
        assert_eq!(report.review.pass_rate, Some(0.5));

        let md = render_insights_markdown(&report);
        assert!(md.contains("review resolution rate: **60%**"), "{md}");
        assert!(
            md.contains("3 resolved, 1 open, 1 dismissed, 1 wontfix"),
            "{md}"
        );
    }
}
