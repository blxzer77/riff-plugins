//! Real user-interaction actions for `browser_flow` and profile UI login,
//! strict `deny_unknown_fields` step schemas, semantic element resolution
//! (`testid:`, `role:`, `label:`, `text:`, CSS), strict visibility & occlusion
//! actionability checks, CDP mouse/keyboard/React-verified text input,
//! per-request Fetch policy enforcement, and opaque atomic PNG screenshots.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use riff_core::home::{ensure_private_dir, riff_home};
use riff_core::workspace::ensure_no_symlink_components;

use crate::browser::cdp::{CdpConn, decode_base64};
use crate::browser::observer::{
    PageObserver, inspect_page_health_with_assertions, redact_url, verify_canvas_non_blank,
};
use crate::browser::pool::{BrowserTab, validate_browser_url_not_cdp};
use crate::browser::report::{scrub_text, write_private_file_atomic};
use crate::evidence::EVIDENCE_DIR_REL;
use crate::process::{run_command_bounded, sanitize_filename_token};

/// Deterministic visual, layout, loading-hang, waterfall-latency, and optional
/// external visual-critic audit configuration for `browser_sweep` and
/// `browser_flow`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualAuditConfig {
    pub max_request_ms: Option<u64>,
    pub forbid_stuck_text: Vec<String>,
    pub check_no_overlap: bool,
    pub check_no_clipped_overflow: bool,
    pub forbid_empty_cards: bool,
    pub visual_check_cmd: Option<String>,
}

impl VisualAuditConfig {
    pub fn has_dom_checks(&self) -> bool {
        !self.forbid_stuck_text.is_empty()
            || self.check_no_overlap
            || self.check_no_clipped_overflow
            || self.forbid_empty_cards
    }

    pub fn has_visual_cmd(&self) -> bool {
        self.visual_check_cmd
            .as_deref()
            .is_some_and(|cmd| !cmd.trim().is_empty())
    }

    pub fn has_any_checks(&self) -> bool {
        self.max_request_ms.is_some() || self.has_dom_checks() || self.has_visual_cmd()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum FlowStep {
    Goto {
        url: String,
        #[serde(default)]
        wait_ms: Option<u64>,
        #[serde(default)]
        network_idle_ms: Option<u64>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Click {
        selector: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Fill {
        selector: String,
        value: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Select {
        selector: String,
        value: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Press {
        key: String,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    WaitFor {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        not_text: Option<String>,
        #[serde(default)]
        url_contains: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Reload {
        #[serde(default)]
        wait_ms: Option<u64>,
        #[serde(default)]
        network_idle_ms: Option<u64>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    AssertText {
        text: String,
        #[serde(default)]
        selector: Option<String>,
    },
    AssertNotText {
        text: String,
        #[serde(default)]
        selector: Option<String>,
    },
    AssertSelector {
        selector: String,
        #[serde(default)]
        visible: Option<bool>,
    },
    AssertUrl {
        #[serde(default)]
        contains: Option<String>,
        #[serde(default)]
        equals: Option<String>,
        #[serde(default)]
        not_contains: Option<String>,
    },
    AssertCanvasNonBlank {
        #[serde(default)]
        selector: Option<String>,
    },
    Eval {
        js: String,
        #[serde(default)]
        expect_contains: Option<String>,
        #[serde(default)]
        expect_equals: Option<String>,
    },
    Screenshot {
        name: String,
    },
}

impl FlowStep {
    pub fn validate(&self, context: &str) -> Result<(), String> {
        match self {
            FlowStep::Goto { url, .. } if url.trim().is_empty() => {
                Err(format!("{context}: `goto` requires a non-empty `url`"))
            }
            FlowStep::Click { selector, .. }
            | FlowStep::Fill { selector, .. }
            | FlowStep::Select { selector, .. }
            | FlowStep::AssertSelector { selector, .. }
                if selector.trim().is_empty() =>
            {
                Err(format!("{context}: step requires a non-empty `selector`"))
            }
            FlowStep::Press { key, .. } if key.trim().is_empty() => {
                Err(format!("{context}: `press` requires a non-empty `key`"))
            }
            FlowStep::WaitFor {
                selector,
                text,
                not_text,
                url_contains,
                ..
            } => {
                if selector.is_none()
                    && text.is_none()
                    && not_text.is_none()
                    && url_contains.is_none()
                {
                    return Err(format!(
                        "{context}: `wait_for` must specify at least one condition (`selector`, `text`, `not_text`, or `url_contains`)"
                    ));
                }
                if selector.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "{context}: `wait_for.selector` cannot be empty (check env fallback)"
                    ));
                }
                if text.as_deref().is_some_and(str::is_empty) {
                    return Err(format!(
                        "{context}: `wait_for.text` cannot be empty (check env fallback)"
                    ));
                }
                if not_text.as_deref().is_some_and(str::is_empty) {
                    return Err(format!(
                        "{context}: `wait_for.not_text` cannot be empty (check env fallback)"
                    ));
                }
                if url_contains.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "{context}: `wait_for.url_contains` cannot be empty (check env fallback)"
                    ));
                }
                Ok(())
            }
            FlowStep::AssertText { text, .. } | FlowStep::AssertNotText { text, .. }
                if text.is_empty() =>
            {
                Err(format!(
                    "{context}: text assertion requires non-empty `text`"
                ))
            }
            FlowStep::AssertUrl {
                contains,
                equals,
                not_contains,
            } => {
                if contains.is_none() && equals.is_none() && not_contains.is_none() {
                    return Err(format!(
                        "{context}: `assert_url` must specify at least one condition (`contains`, `equals`, or `not_contains`)"
                    ));
                }
                if contains.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "{context}: `assert_url.contains` cannot be empty (check env fallback)"
                    ));
                }
                if equals.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "{context}: `assert_url.equals` cannot be empty (check env fallback)"
                    ));
                }
                if not_contains.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "{context}: `assert_url.not_contains` cannot be empty (check env fallback)"
                    ));
                }
                Ok(())
            }
            FlowStep::Eval {
                js,
                expect_contains,
                ..
            } => {
                if js.trim().is_empty() {
                    return Err(format!("{context}: `eval` requires non-empty `js`"));
                }
                if expect_contains.as_deref().is_some_and(str::is_empty) {
                    return Err(format!(
                        "{context}: `eval.expect_contains` cannot be empty (check env fallback)"
                    ));
                }
                Ok(())
            }
            FlowStep::Screenshot { name } if name.trim().is_empty() => {
                Err(format!("{context}: `screenshot` requires non-empty `name`"))
            }
            _ => Ok(()),
        }
    }

    pub fn label(&self) -> String {
        match self {
            FlowStep::Goto { url, .. } => format!("goto `{url}`"),
            FlowStep::Click { selector, .. } => format!("click `{selector}`"),
            FlowStep::Fill { selector, .. } => format!("fill `{selector}`"),
            FlowStep::Select { selector, .. } => format!("select `{selector}`"),
            FlowStep::Press { key, .. } => format!("press `{key}`"),
            FlowStep::WaitFor {
                selector,
                text,
                not_text,
                url_contains,
                ..
            } => {
                if let Some(s) = selector {
                    format!("wait_for selector `{s}`")
                } else if let Some(t) = text {
                    format!("wait_for text `{t}`")
                } else if let Some(nt) = not_text {
                    format!("wait_for not_text `{nt}`")
                } else if let Some(u) = url_contains {
                    format!("wait_for url `{u}`")
                } else {
                    "wait_for".into()
                }
            }
            FlowStep::Reload { .. } => "reload".into(),
            FlowStep::AssertText { text, .. } => format!("assert_text `{text}`"),
            FlowStep::AssertNotText { text, .. } => format!("assert_not_text `{text}`"),
            FlowStep::AssertSelector { selector, .. } => format!("assert_selector `{selector}`"),
            FlowStep::AssertUrl { .. } => "assert_url".into(),
            FlowStep::AssertCanvasNonBlank { .. } => "assert_canvas_non_blank".into(),
            FlowStep::Eval { .. } => "eval".into(),
            FlowStep::Screenshot { name } => format!("screenshot `{name}`"),
        }
    }
}

