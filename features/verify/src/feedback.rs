//! Structured, agent-actionable, strictly byte-capped verification failure
//! feedback (`FailurePacket`) and deterministic per-probe log persistence.
//!
//! This module is a pure projection over [`EvidenceReceipt`] (plus optional
//! read-only discovery of persisted `.riff/evidence/runs/<run_id>/` logs) so
//! CLI output, host Stop/PreCommit hook reasons, and MCP responses all enforce
//! tight, cache-friendly payload budgets without losing the root cause,
//! reproduction command, or full-log path.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::decision::egress::redact_text;
use riff_core::home::ensure_private_dir;
use riff_core::state::set_private;
use riff_core::workspace::ensure_no_symlink_components;

use crate::evidence::{
    EVIDENCE_DIR_REL, EvidenceReceipt, LATEST_RECEIPT_REL, ProbeReceipt, Verdict,
};
use crate::probe::strip_ansi;
use crate::process::sanitize_filename_token;

pub const DEFAULT_HOOK_REASON_MAX_BYTES: usize = 1_200;
pub const CLI_PASS_MAX_BYTES: usize = 400;
pub const CLI_FAILURE_MAX_BYTES: usize = 3_500;
pub const MAX_FAILURE_ITEMS: usize = 3;
pub const MAX_HEADLINE_CHARS: usize = 160;
pub const MAX_TAIL_EXCERPT_CHARS: usize = 800;
pub const MAX_SERVICE_LOG_LINES: usize = 15;
pub const MAX_SERVICE_LOG_CHARS: usize = 600;
const DIGEST_SHORT_CHARS: usize = 12;
const SERVICE_LOG_READ_TAIL_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureItem {
    pub id: String,
    pub kind: String,
    pub headline: String,
    pub repro_cmd: String,
    pub tail_excerpt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailurePacket {
    pub verdict: Verdict,
    pub passed_count: usize,
    pub failed_count: usize,
    pub blocked_count: usize,
    pub skipped_count: usize,
    pub total_count: usize,
    pub digest_short: String,
    pub items: Vec<FailureItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_log_tail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_report: Option<String>,
    pub truncated_items: usize,
}

/// Projects an [`EvidenceReceipt`] into a bounded, agent-actionable [`FailurePacket`].
///
/// When `workspace_root` is provided, checks for deterministic run directories,
/// per-probe full logs (`.riff/evidence/runs/<run_id>/probes/<sanitized_id>.log`),
/// and managed service logs (`.riff/evidence/runs/<run_id>/services/*.log`).
pub fn build_failure_packet(
    receipt: &EvidenceReceipt,
    workspace_root: Option<&Path>,
) -> FailurePacket {
    let total_count = receipt.probes.len();
    let mut passed_count = 0usize;
    let mut failed_count = 0usize;
    let mut blocked_count = 0usize;
    let mut skipped_count = 0usize;

    let mut failed_probes: Vec<&ProbeReceipt> = Vec::new();
    let mut blocked_probes: Vec<&ProbeReceipt> = Vec::new();

    for probe in &receipt.probes {
        if probe.skipped {
            skipped_count += 1;
        } else if probe.blocked {
            blocked_count += 1;
            blocked_probes.push(probe);
        } else if probe.passed {
            passed_count += 1;
        } else {
            failed_count += 1;
            failed_probes.push(probe);
        }
    }

    // Prioritize real failures ahead of blocked probes so tool-availability blocks
    // never crowd out failing tests in the top-3 budget.
    let mut non_passing = failed_probes;
    non_passing.extend(blocked_probes);

    let truncated_items = non_passing.len().saturating_sub(MAX_FAILURE_ITEMS);
    let selected = &non_passing[..non_passing.len().min(MAX_FAILURE_ITEMS)];

    let run_id_safe = is_safe_single_segment(&receipt.run_id);
    let log_dir = workspace_root.and_then(|root| {
        if !run_id_safe {
            return None;
        }
        let rel = format!("{EVIDENCE_DIR_REL}/runs/{}", receipt.run_id);
        let full = ensure_no_symlink_components(root, Path::new(&rel)).ok()?;
        full.is_dir().then_some(rel)
    });
    let browser_report = workspace_root.and_then(|root| {
        if !run_id_safe {
            return None;
        }
        let rel = format!(
            "{EVIDENCE_DIR_REL}/runs/{}/browser-report.md",
            receipt.run_id
        );
        let full = ensure_no_symlink_components(root, Path::new(&rel)).ok()?;
        full.is_file().then_some(rel)
    });

    let items = selected
        .iter()
        .map(|probe| {
            let log_path = workspace_root.and_then(|root| {
                if !run_id_safe {
                    return None;
                }
                let safe_id = sanitize_filename_token(&probe.id);
                let rel = format!(
                    "{EVIDENCE_DIR_REL}/runs/{}/probes/{safe_id}.log",
                    receipt.run_id
                );
                let full = ensure_no_symlink_components(root, Path::new(&rel)).ok()?;
                full.is_file().then_some(rel)
            });

            let tail_excerpt = build_tail_excerpt(
                probe.stderr_excerpt.as_deref().unwrap_or(""),
                MAX_TAIL_EXCERPT_CHARS,
            );
            let headline = build_headline(probe, &tail_excerpt, MAX_HEADLINE_CHARS);
            let repro_cmd = build_repro_cmd(probe, receipt.target_url_hint.as_deref());
            let artifacts: Vec<String> = probe.artifacts.iter().take(3).cloned().collect();
            let remediation = probe
                .remediation
                .as_deref()
                .map(|r| truncate_chars_ellipsis(&normalize_single_line(r), 200))
                .filter(|s| !s.is_empty());

            FailureItem {
                id: probe.id.clone(),
                kind: probe.kind.clone(),
                headline,
                repro_cmd,
                tail_excerpt,
                log_path,
                artifacts,
                remediation,
            }
        })
        .collect();

    let service_log_tail = if receipt.verdict == Verdict::Pass {
        None
    } else {
        load_service_log_tail(receipt, workspace_root, &non_passing)
    };

    FailurePacket {
        verdict: receipt.verdict,
        passed_count,
        failed_count,
        blocked_count,
        skipped_count,
        total_count,
        digest_short: short_digest(&receipt.workspace_digest),
        items,
        service_log_tail,
        log_dir,
        browser_report,
        truncated_items,
    }
}

/// Persists full ANSI-stripped, credential-redacted probe output to
/// `<run_dir>/probes/<sanitized_id>.log` with private (`0600`) permissions.
pub fn save_probe_log(
    run_dir: &Path,
    probe_id: &str,
    stdout: &str,
    stderr: &str,
) -> Result<PathBuf, String> {
    save_probe_log_with_secrets(run_dir, probe_id, stdout, stderr, &[])
}

pub fn save_probe_log_with_secrets(
    run_dir: &Path,
    probe_id: &str,
    stdout: &str,
    stderr: &str,
    extra_secrets: &[String],
) -> Result<PathBuf, String> {
    let safe_id = sanitize_filename_token(probe_id);
    let rel = Path::new("probes").join(format!("{safe_id}.log"));
    let log_path = ensure_no_symlink_components(run_dir, &rel)?;
    if let Some(parent) = log_path.parent() {
        ensure_private_dir(parent)
            .map_err(|e| format!("cannot create probe log dir {}: {e}", parent.display()))?;
    }

    // Strip ANSI escapes BEFORE redacting credentials (including URL-encoded forms)
    // so color codes or URL encoding inside a secret cannot evade redaction.
    let clean_out = crate::browser::scrub_text(&strip_ansi(stdout), extra_secrets);
    let clean_err = crate::browser::scrub_text(&strip_ansi(stderr), extra_secrets);

    let mut content = String::new();
    if !clean_out.is_empty() {
        content.push_str("=== stdout ===\n");
        content.push_str(&clean_out);
        if !content.ends_with('\n') {
            content.push('\n');
        }
    }
    if !clean_err.is_empty() {
        content.push_str("=== stderr ===\n");
        content.push_str(&clean_err);
        if !content.ends_with('\n') {
            content.push('\n');
        }
    }

    std::fs::write(&log_path, content.as_bytes())
        .map_err(|e| format!("cannot write probe log {}: {e}", log_path.display()))?;
    set_private(&log_path);
    Ok(log_path)
}

/// Renders a strictly byte-bounded, objective, factual hook reason string
/// suitable for host Stop/PreCommit gates (default budget `1,200` bytes).
///
/// Guarantees `output.len() <= max_bytes` on UTF-8 char boundaries while
/// prioritizing the primary failing probe's id, `riff verify --probe <id>`,
/// tightest error headline, and persisted `log_path` when available.
pub fn render_hook_reason(
    packet: &FailurePacket,
    extra_reasons: &[String],
    max_bytes: usize,
) -> String {
    if max_bytes == 0 {
        return String::new();
    }

    let cleaned_extras = dedup_clean_reasons(extra_reasons);
    let header = format_hook_header(packet);

    if packet.items.is_empty() {
        let mut out = header;
        append_extra_reasons(&mut out, &cleaned_extras, max_bytes);
        if let Some(ref log_dir) = packet.log_dir {
            let note = format!(" Logs: `{log_dir}`.");
            if out.len() + note.len() <= max_bytes {
                out.push_str(&note);
            }
        }
        return truncate_utf8_bytes(&out, max_bytes);
    }

    let mut out = header;
    let mut unrendered_items = 0usize;
    let mut any_log_path_shown = false;

    // Reserve space for extra reasons and overflow suffix so primary/secondary items
    // never starve them, while still giving the primary item full priority.
    let reserve_extras = if cleaned_extras.is_empty() {
        0
    } else {
        160usize.min(max_bytes / 4)
    };
    let reserve_overflow = if packet.truncated_items > 0 { 44 } else { 0 };

    for (idx, item) in packet.items.iter().enumerate() {
        let is_primary = idx == 0;
        let effective_headline = hook_item_headline(item);
        let log_part = item
            .log_path
            .as_ref()
            .map(|p| format!("; log: `{p}`"))
            .unwrap_or_default();
        let repro_part = format!("; repro: `{}`", item.repro_cmd);
        let prefix = if is_primary {
            format!(" Probe `{}` ({}): ", item.id, item.kind)
        } else {
            format!(" Probe `{}`: ", item.id)
        };

        if is_primary {
            let shot_part = item
                .artifacts
                .first()
                .map(|a| format!("; shot: `{a}`"))
                .unwrap_or_default();
            let rem_part = item
                .remediation
                .as_deref()
                .map(|r| format!("; fix: {}", truncate_chars_ellipsis(r, 120)))
                .unwrap_or_default();
            let fixed = prefix.len() + repro_part.len() + log_part.len() + shot_part.len() + 1;
            let remaining_after_header = max_bytes.saturating_sub(out.len());
            let include_shot = !shot_part.is_empty() && remaining_after_header > fixed + 48;
            let effective_shot = if include_shot {
                shot_part
            } else {
                String::new()
            };
            let include_rem = !rem_part.is_empty()
                && remaining_after_header
                    > prefix.len()
                        + repro_part.len()
                        + log_part.len()
                        + effective_shot.len()
                        + rem_part.len()
                        + 48;
            let effective_rem = if include_rem { rem_part } else { String::new() };
            let effective_fixed = prefix.len()
                + repro_part.len()
                + log_part.len()
                + effective_shot.len()
                + effective_rem.len()
                + 1;
            let headline_cap = if packet.items.len() == 1 && cleaned_extras.is_empty() {
                remaining_after_header.saturating_sub(effective_fixed)
            } else {
                remaining_after_header
                    .saturating_sub(effective_fixed + reserve_extras + reserve_overflow)
                    .max(
                        remaining_after_header
                            .saturating_sub(effective_fixed)
                            .min(120),
                    )
                    .min(220)
            };

            let hl = truncate_utf8_bytes(&effective_headline, headline_cap);
            out.push_str(&prefix);
            out.push_str(&hl);
            out.push_str(&repro_part);
            if !effective_rem.is_empty() {
                out.push_str(&effective_rem);
            }
            if !log_part.is_empty() {
                out.push_str(&log_part);
                any_log_path_shown = true;
            }
            if !effective_shot.is_empty() {
                out.push_str(&effective_shot);
            }
            out.push('.');
        } else {
            let budget_limit = max_bytes.saturating_sub(reserve_extras + reserve_overflow);
            let remaining = budget_limit.saturating_sub(out.len());
            let fixed_with_log = prefix.len() + repro_part.len() + log_part.len() + 1;
            let fixed_no_log = prefix.len() + repro_part.len() + 1;

            if remaining >= fixed_with_log + 24 {
                let hl_cap = (remaining - fixed_with_log).min(140);
                let hl = truncate_utf8_bytes(&effective_headline, hl_cap);
                out.push_str(&prefix);
                out.push_str(&hl);
                out.push_str(&repro_part);
                if !log_part.is_empty() {
                    out.push_str(&log_part);
                    any_log_path_shown = true;
                }
                out.push('.');
            } else if !log_part.is_empty() && remaining >= fixed_no_log + 24 {
                let hl_cap = (remaining - fixed_no_log).min(140);
                let hl = truncate_utf8_bytes(&effective_headline, hl_cap);
                out.push_str(&prefix);
                out.push_str(&hl);
                out.push_str(&repro_part);
                out.push('.');
            } else {
                unrendered_items += 1;
            }
        }
    }

    let total_omitted = packet.truncated_items + unrendered_items;
    if total_omitted > 0 {
        let suffix = format!(" (+{total_omitted} more failing/blocked probe(s)).");
        if out.len() + suffix.len() <= max_bytes {
            out.push_str(&suffix);
        }
    }

    if !any_log_path_shown && let Some(ref log_dir) = packet.log_dir {
        let note = format!(" Logs: `{log_dir}`.");
        if out.len() + note.len() <= max_bytes {
            out.push_str(&note);
        }
    }

    append_extra_reasons(&mut out, &cleaned_extras, max_bytes);
    truncate_utf8_bytes(&out, max_bytes)
}

/// Renders a strictly byte-bounded CLI summary for `riff verify`.
///
/// - On `Verdict::Pass`: compact summary `<= 400` bytes (verdict,
///   passed/skipped/total counts, duration_ms, short digest, receipt path).
/// - On `Verdict::Fail` / `Verdict::Blocked`: structured actionable markdown
///   `<= 3,500` bytes built from [`FailurePacket`].
pub fn render_cli_summary(receipt: &EvidenceReceipt, workspace_root: Option<&Path>) -> String {
    let packet = build_failure_packet(receipt, workspace_root);
    let receipt_path = deterministic_receipt_path(&receipt.run_id);

    if receipt.verdict == Verdict::Pass {
        let tier_suffix = match receipt.tier {
            Some(t) => format!(" [tier: {}]", t.as_str()),
            None => String::new(),
        };
        let ext_suffix = if receipt.external_target {
            " [external-target; local gate unchanged]"
        } else {
            ""
        };
        let mut full = format!(
            "riff verify: PASS ({}/{} passed, {} skipped, {} ms, digest `{}`){tier_suffix}{ext_suffix}\nreceipt: `{receipt_path}`\n",
            packet.passed_count,
            packet.total_count,
            packet.skipped_count,
            receipt.duration_ms,
            packet.digest_short,
        );
        if let Some(ref br) = packet.browser_report {
            let line = format!("browser-report: `{br}`\n");
            if full.len() + line.len() <= CLI_PASS_MAX_BYTES {
                full.push_str(&line);
            }
        }
        return clamp_markdown_bytes(&full, CLI_PASS_MAX_BYTES);
    }

    let mut header = format!(
        "riff verify: **{}** ({} failed, {} blocked, {}/{} passed, {} skipped, {} ms, digest `{}`)\nreceipt: `{receipt_path}`\n",
        packet.verdict.as_str(),
        packet.failed_count,
        packet.blocked_count,
        packet.passed_count,
        packet.total_count,
        packet.skipped_count,
        receipt.duration_ms,
        packet.digest_short,
    );
    if receipt.external_target {
        header.push_str("mode: external-target audit (local delivery gate unchanged)\n");
    }
    if let Some(ref log_dir) = packet.log_dir {
        header.push_str(&format!("logs: `{log_dir}`\n"));
    }
    if let Some(ref br) = packet.browser_report {
        header.push_str(&format!("browser-report: `{br}`\n"));
    }

    // Pre-build secondary sections so we know their exact byte footprint before
    // distributing excerpt bytes across failing probe items.
    let truncation_section = if packet.truncated_items > 0 {
        format!(
            "\n... +{} more failing/blocked probe(s) (see `{receipt_path}`)\n",
            packet.truncated_items
        )
    } else {
        String::new()
    };

    let contract_section = render_bullet_section(
        "\n### Contract violations\n",
        &receipt.contract_violations,
        460,
    );
    let unmet_criteria_section =
        render_bullet_section("\n### Unmet criteria\n", &receipt.unmet_criteria, 320);
    let service_section = packet
        .service_log_tail
        .as_deref()
        .map(|tail| render_service_log_section(tail, 640))
        .unwrap_or_default();

    // Build metadata headers for each failing/blocked probe item first.
    let mut item_metas: Vec<String> = Vec::with_capacity(packet.items.len());
    for item in &packet.items {
        let is_blocked = receipt
            .probes
            .iter()
            .find(|p| p.id == item.id)
            .is_some_and(|p| p.blocked);
        let badge = if is_blocked { "BLOCKED" } else { "FAIL" };
        let mut meta = format!(
            "\n### [{badge}] `{}` (`{}`)\n- headline: {}\n- repro: `{}`\n",
            item.id, item.kind, item.headline, item.repro_cmd
        );
        if let Some(ref rem) = item.remediation {
            meta.push_str(&format!("- remediation: {rem}\n"));
        }
        if let Some(ref lp) = item.log_path {
            meta.push_str(&format!("- log: `{lp}`\n"));
        }
        if !item.artifacts.is_empty() {
            let joined = item
                .artifacts
                .iter()
                .map(|a| format!("`{a}`"))
                .collect::<Vec<_>>()
                .join(", ");
            meta.push_str(&format!("- screenshots: {joined}\n"));
        }
        item_metas.push(meta);
    }

    let fixed_bytes = header.len()
        + item_metas.iter().map(String::len).sum::<usize>()
        + truncation_section.len()
        + contract_section.len()
        + unmet_criteria_section.len()
        + service_section.len();

    let excerpt_pool = CLI_FAILURE_MAX_BYTES.saturating_sub(fixed_bytes);
    let excerpt_budgets = allocate_excerpt_budgets(&packet.items, excerpt_pool);

    let mut out = String::with_capacity(CLI_FAILURE_MAX_BYTES.min(fixed_bytes + excerpt_pool));
    out.push_str(&header);

    for (item, (meta, budget)) in packet
        .items
        .iter()
        .zip(item_metas.into_iter().zip(excerpt_budgets))
    {
        out.push_str(&meta);
        if !item.tail_excerpt.is_empty() && budget >= 24 {
            let fence = choose_code_fence(&item.tail_excerpt);
            let framing_len = fence.len() * 2 + 3; // "<fence>\n...\n<fence>\n"
            if budget > framing_len + 8 {
                let inner_budget = budget - framing_len;
                let trimmed = tail_utf8_bytes(&item.tail_excerpt, inner_budget);
                out.push_str(fence);
                out.push('\n');
                out.push_str(&trimmed);
                if !trimmed.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(fence);
                out.push('\n');
            }
        }
    }

    out.push_str(&truncation_section);
    out.push_str(&contract_section);
    out.push_str(&unmet_criteria_section);
    out.push_str(&service_section);

    clamp_markdown_bytes(&out, CLI_FAILURE_MAX_BYTES)
}

fn short_digest(raw: &str) -> String {
    let stripped = raw
        .strip_prefix("ws-sha256:")
        .or_else(|| raw.strip_prefix("sha256:"))
        .unwrap_or(raw);
    stripped.chars().take(DIGEST_SHORT_CHARS).collect()
}

fn is_safe_single_segment(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    let mut comps = Path::new(segment).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn deterministic_receipt_path(run_id: &str) -> String {
    if is_safe_single_segment(run_id) {
        format!("{EVIDENCE_DIR_REL}/runs/{run_id}/receipt.json")
    } else {
        LATEST_RECEIPT_REL.to_string()
    }
}

fn build_repro_cmd(probe: &ProbeReceipt, target_url_hint: Option<&str>) -> String {
    let base = if probe.kind == "route_coverage" {
        "riff verify --full".to_string()
    } else if probe.kind == "service_startup" && probe.id.starts_with("service:") {
        "riff verify".to_string()
    } else if probe.id.chars().any(char::is_whitespace) {
        format!("riff verify --probe '{}'", probe.id.replace('\'', "'\\''"))
    } else {
        format!("riff verify --probe {}", probe.id)
    };
    match target_url_hint {
        Some("$RIFF_TARGET_URL") => format!("{base} --target-url \"$RIFF_TARGET_URL\""),
        Some(url) if !url.trim().is_empty() => {
            if url
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.' | '-' | '_'))
            {
                format!("{base} --target-url {url}")
            } else {
                format!("{base} --target-url '{}'", url.replace('\'', "'\\''"))
            }
        }
        _ => base,
    }
}

fn build_tail_excerpt(raw: &str, max_chars: usize) -> String {
    let clean = strip_ansi(raw);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    tail_chars_clean(trimmed, max_chars)
}

fn build_headline(probe: &ProbeReceipt, tail_excerpt: &str, max_chars: usize) -> String {
    let clean_summary = normalize_single_line(&strip_ansi(&probe.summary));
    let error_line = extract_tightest_error_line(tail_excerpt);

    let combined = if clean_summary.is_empty() {
        error_line.unwrap_or_else(|| {
            format!(
                "probe `{}` {}",
                probe.id,
                if probe.blocked { "blocked" } else { "failed" }
            )
        })
    } else if probe.kind == "browser_sweep" {
        match tail_excerpt
            .lines()
            .map(normalize_single_line)
            .find(|l| !l.is_empty() && !is_noise_line(l))
        {
            Some(first_route) if !clean_summary.contains(&first_route) => {
                format!("{clean_summary} — {first_route}")
            }
            _ => clean_summary,
        }
    } else if clean_summary.starts_with("exit code ")
        || clean_summary.starts_with("TLC failed")
        || clean_summary.starts_with("SQLite query failed")
    {
        match error_line {
            Some(err) if !clean_summary.contains(&err) => {
                let prefix = if clean_summary.chars().count() > 60 {
                    clean_summary
                        .split_once(" for `")
                        .map(|(head, _)| head)
                        .unwrap_or(&clean_summary)
                } else {
                    clean_summary.as_str()
                };
                format!("{prefix} — {err}")
            }
            _ => clean_summary,
        }
    } else {
        clean_summary
    };

    truncate_chars_ellipsis(&combined, max_chars)
}

fn hook_item_headline(item: &FailureItem) -> String {
    let clean_hl = normalize_single_line(&strip_ansi(&item.headline));
    if !clean_hl.is_empty() {
        if clean_hl.starts_with("exit code ")
            && !clean_hl.contains(" — ")
            && let Some(err) = extract_tightest_error_line(&item.tail_excerpt)
            && !clean_hl.contains(&err)
        {
            return format!("{clean_hl} — {err}");
        }
        return clean_hl;
    }
    extract_tightest_error_line(&item.tail_excerpt)
        .unwrap_or_else(|| format!("probe `{}` failed", item.id))
}

fn extract_tightest_error_line(text: &str) -> Option<String> {
    let clean = strip_ansi(text);
    let candidates: Vec<String> = clean
        .lines()
        .map(normalize_single_line)
        .filter(|line| !line.is_empty() && !is_noise_line(line))
        .collect();

    if candidates.is_empty() {
        return None;
    }

    // Pass 1 (bottom-up): high-signal diagnostic lines from pytest, cargo/rustc,
    // tsc, eslint, go test, and runtime tracebacks.
    if let Some(hit) = candidates
        .iter()
        .rev()
        .find(|line| is_high_signal_error(line))
    {
        return Some(hit.clone());
    }

    // Pass 2 (bottom-up): generic error/failure lines.
    if let Some(hit) = candidates.iter().rev().find(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("error")
            || lower.contains("failed")
            || lower.contains("fatal")
            || lower.contains("panic")
            || lower.contains("exception")
    }) {
        return Some(hit.clone());
    }

    // Pass 3: last non-noise line of the excerpt.
    candidates.last().cloned()
}

fn is_noise_line(line: &str) -> bool {
    if line.starts_with("... [omitted ") && line.ends_with(" chars] ...") {
        return true;
    }
    if line == "[stdout]" || line == "[stderr]" || line == "..." {
        return true;
    }
    line.chars()
        .all(|c| matches!(c, '=' | '-' | '_' | '*' | '~' | '#' | '|' | ' '))
}

fn is_high_signal_error(line: &str) -> bool {
    // Skip generic rustc wrapper so the real `error[E...]` diagnostic wins.
    if line.starts_with("error: could not compile ")
        || line.starts_with("error: aborting due to ")
        || line.starts_with("error: test failed, to rerun pass ")
    {
        return false;
    }
    line.starts_with("FAILED ")
        || line.starts_with("FAIL\t")
        || line.starts_with("E       ")
        || line.starts_with("error[E")
        || line.contains("error TS")
        || line.contains("AssertionError")
        || line.contains("assertion ")
        || line.contains("panicked at ")
        || line.contains("TypeError:")
        || line.contains("ReferenceError:")
        || line.contains("SyntaxError:")
        || line.contains("ValueError:")
        || line.contains("RuntimeError:")
        || line.contains("KeyError:")
        || line.contains("Exception:")
        || line.contains("  error  ")
        || line.starts_with("✖ ")
        || line.starts_with("FATAL")
        || line.starts_with("Error:")
        || line.contains("test result: FAILED")
}

fn load_service_log_tail(
    receipt: &EvidenceReceipt,
    workspace_root: Option<&Path>,
    non_passing_probes: &[&ProbeReceipt],
) -> Option<String> {
    let referenced_services = extract_referenced_services(non_passing_probes);

    if let Some(root) = workspace_root
        && is_safe_single_segment(&receipt.run_id)
    {
        let rel = Path::new(EVIDENCE_DIR_REL)
            .join("runs")
            .join(&receipt.run_id)
            .join("services");
        if let Ok(services_dir) = ensure_no_symlink_components(root, &rel)
            && services_dir.is_dir()
            && let Some(tail) = read_best_service_log_from_dir(&services_dir, &referenced_services)
        {
            return Some(tail);
        }
    }

    if receipt.service_logs_tail.is_empty() {
        return None;
    }

    // Fallback to in-receipt `service_logs_tail` when on-disk `services/*.log` is absent.
    let mut entries: Vec<(&String, &String)> = receipt.service_logs_tail.iter().collect();
    entries.sort_by_key(|(name, _)| {
        let matched = referenced_services.iter().any(|s| s == *name);
        (if matched { 0u8 } else { 1u8 }, name.as_str())
    });

    for (name, raw_log) in entries {
        let preferred = extract_stderr_section(raw_log).unwrap_or(raw_log.as_str());
        let cleaned = redact_text(&strip_ansi(preferred));
        if let Some(tail) =
            format_service_tail(name, &cleaned, MAX_SERVICE_LOG_LINES, MAX_SERVICE_LOG_CHARS)
        {
            return Some(tail);
        }
    }

    None
}

fn extract_referenced_services(probes: &[&ProbeReceipt]) -> Vec<String> {
    let mut names = Vec::new();
    for p in probes {
        if let Some(svc) = p.id.strip_prefix("service:")
            && !svc.is_empty()
        {
            names.push(svc.to_string());
        }
        if let Some(rest) = p.summary.strip_prefix("service `")
            && let Some((svc, _)) = rest.split_once('`')
            && !svc.is_empty()
        {
            names.push(svc.to_string());
        }
    }
    names
}

fn read_best_service_log_from_dir(
    services_dir: &Path,
    referenced_services: &[String],
) -> Option<String> {
    let entries = std::fs::read_dir(services_dir).ok()?;
    let mut candidates: Vec<(u8, u8, String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.ends_with(".log") {
            continue;
        }
        let lower = fname.to_ascii_lowercase();
        let stream_rank = if lower.contains("stderr") {
            0u8
        } else if lower.contains("stdout") {
            2u8
        } else {
            1u8
        };
        let stem = fname
            .trim_end_matches(".log")
            .trim_end_matches(".stderr")
            .trim_end_matches(".stdout")
            .trim_start_matches("svc-");
        let svc_rank = if referenced_services
            .iter()
            .any(|s| s == stem || sanitize_filename_token(s) == stem)
        {
            0u8
        } else {
            1u8
        };
        candidates.push((svc_rank, stream_rank, fname.to_string(), path));
    }

    candidates.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));

    for (_, _, fname, path) in candidates {
        let raw = read_file_tail_utf8(&path, SERVICE_LOG_READ_TAIL_BYTES);
        let cleaned = redact_text(&strip_ansi(&raw));
        let label = fname.trim_end_matches(".log");
        if let Some(tail) = format_service_tail(
            label,
            &cleaned,
            MAX_SERVICE_LOG_LINES,
            MAX_SERVICE_LOG_CHARS,
        ) {
            return Some(tail);
        }
    }

    None
}

