//! The one decision-provider JSONL log (decision-provider §7).
//!
//! Every point appends one JSON object per decision to
//! `$RIFF_HOME/decision/decisions.jsonl`. Records are self-describing:
//! each carries `point`, `outcome` and, where applicable, `mode` and latency,
//! plus the calling `agent` and `session` (design 5), so the log can be
//! aggregated without knowing point-specific payloads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::decision::{DecisionOutcome, DecisionPoint, FallbackReason};

/// `$RIFF_HOME/decision`.
pub fn log_dir() -> PathBuf {
    crate::home::riff_home().join("decision")
}

/// `$RIFF_HOME/decision/decisions.jsonl`.
pub fn log_path() -> PathBuf {
    log_dir().join("decisions.jsonl")
}

/// Append one record as a single JSON line.
pub fn append<T: Serialize>(record: &T) -> std::io::Result<()> {
    let path = log_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let line = serde_json::to_string(record)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    use std::io::Write;
    writeln!(file, "{line}")
}

#[derive(Clone, Debug, Default)]
struct Context {
    agent: Option<String>,
    session: Option<String>,
}

fn context() -> &'static RwLock<Context> {
    static CELL: OnceLock<RwLock<Context>> = OnceLock::new();
    CELL.get_or_init(|| RwLock::new(Context::default()))
}

/// Who is deciding: the `--agent` name and the session id, stamped on every
/// record this process writes. Unset fields are written as `unknown` / absent.
pub fn set_context(agent: Option<&str>, session: Option<&str>) {
    *context().write().unwrap_or_else(|e| e.into_inner()) = Context {
        agent: agent.map(str::to_string),
        session: session.map(str::to_string),
    };
}

/// The record written by every web seam.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutcomeRecord<'a> {
    timestamp: String,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    point: &'a str,
    model: &'a str,
    latency_ms: u64,
    /// `answered`, `shadow`, or `fallback`.
    outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<&'a str>,
    state_sha256: &'a str,
    state_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    agreed_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    differed_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Value>,
}

/// Append one decision made by a retrieval or web seam.
///
/// `off` and globally-disabled points never reach a backend, so they are not
/// decisions and are not logged. A shadow answer (`reason == Shadow`) is
/// recorded as `outcome: "shadow"`: the request happened, the behaviour did
/// not change.
pub fn log_outcome(point: DecisionPoint, outcome: &DecisionOutcome) {
    let receipt = outcome.receipt();
    let (result, fallback_reason) = match outcome {
        DecisionOutcome::Answered { .. } => ("answered", None),
        DecisionOutcome::Fallback {
            reason: FallbackReason::Shadow,
            ..
        } => ("shadow", None),
        DecisionOutcome::Fallback {
            reason: FallbackReason::Disabled,
            ..
        } => return,
        DecisionOutcome::Fallback { reason, .. } => ("fallback", Some(reason.as_str())),
    };
    let total = receipt.agreement.len();
    let agreed = receipt.agreement.values().filter(|agrees| **agrees).count();
    // `/decision` reads `detail.agrees` and `agreedCount`/`differedCount`
    // independently and adds both. Emit exactly one shape: the detail for a
    // single question, the counts for several. Emitting both made every
    // single-question point count the same agreement twice.
    let detail = match total {
        0 => None,
        1 => receipt
            .agreement
            .values()
            .next()
            .map(|agrees| json!({"agrees": agrees})),
        _ => None,
    };
    let context = context().read().unwrap_or_else(|e| e.into_inner()).clone();
    let record = OutcomeRecord {
        timestamp: chrono::Utc::now().to_rfc3339(),
        agent: context.agent.unwrap_or_else(|| "unknown".to_string()),
        session: context.session,
        point: point.as_str(),
        model: &receipt.model,
        latency_ms: receipt.latency.as_millis().min(u128::from(u64::MAX)) as u64,
        outcome: result,
        fallback_reason,
        request_id: receipt.request_id.as_deref(),
        state_sha256: &receipt.state.sha256,
        state_bytes: receipt.state.bytes,
        agreed_count: (total > 1).then_some(agreed),
        differed_count: (total > 1).then_some(total - agreed),
        detail,
    };
    if let Err(error) = append(&record) {
        crate::runtime::log_for_debugging(&format!(
            "DecisionProvider: cannot append {}: {error}",
            point.as_str()
        ));
    }
}

/// Returns `true` when `reason` means the decision model returned a valid
/// answer that policy declined to act on (`out_of_safe_set`, `low_confidence`),
/// rather than a runtime or backend error.
pub fn is_policy_decline_reason(reason: &str) -> bool {
    matches!(reason, "out_of_safe_set" | "low_confidence")
}