/// Shared JS locator resolver with exact-match-first precedence for `role:`,
/// `label:`, and `text:` so `label:Name` never accidentally selects `Last Name`
/// ahead of an exact `Name` label.
const LOCATOR_RESOLVER_JS: &str = r#"
function __riffIsVisible(el) {
  if (!el || !el.isConnected) return false;
  const style = window.getComputedStyle(el);
  if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) {
    return false;
  }
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}
function __riffAccessibleName(el) {
  const aria = el.getAttribute && el.getAttribute('aria-label');
  if (aria && aria.trim()) return aria.trim();
  const labelledBy = el.getAttribute && el.getAttribute('aria-labelledby');
  if (labelledBy) {
    const parts = labelledBy.split(/\s+/).map((id) => {
      const ref = document.getElementById(id);
      return ref ? (ref.innerText || ref.textContent || '').trim() : '';
    }).filter(Boolean);
    if (parts.length) return parts.join(' ');
  }
  if (el.id) {
    const lbl = document.querySelector('label[for="' + CSS.escape(el.id) + '"]');
    if (lbl) return (lbl.innerText || lbl.textContent || '').trim();
  }
  const ph = el.getAttribute && el.getAttribute('placeholder');
  if (ph && ph.trim()) return ph.trim();
  const title = el.getAttribute && el.getAttribute('title');
  if (title && title.trim()) return title.trim();
  if (el.tagName === 'INPUT' && (el.type === 'submit' || el.type === 'button') && el.value) {
    return String(el.value).trim();
  }
  return (el.innerText || '').trim();
}
function __riffMatchesRole(el, role) {
  const explicit = (el.getAttribute && el.getAttribute('role') || '').toLowerCase();
  if (explicit === role) return true;
  const tag = (el.tagName || '').toLowerCase();
  const type = (el.getAttribute && el.getAttribute('type') || '').toLowerCase();
  if (role === 'button') return tag === 'button' || (tag === 'input' && (type === 'submit' || type === 'button' || type === 'reset'));
  if (role === 'link') return tag === 'a' && el.hasAttribute('href');
  if (role === 'textbox') return tag === 'textarea' || (tag === 'input' && (!type || ['text','email','password','search','tel','url','number'].includes(type)));
  if (role === 'checkbox') return tag === 'input' && type === 'checkbox';
  if (role === 'radio') return tag === 'input' && type === 'radio';
  if (role === 'combobox') return tag === 'select';
  if (role === 'heading') return /^h[1-6]$/.test(tag);
  return false;
}
function __riffLabelTarget(lbl) {
  const forId = lbl.getAttribute('for');
  if (forId) {
    const target = document.getElementById(forId);
    if (target && __riffIsVisible(target)) return target;
  }
  const nested = lbl.querySelector('input, textarea, select');
  if (nested && __riffIsVisible(nested)) return nested;
  return null;
}
function __riffResolve(selector) {
  if (selector.startsWith('testid:')) {
    const val = selector.slice('testid:'.length).trim();
    return document.querySelector('[data-testid="' + CSS.escape(val) + '"]');
  }
  if (selector.startsWith('role:')) {
    const rest = selector.slice('role:'.length).trim();
    const m = /^([a-zA-Z0-9_-]+)(?:\[name=(?:'([^']*)'|"([^"]*)"|([^\]]+))\])?$/.exec(rest);
    if (!m) return null;
    const role = m[1].toLowerCase();
    const expectedName = (m[2] ?? m[3] ?? m[4] ?? '').trim();
    const candidates = Array.from(document.querySelectorAll('*')).filter((el) => __riffMatchesRole(el, role) && __riffIsVisible(el));
    if (!expectedName) return candidates[0] || null;
    const exact = candidates.find((el) => __riffAccessibleName(el) === expectedName);
    if (exact) return exact;
    return candidates.find((el) => __riffAccessibleName(el).includes(expectedName)) || null;
  }
  if (selector.startsWith('label:')) {
    const needle = selector.slice('label:'.length).trim();
    const labels = Array.from(document.querySelectorAll('label'));
    // Pass 1: exact <label> text match before any substring match.
    for (const lbl of labels) {
      const txt = (lbl.innerText || '').trim();
      if (txt === needle) {
        const target = __riffLabelTarget(lbl);
        if (target) return target;
      }
    }
    // Pass 2: exact accessible name on form controls.
    const controls = Array.from(document.querySelectorAll('input, textarea, select, [contenteditable="true"]')).filter(__riffIsVisible);
    const exactCtrl = controls.find((el) => __riffAccessibleName(el) === needle);
    if (exactCtrl) return exactCtrl;
    // Pass 3: substring <label> text match, then substring accessible name.
    for (const lbl of labels) {
      const txt = (lbl.innerText || '').trim();
      if (txt.includes(needle)) {
        const target = __riffLabelTarget(lbl);
        if (target) return target;
      }
    }
    return controls.find((el) => __riffAccessibleName(el).includes(needle)) || null;
  }
  if (selector.startsWith('text:')) {
    const needle = selector.slice('text:'.length).trim();
    const interactive = Array.from(document.querySelectorAll('button, a, [role="button"], [role="link"], label, li, option')).filter(__riffIsVisible);
    const exactInteractive = interactive.find((el) => (el.innerText || '').trim() === needle);
    if (exactInteractive) return exactInteractive;
    const partialInteractive = interactive.find((el) => (el.innerText || '').trim().includes(needle));
    if (partialInteractive) return partialInteractive;
    const all = Array.from(document.querySelectorAll('*')).filter((el) => {
      if (!__riffIsVisible(el)) return false;
      const t = (el.innerText || '').trim();
      return t.includes(needle);
    });
    let best = null;
    for (const el of all) {
      if (!best || best.contains(el)) best = el;
    }
    return best;
  }
  return document.querySelector(selector);
}
"#;

/// Processes any `Fetch.requestPaused` events queued on `tab.observer`:
/// - Enforces host/port/mutating policy (`validate_browser_url`) BEFORE the
///   browser sends any hop or subresource request (preventing port widening and
///   cross-origin redirect bypasses).
/// - Injects `tab.profile_headers` ONLY when the request origin matches
///   `tab.profile_origin` (never leaking credentials to third-party or
///   redirected origins).
pub async fn pump_paused_requests(tab: &mut BrowserTab, budget: Duration) -> Result<(), String> {
    if tab.observer.paused_fetch_requests.is_empty() {
        return Ok(());
    }
    let paused = std::mem::take(&mut tab.observer.paused_fetch_requests);
    let step_timeout = budget.min(Duration::from_secs(3));

    for req in paused {
        let is_doc = req.resource_type == "Document";
        let allowed = if req.url.starts_with("data:")
            || req.url.starts_with("blob:")
            || req.url == "about:blank"
        {
            Ok(None)
        } else {
            validate_browser_url_not_cdp(
                &req.url,
                &tab.settings,
                tab.is_mutating_flow && is_doc,
                Some(tab.debug_port),
            )
            .map(Some)
        };

        match allowed {
            Ok(maybe_url) => {
                let mut params = json!({ "requestId": req.request_id });
                if !tab.profile_headers.is_empty()
                    && let Some(ref parsed) = maybe_url
                    && let Some(ref allowed_origin) = tab.profile_origin
                    && url_origin_key(parsed) == *allowed_origin
                {
                    let mut merged: BTreeMap<String, String> = req.headers;
                    for (k, v) in &tab.profile_headers {
                        merged.insert(k.clone(), v.clone());
                    }
                    let hdr_list: Vec<Value> = merged
                        .into_iter()
                        .map(|(name, value)| json!({ "name": name, "value": value }))
                        .collect();
                    params["headers"] = Value::Array(hdr_list);
                }
                tab.conn
                    .send_fire_and_forget("Fetch.continueRequest", params, step_timeout)
                    .await?;
            }
            Err(reason) => {
                tab.observer.policy_violations.push(reason);
                tab.conn
                    .send_fire_and_forget(
                        "Fetch.failRequest",
                        json!({
                            "requestId": req.request_id,
                            "errorReason": "BlockedByClient"
                        }),
                        step_timeout,
                    )
                    .await?;
            }
        }
    }
    Ok(())
}

pub fn url_origin_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port_or_known_default() {
        Some(p) => format!("{}://{host}:{p}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

async fn wait_for_condition_pumping<F>(
    tab: &mut BrowserTab,
    timeout: Duration,
    poll_slice: Duration,
    mut predicate: F,
) -> Result<bool, String>
where
    F: FnMut(&PageObserver) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        pump_paused_requests(tab, Duration::from_secs(2)).await?;
        if predicate(&tab.observer) {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        let slice = remaining.min(poll_slice);
        let _ = tab
            .conn
            .wait_until(slice, Duration::from_millis(20), &mut tab.observer, |obs| {
                !obs.paused_fetch_requests.is_empty() || predicate(obs)
            })
            .await?;
    }
}

/// Bounded wait for finite network requests to finish and stay quiet.
/// Returns `Err` listing still-pending URLs if the budget expires before idle.
pub async fn wait_for_network_idle_strict(
    tab: &mut BrowserTab,
    network_idle_ms: u64,
    budget: Duration,
) -> Result<(), String> {
    if network_idle_ms == 0 {
        return Ok(());
    }
    let quiet = Duration::from_millis(network_idle_ms);
    let settled = wait_for_condition_pumping(tab, budget, Duration::from_millis(35), |obs| {
        obs.is_network_idle(quiet)
    })
    .await?;
    if !settled {
        let pending = tab.observer.pending_blocking_urls(5);
        if pending.is_empty() {
            return Err(format!(
                "network_idle_timeout: network did not remain idle for {network_idle_ms}ms within {}ms",
                budget.as_millis()
            ));
        }
        return Err(format!(
            "network_idle_timeout: {} request(s) still pending after {}ms: {}",
            pending.len(),
            budget.as_millis(),
            pending.join(", ")
        ));
    }
    Ok(())
}

pub async fn navigate_and_settle_tab(
    tab: &mut BrowserTab,
    url: &str,
    wait_ms: u64,
    network_idle_ms: u64,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    validate_browser_url_not_cdp(
        url,
        &tab.settings,
        tab.is_mutating_flow,
        Some(tab.debug_port),
    )?;

    tab.observer.reset_load_flag();
    let rem = remaining_budget(deadline, "Page.navigate")?;
    let nav_res = send_command_pumping(tab, "Page.navigate", json!({ "url": url }), rem).await?;
    if let Some(err_text) = nav_res.get("errorText").and_then(Value::as_str)
        && !err_text.is_empty()
    {
        return Err(format!("browser navigation to `{url}` failed: {err_text}"));
    }

    let rem_load = remaining_budget(deadline, "Page.loadEventFired")?;
    let loaded = wait_for_condition_pumping(tab, rem_load, Duration::from_millis(25), |obs| {
        obs.load_fired || !obs.policy_violations.is_empty()
    })
    .await?;
    if !tab.observer.policy_violations.is_empty() {
        return Err(format!(
            "security_policy: {}",
            tab.observer.policy_violations.join("; ")
        ));
    }
    if !loaded {
        return Err(format!(
            "timed out waiting for Page.loadEventFired on `{url}`"
        ));
    }

    if wait_ms > 0 {
        let rem_wait = deadline.saturating_duration_since(tokio::time::Instant::now());
        let pause = Duration::from_millis(wait_ms).min(rem_wait);
        if !pause.is_zero() {
            let _ = wait_for_condition_pumping(tab, pause, Duration::from_millis(25), |_| false)
                .await?;
        }
    }

    if network_idle_ms > 0 {
        let rem_idle = remaining_budget(deadline, "network_idle")?;
        wait_for_network_idle_strict(tab, network_idle_ms, rem_idle).await?;
    }

    let rem_drain = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_millis(250));
    if !rem_drain.is_zero() {
        tab.conn
            .drain_events_bounded(Duration::from_millis(25), rem_drain, &mut tab.observer)
            .await?;
        pump_paused_requests(tab, rem_drain).await?;
    }

    // Re-validate final post-redirect document URL against host/port/flow policy!
    let rem_loc = remaining_budget(deadline, "post-navigation location check")?;
    let final_url = tab
        .conn
        .evaluate_js_string_with_timeout("window.location.href || ''", rem_loc, &mut tab.observer)
        .await?;
    if !final_url.is_empty() && final_url != "about:blank" {
        validate_browser_url_not_cdp(
            &final_url,
            &tab.settings,
            tab.is_mutating_flow,
            Some(tab.debug_port),
        )
        .map_err(|e| format!("post-redirect URL rejected (`{url}` -> `{final_url}`): {e}"))?;
    }
    Ok(final_url)
}

pub async fn reload_and_settle_tab(
    tab: &mut BrowserTab,
    wait_ms: u64,
    network_idle_ms: u64,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    tab.observer.reset_load_flag();
    let rem = remaining_budget(deadline, "Page.reload")?;
    send_command_pumping(tab, "Page.reload", json!({ "ignoreCache": false }), rem).await?;

    let rem_load = remaining_budget(deadline, "Page.loadEventFired after reload")?;
    let loaded = wait_for_condition_pumping(tab, rem_load, Duration::from_millis(25), |obs| {
        obs.load_fired || !obs.policy_violations.is_empty()
    })
    .await?;
    if !tab.observer.policy_violations.is_empty() {
        return Err(format!(
            "security_policy: {}",
            tab.observer.policy_violations.join("; ")
        ));
    }
    if !loaded {
        return Err("timed out waiting for Page.loadEventFired after reload".into());
    }

    if wait_ms > 0 {
        let rem_wait = deadline.saturating_duration_since(tokio::time::Instant::now());
        let pause = Duration::from_millis(wait_ms).min(rem_wait);
        if !pause.is_zero() {
            let _ = wait_for_condition_pumping(tab, pause, Duration::from_millis(25), |_| false)
                .await?;
        }
    }

    if network_idle_ms > 0 {
        let rem_idle = remaining_budget(deadline, "network_idle after reload")?;
        wait_for_network_idle_strict(tab, network_idle_ms, rem_idle).await?;
    }

    let rem_drain = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_millis(250));
    if !rem_drain.is_zero() {
        tab.conn
            .drain_events_bounded(Duration::from_millis(25), rem_drain, &mut tab.observer)
            .await?;
        pump_paused_requests(tab, rem_drain).await?;
    }

    let rem_loc = remaining_budget(deadline, "post-reload location check")?;
    let final_url = tab
        .conn
        .evaluate_js_string_with_timeout("window.location.href || ''", rem_loc, &mut tab.observer)
        .await?;
    if !final_url.is_empty() && final_url != "about:blank" {
        validate_browser_url_not_cdp(
            &final_url,
            &tab.settings,
            tab.is_mutating_flow,
            Some(tab.debug_port),
        )?;
    }
    Ok(final_url)
}