fn read_file_tail_utf8(path: &Path, max_bytes: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    let mut seeked = false;
    if len > max_bytes {
        if file.seek(SeekFrom::Start(len - max_bytes)).is_err() {
            return String::new();
        }
        seeked = true;
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let slice = if seeked {
        // Advance past any partial UTF-8 leading byte or partial first line.
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            &buf[nl + 1..]
        } else {
            let mut start = 0;
            while start < buf.len() && (buf[start] & 0xC0) == 0x80 {
                start += 1;
            }
            &buf[start..]
        }
    } else {
        &buf[..]
    };
    String::from_utf8_lossy(slice).into_owned()
}

fn extract_stderr_section(combined: &str) -> Option<&str> {
    let after = combined
        .strip_prefix("[stderr]\n")
        .or_else(|| combined.split_once("\n[stderr]\n").map(|(_, right)| right))?;
    let stderr_only = after
        .split_once("\n[stdout]\n")
        .map(|(left, _)| left)
        .unwrap_or(after);
    (!stderr_only.trim().is_empty()).then_some(stderr_only)
}

fn format_service_tail(
    label: &str,
    cleaned_log: &str,
    max_lines: usize,
    max_chars: usize,
) -> Option<String> {
    let trimmed = cleaned_log.trim();
    if trimmed.is_empty() || max_lines == 0 || max_chars == 0 {
        return None;
    }

    let header = format!("[{label}]\n");
    let header_chars = header.chars().count();
    let (use_header, content_lines_cap, content_chars_cap) =
        if max_lines >= 2 && max_chars > header_chars + 16 {
            (true, max_lines - 1, max_chars - header_chars)
        } else {
            (false, max_lines, max_chars)
        };

    let all_lines: Vec<&str> = trimmed.lines().collect();
    let start_line = all_lines.len().saturating_sub(content_lines_cap);
    let joined = all_lines[start_line..].join("\n");
    let bounded = tail_chars_clean(&joined, content_chars_cap);

    if bounded.trim().is_empty() {
        return None;
    }

    if use_header {
        Some(format!("{header}{bounded}"))
    } else {
        Some(bounded)
    }
}