/// Aggregated summary for a single DecisionProvider point (`web.answers`, etc.).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionPointSummary {
    pub point: String,
    pub samples: usize,
    pub answered: usize,
    pub shadow: usize,
    pub fallback: usize,
    pub agree: usize,
    pub disagree: usize,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub probes: usize,
    pub used_probes: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fallback_reasons: BTreeMap<String, usize>,
}

impl DecisionPointSummary {
    /// Count of non-error fallbacks where the model answered, but safe-set or
    /// confidence policy kept the deterministic path (`out_of_safe_set`,
    /// `low_confidence`).
    pub fn policy_decline_count(&self) -> usize {
        self.fallback_reasons
            .iter()
            .filter(|(reason, _)| is_policy_decline_reason(reason.as_str()))
            .map(|(_, count)| *count)
            .sum()
    }

    /// Count of runtime / operational fallback reasons (every reason outside
    /// [`is_policy_decline_reason`]).
    pub fn error_fallback_count(&self) -> usize {
        self.fallback_reasons
            .iter()
            .filter(|(reason, _)| !is_policy_decline_reason(reason.as_str()))
            .map(|(_, count)| *count)
            .sum()
    }
}

/// Privacy-safe aggregate summary over `$RIFF_HOME/decision/decisions.jsonl`.
///
/// Lives in `riff-core` so both `features/web` (`riff web decisions`) and
/// `features/verify` (`riff insights`) can aggregate web decisions without
/// introducing a cross-feature crate dependency.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionSummary {
    pub total_samples: usize,
    pub answered: usize,
    pub shadow: usize,
    pub fallback: usize,
    pub probes: usize,
    pub used_probes: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_point: Vec<DecisionPointSummary>,
}

impl DecisionSummary {
    pub fn is_empty(&self) -> bool {
        self.total_samples == 0 && self.probes == 0 && self.by_point.is_empty()
    }

    /// Combines multiple privacy-safe summaries (used by `riff insights merge`).
    pub fn merge_all<'a>(summaries: impl IntoIterator<Item = &'a DecisionSummary>) -> Self {
        let mut by_point: BTreeMap<String, DecisionPointSummary> = BTreeMap::new();
        for s in summaries {
            for pt in &s.by_point {
                let entry =
                    by_point
                        .entry(pt.point.clone())
                        .or_insert_with(|| DecisionPointSummary {
                            point: pt.point.clone(),
                            ..Default::default()
                        });
                entry.samples = entry.samples.saturating_add(pt.samples);
                entry.answered = entry.answered.saturating_add(pt.answered);
                entry.shadow = entry.shadow.saturating_add(pt.shadow);
                entry.fallback = entry.fallback.saturating_add(pt.fallback);
                entry.agree = entry.agree.saturating_add(pt.agree);
                entry.disagree = entry.disagree.saturating_add(pt.disagree);
                entry.probes = entry.probes.saturating_add(pt.probes);
                entry.used_probes = entry.used_probes.saturating_add(pt.used_probes);
                // Conservative upper envelope across pre-aggregated machine bundles.
                entry.p50_latency_ms = entry.p50_latency_ms.max(pt.p50_latency_ms);
                entry.p95_latency_ms = entry.p95_latency_ms.max(pt.p95_latency_ms);
                for (reason, count) in &pt.fallback_reasons {
                    *entry.fallback_reasons.entry(reason.clone()).or_insert(0) += count;
                }
            }
        }
        let mut out = DecisionSummary::default();
        for pt in by_point.into_values() {
            out.total_samples = out.total_samples.saturating_add(pt.samples);
            out.answered = out.answered.saturating_add(pt.answered);
            out.shadow = out.shadow.saturating_add(pt.shadow);
            out.fallback = out.fallback.saturating_add(pt.fallback);
            out.probes = out.probes.saturating_add(pt.probes);
            out.used_probes = out.used_probes.saturating_add(pt.used_probes);
            out.by_point.push(pt);
        }
        out
    }
}

#[derive(Default)]
struct DecisionPointAcc {
    samples: usize,
    answered: usize,
    shadow: usize,
    fallback: usize,
    fallback_reasons: BTreeMap<String, usize>,
    agree: usize,
    disagree: usize,
    probes: usize,
    used_probes: BTreeSet<String>,
    latencies: Vec<u64>,
}

impl DecisionPointAcc {
    fn percentile(&mut self, pct: f64) -> u64 {
        if self.latencies.is_empty() {
            return 0;
        }
        self.latencies.sort_unstable();
        let index = ((self.latencies.len() as f64 - 1.0) * pct).round() as usize;
        self.latencies[index]
    }
}