/// Sends a CDP RPC while concurrently answering any `Fetch.requestPaused`
/// events that arrive before the RPC response (preventing deadlock when
/// `Fetch.enable` is active during `Page.navigate` or `Runtime.evaluate`).
pub async fn send_command_pumping(
    tab: &mut BrowserTab,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    if !tab.fetch_intercept_enabled {
        return tab
            .conn
            .call_with_timeout(method, params, timeout, &mut tab.observer)
            .await;
    }
    // Pump any already-queued paused requests before sending the RPC, then execute
    // with bounded slices so Fetch.requestPaused events arriving mid-RPC never stall.
    pump_paused_requests(tab, timeout.min(Duration::from_secs(2))).await?;
    tab.conn
        .call_with_timeout(method, params, timeout, &mut tab.observer)
        .await
}

pub async fn execute_click(
    tab: &mut BrowserTab,
    selector: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    let probe_js = format!(
        r#"(() => {{
          {LOCATOR_RESOLVER_JS}
          const el = __riffResolve({sel_json});
          if (!el) return {{ ready: false, reason: 'element not found' }};
          if (!__riffIsVisible(el)) return {{ ready: false, reason: 'element not visible' }};
          if (el.disabled || el.getAttribute('aria-disabled') === 'true') {{
            return {{ ready: false, reason: 'element is disabled' }};
          }}
          const cs = window.getComputedStyle(el);
          if (cs && cs.pointerEvents === 'none') {{
            return {{ ready: false, reason: 'element has pointer-events: none' }};
          }}
          el.scrollIntoView({{ block: 'center', inline: 'center' }});
          const r = el.getBoundingClientRect();
          const cx = r.left + r.width / 2;
          const cy = r.top + r.height / 2;
          const top = document.elementFromPoint(cx, cy);
          // Require hit target to exist and be the element itself or a descendant (NEVER an ancestor or null).
          if (!top) {{
            return {{ ready: false, reason: 'element center outside viewport or hit-test returned null' }};
          }}
          if (top !== el && !el.contains(top)) {{
            const blocker = (top.tagName || 'EL') + (top.id ? '#' + top.id : '');
            return {{ ready: false, reason: 'element occluded by ' + blocker }};
          }}
          return {{ ready: true, x: cx, y: cy }};
        }})()"#
    );

    let (x, y) = loop {
        let rem = remaining_budget(deadline, &format!("click `{selector}`"))?;
        let res = tab
            .conn
            .evaluate_js_with_timeout(&probe_js, rem, &mut tab.observer)
            .await?;
        if res.get("ready").and_then(Value::as_bool) == Some(true) {
            let x = res.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = res.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            break (x, y);
        }
        let reason = res
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("not actionable");
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "action_timeout: click `{selector}` failed after {}ms ({reason})",
                timeout.as_millis()
            ));
        }
        let sleep_rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(60));
        let _ = wait_for_condition_pumping(tab, sleep_rem, Duration::from_millis(25), |_| false)
            .await?;
    };

    let rem = remaining_budget(deadline, "mouseMoved")?;
    tab.conn
        .call_with_timeout(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
            rem,
            &mut tab.observer,
        )
        .await?;
    let rem = remaining_budget(deadline, "mousePressed")?;
    tab.conn
        .call_with_timeout(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            rem,
            &mut tab.observer,
        )
        .await?;
    let rem = remaining_budget(deadline, "mouseReleased")?;
    tab.conn
        .call_with_timeout(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            rem,
            &mut tab.observer,
        )
        .await?;

    let drain_cap = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_millis(150));
    if !drain_cap.is_zero() {
        tab.conn
            .drain_events_bounded(Duration::from_millis(30), drain_cap, &mut tab.observer)
            .await?;
        pump_paused_requests(tab, drain_cap).await?;
    }
    Ok(())
}