fn format_hook_header(packet: &FailurePacket) -> String {
    if packet.failed_count > 0 || packet.blocked_count > 0 {
        format!(
            "Verification {} ({} failed, {} blocked, {}/{} passed, digest {}).",
            packet.verdict.as_str(),
            packet.failed_count,
            packet.blocked_count,
            packet.passed_count,
            packet.total_count,
            packet.digest_short,
        )
    } else {
        format!(
            "Verification status: {} ({}/{} passed, digest {}).",
            packet.verdict.as_str(),
            packet.passed_count,
            packet.total_count,
            packet.digest_short,
        )
    }
}

fn dedup_clean_reasons(extra_reasons: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in extra_reasons {
        let cleaned = normalize_single_line(&strip_ansi(raw));
        if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
            out.push(cleaned);
        }
    }
    out
}

fn append_extra_reasons(out: &mut String, reasons: &[String], max_bytes: usize) {
    if reasons.is_empty() {
        return;
    }
    let prefix = " Notes: ";
    if out.len() + prefix.len() + 12 > max_bytes {
        return;
    }
    out.push_str(prefix);

    let total = reasons.len();
    for (idx, reason) in reasons.iter().enumerate() {
        let sep = if idx == 0 { "" } else { "; " };
        let remaining = max_bytes.saturating_sub(out.len() + sep.len());
        if remaining < 16 {
            break;
        }
        let left_count = total - idx;
        let share = if left_count > 1 {
            (remaining / left_count).max(80).min(remaining)
        } else {
            remaining
        };
        let snippet = truncate_utf8_bytes(reason, share);
        out.push_str(sep);
        out.push_str(&snippet);
    }
}