/// Summarizes `$RIFF_HOME/decision/decisions.jsonl`, optionally restricted to
/// records whose RFC 3339 `timestamp` is `>= since_unix`.
pub fn summarize_decisions(since_unix: Option<u64>) -> DecisionSummary {
    summarize_decisions_from_path(&log_path(), since_unix)
}

pub fn summarize_decisions_from_path(path: &Path, since_unix: Option<u64>) -> DecisionSummary {
    let Ok(content) = std::fs::read_to_string(path) else {
        return DecisionSummary::default();
    };
    let mut by_point: BTreeMap<String, DecisionPointAcc> = BTreeMap::new();
    for line in content.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(cutoff) = since_unix
            && let Some(ts_str) = record.get("timestamp").and_then(Value::as_str)
            && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str)
            && (dt.timestamp().max(0) as u64) < cutoff
        {
            continue;
        }
        let Some(point) = record.get("point").and_then(Value::as_str) else {
            continue;
        };
        let acc = by_point.entry(point.to_string()).or_default();
        match record.get("event").and_then(Value::as_str) {
            Some("probe") => {
                acc.probes += 1;
                continue;
            }
            Some("posthoc") => {
                if let Some(id) = record.get("probeId").and_then(Value::as_str) {
                    acc.used_probes.insert(id.to_string());
                }
                continue;
            }
            Some(_) => continue,
            None => {}
        }
        acc.samples += 1;
        match record.get("outcome").and_then(Value::as_str) {
            Some("fallback") => {
                acc.fallback += 1;
                let reason = record
                    .get("fallbackReason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                *acc.fallback_reasons.entry(reason.to_string()).or_default() += 1;
            }
            Some("shadow") => acc.shadow += 1,
            _ => acc.answered += 1,
        }
        if let Some(latency) = record.get("latencyMs").and_then(Value::as_u64)
            && latency > 0
        {
            acc.latencies.push(latency);
        }
        if let Some(agree) = record
            .get("detail")
            .and_then(|detail| detail.get("agrees"))
            .and_then(Value::as_bool)
        {
            if agree {
                acc.agree += 1;
            } else {
                acc.disagree += 1;
            }
        }
        let agreed = record.get("agreedCount").and_then(Value::as_u64);
        let differed = record.get("differedCount").and_then(Value::as_u64);
        if agreed.is_some() || differed.is_some() {
            acc.agree += agreed.unwrap_or(0) as usize;
            acc.disagree += differed.unwrap_or(0) as usize;
        }
    }

    let mut out = DecisionSummary::default();
    for (point, mut acc) in by_point {
        let p50 = acc.percentile(0.50);
        let p95 = acc.percentile(0.95);
        let used = acc.used_probes.len();
        out.total_samples = out.total_samples.saturating_add(acc.samples);
        out.answered = out.answered.saturating_add(acc.answered);
        out.shadow = out.shadow.saturating_add(acc.shadow);
        out.fallback = out.fallback.saturating_add(acc.fallback);
        out.probes = out.probes.saturating_add(acc.probes);
        out.used_probes = out.used_probes.saturating_add(used);
        out.by_point.push(DecisionPointSummary {
            point,
            samples: acc.samples,
            answered: acc.answered,
            shadow: acc.shadow,
            fallback: acc.fallback,
            agree: acc.agree,
            disagree: acc.disagree,
            p50_latency_ms: p50,
            p95_latency_ms: p95,
            probes: acc.probes,
            used_probes: used,
            fallback_reasons: acc.fallback_reasons,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::{Answer, Receipt};
    use crate::test_env::TEST_ENV_LOCK;

    fn outcome(answer: Option<Answer>, agreement: bool) -> DecisionOutcome {
        let mut receipt = Receipt {
            point: "web.answers".into(),
            backend: "mock".into(),
            model: "mock-model".into(),
            latency: std::time::Duration::from_millis(42),
            request_id: Some("req_1".into()),
            state: crate::decision::StateDigest {
                sha256: "abc".into(),
                bytes: 12,
            },
            ..Default::default()
        };
        receipt.agreement.insert("q".into(), agreement);
        match answer {
            Some(answer) => {
                let mut answers = std::collections::BTreeMap::new();
                answers.insert("q".into(), answer);
                receipt.answers = answers.clone();
                DecisionOutcome::Answered { answers, receipt }
            }
            None => DecisionOutcome::Fallback {
                reason: FallbackReason::Timeout,
                receipt,
            },
        }
    }

    #[test]
    fn logs_answers_fallbacks_and_shadow_outcomes_with_agreement() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = crate::test_env::scratch_root().join(format!(
            "riff-decision-log-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _env = crate::test_env::HomeGuard::set(&dir);

        log_outcome(
            DecisionPoint::WebAnswers,
            &outcome(Some(Answer::Noul { probability: 0.9 }), true),
        );
        log_outcome(DecisionPoint::WebQueryKind, &outcome(None, false));
        let mut shadow = outcome(Some(Answer::Noul { probability: 0.9 }), false);
        if let DecisionOutcome::Answered { receipt, .. } = shadow {
            shadow = DecisionOutcome::Fallback {
                reason: FallbackReason::Shadow,
                receipt,
            };
        }
        log_outcome(DecisionPoint::WebPrune, &shadow);
        let mut multi = outcome(Some(Answer::Noul { probability: 0.9 }), true);
        if let DecisionOutcome::Answered { receipt, .. } = &mut multi {
            receipt.agreement.insert("q2".into(), false);
        }
        log_outcome(DecisionPoint::WebPageAnswers, &multi);

        let text = std::fs::read_to_string(log_path()).unwrap();
        let records = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 4);
        assert_eq!(records[0]["outcome"], "answered");
        // One question is described by `detail` alone; also emitting counts
        // would make `/decision` add the same agreement twice.
        assert_eq!(records[0]["detail"]["agrees"], true);
        assert!(records[0].get("agreedCount").is_none());
        assert!(records[0].get("differedCount").is_none());
        assert_eq!(records[1]["outcome"], "fallback");
        assert_eq!(records[1]["fallbackReason"], "timeout");
        assert_eq!(records[2]["outcome"], "shadow");
        assert!(records[2].get("fallbackReason").is_none());
        // Several questions are described by the counts, with no detail.
        assert_eq!(records[3]["agreedCount"], 1);
        assert_eq!(records[3]["differedCount"], 1);
        assert!(records[3].get("detail").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_decisions_are_not_logged() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = crate::test_env::scratch_root().join(format!(
            "riff-decision-log-off-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _env = crate::test_env::HomeGuard::set(&dir);
        log_outcome(
            DecisionPoint::WebAnswers,
            &DecisionOutcome::Fallback {
                reason: FallbackReason::Disabled,
                receipt: Receipt::default(),
            },
        );
        assert!(!log_path().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_decisions_filters_by_since_unix_counts_probes_and_merges() {
        let dir = crate::test_env::scratch_root().join(format!(
            "riff-decision-summary-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("decisions.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"timestamp":"2026-01-01T00:00:00Z","point":"web.query_kind","outcome":"answered","latencyMs":12,"detail":{"agrees":true}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T00:00:00Z","point":"web.answers","outcome":"answered","latencyMs":40,"agreedCount":2,"differedCount":1}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T00:00:01Z","point":"web.answers","outcome":"fallback","fallbackReason":"timeout","latencyMs":0}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T00:00:02Z","point":"web.answers","event":"probe","probeId":"p1"}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T00:00:03Z","point":"web.answers","event":"posthoc","probeId":"p1"}"#,
                "\n",
            ),
        )
        .unwrap();

        let cutoff = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let summary = summarize_decisions_from_path(&path, Some(cutoff));
        assert_eq!(summary.total_samples, 2);
        assert_eq!(summary.answered, 1);
        assert_eq!(summary.fallback, 1);
        assert_eq!(summary.probes, 1);
        assert_eq!(summary.used_probes, 1);
        assert_eq!(summary.by_point.len(), 1);
        assert_eq!(summary.by_point[0].point, "web.answers");
        assert_eq!(summary.by_point[0].p50_latency_ms, 40);
        assert_eq!(
            summary.by_point[0].fallback_reasons.get("timeout"),
            Some(&1)
        );

        let merged = DecisionSummary::merge_all([&summary, &summary]);
        assert_eq!(merged.total_samples, 4);
        assert_eq!(merged.probes, 2);
        assert_eq!(merged.used_probes, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn policy_decline_classification_separates_safe_set_noops_from_errors() {
        assert!(is_policy_decline_reason("out_of_safe_set"));
        assert!(is_policy_decline_reason("low_confidence"));
        for err in [
            "backend_down",
            "timeout",
            "rate_limited",
            "budget_exhausted",
            "model_not_found",
            "egress_denied",
            "invalid_response",
            "cancelled",
            "unknown",
        ] {
            assert!(!is_policy_decline_reason(err), "{err}");
        }

        let pt = DecisionPointSummary {
            point: "web.answers".into(),
            samples: 10,
            fallback: 7,
            fallback_reasons: BTreeMap::from([
                ("out_of_safe_set".into(), 3),
                ("low_confidence".into(), 2),
                ("timeout".into(), 1),
                ("backend_down".into(), 1),
            ]),
            ..Default::default()
        };
        assert_eq!(pt.policy_decline_count(), 5);
        assert_eq!(pt.error_fallback_count(), 2);
    }
}