pub async fn execute_fill(
    tab: &mut BrowserTab,
    selector: &str,
    value: &str,
    expected_origin: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    // C1: Verify active origin matches the expected target origin BEFORE typing
    // potentially sensitive credentials into a redirected cross-origin page.
    if let Some(exp_orig) = expected_origin {
        let rem = remaining_budget(deadline, "fill origin check")?;
        let cur_url = tab
            .conn
            .evaluate_js_string_with_timeout("window.location.href || ''", rem, &mut tab.observer)
            .await?;
        let actual_origin = Url::parse(&cur_url)
            .map(|u| url_origin_key(&u))
            .unwrap_or_default();
        if actual_origin != exp_orig {
            return Err(format!(
                "security_policy: refusing to fill `{selector}` on unexpected cross-origin page (`{exp_orig}` -> `{actual_origin}`)"
            ));
        }
    }
    let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    let val_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
    let exp_orig_json = serde_json::to_string(&expected_origin).map_err(|e| e.to_string())?;

    // C1: Check origin atomically inside `focus_clear_js` on EVERY polling attempt
    // (closing async client-redirect TOCTOU between entry check and element readiness).
    let origin_helper_js = r#"
function __riffCurrentOriginKey() {
  const proto = String(window.location.protocol || '').replace(/:$/, '').toLowerCase();
  const host = String(window.location.hostname || '').toLowerCase();
  const port = window.location.port || (proto === 'https' ? '443' : (proto === 'http' ? '80' : ''));
  return port ? (proto + '://' + host + ':' + port) : (proto + '://' + host);
}
"#;

    let focus_clear_js = format!(
        r#"(() => {{
          {origin_helper_js}
          const expOrigin = {exp_orig_json};
          if (expOrigin) {{
            const curOrigin = __riffCurrentOriginKey();
            if (curOrigin !== expOrigin) {{
              return {{ ready: false, fatal: true, reason: 'security_policy: refusing to fill on unexpected cross-origin page (' + expOrigin + ' -> ' + curOrigin + ')' }};
            }}
          }}
          {LOCATOR_RESOLVER_JS}
          const el = __riffResolve({sel_json});
          if (!el) return {{ ready: false, reason: 'element not found' }};
          if (!__riffIsVisible(el)) return {{ ready: false, reason: 'element not visible' }};
          if (el.disabled || el.readOnly || el.getAttribute('aria-disabled') === 'true') {{
            return {{ ready: false, reason: 'element disabled or readonly' }};
          }}
          const tag = (el.tagName || '').toLowerCase();
          const nonTextTypes = new Set(['button','submit','reset','checkbox','radio','file','image','range','color','hidden']);
          const inputType = (el.getAttribute('type') || 'text').toLowerCase();
          const isEditable =
            (tag === 'input' && !nonTextTypes.has(inputType)) ||
            tag === 'textarea' ||
            el.isContentEditable === true;
          if (!isEditable) {{
            return {{ ready: false, reason: 'target <' + tag + '> is not a text-editable control' }};
          }}
          el.scrollIntoView({{ block: 'center', inline: 'center' }});
          el.focus();
          if (document.activeElement !== el) {{
            return {{ ready: false, reason: 'element could not receive focus' }};
          }}
          if (tag === 'input' || tag === 'textarea') {{
            const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
            const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
            if (setter) setter.call(el, '');
            else el.value = '';
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
          }} else if (el.isContentEditable) {{
            el.textContent = '';
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
          }}
          if (expOrigin) {{
            const curOrigin2 = __riffCurrentOriginKey();
            if (curOrigin2 !== expOrigin) {{
              return {{ ready: false, fatal: true, reason: 'security_policy: origin changed during fill preparation (' + expOrigin + ' -> ' + curOrigin2 + ')' }};
            }}
          }}
          // Re-verify focus after dispatching the clear input event so an input handler
          // that shifted focus cannot divert Input.insertText into another element.
          if (document.activeElement !== el) {{
            el.focus();
            if (document.activeElement !== el || el.disabled || el.readOnly || !__riffIsVisible(el)) {{
              return {{ ready: false, reason: 'element lost focus after clearing input' }};
            }}
          }}
          return {{ ready: true, tag }};
        }})()"#
    );

    loop {
        let rem = remaining_budget(deadline, &format!("fill `{selector}`"))?;
        let res = tab
            .conn
            .evaluate_js_with_timeout(&focus_clear_js, rem, &mut tab.observer)
            .await?;
        if res.get("ready").and_then(Value::as_bool) == Some(true) {
            break;
        }
        let reason = res
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("not editable");
        if res.get("fatal").and_then(Value::as_bool) == Some(true) {
            return Err(reason.to_string());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "action_timeout: fill `{selector}` failed after {}ms ({reason})",
                timeout.as_millis()
            ));
        }
        let sleep_rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(60));
        let _ = wait_for_condition_pumping(tab, sleep_rem, Duration::from_millis(25), |_| false)
            .await?;
    }

    if !value.is_empty() {
        let rem = remaining_budget(deadline, "Input.insertText")?;
        tab.conn
            .call_with_timeout(
                "Input.insertText",
                json!({ "text": value }),
                rem,
                &mut tab.observer,
            )
            .await?;
    }

    // Dispatch change and wait two animation frames so React/Vue controlled
    // state commits (or reverts!) before verifying final rendered value AND origin.
    let verify_js = format!(
        r#"(async () => {{
          {origin_helper_js}
          const expOrigin = {exp_orig_json};
          if (expOrigin) {{
            const curOrigin = __riffCurrentOriginKey();
            if (curOrigin !== expOrigin) {{
              return {{ ok: false, reason: 'security_policy: origin changed after input (' + expOrigin + ' -> ' + curOrigin + ')' }};
            }}
          }}
          {LOCATOR_RESOLVER_JS}
          const el = __riffResolve({sel_json});
          if (!el) return {{ ok: false, reason: 'element disappeared after input' }};
          const expected = {val_json};
          const tag = (el.tagName || '').toLowerCase();
          if (tag === 'input' || tag === 'textarea') {{
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
          }}
          await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
          const after = __riffResolve({sel_json});
          if (!after) return {{ ok: false, reason: 'element disappeared after re-render' }};
          const actual = (tag === 'input' || tag === 'textarea')
            ? String(after.value ?? '')
            : String(after.textContent ?? '');
          if (actual !== expected) {{
            return {{ ok: false, reason: 'controlled input did not keep expected value (actualLen=' + actual.length + ', expectedLen=' + expected.length + ')' }};
          }}
          return {{ ok: true }};
        }})()"#
    );
    let rem = remaining_budget(deadline, "fill verification")?;
    let verify = tab
        .conn
        .evaluate_js_with_timeout(&verify_js, rem, &mut tab.observer)
        .await?;
    if verify.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = verify
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("value mismatch");
        return Err(format!(
            "fill_value_mismatch: fill `{selector}` failed ({reason})"
        ));
    }

    let drain_cap = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_millis(120));
    if !drain_cap.is_zero() {
        tab.conn
            .drain_events_bounded(Duration::from_millis(25), drain_cap, &mut tab.observer)
            .await?;
        pump_paused_requests(tab, drain_cap).await?;
    }
    Ok(())
}

pub async fn execute_select(
    tab: &mut BrowserTab,
    selector: &str,
    value: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    let val_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
          {LOCATOR_RESOLVER_JS}
          const el = __riffResolve({sel_json});
          if (!el) return {{ ok: false, reason: 'element not found' }};
          if (!__riffIsVisible(el)) return {{ ok: false, reason: 'element not visible' }};
          if (el.disabled || el.getAttribute('aria-disabled') === 'true') {{
            return {{ ok: false, reason: 'select element is disabled' }};
          }}
          if ((el.tagName || '').toLowerCase() !== 'select') {{
            return {{ ok: false, reason: 'target is not a <select> element' }};
          }}
          const want = {val_json};
          const opt = Array.from(el.options).find((o) => o.value === want || (o.textContent || '').trim() === want);
          if (!opt) return {{ ok: false, reason: 'option not found' }};
          if (opt.disabled || (opt.parentElement && opt.parentElement.tagName === 'OPTGROUP' && opt.parentElement.disabled)) {{
            return {{ ok: false, reason: 'target option or optgroup is disabled' }};
          }}
          el.value = opt.value;
          el.dispatchEvent(new Event('input', {{ bubbles: true }}));
          el.dispatchEvent(new Event('change', {{ bubbles: true }}));
          if (el.value !== opt.value) return {{ ok: false, reason: 'select rejected value' }};
          return {{ ok: true }};
        }})()"#
    );
    loop {
        let rem = remaining_budget(deadline, &format!("select `{selector}`"))?;
        let res = tab
            .conn
            .evaluate_js_with_timeout(&js, rem, &mut tab.observer)
            .await?;
        if res.get("ok").and_then(Value::as_bool) == Some(true) {
            let drain_cap = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(120));
            if !drain_cap.is_zero() {
                tab.conn
                    .drain_events_bounded(Duration::from_millis(25), drain_cap, &mut tab.observer)
                    .await?;
            }
            return Ok(());
        }
        let reason = res
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("select failed");
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "action_timeout: select `{selector}` failed ({reason})"
            ));
        }
        let sleep_rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(60));
        let _ = wait_for_condition_pumping(tab, sleep_rem, Duration::from_millis(25), |_| false)
            .await?;
    }
}

pub async fn execute_press(
    tab: &mut BrowserTab,
    key: &str,
    selector: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    if let Some(sel) = selector {
        let sel_json = serde_json::to_string(sel).map_err(|e| e.to_string())?;
        let js = format!(
            r#"(() => {{
              {LOCATOR_RESOLVER_JS}
              const el = __riffResolve({sel_json});
              if (!el || !__riffIsVisible(el) || el.disabled) return false;
              el.focus();
              return document.activeElement === el;
            }})()"#
        );
        loop {
            let rem = remaining_budget(deadline, &format!("press `{key}` focus"))?;
            if tab
                .conn
                .evaluate_js_with_timeout(&js, rem, &mut tab.observer)
                .await?
                .as_bool()
                == Some(true)
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "action_timeout: press `{key}` could not focus `{sel}`"
                ));
            }
            let sleep_rem = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(60));
            let _ =
                wait_for_condition_pumping(tab, sleep_rem, Duration::from_millis(25), |_| false)
                    .await?;
        }
    }

    let (code, vk, text) = match key {
        "Enter" => ("Enter", 13, Some("\r")),
        "Tab" => ("Tab", 9, None),
        "Escape" => ("Escape", 27, None),
        "Backspace" => ("Backspace", 8, None),
        "Delete" => ("Delete", 46, None),
        "Space" | " " => ("Space", 32, Some(" ")),
        "ArrowDown" => ("ArrowDown", 40, None),
        "ArrowUp" => ("ArrowUp", 38, None),
        "ArrowLeft" => ("ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", 39, None),
        other => (other, 0, if other.len() == 1 { Some(other) } else { None }),
    };

    let mut down = json!({
        "type": "keyDown",
        "key": key,
        "code": code,
        "windowsVirtualKeyCode": vk,
    });
    if let Some(t) = text {
        down["text"] = json!(t);
    }
    let rem = remaining_budget(deadline, "keyDown")?;
    tab.conn
        .call_with_timeout("Input.dispatchKeyEvent", down, rem, &mut tab.observer)
        .await?;
    let rem = remaining_budget(deadline, "keyUp")?;
    tab.conn
        .call_with_timeout(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
            }),
            rem,
            &mut tab.observer,
        )
        .await?;

    let drain_cap = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_millis(120));
    if !drain_cap.is_zero() {
        tab.conn
            .drain_events_bounded(Duration::from_millis(25), drain_cap, &mut tab.observer)
            .await?;
        pump_paused_requests(tab, drain_cap).await?;
    }
    Ok(())
}

pub async fn execute_wait_for(
    tab: &mut BrowserTab,
    selector: Option<&str>,
    text: Option<&str>,
    not_text: Option<&str>,
    url_contains: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut all_ok = true;
        let mut unmet = String::new();

        if let Some(sel) = selector {
            let rem = remaining_budget(deadline, "wait_for selector")?;
            let sel_json = serde_json::to_string(sel).map_err(|e| e.to_string())?;
            let js = format!(
                r#"(() => {{
                  {LOCATOR_RESOLVER_JS}
                  const el = __riffResolve({sel_json});
                  return Boolean(el && __riffIsVisible(el));
                }})()"#
            );
            if tab
                .conn
                .evaluate_js_with_timeout(&js, rem, &mut tab.observer)
                .await?
                .as_bool()
                != Some(true)
            {
                all_ok = false;
                unmet = format!("selector `{sel}` not visible");
            }
        }

        if all_ok && (text.is_some() || not_text.is_some() || url_contains.is_some()) {
            let rem = remaining_budget(deadline, "wait_for text/url")?;
            let expect_list: Vec<String> = text.into_iter().map(str::to_string).collect();
            let forbid_list: Vec<String> = not_text.into_iter().map(str::to_string).collect();
            let snap = inspect_page_health_with_assertions(
                &mut tab.conn,
                &mut tab.observer,
                &forbid_list,
                &expect_list,
                rem,
            )
            .await?;
            if !snap.missing_expect.is_empty() {
                all_ok = false;
                unmet = format!("text `{}` not present", snap.missing_expect[0]);
            }
            if all_ok && !snap.matched_forbid.is_empty() {
                all_ok = false;
                unmet = format!("forbidden text `{}` still present", snap.matched_forbid[0]);
            }
            if all_ok
                && let Some(sub) = url_contains
                && !snap.url.contains(sub)
            {
                all_ok = false;
                unmet = format!("url `{}` missing `{sub}`", snap.url);
            }
        }

        if all_ok {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "action_timeout: wait_for timed out after {}ms ({unmet})",
                timeout.as_millis()
            ));
        }
        let sleep_rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(80));
        let _ = wait_for_condition_pumping(tab, sleep_rem, Duration::from_millis(30), |_| false)
            .await?;
    }
}