fn render_bullet_section(heading: &str, items: &[String], max_bytes: usize) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from(heading);
    let shown_cap = 3usize;
    for item in items.iter().take(shown_cap) {
        let cleaned = normalize_single_line(&strip_ansi(item));
        let line = format!("- {}\n", truncate_utf8_bytes(&cleaned, 128));
        if out.len() + line.len() > max_bytes {
            break;
        }
        out.push_str(&line);
    }
    if items.len() > shown_cap {
        let more = format!("- (+{} more)\n", items.len() - shown_cap);
        if out.len() + more.len() <= max_bytes {
            out.push_str(&more);
        }
    }
    out
}

fn render_service_log_section(tail: &str, max_bytes: usize) -> String {
    let header = "\n### Service log tail\n";
    let fence = choose_code_fence(tail);
    let framing = header.len() + fence.len() * 2 + 3;
    if max_bytes <= framing + 8 {
        return String::new();
    }
    let body_budget = max_bytes - framing;
    let body = tail_utf8_bytes(tail, body_budget);
    let mut out = String::with_capacity(framing + body.len());
    out.push_str(header);
    out.push_str(fence);
    out.push('\n');
    out.push_str(&body);
    if !body.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(fence);
    out.push('\n');
    out
}

fn allocate_excerpt_budgets(items: &[FailureItem], total_pool: usize) -> Vec<usize> {
    let mut allocations = vec![0usize; items.len()];
    let mut needs: Vec<(usize, usize)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !item.tail_excerpt.is_empty())
        .map(|(idx, item)| {
            let fence = choose_code_fence(&item.tail_excerpt);
            let full_need = item.tail_excerpt.len() + fence.len() * 2 + 3;
            (idx, full_need)
        })
        .collect();

    if needs.is_empty() || total_pool == 0 {
        return allocations;
    }

    // Water-filling allocation: shorter excerpts take only what they need and
    // leave the surplus for longer failure tails.
    needs.sort_by_key(|&(_, need)| need);
    let mut remaining_pool = total_pool;
    let mut remaining_items = needs.len();

    for (idx, need) in needs {
        let fair_share = remaining_pool / remaining_items;
        let grant = need.min(fair_share);
        allocations[idx] = grant;
        remaining_pool = remaining_pool.saturating_sub(grant);
        remaining_items -= 1;
    }

    allocations
}