pub async fn check_selector_exists(
    tab: &mut BrowserTab,
    selector: &str,
    require_visible: bool,
    timeout: Duration,
) -> Result<(), String> {
    let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
          {LOCATOR_RESOLVER_JS}
          const el = __riffResolve({sel_json});
          if (!el) return {{ ok: false, reason: 'not found' }};
          if ({require_visible} && !__riffIsVisible(el)) return {{ ok: false, reason: 'not visible' }};
          return {{ ok: true }};
        }})()"#
    );
    let res = tab
        .conn
        .evaluate_js_with_timeout(&js, timeout, &mut tab.observer)
        .await?;
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        let reason = res
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("missing");
        Err(format!(
            "assertion_failed: selector `{selector}` check failed ({reason})"
        ))
    }
}

/// Evaluates `contains` / `not_contains` strictly against full rendered
/// `innerText` inside the page (never truncating at 64 KiB and never falling
/// back to hidden `textContent`).
pub async fn assert_rendered_text(
    tab: &mut BrowserTab,
    selector: Option<&str>,
    needle: &str,
    expect_present: bool,
    timeout: Duration,
) -> Result<(), String> {
    let needle_json = serde_json::to_string(needle).map_err(|e| e.to_string())?;
    let js = if let Some(sel) = selector {
        let sel_json = serde_json::to_string(sel).map_err(|e| e.to_string())?;
        format!(
            r#"(() => {{
              {LOCATOR_RESOLVER_JS}
              const el = __riffResolve({sel_json});
              if (!el) return {{ found: false, present: false }};
              const vis = __riffIsVisible(el) && __riffIsVisible(document.body);
              const t = vis && typeof el.innerText === 'string' ? el.innerText : '';
              return {{ found: true, present: t.includes({needle_json}) }};
            }})()"#
        )
    } else {
        format!(
            r#"(() => {{
              const isVis = (el) => {{
                if (!el) return false;
                const st = window.getComputedStyle(el);
                return !!st && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') > 0;
              }};
              const body = document.body;
              const vis = isVis(document.documentElement) && isVis(body);
              const t = vis && body && typeof body.innerText === 'string' ? body.innerText : '';
              return {{ found: true, present: t.includes({needle_json}) }};
            }})()"#
        )
    };
    let res = tab
        .conn
        .evaluate_js_with_timeout(&js, timeout, &mut tab.observer)
        .await?;
    if res.get("found").and_then(Value::as_bool) != Some(true) {
        return Err(format!(
            "assertion_failed: selector `{}` not found",
            selector.unwrap_or("body")
        ));
    }
    let present = res.get("present").and_then(Value::as_bool).unwrap_or(false);
    if expect_present && !present {
        return Err(format!(
            "assertion_failed: expected rendered text `{needle}` not found"
        ));
    }
    if !expect_present && present {
        return Err(format!(
            "assertion_failed: forbidden rendered text `{needle}` was present"
        ));
    }
    Ok(())
}

/// Captures raw PNG bytes from the active page via CDP `Page.captureScreenshot`.
pub async fn capture_screenshot_png_bytes(
    conn: &mut CdpConn,
    observer: &mut PageObserver,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let shot = conn
        .call_with_timeout(
            "Page.captureScreenshot",
            json!({ "format": "png", "fromSurface": true }),
            timeout.min(Duration::from_secs(10)),
            observer,
        )
        .await?;
    let b64 = shot
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "Page.captureScreenshot returned no base64 data".to_string())?;
    decode_base64(b64)
}

/// Persists already-captured PNG bytes atomically under
/// `.riff/evidence/runs/<run_id>/screenshots/<safe_probe>__<opaque_slot>.png`.
pub fn write_screenshot_artifact_bytes(
    png_bytes: &[u8],
    workspace_root: &Path,
    run_id: &str,
    probe_id: &str,
    opaque_slot: &str,
) -> Result<String, String> {
    let safe_probe = sanitize_filename_token(probe_id);
    let safe_slot = sanitize_filename_token(opaque_slot);
    let probe_prefix = if safe_probe == probe_id {
        safe_probe
    } else {
        let hash = fnv1a_32(probe_id.as_bytes());
        format!("{safe_probe}-{hash:06x}")
    };
    let filename = format!("{probe_prefix}__{safe_slot}.png");
    let rel = format!("{EVIDENCE_DIR_REL}/runs/{run_id}/screenshots/{filename}");
    let full = ensure_no_symlink_components(workspace_root, Path::new(&rel))?;
    if let Some(parent) = full.parent() {
        ensure_private_dir(parent)
            .map_err(|e| format!("cannot create screenshot dir {}: {e}", parent.display()))?;
    }
    write_private_file_atomic(&full, png_bytes)?;
    Ok(rel)
}

/// Captures a PNG screenshot from the active page and persists it atomically
/// under `.riff/evidence/runs/<run_id>/screenshots/<safe_probe>__<opaque_slot>.png`.
///
/// Callers pass opaque slot IDs (`r0001`, `s003-01`) rather than raw route/user
/// strings so secrets can never leak into filenames and distinct routes
/// (`/a/b` vs `/a_b`) never collide.
pub async fn capture_screenshot_artifact(
    conn: &mut CdpConn,
    observer: &mut PageObserver,
    workspace_root: &Path,
    run_id: &str,
    probe_id: &str,
    opaque_slot: &str,
    timeout: Duration,
) -> Result<String, String> {
    let png_bytes = capture_screenshot_png_bytes(conn, observer, timeout).await?;
    write_screenshot_artifact_bytes(&png_bytes, workspace_root, run_id, probe_id, opaque_slot)
}

/// Runs deterministic post-settle DOM visual/UX checks configured in
/// [`VisualAuditConfig`] (`forbid_stuck_text`, `check_no_overlap`,
/// `check_no_clipped_overflow`, `forbid_empty_cards`).
pub async fn run_dom_visual_audit(
    conn: &mut CdpConn,
    observer: &mut PageObserver,
    config: &VisualAuditConfig,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    if !config.has_dom_checks() {
        return Ok(Vec::new());
    }

    let stuck_json = serde_json::to_string(&config.forbid_stuck_text).map_err(|e| e.to_string())?;
    let check_overlap = config.check_no_overlap;
    let check_overflow = config.check_no_clipped_overflow;
    let forbid_empty = config.forbid_empty_cards;

    let js = format!(
        r#"(() => {{
          const stuckNeedles = {stuck_json};
          const checkOverlap = {check_overlap};
          const checkOverflow = {check_overflow};
          const forbidEmpty = {forbid_empty};

          function cssVisible(el) {{
            if (!el || !el.isConnected) return false;
            if (typeof el.checkVisibility === 'function') {{
              try {{
                if (!el.checkVisibility({{ checkOpacity: true, checkVisibilityCSS: true }})) {{
                  return false;
                }}
              }} catch (_e) {{}}
            }}
            let cur = el;
            while (cur && cur.nodeType === 1) {{
              const tag = (cur.tagName || '').toLowerCase();
              if (tag === 'dialog' && !cur.open) return false;
              const parent = cur.parentElement;
              if (parent && (parent.tagName || '').toLowerCase() === 'details' && !parent.open) {{
                const firstSummary = parent.querySelector(':scope > summary');
                if (cur !== firstSummary) return false;
              }}
              const st = window.getComputedStyle(cur);
              if (!st) return false;
              if (
                st.display === 'none' ||
                st.visibility === 'hidden' ||
                st.visibility === 'collapse' ||
                st.contentVisibility === 'hidden' ||
                parseFloat(st.opacity || '1') <= 0.01
              ) {{
                return false;
              }}
              if (st.clip === 'rect(0px, 0px, 0px, 0px)') return false;
              cur = parent;
            }}
            return true;
          }}

          function describeEl(el) {{
            const tag = (el.tagName || 'el').toLowerCase();
            const id = el.id ? '#' + el.id : '';
            const testid = el.getAttribute && el.getAttribute('data-testid');
            const label = (
              (el.getAttribute && el.getAttribute('aria-label')) ||
              (el.innerText || '').trim() ||
              (el.value !== undefined && el.value !== null ? String(el.value).trim() : '') ||
              (el.getAttribute && el.getAttribute('alt')) ||
              (el.getAttribute && el.getAttribute('title')) ||
              (el.getAttribute && el.getAttribute('placeholder')) ||
              ''
            ).replace(/\s+/g, ' ').slice(0, 40);
            const parts = [tag + id];
            if (testid) parts.push('[data-testid="' + testid + '"]');
            if (label) parts.push('"' + label + '"');
            return parts.join(' ');
          }}

          function clipsElement(anc, el, elPos) {{
            if (elPos === 'fixed') {{
              const ast = window.getComputedStyle(anc);
              return Boolean(
                ast && (
                  (ast.transform && ast.transform !== 'none') ||
                  (ast.filter && ast.filter !== 'none') ||
                  (ast.perspective && ast.perspective !== 'none')
                )
              );
            }}
            if (elPos === 'absolute') {{
              const op = el.offsetParent;
              if (op && anc !== op && !anc.contains(op)) return false;
            }}
            return true;
          }}

          function clippedRect(el) {{
            const r = el.getBoundingClientRect();
            let left = r.left;
            let top = r.top;
            let right = r.right;
            let bottom = r.bottom;
            const elStyle = window.getComputedStyle(el);
            const elPos = elStyle ? elStyle.position : 'static';
            let anc = el.parentElement;
            while (anc && anc.nodeType === 1 && anc !== document.documentElement) {{
              if (clipsElement(anc, el, elPos)) {{
                const ast = window.getComputedStyle(anc);
                if (ast) {{
                  const ox = ast.overflowX;
                  const oy = ast.overflowY;
                  if (ox === 'hidden' || ox === 'clip' || ox === 'scroll' || ox === 'auto') {{
                    const ar = anc.getBoundingClientRect();
                    left = Math.max(left, ar.left);
                    right = Math.min(right, ar.right);
                  }}
                  if (oy === 'hidden' || oy === 'clip' || oy === 'scroll' || oy === 'auto') {{
                    const ar = anc.getBoundingClientRect();
                    top = Math.max(top, ar.top);
                    bottom = Math.min(bottom, ar.bottom);
                  }}
                }}
              }}
              anc = anc.parentElement;
            }}
            return {{
              left,
              top,
              right,
              bottom,
              width: Math.max(0, right - left),
              height: Math.max(0, bottom - top),
            }};
          }}

          const stuckMatches = [];
          if (stuckNeedles.length > 0 && cssVisible(document.documentElement) && cssVisible(document.body)) {{
            const text = document.body && typeof document.body.innerText === 'string'
              ? document.body.innerText.toLowerCase()
              : '';
            for (const needle of stuckNeedles) {{
              if (needle && text.includes(String(needle).toLowerCase())) {{
                stuckMatches.push(String(needle));
              }}
            }}
          }}

          function isInertOrAriaHidden(el) {{
            return Boolean(
              el && typeof el.closest === 'function' && el.closest('[aria-hidden="true"], [inert]')
            );
          }}

          function hasFixedOrStickyLayer(el) {{
            let cur = el;
            while (cur && cur.nodeType === 1 && cur !== document.documentElement) {{
              const st = window.getComputedStyle(cur);
              if (st && (st.position === 'fixed' || st.position === 'sticky')) {{
                return true;
              }}
              cur = cur.parentElement;
            }}
            return false;
          }}

          const overlaps = [];
          let omittedOverlaps = 0;
          if (checkOverlap) {{
            const pageScrolled =
              (window.scrollY || window.pageYOffset || 0) > 0 ||
              (window.scrollX || window.pageXOffset || 0) > 0;
            const sel = 'button, a[href], input:not([type="hidden"]), select, textarea, [role="button"], [role="tab"]';
            const nodes = Array.from(document.querySelectorAll(sel));
            const items = [];
            for (const el of nodes) {{
              if (items.length >= 300) break;
              if (!cssVisible(el) || isInertOrAriaHidden(el)) continue;
              const raw = el.getBoundingClientRect();
              if (raw.width < 8 || raw.height < 8) continue;
              const vis = clippedRect(el);
              if (vis.width < 8 || vis.height < 8) continue;
              const tag = (el.tagName || '').toLowerCase();
              const role = (el.getAttribute && el.getAttribute('role') || '').toLowerCase();
              const st = window.getComputedStyle(el);
              const padL = st ? Math.max(0, parseFloat(st.paddingLeft || '0') || 0) : 0;
              const padR = st ? Math.max(0, parseFloat(st.paddingRight || '0') || 0) : 0;
              const padT = st ? Math.max(0, parseFloat(st.paddingTop || '0') || 0) : 0;
              const padB = st ? Math.max(0, parseFloat(st.paddingBottom || '0') || 0) : 0;
              items.push({{
                el,
                tag,
                role,
                r: vis,
                padL,
                padR,
                padT,
                padB,
                modal: el.closest('dialog[open], [aria-modal="true"]'),
                fixedLayer: hasFixedOrStickyLayer(el),
              }});
            }}
            function isTextInputItem(it) {{
              return it.tag === 'input' || it.tag === 'textarea';
            }}
            function isAdornmentControlItem(it) {{
              return it.tag === 'button' || it.tag === 'a' || it.role === 'button';
            }}
            function effectiveRectForPair(it, other) {{
              if (isTextInputItem(it) && isAdornmentControlItem(other)) {{
                const left = Math.min(it.r.right, it.r.left + it.padL);
                const right = Math.max(left, it.r.right - it.padR);
                const top = Math.min(it.r.bottom, it.r.top + it.padT);
                const bottom = Math.max(top, it.r.bottom - it.padB);
                return {{ left, right, top, bottom }};
              }}
              return it.r;
            }}
            for (let i = 0; i < items.length; i++) {{
              const a = items[i];
              for (let j = i + 1; j < items.length; j++) {{
                const b = items[j];
                if (a.modal !== b.modal) continue;
                if (pageScrolled && a.fixedLayer !== b.fixedLayer) continue;
                if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
                const ar = effectiveRectForPair(a, b);
                const br = effectiveRectForPair(b, a);
                const iw = Math.min(ar.right, br.right) - Math.max(ar.left, br.left);
                const ih = Math.min(ar.bottom, br.bottom) - Math.max(ar.top, br.top);
                if (iw >= 6 && ih >= 6) {{
                  if (overlaps.length < 10) {{
                    overlaps.push({{
                      a: describeEl(a.el),
                      b: describeEl(b.el),
                      w: Math.round(iw),
                      h: Math.round(ih),
                    }});
                  }} else {{
                    omittedOverlaps++;
                  }}
                }}
              }}
            }}
          }}

          const overflows = [];
          let omittedOverflows = 0;
          if (checkOverflow) {{
            const docEl = document.documentElement;
            const innerW = window.innerWidth || 0;
            if (docEl && innerW > 0 && docEl.scrollWidth > innerW + 8) {{
              overflows.push(
                'horizontal page overflow (scrollWidth=' +
                Math.round(docEl.scrollWidth) +
                'px > innerWidth=' +
                Math.round(innerW) +
                'px + 8px)'
              );
            }}
            const textSel = 'button, a[href], [role="button"], [role="tab"], h1, h2, h3, h4, p, label, span';
            const nodes = Array.from(document.querySelectorAll(textSel));
            let scanned = 0;
            for (const el of nodes) {{
              if (scanned >= 300) break;
              if (!cssVisible(el) || isInertOrAriaHidden(el)) continue;
              const tag = (el.tagName || '').toLowerCase();
              if (tag === 'span' && el.parentElement) {{
                const pt = (el.parentElement.tagName || '').toLowerCase();
                if (['button', 'a', 'h1', 'h2', 'h3', 'h4', 'p', 'label'].includes(pt)) continue;
              }}
              const raw = el.getBoundingClientRect();
              if (raw.width < 8 || raw.height < 8) continue;
              const txt = (el.innerText || '').trim();
              if (!txt) continue;
              scanned++;

              const elStyle = window.getComputedStyle(el);
              const elPos = elStyle ? elStyle.position : 'static';
              let clippedReason = null;
              let insideHorizScroller = false;
              let insideVertScroller = false;
              let anc = el.parentElement;
              while (anc && anc.nodeType === 1 && anc !== document.documentElement) {{
                const ast = window.getComputedStyle(anc);
                if (ast) {{
                  if (ast.overflowX === 'auto' || ast.overflowX === 'scroll') {{
                    insideHorizScroller = true;
                  }}
                  if (ast.overflowY === 'auto' || ast.overflowY === 'scroll') {{
                    insideVertScroller = true;
                  }}
                }}
                if (anc.getAttribute('aria-hidden') !== 'true' && clipsElement(anc, el, elPos) && ast) {{
                  const oxHidden =
                    !insideHorizScroller && (ast.overflowX === 'hidden' || ast.overflowX === 'clip');
                  const oyHidden =
                    !insideVertScroller && (ast.overflowY === 'hidden' || ast.overflowY === 'clip');
                  if (oxHidden || oyHidden) {{
                    const ar = anc.getBoundingClientRect();
                    if (ar.width >= 8 && ar.height >= 8) {{
                      if (oxHidden && (raw.right <= ar.left + 1 || raw.left >= ar.right - 1)) {{
                        clippedReason = describeEl(el) + ' clipped horizontally outside ' + describeEl(anc);
                        break;
                      }}
                      if (oyHidden && (raw.bottom <= ar.top + 1 || raw.top >= ar.bottom - 1)) {{
                        clippedReason = describeEl(el) + ' clipped vertically outside ' + describeEl(anc);
                        break;
                      }}
                    }}
                  }}
                }}
                anc = anc.parentElement;
              }}
              if (!clippedReason && !insideHorizScroller && innerW > 0) {{
                if (
                  raw.right <= 0 ||
                  (raw.left >= innerW && (elPos === 'fixed' || (docEl && docEl.scrollWidth <= innerW + 8)))
                ) {{
                  clippedReason =
                    describeEl(el) +
                    ' clipped outside viewport (left=' +
                    Math.round(raw.left) +
                    ', right=' +
                    Math.round(raw.right) +
                    ', viewportWidth=' +
                    Math.round(innerW) +
                    ')';
                }}
              }}
              if (clippedReason) {{
                if (overflows.length < 10) {{
                  overflows.push(clippedReason);
                }} else {{
                  omittedOverflows++;
                }}
              }}
            }}
          }}

          const emptyCards = [];
          let omittedEmptyCards = 0;
          function pushEmpty(entry) {{
            if (emptyCards.length < 12) {{
              emptyCards.push(entry);
            }} else {{
              omittedEmptyCards++;
            }}
          }}

          if (forbidEmpty) {{
            // 1. Visible broken <img> (`complete && naturalWidth === 0`)
            for (const img of Array.from(document.querySelectorAll('img'))) {{
              if (!cssVisible(img)) continue;
              if (img.complete && img.naturalWidth === 0) {{
                pushEmpty({{
                  kind: 'broken_img',
                  desc: describeEl(img),
                  src: String(img.currentSrc || img.getAttribute('src') || ''),
                }});
              }}
            }}

            // 2. Zero-size or all-transparent / blank visible <canvas>
            const blankCanvases = new Set();
            const lostIds = Array.isArray(window.__riffWebglLost) ? window.__riffWebglLost : [];
            const lostEls =
              window.__riffWebglLostEls && typeof window.__riffWebglLostEls.has === 'function'
                ? window.__riffWebglLostEls
                : null;
            const lostElCount = Number(window.__riffWebglLostElCount || 0);
            for (const canvas of Array.from(document.querySelectorAll('canvas'))) {{
              if (!cssVisible(canvas)) continue;
              const cr = canvas.getBoundingClientRect();
              const bw = canvas.width || 0;
              const bh = canvas.height || 0;
              if (bw < 2 || bh < 2 || cr.width < 2 || cr.height < 2) {{
                blankCanvases.add(canvas);
                pushEmpty({{
                  kind: 'zero_canvas',
                  desc: describeEl(canvas) + ' (backing=' + bw + 'x' + bh + ', box=' + Math.round(cr.width) + 'x' + Math.round(cr.height) + 'px)',
                  src: '',
                }});
                continue;
              }}
              let ctx2d = null;
              try {{
                ctx2d = canvas.getContext('2d');
              }} catch (_e) {{
                ctx2d = null;
              }}
              if (ctx2d) {{
                try {{
                  const sw = Math.min(64, bw);
                  const sh = Math.min(64, bh);
                  const tmp = document.createElement('canvas');
                  tmp.width = sw;
                  tmp.height = sh;
                  const tctx = tmp.getContext('2d');
                  tctx.drawImage(canvas, 0, 0, sw, sh);
                  const data = tctx.getImageData(0, 0, sw, sh).data;
                  const colors = new Set();
                  let nonTransparent = 0;
                  for (let i = 0; i < data.length; i += 4) {{
                    const a = data[i + 3];
                    if (a > 0) nonTransparent++;
                    const q = ((data[i] >> 3) << 15) | ((data[i + 1] >> 3) << 10) | ((data[i + 2] >> 3) << 5) | (a >> 3);
                    colors.add(q);
                    if (nonTransparent > 0 && colors.size >= 4) break;
                  }}
                  if (nonTransparent === 0) {{
                    blankCanvases.add(canvas);
                    pushEmpty({{
                      kind: 'transparent_canvas',
                      desc: describeEl(canvas) + ' (' + Math.round(cr.width) + 'x' + Math.round(cr.height) + 'px)',
                      src: '',
                    }});
                  }} else if (cr.width >= 20 && cr.height >= 20 && colors.size <= 1) {{
                    blankCanvases.add(canvas);
                    pushEmpty({{
                      kind: 'blank_canvas',
                      desc: describeEl(canvas) + ' (' + Math.round(cr.width) + 'x' + Math.round(cr.height) + 'px uniform fill)',
                      src: '',
                    }});
                  }}
                }} catch (_e) {{
                  // Cross-origin tainted 2D canvas already has drawn content; do not falsely flag.
                }}
              }} else if (
                (lostEls && lostEls.has(canvas)) ||
                (canvas.id && lostIds.includes(canvas.id)) ||
                (!canvas.id && lostElCount === 0 && lostIds.includes('canvas'))
              ) {{
                blankCanvases.add(canvas);
                pushEmpty({{
                  kind: 'webgl_lost_canvas',
                  desc: describeEl(canvas),
                  src: '',
                }});
              }}
            }}

            // 3. Explicit `[data-card]` / `[role="region"]` containers >= 80x80 with empty text & no rendered media
            for (const card of Array.from(document.querySelectorAll('[data-card], [role="region"]'))) {{
              if (!cssVisible(card)) continue;
              const r = card.getBoundingClientRect();
              if (r.width < 80 || r.height < 80) continue;
              if ((card.innerText || '').trim().length > 0) continue;

              let hasMedia = false;
              for (const img of Array.from(card.querySelectorAll('img'))) {{
                if (cssVisible(img) && img.complete && img.naturalWidth > 0) {{
                  const ir = img.getBoundingClientRect();
                  if (ir.width >= 4 && ir.height >= 4) {{
                    hasMedia = true;
                    break;
                  }}
                }}
              }}
              if (!hasMedia) {{
                for (const c of Array.from(card.querySelectorAll('canvas'))) {{
                  if (cssVisible(c) && !blankCanvases.has(c) && (c.width || 0) >= 2 && (c.height || 0) >= 2) {{
                    const cr = c.getBoundingClientRect();
                    if (cr.width >= 8 && cr.height >= 8) {{
                      hasMedia = true;
                      break;
                    }}
                  }}
                }}
              }}
              if (!hasMedia) {{
                for (const s of Array.from(card.querySelectorAll('svg'))) {{
                  if (cssVisible(s) && s.querySelector('path,circle,rect,polygon,line,polyline,ellipse,text,image,use')) {{
                    const sr = s.getBoundingClientRect();
                    if (sr.width >= 8 && sr.height >= 8) {{
                      hasMedia = true;
                      break;
                    }}
                  }}
                }}
              }}
              if (!hasMedia) {{
                for (const v of Array.from(card.querySelectorAll('video'))) {{
                  if (cssVisible(v) && v.readyState >= 2) {{
                    const vr = v.getBoundingClientRect();
                    if (vr.width >= 8 && vr.height >= 8) {{
                      hasMedia = true;
                      break;
                    }}
                  }}
                }}
              }}
              if (!hasMedia) {{
                const bgNodes = [card, ...Array.from(card.querySelectorAll('*')).slice(0, 64)];
                for (const bn of bgNodes) {{
                  if (!cssVisible(bn)) continue;
                  const bst = window.getComputedStyle(bn);
                  if (bst && bst.backgroundImage && bst.backgroundImage.includes('url(')) {{
                    const br = bn.getBoundingClientRect();
                    if (br.width >= 16 && br.height >= 16) {{
                      hasMedia = true;
                      break;
                    }}
                  }}
                }}
              }}
              if (!hasMedia) {{
                pushEmpty({{
                  kind: 'empty_container',
                  desc: describeEl(card) + ' (' + Math.round(r.width) + 'x' + Math.round(r.height) + 'px)',
                  src: '',
                }});
              }}
            }}
          }}

          return {{
            stuckMatches,
            overlaps,
            omittedOverlaps,
            overflows,
            omittedOverflows,
            emptyCards,
            omittedEmptyCards,
          }};
        }})()"#
    );

    let val = conn
        .evaluate_js_with_timeout(&js, timeout, observer)
        .await?;

    let mut findings = Vec::new();

    if let Some(arr) = val.get("stuckMatches").and_then(Value::as_array) {
        for item in arr {
            if let Some(needle) = item.as_str() {
                findings.push(format!(
                    "stuck_text: visible page still displays forbidden text `{needle}`"
                ));
            }
        }
    }

    if let Some(arr) = val.get("overlaps").and_then(Value::as_array) {
        for item in arr {
            let a = item.get("a").and_then(Value::as_str).unwrap_or("element");
            let b = item.get("b").and_then(Value::as_str).unwrap_or("element");
            let w = item.get("w").and_then(Value::as_u64).unwrap_or(0);
            let h = item.get("h").and_then(Value::as_u64).unwrap_or(0);
            findings.push(format!(
                "ui_overlap: {a} overlaps {b} (intersection {w}x{h}px)"
            ));
        }
    }
    if let Some(omitted) = val.get("omittedOverlaps").and_then(Value::as_u64)
        && omitted > 0
    {
        findings.push(format!(
            "ui_overlap: ... (+{omitted} more overlapping pair(s) omitted)"
        ));
    }

    if let Some(arr) = val.get("overflows").and_then(Value::as_array) {
        for item in arr {
            if let Some(msg) = item.as_str() {
                findings.push(format!("clipped_overflow: {msg}"));
            }
        }
    }
    if let Some(omitted) = val.get("omittedOverflows").and_then(Value::as_u64)
        && omitted > 0
    {
        findings.push(format!(
            "clipped_overflow: ... (+{omitted} more clipped element(s) omitted)"
        ));
    }

    if let Some(arr) = val.get("emptyCards").and_then(Value::as_array) {
        for item in arr {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("empty");
            let desc = item.get("desc").and_then(Value::as_str).unwrap_or("card");
            let src = item.get("src").and_then(Value::as_str).unwrap_or("");
            match kind {
                "broken_img" => {
                    if src.is_empty() {
                        findings.push(format!("empty_card: broken <img> {desc} (missing src)"));
                    } else {
                        let safe_src = redact_url(src);
                        findings.push(format!("empty_card: broken <img> {desc} (src={safe_src})"));
                    }
                }
                "zero_canvas" => {
                    findings.push(format!("empty_card: zero-size <canvas> {desc}"));
                }
                "transparent_canvas" => {
                    findings.push(format!("empty_card: all-transparent <canvas> {desc}"));
                }
                "blank_canvas" => {
                    findings.push(format!("empty_card: blank <canvas> {desc}"));
                }
                "webgl_lost_canvas" => {
                    findings.push(format!("empty_card: webglcontextlost <canvas> {desc}"));
                }
                _ => {
                    findings.push(format!(
                        "empty_card: visible card {desc} has empty text and no rendered media"
                    ));
                }
            }
        }
    }
    if let Some(omitted) = val.get("omittedEmptyCards").and_then(Value::as_u64)
        && omitted > 0
    {
        findings.push(format!(
            "empty_card: ... (+{omitted} more empty card/media finding(s) omitted)"
        ));
    }

    Ok(findings)
}