fn choose_code_fence(content: &str) -> &'static str {
    if !content.contains("```") {
        "```"
    } else if !content.contains("~~~") {
        "~~~"
    } else {
        "````"
    }
}

fn normalize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn truncate_chars_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let keep = max_chars - 3;
    let end = s
        .char_indices()
        .nth(keep)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    format!("{}...", &s[..end])
}

fn tail_chars_clean(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    if max_chars <= 4 {
        let start = s
            .char_indices()
            .nth(total.saturating_sub(max_chars))
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        return s[start..].to_string();
    }

    // Reserve 4 chars for "...\n" (or 3 for "..." on single-line output) so the
    // returned string is strictly `<= max_chars` characters.
    let keep = max_chars - 4;
    let start = s
        .char_indices()
        .nth(total - keep)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let tail_slice = &s[start..];

    // If a newline appears near the start of the tail slice, align to the next
    // full line so we do not display a half-chopped line.
    if let Some(nl_pos) = tail_slice.find('\n') {
        let after_nl = &tail_slice[nl_pos + 1..];
        if !after_nl.is_empty() && tail_slice[..nl_pos].chars().count() <= 80 {
            return format!("...\n{after_nl}");
        }
    }
    format!("...{tail_slice}")
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    if min_bytes >= s.len() {
        return s.len();
    }
    let mut start = min_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if max_bytes <= 3 {
        let end = floor_char_boundary(s, max_bytes);
        return s[..end].to_string();
    }
    let end = floor_char_boundary(s, max_bytes - 3);
    format!("{}...", &s[..end])
}

fn tail_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if max_bytes <= 4 {
        let start = ceil_char_boundary(s, s.len() - max_bytes);
        return s[start..].to_string();
    }
    let raw_start = s.len() - (max_bytes - 4);
    let start = ceil_char_boundary(s, raw_start);
    let tail_slice = &s[start..];
    if let Some(nl_pos) = tail_slice.find('\n') {
        let after_nl = &tail_slice[nl_pos + 1..];
        if !after_nl.is_empty() && nl_pos <= 80 {
            return format!("...\n{after_nl}");
        }
    }
    format!("...{tail_slice}")
}