struct TempDirCleanup(std::path::PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_private_visual_tmp_dir(prefix: &str) -> Result<TempDirCleanup, String> {
    let base = riff_home().join("tmp");
    if let Ok(meta) = std::fs::symlink_metadata(&base)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing symlinked visual check tmp base {}",
            base.display()
        ));
    }
    let dir = base.join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
    ensure_private_dir(&dir)
        .map_err(|e| format!("cannot create visual check tmp dir {}: {e}", dir.display()))?;
    Ok(TempDirCleanup(dir))
}

/// Runs an optional bounded external visual/VLM critic command with
/// `RIFF_SCREENSHOT_PATH`, `RIFF_ROUTE_URL` (redacted), and `RIFF_PROBE_ID`.
///
/// Returns `Ok(None)` when the command exits 0, or `Ok(Some(finding))` with a
/// scrubbed/bounded summary on timeout or non-zero exit.
pub fn run_visual_check_cmd(
    cmd: &str,
    screenshot_path: &Path,
    route_url: &str,
    probe_id: &str,
    workspace_root: &Path,
    timeout: Duration,
    extra_secrets: &[String],
) -> Result<Option<String>, String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let log_dir_guard = create_private_visual_tmp_dir("visual-check-log")?;

    let mut envs = BTreeMap::new();
    envs.insert(
        "RIFF_SCREENSHOT_PATH".into(),
        screenshot_path.to_string_lossy().into_owned(),
    );
    envs.insert(
        "RIFF_ROUTE_URL".into(),
        scrub_text(&redact_url(route_url), extra_secrets),
    );
    envs.insert("RIFF_PROBE_ID".into(), probe_id.to_string());

    let outcome = run_command_bounded(
        trimmed,
        workspace_root,
        &envs,
        &log_dir_guard.0,
        &format!("visual-{probe_id}"),
        timeout,
    )?;

    if outcome.timed_out {
        return Ok(Some(format!(
            "visual_check_cmd: timed out after {}ms",
            timeout.as_millis()
        )));
    }
    if outcome.exit_code == Some(0) {
        return Ok(None);
    }

    let mut combined = String::new();
    if !outcome.stderr.trim().is_empty() {
        combined.push_str(outcome.stderr.trim());
    }
    if !outcome.stdout.trim().is_empty() {
        if !combined.is_empty() {
            combined.push_str(" | ");
        }
        combined.push_str(outcome.stdout.trim());
    }
    let scrubbed = scrub_text(&combined, extra_secrets);
    let compact = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary = if compact.is_empty() {
        "no output".to_string()
    } else if compact.chars().count() > 384 {
        let mut s: String = compact.chars().take(384).collect();
        s.push_str("...[truncated]");
        s
    } else {
        compact
    };
    let code_str = outcome
        .exit_code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".into());
    Ok(Some(format!(
        "visual_check_cmd: exited with status {code_str}: {summary}"
    )))
}