fn clamp_markdown_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if max_bytes <= 4 {
        return truncate_utf8_bytes(s, max_bytes);
    }
    let mut clamped = truncate_utf8_bytes(s, max_bytes - 1);
    clamped.push('\n');
    clamped
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::scratch_dir;
    use serde_json::json;

    fn make_probe(
        id: &str,
        kind: &str,
        passed: bool,
        blocked: bool,
        summary: &str,
        stderr_excerpt: Option<&str>,
    ) -> ProbeReceipt {
        serde_json::from_value(json!({
            "id": id,
            "kind": kind,
            "passed": passed,
            "blocked": blocked,
            "durationMs": 42,
            "summary": summary,
            "stderrExcerpt": stderr_excerpt,
        }))
        .expect("valid ProbeReceipt fixture")
    }

    fn make_receipt(
        run_id: &str,
        verdict: Verdict,
        probes: Vec<ProbeReceipt>,
        service_logs_tail: Vec<(&str, &str)>,
        contract_violations: Vec<&str>,
    ) -> EvidenceReceipt {
        let svc_map: serde_json::Map<String, serde_json::Value> = service_logs_tail
            .into_iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect();
        serde_json::from_value(json!({
            "schemaVersion": 1,
            "runId": run_id,
            "timestampUtc": "2026-12-19T12:00:00Z",
            "timestampUnix": 1_797_681_600u64,
            "workspaceRoot": "/tmp/example",
            "workspaceDigest": "ws-sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "harnessSha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "riskTier": "standard_code",
            "verdict": verdict,
            "durationMs": 1_420,
            "probes": probes,
            "serviceLogsTail": svc_map,
            "contractViolations": contract_violations,
        }))
        .expect("valid EvidenceReceipt fixture")
    }

    #[test]
    fn build_failure_packet_caps_at_three_prioritizes_failures_and_uses_12_char_hex_digest() {
        let probes = vec![
            make_probe("pass-1", "command", true, false, "exit 0", None),
            make_probe("blocked-1", "tla", false, true, "TLC not installed", None),
            make_probe(
                "fail-1",
                "command",
                false,
                false,
                "exit code 1 != expected 0 for `pytest`",
                Some(
                    "\x1b[31mFAILED tests/test_auth.py::test_login - AssertionError: 401 != 200\x1b[0m",
                ),
            ),
            make_probe(
                "fail-2",
                "http",
                false,
                false,
                "HTTP status 500 != expected 200 (GET `http://127.0.0.1:8000/api`)",
                Some("Internal Server Error"),
            ),
            make_probe(
                "fail-3",
                "command",
                false,
                false,
                "exit code 1 != expected 0 for `tsc --noEmit`",
                Some(
                    "src/app.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.",
                ),
            ),
            make_probe(
                "fail-4",
                "command",
                false,
                false,
                "exit code 1 != expected 0 for `eslint`",
                Some("  12:7  error  'x' is unused  no-unused-vars"),
            ),
            make_probe(
                "blocked-2",
                "browser_dom",
                false,
                true,
                "Chrome missing",
                None,
            ),
            make_probe("pass-2", "file", true, false, "file verified", None),
        ];
        let receipt = make_receipt(
            "20261219T120000Z-abcd1234",
            Verdict::Fail,
            probes,
            vec![],
            vec![],
        );

        let packet = build_failure_packet(&receipt, None);
        assert_eq!(packet.verdict, Verdict::Fail);
        assert_eq!(packet.passed_count, 2);
        assert_eq!(packet.failed_count, 4);
        assert_eq!(packet.blocked_count, 2);
        assert_eq!(packet.skipped_count, 0);
        assert_eq!(packet.total_count, 8);
        assert_eq!(packet.digest_short, "0123456789ab");
        assert_eq!(packet.items.len(), 3);
        assert_eq!(packet.truncated_items, 3);
        assert!(packet.log_dir.is_none());

        let ids: Vec<&str> = packet.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["fail-1", "fail-2", "fail-3"]);

        assert_eq!(packet.items[0].repro_cmd, "riff verify --probe fail-1");
        assert!(
            packet.items[0]
                .headline
                .contains("FAILED tests/test_auth.py::test_login - AssertionError: 401 != 200"),
            "headline={}",
            packet.items[0].headline
        );
        assert!(packet.items[0].headline.chars().count() <= MAX_HEADLINE_CHARS);
        assert!(!packet.items[0].headline.contains('\x1b'));
        assert!(!packet.items[0].tail_excerpt.contains('\x1b'));
        assert!(packet.items[0].tail_excerpt.chars().count() <= MAX_TAIL_EXCERPT_CHARS);
        assert!(packet.items[0].log_path.is_none());
    }

    #[test]
    fn save_probe_log_writes_redacted_ansi_free_log_and_build_failure_packet_discovers_it() {
        let ws = scratch_dir("feedback-log-save");
        let run_id = "20261219T120000Z-feedbeef";
        let run_dir = ws.join(EVIDENCE_DIR_REL).join("runs").join(run_id);

        let huge_stdout = format!(
            "\x1b[32mstart\x1b[0m\n{}\ntoken=sk-proj-abcdefghijklmnopqrstuvwxyz012345\nFINAL_TEST_LINE\n",
            "line ok\n".repeat(400)
        );
        let stderr = "\x1b[31mAssertionError: boom\x1b[0m\n";

        let saved_path = save_probe_log(&run_dir, "pytest/auth:v1", &huge_stdout, stderr)
            .expect("save_probe_log succeeds");
        assert_eq!(
            saved_path,
            run_dir.join("probes").join("pytest_auth_v1.log")
        );
        assert!(saved_path.is_file());

        let disk_text = std::fs::read_to_string(&saved_path).unwrap();
        assert!(
            !disk_text.contains('\x1b'),
            "ANSI must be stripped in saved log"
        );
        assert!(
            !disk_text.contains("sk-proj-abcdefghijklmnopqrstuvwxyz012345"),
            "credentials must be redacted before writing probe log"
        );
        assert!(disk_text.contains("<redacted>"));
        assert!(disk_text.contains("FINAL_TEST_LINE"));
        assert!(disk_text.contains("AssertionError: boom"));

        let probes = vec![
            make_probe(
                "pytest/auth:v1",
                "command",
                false,
                false,
                "exit code 1 != expected 0 for `pytest`",
                Some("AssertionError: boom"),
            ),
            make_probe(
                "no-saved-log",
                "http",
                false,
                false,
                "HTTP status 500 != expected 200",
                None,
            ),
        ];
        let receipt = make_receipt(run_id, Verdict::Fail, probes, vec![], vec![]);

        let packet = build_failure_packet(&receipt, Some(&ws));
        assert_eq!(
            packet.log_dir.as_deref(),
            Some(".riff/evidence/runs/20261219T120000Z-feedbeef")
        );
        assert_eq!(
            packet.items[0].log_path.as_deref(),
            Some(".riff/evidence/runs/20261219T120000Z-feedbeef/probes/pytest_auth_v1.log")
        );
        assert_eq!(packet.items[1].log_path, None);
    }

    #[test]
    fn build_failure_packet_pulls_bounded_ansi_free_service_stderr_tail_from_disk() {
        let ws = scratch_dir("feedback-service-tail");
        let run_id = "20261219T120000Z-svc12345";
        let services_dir = ws
            .join(EVIDENCE_DIR_REL)
            .join("runs")
            .join(run_id)
            .join("services");
        std::fs::create_dir_all(&services_dir).unwrap();

        // Write stdout noise and 30 ANSI-colored stderr lines (exceeding 15 lines and 600 chars).
        std::fs::write(services_dir.join("api.stdout.log"), "GET /health 200\n").unwrap();
        let mut stderr_lines = String::new();
        for n in 1..=30 {
            stderr_lines.push_str(&format!(
                "\x1b[31m[2026-12-19] api stderr event #{n:02}: database pool timeout while handling request\x1b[0m\n"
            ));
        }
        std::fs::write(services_dir.join("api.stderr.log"), &stderr_lines).unwrap();

        let probes = vec![make_probe(
            "http-api",
            "http",
            false,
            false,
            "HTTP status 500 != expected 200",
            Some("db error"),
        )];
        let fail_receipt = make_receipt(run_id, Verdict::Fail, probes.clone(), vec![], vec![]);
        let packet = build_failure_packet(&fail_receipt, Some(&ws));

        let tail = packet
            .service_log_tail
            .expect("service_log_tail must be populated on FAIL");
        assert!(!tail.contains('\x1b'), "ANSI must be stripped: {tail}");
        assert!(
            tail.lines().count() <= MAX_SERVICE_LOG_LINES,
            "lines={} > 15:\n{tail}",
            tail.lines().count()
        );
        assert!(
            tail.chars().count() <= MAX_SERVICE_LOG_CHARS,
            "chars={} > 600:\n{tail}",
            tail.chars().count()
        );
        assert!(
            tail.contains("event #30"),
            "final stderr crash line must be preserved: {tail}"
        );
        assert!(
            !tail.contains("GET /health 200"),
            "stderr log must take priority over stdout log: {tail}"
        );

        // On PASS, service_log_tail is omitted.
        let pass_receipt = make_receipt(
            run_id,
            Verdict::Pass,
            vec![make_probe(
                "http-api", "http", true, false, "HTTP 200", None,
            )],
            vec![],
            vec![],
        );
        assert!(
            build_failure_packet(&pass_receipt, Some(&ws))
                .service_log_tail
                .is_none()
        );

        // Empty service log file produces None.
        let ws_empty = scratch_dir("feedback-service-empty");
        let empty_svc_dir = ws_empty
            .join(EVIDENCE_DIR_REL)
            .join("runs")
            .join(run_id)
            .join("services");
        std::fs::create_dir_all(&empty_svc_dir).unwrap();
        std::fs::write(empty_svc_dir.join("api.stderr.log"), "   \n\x1b[0m\n").unwrap();
        assert!(
            build_failure_packet(&fail_receipt, Some(&ws_empty))
                .service_log_tail
                .is_none()
        );
    }

    #[test]
    fn render_hook_reason_enforces_1200_byte_cap_with_10_huge_multibyte_probes_and_objective_tone()
    {
        let ws = scratch_dir("feedback-hook-budget");
        let run_id = "20261219T120000Z-hook1234";
        let run_dir = ws.join(EVIDENCE_DIR_REL).join("runs").join(run_id);

        let mut probes = Vec::new();
        for i in 1..=10 {
            let id = format!("probe-suite-{i:02}-auth-regression");
            let huge_excerpt = format!(
                "\x1b[31m{}\nFAILED tests/test_auth_{i}.py::test_token - AssertionError: 校验失败 🚀 {}\x1b[0m",
                "noise line 中文字段 ".repeat(400),
                "细节".repeat(120)
            );
            save_probe_log(&run_dir, &id, &huge_excerpt, "").unwrap();
            probes.push(make_probe(
                &id,
                "command",
                false,
                false,
                &format!(
                    "exit code 1 != expected 0 for `pytest tests/test_auth_{i}.py --verbose --tb=long --capture=no`"
                ),
                Some(&huge_excerpt),
            ));
        }

        let receipt = make_receipt(run_id, Verdict::Fail, probes, vec![], vec![]);
        let packet = build_failure_packet(&receipt, Some(&ws));

        let extra_reasons = vec![
            format!("stale receipt mismatch: {}", "路径/文件.rs ".repeat(80)),
            "contract boundary violation on src/auth.rs".into(),
            "contract boundary violation on src/auth.rs".into(), // duplicate
        ];

        let reason = render_hook_reason(&packet, &extra_reasons, DEFAULT_HOOK_REASON_MAX_BYTES);
        assert!(
            reason.len() <= DEFAULT_HOOK_REASON_MAX_BYTES,
            "hook reason exceeded 1200 bytes ({} bytes): {reason}",
            reason.len()
        );
        assert!(!reason.contains('\x1b'));
        assert!(
            reason.contains("probe-suite-01-auth-regression"),
            "primary failing probe id missing: {reason}"
        );
        assert!(
            reason.contains("riff verify --probe probe-suite-01-auth-regression"),
            "repro command missing: {reason}"
        );
        assert!(
            reason.contains("FAILED tests/test_auth_1.py::test_token"),
            "tightest error headline missing: {reason}"
        );
        assert!(
            reason.contains(
                ".riff/evidence/runs/20261219T120000Z-hook1234/probes/probe-suite-01-auth-regression.log"
            ),
            "persisted log_path missing: {reason}"
        );

        // Objective factual tone check (no imperative/prompt-injection phrasing).
        for forbidden in ["MUST", "DO NOT", "IGNORE", "YOU ARE REQUIRED", "IMPORTANT:"] {
            assert!(
                !reason.contains(forbidden),
                "hook reason should stay objective, found `{forbidden}`: {reason}"
            );
        }

        // Tiny / edge budgets with multibyte UTF-8 never panic and strictly respect max_bytes.
        for cap in [0, 1, 2, 3, 4, 15, 64, 200] {
            let tiny = render_hook_reason(&packet, &extra_reasons, cap);
            assert!(tiny.len() <= cap, "cap={cap}, got {} bytes", tiny.len());
        }
    }

    #[test]
    fn render_cli_summary_pass_is_under_400_bytes_and_contains_key_metadata() {
        let probes: Vec<ProbeReceipt> = (1..=15)
            .map(|i| {
                make_probe(
                    &format!("probe-{i:02}"),
                    "command",
                    true,
                    false,
                    &format!("exit 0 (`cargo test test_{i}`)"),
                    None,
                )
            })
            .collect();
        let receipt = make_receipt(
            "20261219T120000Z-pass9999",
            Verdict::Pass,
            probes,
            vec![],
            vec![],
        );

        let summary = render_cli_summary(&receipt, None);
        assert!(
            summary.len() <= CLI_PASS_MAX_BYTES,
            "PASS summary exceeded 400 bytes ({} bytes):\n{summary}",
            summary.len()
        );
        assert!(summary.contains("PASS"), "{summary}");
        assert!(summary.contains("15/15 passed"), "{summary}");
        assert!(summary.contains("0 skipped"), "{summary}");
        assert!(summary.contains("1420 ms"), "{summary}");
        assert!(summary.contains("0123456789ab"), "{summary}");
        assert!(
            summary.contains(".riff/evidence/runs/20261219T120000Z-pass9999/receipt.json"),
            "{summary}"
        );

        // Even an adversarially long run_id stays <= 400 bytes.
        let huge_run_id = "r".repeat(500);
        let huge_pass = make_receipt(&huge_run_id, Verdict::Pass, vec![], vec![], vec![]);
        let clamped = render_cli_summary(&huge_pass, None);
        assert!(clamped.len() <= CLI_PASS_MAX_BYTES, "len={}", clamped.len());
    }

    #[test]
    fn render_cli_summary_fail_and_blocked_stay_under_3500_bytes_with_actionable_details() {
        let ws = scratch_dir("feedback-cli-fail");
        let run_id = "20261219T120000Z-fail7777";
        let run_dir = ws.join(EVIDENCE_DIR_REL).join("runs").join(run_id);
        let services_dir = run_dir.join("services");
        std::fs::create_dir_all(&services_dir).unwrap();
        std::fs::write(
            services_dir.join("backend.stderr.log"),
            format!(
                "{}\n\x1b[31mFATAL: panic in auth_handler at src/api.rs:99\x1b[0m\n",
                "WARN connection retry\n".repeat(40)
            ),
        )
        .unwrap();

        let mut probes = Vec::new();
        for i in 1..=10 {
            let id = format!("check-{i:02}");
            let excerpt = format!(
                "\x1b[33mheader info\x1b[0m\n{}\n\x1b[31merror[E0308]: mismatched types in module_{i} 测试🚀\x1b[0m",
                "verbose compilation trace line\n".repeat(120)
            );
            save_probe_log(&run_dir, &id, "", &excerpt).unwrap();
            probes.push(make_probe(
                &id,
                "command",
                false,
                false,
                &format!("exit code 101 != expected 0 for `cargo test -p mod_{i}`"),
                Some(&excerpt),
            ));
        }

        let receipt = make_receipt(
            run_id,
            Verdict::Fail,
            probes,
            vec![],
            vec![
                "anti-weakening violation in `tests/auth.rs`: added #[ignore]",
                "forbidden path modified: `prod/secrets.yaml`",
            ],
        );

        let summary = render_cli_summary(&receipt, Some(&ws));
        assert!(
            summary.len() <= CLI_FAILURE_MAX_BYTES,
            "FAIL summary exceeded 3,500 bytes ({} bytes):\n{summary}",
            summary.len()
        );
        assert!(!summary.contains('\x1b'), "ANSI leaked into CLI summary");
        assert!(summary.contains("**FAIL**"), "{summary}");
        assert!(
            summary.contains("riff verify --probe check-01"),
            "{summary}"
        );
        assert!(
            summary.contains("riff verify --probe check-02"),
            "{summary}"
        );
        assert!(
            summary.contains("riff verify --probe check-03"),
            "{summary}"
        );
        assert!(
            summary.contains("error[E0308]: mismatched types in module_1"),
            "probe 1 final error missing:\n{summary}"
        );
        assert!(
            summary.contains("error[E0308]: mismatched types in module_3"),
            "probe 3 final error missing:\n{summary}"
        );
        assert!(
            summary.contains(".riff/evidence/runs/20261219T120000Z-fail7777/probes/check-01.log"),
            "probe log path missing:\n{summary}"
        );
        assert!(
            summary.contains("+7 more"),
            "truncation count missing:\n{summary}"
        );
        assert!(
            summary.contains("FATAL: panic in auth_handler at src/api.rs:99"),
            "service log tail missing:\n{summary}"
        );
        assert!(
            summary.contains("anti-weakening violation"),
            "contract violation missing:\n{summary}"
        );

        // BLOCKED verdict also renders concisely under 3,500 bytes.
        let blocked_receipt = make_receipt(
            "20261219T120000Z-blk00001",
            Verdict::Blocked,
            vec![make_probe(
                "dom-smoke",
                "browser_dom",
                false,
                true,
                "headless Chrome binary not installed",
                None,
            )],
            vec![],
            vec![],
        );
        let blocked_md = render_cli_summary(&blocked_receipt, None);
        assert!(blocked_md.len() <= CLI_FAILURE_MAX_BYTES);
        assert!(blocked_md.contains("**BLOCKED**"), "{blocked_md}");
        assert!(blocked_md.contains("[BLOCKED] `dom-smoke`"), "{blocked_md}");
        assert!(
            blocked_md.contains("headless Chrome binary not installed"),
            "{blocked_md}"
        );

        // Contract-only FAIL (all probes passed) still surfaces violations within budget.
        let contract_only = make_receipt(
            "20261219T120000Z-ctr00001",
            Verdict::Fail,
            vec![make_probe("unit", "command", true, false, "exit 0", None)],
            vec![],
            vec!["forbidden path modified: `prod/secrets.yaml`"],
        );
        let ctr_md = render_cli_summary(&contract_only, None);
        assert!(ctr_md.len() <= CLI_FAILURE_MAX_BYTES);
        assert!(ctr_md.contains("**FAIL**"), "{ctr_md}");
        assert!(
            ctr_md.contains("forbidden path modified: `prod/secrets.yaml`"),
            "{ctr_md}"
        );
    }

    #[test]
    fn build_failure_packet_falls_back_to_receipt_service_logs_tail_and_prefers_stderr() {
        let mut raw_stderr = String::from("[stderr]\n");
        for n in 1..=25 {
            raw_stderr.push_str(&format!("\x1b[31mcrash line {n:02}\x1b[0m\n"));
        }
        raw_stderr.push_str("[stdout]\nHTTP 200 OK\n");

        let receipt = make_receipt(
            "20261219T120000Z-fb000001",
            Verdict::Fail,
            vec![make_probe(
                "http-check",
                "http",
                false,
                false,
                "HTTP status 502 != expected 200",
                None,
            )],
            vec![("api", &raw_stderr)],
            vec![],
        );

        let packet = build_failure_packet(&receipt, None);
        let tail = packet
            .service_log_tail
            .expect("fallback service_log_tail present");
        assert!(!tail.contains('\x1b'));
        assert!(tail.lines().count() <= MAX_SERVICE_LOG_LINES);
        assert!(tail.chars().count() <= MAX_SERVICE_LOG_CHARS);
        assert!(tail.contains("crash line 25"), "{tail}");
        assert!(
            !tail.contains("HTTP 200 OK"),
            "stderr section preferred: {tail}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_probe_log_refuses_symlink_escape() {
        let ws = scratch_dir("feedback-symlink");
        let run_dir = ws.join("run");
        let outside = ws.join("outside");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, run_dir.join("probes")).unwrap();

        let err = save_probe_log(&run_dir, "unit", "out", "err")
            .expect_err("symlink probes dir must be rejected");
        assert!(err.contains("symlink"), "{err}");
    }

    #[test]
    fn render_cli_summary_surfaces_unmet_criteria_separately_within_budget() {
        // 1. Failing probe + unmet_criteria only (no contract_violations)
        let mut probe_only = make_receipt(
            "20261219T120000Z-crit0001",
            Verdict::Fail,
            vec![make_probe(
                "unit-tests",
                "command",
                false,
                false,
                "exit code 1 != expected 0 for `pytest`",
                Some("AssertionError: expected 200"),
            )],
            vec![],
            vec![],
        );
        probe_only.unmet_criteria =
            vec!["criterion `C1` (Unit tests pass) requires passing probe `unit-tests`".into()];
        let md1 = render_cli_summary(&probe_only, None);
        assert!(md1.len() <= CLI_FAILURE_MAX_BYTES);
        assert!(md1.contains("### Unmet criteria"), "{md1}");
        assert!(md1.contains("requires passing probe `unit-tests`"), "{md1}");
        assert!(
            !md1.contains("### Contract violations"),
            "probe-only failure must not show Contract violations heading: {md1}"
        );

        // 2. Unmet-criteria-only FAIL (all probes passed, missing required criterion probe)
        let mut unmet_only = make_receipt(
            "20261219T120000Z-crit0002",
            Verdict::Fail,
            vec![make_probe("unit", "command", true, false, "exit 0", None)],
            vec![],
            vec![],
        );
        unmet_only.unmet_criteria =
            vec!["criterion `C2` (Auth E2E) requires passing probe `auth-e2e`".into()];
        let md2 = render_cli_summary(&unmet_only, None);
        assert!(md2.len() <= CLI_FAILURE_MAX_BYTES);
        assert!(md2.contains("**FAIL**"), "{md2}");
        assert!(md2.contains("### Unmet criteria"), "{md2}");
        assert!(md2.contains("auth-e2e"), "{md2}");

        // 3. Both contract_violations and unmet_criteria rendered cleanly under budget
        let mut both = make_receipt(
            "20261219T120000Z-crit0003",
            Verdict::Fail,
            vec![make_probe(
                "unit-tests",
                "command",
                false,
                false,
                "exit code 1",
                Some("FAILED test_x"),
            )],
            vec![],
            vec!["changed path `secrets/prod.env` matches forbidden_globs"],
        );
        both.unmet_criteria =
            vec!["criterion `C1` (Unit tests pass) requires passing probe `unit-tests`".into()];
        let md3 = render_cli_summary(&both, None);
        assert!(md3.len() <= CLI_FAILURE_MAX_BYTES);
        assert!(md3.contains("### Contract violations"), "{md3}");
        assert!(md3.contains("secrets/prod.env"), "{md3}");
        assert!(md3.contains("### Unmet criteria"), "{md3}");
        assert!(md3.contains("requires passing probe `unit-tests`"), "{md3}");
    }

    #[test]
    fn failure_packet_and_renderers_surface_probe_remediation_within_byte_caps() {
        let mut p = make_probe(
            "api-latency",
            "http",
            false,
            false,
            "latency budget exceeded (950 ms > max_duration_ms 200 ms); HTTP 200",
            None,
        );
        p.remediation = Some("Check N+1 query in /api/items handler.".into());
        p.max_duration_ms = Some(200);
        p.latency_budget_exceeded = true;

        let rec = make_receipt(
            "20261230T120000Z-rem00001",
            Verdict::Fail,
            vec![p],
            vec![],
            vec![],
        );
        let pkt = build_failure_packet(&rec, None);
        assert_eq!(
            pkt.items[0].remediation.as_deref(),
            Some("Check N+1 query in /api/items handler.")
        );

        let cli_md = render_cli_summary(&rec, None);
        assert!(cli_md.len() <= CLI_FAILURE_MAX_BYTES);
        assert!(
            cli_md.contains("- remediation: Check N+1 query in /api/items handler."),
            "{cli_md}"
        );
        assert!(cli_md.contains("latency budget exceeded"), "{cli_md}");

        let hook_reason = render_hook_reason(&pkt, &[], DEFAULT_HOOK_REASON_MAX_BYTES);
        assert!(hook_reason.len() <= DEFAULT_HOOK_REASON_MAX_BYTES);
        assert!(
            hook_reason.contains("fix: Check N+1 query in /api/items handler."),
            "{hook_reason}"
        );
    }
}