/// Runs `visual_check_cmd` asynchronously (offloading the blocking child-process
/// wait to a Tokio blocking thread) against already-captured `png_bytes`,
/// managing a private temporary PNG file under `$RIFF_HOME/tmp/` that is
/// always cleaned up on drop.
pub async fn evaluate_visual_check_cmd_async(
    cmd: String,
    png_bytes: Vec<u8>,
    route_url: String,
    probe_id: String,
    workspace_root: std::path::PathBuf,
    timeout: Duration,
    extra_secrets: Vec<String>,
) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || {
        let tmp_dir_guard = create_private_visual_tmp_dir("visual-check-shot")?;
        let tmp_png = tmp_dir_guard.0.join("shot.png");
        write_private_file_atomic(&tmp_png, &png_bytes)?;
        run_visual_check_cmd(
            &cmd,
            &tmp_png,
            &route_url,
            &probe_id,
            &workspace_root,
            timeout,
            &extra_secrets,
        )
    })
    .await
    .map_err(|e| format!("visual_check_cmd worker panicked: {e}"))?
}

pub async fn assert_canvas_step(
    conn: &mut CdpConn,
    observer: &mut PageObserver,
    selector: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    verify_canvas_non_blank(conn, observer, selector, timeout).await
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h & 0x00ff_ffff
}

fn remaining_budget(deadline: tokio::time::Instant, op: &str) -> Result<Duration, String> {
    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    if rem.is_zero() {
        Err(format!("timed out before `{op}`"))
    } else {
        Ok(rem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::scratch_dir;
    use std::time::Instant;

    #[test]
    fn visual_audit_config_defaults_and_roundtrips() {
        let def = VisualAuditConfig::default();
        assert!(!def.has_dom_checks());
        assert!(!def.has_visual_cmd());
        assert!(!def.has_any_checks());

        let parsed: VisualAuditConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, def);

        let full = VisualAuditConfig {
            max_request_ms: Some(150),
            forbid_stuck_text: vec!["正在读取三维文件".into(), "Loading...".into()],
            check_no_overlap: true,
            check_no_clipped_overflow: true,
            forbid_empty_cards: true,
            visual_check_cmd: Some("true".into()),
        };
        assert!(full.has_dom_checks());
        assert!(full.has_visual_cmd());
        assert!(full.has_any_checks());
        let json = serde_json::to_string(&full).unwrap();
        let back: VisualAuditConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, full);
    }

    #[test]
    fn visual_check_cmd_supports_pass_fail_timeout_and_secret_scrubbing() {
        use riff_core::test_env::{TEST_ENV_LOCK, TempHome};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("visual-check-cmd-home");
        let ws = scratch_dir("visual-check-cmd");
        let shot = ws.join("shot.png");
        std::fs::write(&shot, b"\x89PNG\r\n\x1a\n").unwrap();

        // 1. Pass case verifies env vars (and redacted RIFF_ROUTE_URL):
        let pass_cmd = r#"test -f "$RIFF_SCREENSHOT_PATH" && test "$RIFF_PROBE_ID" = "p-vis" && printf '%s' "$RIFF_ROUTE_URL" | grep -vq "secret_tok_999""#;
        let pass_res = run_visual_check_cmd(
            pass_cmd,
            &shot,
            "http://127.0.0.1:3000/studio?token=secret_tok_999&mode=3d",
            "p-vis",
            &ws,
            Duration::from_secs(5),
            &[],
        )
        .unwrap();
        assert_eq!(
            pass_res, None,
            "passing visual_check_cmd should return None"
        );

        // 2. Fail case scrubs both built-in credentials AND extra_secrets from stdout/stderr:
        let fail_cmd = r#"echo "FAIL overlapping toolbar token=sk-proj-abcdefghijklmnopqrstuvwxyz012345 custom=MY_SUPER_SECRET_42" >&2; exit 2"#;
        let fail_res = run_visual_check_cmd(
            fail_cmd,
            &shot,
            "http://127.0.0.1:3000/studio",
            "p-vis",
            &ws,
            Duration::from_secs(5),
            &["MY_SUPER_SECRET_42".into()],
        )
        .unwrap()
        .expect("non-zero exit must produce finding");
        assert!(fail_res.contains("visual_check_cmd"), "{fail_res}");
        assert!(fail_res.contains("status 2"), "{fail_res}");
        assert!(fail_res.contains("overlapping toolbar"), "{fail_res}");
        assert!(
            !fail_res.contains("abcdefghijklmnopqrstuvwxyz012345"),
            "built-in credential leaked: {fail_res}"
        );
        assert!(
            !fail_res.contains("MY_SUPER_SECRET_42"),
            "extra secret leaked: {fail_res}"
        );

        // 3. Timeout case bounds wall time and kills the child process group:
        let start = Instant::now();
        let timeout_res = run_visual_check_cmd(
            "sleep 10",
            &shot,
            "http://127.0.0.1:3000/studio",
            "p-vis",
            &ws,
            Duration::from_millis(200),
            &[],
        )
        .unwrap()
        .expect("timed-out command must produce finding");
        assert!(timeout_res.contains("timed out"), "{timeout_res}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn visual_check_cmd_isolates_tmp_from_workspace_symlinks_and_scrubs_extra_secrets_in_route_url()
    {
        use riff_core::test_env::{TEST_ENV_LOCK, TempHome};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("visual-check-symlink-and-url");
        let base = scratch_dir("visual-check-symlink-ws");
        let ws = base.join("workspace");
        let escape_target = base.join("outside-target");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(&escape_target).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&escape_target, ws.join(".riff/tmp")).unwrap();
        }

        let extra_secrets = vec![
            "PATH_SECRET_VAL_8899".to_string(),
            "QUERY_SECRET_VAL_7766".to_string(),
        ];
        let route_url = "http://127.0.0.1:3000/tenant/PATH_SECRET_VAL_8899/studio?k=QUERY_SECRET_VAL_7766&mode=3d";

        let cmd = r#"test -f "$RIFF_SCREENSHOT_PATH" && printf '%s' "$RIFF_ROUTE_URL" | grep -vq "PATH_SECRET_VAL_8899" && printf '%s' "$RIFF_ROUTE_URL" | grep -vq "QUERY_SECRET_VAL_7766" && printf '%s' "$RIFF_ROUTE_URL" | grep -q "\[REDACTED\]""#;
        let res = riff_core::runtime::block_on(evaluate_visual_check_cmd_async(
            cmd.to_string(),
            b"\x89PNG\r\n\x1a\n".to_vec(),
            route_url.to_string(),
            "p-vis-sec".to_string(),
            ws.clone(),
            Duration::from_secs(5),
            extra_secrets,
        ))
        .unwrap();
        assert_eq!(
            res, None,
            "RIFF_ROUTE_URL must scrub extra_secrets from path and non-standard query params"
        );

        // Symlinked `.riff/tmp` target outside workspace must stay completely empty!
        let outside_entries: Vec<_> = std::fs::read_dir(&escape_target)
            .unwrap()
            .flatten()
            .collect();
        assert!(
            outside_entries.is_empty(),
            "visual_check_cmd must never follow workspace `.riff/tmp` symlink: {outside_entries:?}"
        );

        // Private per-call dirs under `$RIFF_HOME/tmp/` must be cleaned up on drop!
        let tmp_base = riff_home().join("tmp");
        let leaked: Vec<_> = std::fs::read_dir(&tmp_base)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("visual-check-"))
            .collect();
        assert!(
            leaked.is_empty(),
            "per-call visual-check tmp dirs must be cleaned up: {leaked:?}"
        );
    }
}
