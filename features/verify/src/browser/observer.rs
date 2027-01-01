//! White-box browser telemetry observer: tracks Runtime/Console/Log errors,
//! HTTP 4xx/5xx responses, failed subresource/API/EventSource/WebSocket
//! requests, finite-request network idle quiescence, rendered-text blank-screen
//! & full-text assertions, and visible/unoccluded WebGL/2D Canvas verification.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use riff_core::redact::{REDACTED, is_credential_key, redact_text};
use riff_core::settings::BrowserSettings;

use crate::browser::actions::url_origin_key;
use crate::browser::cdp::{CdpConn, CdpEventSink};
use crate::browser::pool::validate_browser_url;
use crate::harness::is_loopback_host;

const MAX_TRACKED_REQUESTS: usize = 1_024;
const MAX_ERRORS_PER_CATEGORY: usize = 64;

/// Small init script injected via `Page.addScriptToEvaluateOnNewDocument` so
/// WebGL context loss is captured deterministically across all pages.
pub const WEBGL_WATCH_INIT_SCRIPT: &str = r#"(() => {
  if (window.__riffWebglHooked) return;
  window.__riffWebglHooked = true;
  window.__riffWebglLost = [];
  window.__riffWebglLostEls = typeof WeakSet === 'function' ? new WeakSet() : null;
  window.__riffWebglLostElCount = 0;
  window.addEventListener('webglcontextlost', (e) => {
    const target = e && e.target ? e.target : null;
    const id = target && target.id ? target.id : 'canvas';
    window.__riffWebglLost.push(String(id));
    if (target && window.__riffWebglLostEls) {
      try {
        window.__riffWebglLostEls.add(target);
        window.__riffWebglLostElCount += 1;
      } catch (_err) {}
    }
  }, true);
})();"#;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpErrorRecord {
    pub status: u16,
    pub method: String,
    pub url: String,
    pub resource_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedRequestRecord {
    pub url: String,
    pub resource_type: String,
    pub error_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlowRequestRecord {
    pub url: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
struct RequestMeta {
    url: String,
    method: String,
    resource_type: String,
    started_cdp_ts: Option<f64>,
    started_at: Instant,
    status: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct FetchPolicy {
    pub settings: BrowserSettings,
    pub allow_mutating_doc: bool,
    pub profile_origin: Option<String>,
    pub profile_headers: BTreeMap<String, String>,
    pub blocked_loopback_port: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct PausedFetchRequest {
    pub request_id: String,
    pub url: String,
    pub resource_type: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct ObserverConfig {
    pub forbid_console_errors: bool,
    pub forbid_http_status_gte: Option<u16>,
    pub forbid_failed_requests: bool,
    pub ignore_url_patterns: Vec<String>,
    pub max_request_ms: Option<u64>,
}

impl Default for ObserverConfig {
    fn default() -> Self {
        Self {
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: Vec::new(),
            max_request_ms: None,
        }
    }
}

pub struct PageObserver {
    pub config: ObserverConfig,
    pub load_fired: bool,
    /// Metadata for ALL requests (including EventSource/WebSocket) so failure
    /// events always resolve the exact URL without blocking network idle.
    requests: BTreeMap<String, RequestMeta>,
    /// Only finite requests (excluding EventSource/WebSocket) that block network idle.
    blocking_inflight: BTreeSet<String>,
    last_network_activity: Instant,
    pub console_errors: Vec<String>,
    pub http_errors: Vec<HttpErrorRecord>,
    pub failed_requests: Vec<FailedRequestRecord>,
    completed_requests: Vec<SlowRequestRecord>,
    slow_requests_log: Vec<SlowRequestRecord>,
    pub omitted_console_errors: usize,
    pub omitted_http_errors: usize,
    pub omitted_failed_requests: usize,
    pub omitted_slow_requests: usize,
    pub omitted_policy_violations: usize,
    pub paused_fetch_requests: Vec<PausedFetchRequest>,
    pub policy_violations: Vec<String>,
    fetch_policy: Option<FetchPolicy>,
    pending_cdp_commands: Vec<(&'static str, Value)>,
}

impl PageObserver {
    pub fn new(config: ObserverConfig) -> Self {
        Self {
            config,
            load_fired: false,
            requests: BTreeMap::new(),
            blocking_inflight: BTreeSet::new(),
            last_network_activity: Instant::now(),
            console_errors: Vec::new(),
            http_errors: Vec::new(),
            failed_requests: Vec::new(),
            completed_requests: Vec::new(),
            slow_requests_log: Vec::new(),
            omitted_console_errors: 0,
            omitted_http_errors: 0,
            omitted_failed_requests: 0,
            omitted_slow_requests: 0,
            omitted_policy_violations: 0,
            paused_fetch_requests: Vec::new(),
            policy_violations: Vec::new(),
            fetch_policy: None,
            pending_cdp_commands: Vec::new(),
        }
    }

    pub fn with_fetch_policy(mut self, policy: FetchPolicy) -> Self {
        self.fetch_policy = Some(policy);
        self
    }

    pub fn reset_load_flag(&mut self) {
        self.load_fired = false;
        self.blocking_inflight.clear();
        self.last_network_activity = Instant::now();
    }

    /// Marks fresh user interaction activity so a subsequent network-idle wait
    /// observes a full new quiet window instead of inheriting stale pre-action time.
    pub fn touch_network_activity(&mut self) {
        self.last_network_activity = Instant::now();
    }

    pub fn clear_violations(&mut self) {
        self.console_errors.clear();
        self.http_errors.clear();
        self.failed_requests.clear();
        self.slow_requests_log.clear();
        self.omitted_console_errors = 0;
        self.omitted_http_errors = 0;
        self.omitted_failed_requests = 0;
        self.omitted_slow_requests = 0;
        self.omitted_policy_violations = 0;
        self.policy_violations.clear();
    }

    /// Returns all completed requests that exceeded `config.max_request_ms`.
    pub fn slow_requests(&self) -> &[SlowRequestRecord] {
        &self.slow_requests_log
    }

    /// Returns the `n` slowest observed finite requests in descending duration
    /// order (always recorded for browser waterfall observability even when
    /// `max_request_ms` is `None`).
    pub fn top_slow_requests(&self, n: usize) -> Vec<SlowRequestRecord> {
        if n == 0 || self.completed_requests.is_empty() {
            return Vec::new();
        }
        let mut sorted = self.completed_requests.clone();
        sorted.sort_by(|a, b| {
            b.duration_ms
                .cmp(&a.duration_ms)
                .then_with(|| a.url.cmp(&b.url))
                .then_with(|| a.method.cmp(&b.method))
        });
        sorted.truncate(n);
        sorted
    }

    fn record_completed_timing(&mut self, meta: &RequestMeta, end_cdp_ts: Option<f64>) {
        if matches!(meta.resource_type.as_str(), "EventSource" | "WebSocket") {
            return;
        }
        if meta.url.is_empty() || meta.url == "about:blank" || self.should_ignore_url(&meta.url) {
            return;
        }
        let duration_ms = compute_duration_ms(meta.started_cdp_ts, end_cdp_ts, meta.started_at);
        let rec = SlowRequestRecord {
            url: redact_url(&meta.url),
            method: meta.method.clone(),
            status: meta.status,
            duration_ms,
        };

        if self.completed_requests.len() < MAX_TRACKED_REQUESTS {
            self.completed_requests.push(rec.clone());
        } else if let Some((min_idx, min_rec)) = self
            .completed_requests
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| r.duration_ms)
            && rec.duration_ms > min_rec.duration_ms
        {
            self.completed_requests[min_idx] = rec.clone();
        }

        if let Some(max_ms) = self.config.max_request_ms
            && duration_ms > max_ms
        {
            if self.slow_requests_log.len() < MAX_ERRORS_PER_CATEGORY {
                self.slow_requests_log.push(rec);
            } else {
                self.omitted_slow_requests += 1;
            }
        }
    }

    fn push_policy_violation(&mut self, msg: String) {
        if self.policy_violations.len() < MAX_ERRORS_PER_CATEGORY {
            self.policy_violations.push(truncate_error(msg, 4_096));
        } else {
            self.omitted_policy_violations += 1;
        }
    }

    fn insert_request_meta(&mut self, req_id: String, meta: RequestMeta) {
        if self.requests.len() >= MAX_TRACKED_REQUESTS {
            let evict_key = self
                .requests
                .keys()
                .find(|k| !self.blocking_inflight.contains(*k))
                .cloned()
                .or_else(|| self.requests.keys().next().cloned());
            if let Some(key) = evict_key {
                self.requests.remove(&key);
            }
        }
        self.requests.insert(req_id, meta);
    }

    pub fn is_network_idle(&self, quiet: Duration) -> bool {
        self.blocking_inflight.is_empty() && self.last_network_activity.elapsed() >= quiet
    }

    pub fn pending_blocking_urls(&self, limit: usize) -> Vec<String> {
        self.blocking_inflight
            .iter()
            .take(limit)
            .filter_map(|id| {
                self.requests
                    .get(id)
                    .map(|m| format!("{} {}", m.method, m.url))
            })
            .collect()
    }

    pub fn push_console_error(&mut self, msg: String) {
        if self.console_errors.len() < MAX_ERRORS_PER_CATEGORY {
            // Keep a generous 4 KiB cap at ingestion so downstream secret scrubbing
            // redacts full tokens BEFORE final 512-char report truncation (C3).
            self.console_errors.push(truncate_error(msg, 4_096));
        } else {
            self.omitted_console_errors += 1;
        }
    }

    fn push_http_error(&mut self, rec: HttpErrorRecord) {
        if self.http_errors.len() < MAX_ERRORS_PER_CATEGORY {
            self.http_errors.push(rec);
        } else {
            self.omitted_http_errors += 1;
        }
    }

    fn push_failed_request(&mut self, rec: FailedRequestRecord) {
        if self.failed_requests.len() < MAX_ERRORS_PER_CATEGORY {
            self.failed_requests.push(rec);
        } else {
            self.omitted_failed_requests += 1;
        }
    }

    pub fn collect_violations(&self) -> Vec<String> {
        let mut out = Vec::new();
        for pv in &self.policy_violations {
            out.push(format!("security_policy: {pv}"));
        }
        if self.config.forbid_console_errors {
            for err in &self.console_errors {
                out.push(format!("console_error: {err}"));
            }
            if self.omitted_console_errors > 0 {
                out.push(format!(
                    "console_error: ... (+{} more omitted)",
                    self.omitted_console_errors
                ));
            }
        }
        if self.config.forbid_http_status_gte.is_some() {
            for h in &self.http_errors {
                out.push(format!(
                    "http_error: {} {} -> {} ({})",
                    h.method, h.url, h.status, h.resource_type
                ));
            }
            if self.omitted_http_errors > 0 {
                out.push(format!(
                    "http_error: ... (+{} more omitted)",
                    self.omitted_http_errors
                ));
            }
        }
        if self.config.forbid_failed_requests {
            for f in &self.failed_requests {
                out.push(format!(
                    "failed_request: {} ({}) -> {}",
                    f.url, f.resource_type, f.error_text
                ));
            }
            if self.omitted_failed_requests > 0 {
                out.push(format!(
                    "failed_request: ... (+{} more omitted)",
                    self.omitted_failed_requests
                ));
            }
        }
        if let Some(max_ms) = self.config.max_request_ms {
            for s in &self.slow_requests_log {
                let status_str = s
                    .status
                    .map(|code| format!(" status={code}"))
                    .unwrap_or_default();
                out.push(format!(
                    "slow_request: {} {}{} took {}ms (max {}ms)",
                    s.method, s.url, status_str, s.duration_ms, max_ms
                ));
            }
            if self.omitted_slow_requests > 0 {
                out.push(format!(
                    "slow_request: ... (+{} more omitted)",
                    self.omitted_slow_requests
                ));
            }
        }
        out
    }

    fn should_ignore_url(&self, url: &str) -> bool {
        if url.is_empty() || url.starts_with("data:") || url.starts_with("blob:") {
            return true;
        }
        if url_is_favicon(url) {
            return true;
        }
        self.config
            .ignore_url_patterns
            .iter()
            .any(|pat| url_matches_pattern(url, pat))
    }

    fn already_recorded_network_url(&self, url: &str) -> bool {
        if url.is_empty() {
            return false;
        }
        self.http_errors.iter().any(|h| h.url == url)
            || self.failed_requests.iter().any(|f| f.url == url)
    }
}

impl CdpEventSink for PageObserver {
    fn on_event(&mut self, method: &str, params: &Value) {
        match method {
            "Page.loadEventFired" => {
                self.load_fired = true;
            }
            "Fetch.requestPaused" => {
                if let Some(req_id) = params.get("requestId").and_then(Value::as_str) {
                    let url = params
                        .pointer("/request/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let req_method = params
                        .pointer("/request/method")
                        .and_then(Value::as_str)
                        .unwrap_or("GET")
                        .to_ascii_uppercase();
                    let resource_type = params
                        .get("resourceType")
                        .and_then(Value::as_str)
                        .unwrap_or("Other")
                        .to_string();
                    let mut headers = BTreeMap::new();
                    if let Some(obj) = params
                        .pointer("/request/headers")
                        .and_then(Value::as_object)
                    {
                        for (k, v) in obj {
                            if let Some(s) = v.as_str() {
                                headers.insert(k.clone(), s.to_string());
                            }
                        }
                    }

                    if let Some(ref policy) = self.fetch_policy {
                        let is_doc = resource_type == "Document";
                        let is_mutating_http = !matches!(req_method.as_str(), "GET" | "HEAD");
                        let allowed = if url.starts_with("data:")
                            || url.starts_with("blob:")
                            || url == "about:blank"
                        {
                            Ok(None)
                        } else {
                            validate_browser_url(
                                &url,
                                &policy.settings,
                                (policy.allow_mutating_doc && is_doc) || is_mutating_http,
                            )
                            .and_then(|parsed| {
                                if let Some(blocked_port) = policy.blocked_loopback_port
                                    && parsed.host_str().is_some_and(is_loopback_host)
                                    && parsed.port_or_known_default() == Some(blocked_port)
                                {
                                    Err(format!(
                                        "browser request `{url}` is blocked from contacting Chrome CDP port {blocked_port}"
                                    ))
                                } else {
                                    Ok(Some(parsed))
                                }
                            })
                        };

                        match allowed {
                            Ok(maybe_url) => {
                                let mut cmd_params = json!({ "requestId": req_id });
                                if !policy.profile_headers.is_empty() {
                                    let same_origin = maybe_url
                                        .as_ref()
                                        .zip(policy.profile_origin.as_ref())
                                        .is_some_and(|(parsed, allowed_origin)| {
                                            url_origin_key(parsed) == *allowed_origin
                                        });
                                    let restricted_names: BTreeSet<String> = policy
                                        .profile_headers
                                        .keys()
                                        .map(|k| k.to_ascii_lowercase())
                                        .collect();
                                    let mut merged: BTreeMap<String, String> = headers
                                        .into_iter()
                                        .filter(|(k, _)| {
                                            !restricted_names.contains(&k.to_ascii_lowercase())
                                        })
                                        .collect();
                                    if same_origin {
                                        for (k, v) in &policy.profile_headers {
                                            merged.insert(k.clone(), v.clone());
                                        }
                                    }
                                    let hdr_list: Vec<Value> = merged
                                        .into_iter()
                                        .map(
                                            |(name, value)| json!({ "name": name, "value": value }),
                                        )
                                        .collect();
                                    cmd_params["headers"] = Value::Array(hdr_list);
                                }
                                self.pending_cdp_commands
                                    .push(("Fetch.continueRequest", cmd_params));
                            }
                            Err(reason) => {
                                self.push_policy_violation(reason);
                                self.pending_cdp_commands.push((
                                    "Fetch.failRequest",
                                    json!({
                                        "requestId": req_id,
                                        "errorReason": "BlockedByClient"
                                    }),
                                ));
                            }
                        }
                    } else {
                        self.paused_fetch_requests.push(PausedFetchRequest {
                            request_id: req_id.to_string(),
                            url,
                            resource_type,
                            headers,
                        });
                    }
                }
            }
            "Network.requestWillBeSent" => {
                if let Some(req_id) = params.get("requestId").and_then(Value::as_str) {
                    let url = params
                        .pointer("/request/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let req_method = params
                        .pointer("/request/method")
                        .and_then(Value::as_str)
                        .unwrap_or("GET")
                        .to_string();
                    let resource_type = params
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("Other")
                        .to_string();
                    let cdp_ts = params.get("timestamp").and_then(Value::as_f64);
                    let is_redirect = params.get("redirectResponse").is_some();

                    let (started_cdp_ts, started_at) =
                        if is_redirect && let Some(prev) = self.requests.get(req_id) {
                            (prev.started_cdp_ts.or(cdp_ts), prev.started_at)
                        } else {
                            (cdp_ts, Instant::now())
                        };

                    let is_long_lived =
                        matches!(resource_type.as_str(), "EventSource" | "WebSocket");
                    self.insert_request_meta(
                        req_id.to_string(),
                        RequestMeta {
                            url,
                            method: req_method,
                            resource_type,
                            started_cdp_ts,
                            started_at,
                            status: None,
                        },
                    );
                    if !is_long_lived {
                        self.blocking_inflight.insert(req_id.to_string());
                        self.last_network_activity = Instant::now();
                    }
                }
            }
            "Network.webSocketCreated" => {
                if let Some(req_id) = params.get("requestId").and_then(Value::as_str) {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.insert_request_meta(
                        req_id.to_string(),
                        RequestMeta {
                            url,
                            method: "GET".into(),
                            resource_type: "WebSocket".into(),
                            started_cdp_ts: params.get("timestamp").and_then(Value::as_f64),
                            started_at: Instant::now(),
                            status: None,
                        },
                    );
                }
            }
            "Network.webSocketFrameError" => {
                let req_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let url = self
                    .requests
                    .get(req_id)
                    .map(|m| m.url.as_str())
                    .unwrap_or("");
                let err_msg = params
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("WebSocket error");
                if !self.should_ignore_url(url) {
                    self.push_failed_request(FailedRequestRecord {
                        url: if url.is_empty() {
                            format!("websocket:{req_id}")
                        } else {
                            url.to_string()
                        },
                        resource_type: "WebSocket".into(),
                        error_text: truncate_error(err_msg.to_string(), 256),
                    });
                }
            }
            "Network.responseReceived" => {
                let req_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let resp_url = params.pointer("/response/url").and_then(Value::as_str);
                let status = params
                    .pointer("/response/status")
                    .and_then(Value::as_u64)
                    .and_then(|s| u16::try_from(s).ok())
                    .unwrap_or(0);
                if let Some(meta) = self.requests.get_mut(req_id) {
                    if status > 0 {
                        meta.status = Some(status);
                    }
                    if let Some(u) = resp_url
                        && !u.is_empty()
                    {
                        meta.url = u.to_string();
                    }
                }
                let tracked = self.requests.get(req_id);
                let url = resp_url
                    .or_else(|| tracked.map(|t| t.url.as_str()))
                    .unwrap_or("");
                let resource_type = params
                    .get("type")
                    .and_then(Value::as_str)
                    .or_else(|| tracked.map(|t| t.resource_type.as_str()))
                    .unwrap_or("Other");
                let req_method = tracked.map(|t| t.method.as_str()).unwrap_or("GET");

                if let Some(threshold) = self.config.forbid_http_status_gte
                    && status >= threshold
                    && !self.should_ignore_url(url)
                {
                    self.push_http_error(HttpErrorRecord {
                        status,
                        method: req_method.to_string(),
                        url: truncate_error(url.to_string(), 4_096),
                        resource_type: resource_type.to_string(),
                    });
                }
            }
            "Network.loadingFinished" => {
                if let Some(req_id) = params.get("requestId").and_then(Value::as_str) {
                    if self.blocking_inflight.remove(req_id) {
                        self.last_network_activity = Instant::now();
                    }
                    let end_ts = params.get("timestamp").and_then(Value::as_f64);
                    if let Some(meta) = self.requests.remove(req_id) {
                        self.record_completed_timing(&meta, end_ts);
                    }
                }
            }
            "Network.loadingFailed" => {
                let req_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if self.blocking_inflight.remove(req_id) {
                    self.last_network_activity = Instant::now();
                }
                let end_ts = params.get("timestamp").and_then(Value::as_f64);
                let tracked = self.requests.remove(req_id);

                let canceled = params
                    .get("canceled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if canceled {
                    return;
                }
                let error_text = params
                    .get("errorText")
                    .and_then(Value::as_str)
                    .unwrap_or("network loading failed");
                if error_text == "net::ERR_ABORTED" {
                    return;
                }
                if let Some(ref meta) = tracked {
                    self.record_completed_timing(meta, end_ts);
                }
                let url = tracked.as_ref().map(|t| t.url.as_str()).unwrap_or("");
                if !url.is_empty() && self.should_ignore_url(url) {
                    return;
                }
                let resource_type = params
                    .get("type")
                    .and_then(Value::as_str)
                    .or_else(|| tracked.as_ref().map(|t| t.resource_type.as_str()))
                    .unwrap_or("Other");
                self.push_failed_request(FailedRequestRecord {
                    url: if url.is_empty() {
                        format!("request:{req_id}")
                    } else {
                        truncate_error(url.to_string(), 4_096)
                    },
                    resource_type: resource_type.to_string(),
                    error_text: truncate_error(error_text.to_string(), 4_096),
                });
            }
            "Runtime.exceptionThrown" => {
                let text = params
                    .pointer("/exceptionDetails/exception/description")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        params
                            .pointer("/exceptionDetails/text")
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("uncaught exception");
                self.push_console_error(format!("uncaught: {text}"));
            }
            "Runtime.consoleAPICalled" => {
                if params.get("type").and_then(Value::as_str) == Some("error") {
                    let text = params
                        .get("args")
                        .and_then(Value::as_array)
                        .map(|args| {
                            args.iter()
                                .filter_map(|a| {
                                    a.get("value")
                                        .and_then(Value::as_str)
                                        .or_else(|| a.get("description").and_then(Value::as_str))
                                })
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_else(|| "console.error".into());
                    self.push_console_error(format!("console.error: {text}"));
                }
            }
            "Log.entryAdded"
                if params.pointer("/entry/level").and_then(Value::as_str) == Some("error") =>
            {
                let source = params
                    .pointer("/entry/source")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let url = params
                    .pointer("/entry/url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if source == "network" && !url.is_empty() && self.should_ignore_url(url) {
                    return;
                }
                // Deduplicate network log entries ONLY when structured network errors are
                // enforced AND already recorded for this exact URL; preserve legacy
                // `browser_dom` behavior where structured network checks are disabled.
                let structured_network_enabled = self.config.forbid_http_status_gte.is_some()
                    || self.config.forbid_failed_requests;
                if source == "network"
                    && structured_network_enabled
                    && self.already_recorded_network_url(url)
                {
                    return;
                }
                let text = params
                    .pointer("/entry/text")
                    .and_then(Value::as_str)
                    .unwrap_or("log error");
                self.push_console_error(format!("log.error: {text}"));
            }
            _ => {}
        }
    }

    fn take_immediate_commands(&mut self) -> Vec<(&'static str, Value)> {
        std::mem::take(&mut self.pending_cdp_commands)
    }
}

fn truncate_error(s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}

fn compute_duration_ms(
    started_cdp_ts: Option<f64>,
    end_cdp_ts: Option<f64>,
    started_at: Instant,
) -> u64 {
    if let (Some(start), Some(end)) = (started_cdp_ts, end_cdp_ts)
        && start.is_finite()
        && end.is_finite()
    {
        let ms = ((end - start).max(0.0) * 1000.0).round();
        if ms.is_finite() && ms >= 0.0 {
            return ms.min(u64::MAX as f64) as u64;
        }
    }
    started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn is_sensitive_url_param(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    is_credential_key(&lower)
        || matches!(
            lower.as_str(),
            "sig"
                | "signature"
                | "key"
                | "apikey"
                | "auth"
                | "code"
                | "session"
                | "sessionid"
                | "session_id"
                | "jwt"
                | "bearer"
                | "cookie"
                | "nonce"
                | "sas"
                | "x-amz-signature"
                | "x-amz-credential"
                | "x-amz-security-token"
                | "x-goog-signature"
                | "x-goog-credential"
        )
}

fn redact_kv_pairs(raw: &str) -> String {
    raw.split('&')
        .map(|part| match part.split_once('=') {
            Some((k, v)) => {
                let decoded_k: String = url::form_urlencoded::parse(k.as_bytes())
                    .next()
                    .map(|(dk, _)| dk.into_owned())
                    .unwrap_or_else(|| k.to_string());
                if is_sensitive_url_param(&decoded_k) {
                    // Avoid `key=<redacted>` because downstream `redact_text` assignment
                    // matching (`key=[^\s"',;]{8,}`) would swallow subsequent `&safe=val` pairs.
                    format!("{k}({REDACTED})")
                } else {
                    format!("{k}={}", redact_text(v))
                }
            }
            None => redact_text(part),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Redacts embedded credentials from a URL: strips `user:pass@` userinfo,
/// redacts sensitive query/fragment parameters (even short values), and runs
/// `riff_core::redact::redact_text` across the full string.
pub fn redact_url(raw: &str) -> String {
    let redacted = if let Ok(parsed) = url::Url::parse(raw) {
        let mut clean = parsed.clone();
        let _ = clean.set_username("");
        let _ = clean.set_password(None);
        let query = parsed.query().map(str::to_string);
        let fragment = parsed.fragment().map(str::to_string);
        clean.set_query(None);
        clean.set_fragment(None);

        let mut out = redact_text(clean.as_str());
        if let Some(q) = query {
            out.push('?');
            out.push_str(&redact_kv_pairs(&q));
        }
        if let Some(f) = fragment {
            out.push('#');
            if f.contains('=') {
                out.push_str(&redact_kv_pairs(&f));
            } else {
                out.push_str(&redact_text(&f));
            }
        }
        redact_text(&out)
    } else {
        redact_text(raw)
    };
    truncate_error(redacted, 4_096)
}

pub fn url_is_favicon(url: &str) -> bool {
    let without_query = url.split('?').next().unwrap_or(url);
    without_query.ends_with("/favicon.ico")
}

/// Simple deterministic glob/substring matcher (`*` wildcard) without regex DoS risk.
///
/// Patterns starting with `/` match against the URL's path (so `ignore_url_patterns = ["/analytics/*"]`
/// matches `http://127.0.0.1:3000/analytics/ping` without requiring a leading `*`).
pub fn url_matches_pattern(url: &str, pattern: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    let target: std::borrow::Cow<'_, str> = if pat.starts_with('/') {
        if let Ok(parsed) = url::Url::parse(url) {
            match parsed.query() {
                Some(q) => std::borrow::Cow::Owned(format!("{}?{q}", parsed.path())),
                None => std::borrow::Cow::Owned(parsed.path().to_string()),
            }
        } else {
            std::borrow::Cow::Borrowed(url)
        }
    } else {
        std::borrow::Cow::Borrowed(url)
    };
    if !pat.contains('*') {
        return target.contains(pat) || url.contains(pat);
    }
    wildcard_match(&target, pat)
}

fn wildcard_match(text: &str, pat: &str) -> bool {
    let parts: Vec<&str> = pat.split('*').collect();
    let mut pos = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 && !pat.starts_with('*') {
            if !text[pos..].starts_with(part) {
                return false;
            }
            pos += part.len();
        } else if let Some(found) = text[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    if !pat.ends_with('*')
        && let Some(last) = parts.last()
        && !last.is_empty()
    {
        return text.ends_with(last);
    }
    true
}

#[derive(Clone, Debug)]
pub struct PageHealthSnapshot {
    pub url: String,
    pub origin: String,
    pub title: String,
    pub text_len: usize,
    pub webgl_lost: Vec<String>,
    pub matched_forbid: Vec<String>,
    pub missing_expect: Vec<String>,
}

/// Inspects rendered visible text (`document.body.innerText` only — never falls
/// back to raw `textContent` which includes hidden nodes and inline scripts) and
/// evaluates `forbid_text` / `expect_contains` against the FULL unclipped text
/// inside the page so strings past 64 KiB are never missed.
pub async fn inspect_page_health_with_assertions(
    conn: &mut CdpConn,
    observer: &mut PageObserver,
    forbid_text: &[String],
    expect_contains: &[String],
    timeout: Duration,
) -> Result<PageHealthSnapshot, String> {
    let forbid_json = serde_json::to_string(forbid_text).map_err(|e| e.to_string())?;
    let expect_json = serde_json::to_string(expect_contains).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
          const root = document.documentElement;
          const body = document.body;
          const isVis = (el) => {{
            if (!el) return false;
            const st = window.getComputedStyle(el);
            return !!st && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') > 0;
          }};
          const visible = isVis(root) && isVis(body);
          const text = visible && body && typeof body.innerText === 'string' ? body.innerText.trim() : '';
          const forbid = {forbid_json};
          const expect = {expect_json};
          const matchedForbid = forbid.filter((n) => n && text.includes(n));
          const missingExpect = expect.filter((n) => n && !text.includes(n));
          return {{
            url: window.location.href || '',
            origin: window.location.origin || '',
            title: document.title || '',
            textLen: text.length,
            webglLost: Array.isArray(window.__riffWebglLost) ? window.__riffWebglLost.slice(0, 8) : [],
            matchedForbid,
            missingExpect,
          }};
        }})()"#
    );

    let val = conn
        .evaluate_js_with_timeout(&js, timeout, observer)
        .await?;
    Ok(PageHealthSnapshot {
        url: val
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        origin: val
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        title: val
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        text_len: val.get("textLen").and_then(Value::as_u64).unwrap_or(0) as usize,
        webgl_lost: string_array_field(&val, "webglLost"),
        matched_forbid: string_array_field(&val, "matchedForbid"),
        missing_expect: string_array_field(&val, "missingExpect"),
    })
}

fn string_array_field(val: &Value, key: &str) -> Vec<String> {
    val.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Checks whether at least one visible, unoccluded `<canvas>` renders
/// non-uniform content:
/// - Filters all matching `<canvas>` elements for visibility, non-zero backing
///   store, and center-point unoccluded hit testing (so a hidden first canvas
///   does not mask a valid second canvas).
/// - For 2D canvases, inspects the canvas's own pixels directly via `getImageData`
///   so a transparent blank canvas over a gradient parent cannot pass falsely.
/// - For WebGL canvases (where `preserveDrawingBuffer` may be false), captures
///   the full scaled canvas region via CDP `Page.captureScreenshot` (scaling
///   large canvases instead of cropping the top-left 1024×1024) and verifies
///   non-uniform rendered pixels.
pub async fn verify_canvas_non_blank(
    conn: &mut CdpConn,
    observer: &mut PageObserver,
    selector: Option<&str>,
    timeout: Duration,
) -> Result<(), String> {
    let sel_json = serde_json::to_string(&selector.unwrap_or("canvas"))
        .map_err(|e| format!("selector encode error: {e}"))?;
    let inspect_js = format!(
        r#"(() => {{
          const lost = Array.isArray(window.__riffWebglLost) ? window.__riffWebglLost : [];
          if (lost.length > 0) return {{ status: 'error', reason: 'webglcontextlost fired on ' + lost.join(',') }};
          const all = Array.from(document.querySelectorAll({sel_json}));
          if (all.length === 0) return {{ status: 'error', reason: 'no canvas matched selector ' + {sel_json} }};
          const candidates = [];
          const rejections = [];
          for (let idx = 0; idx < all.length; idx++) {{
            const el = all[idx];
            const style = window.getComputedStyle(el);
            if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) {{
              rejections.push('hidden');
              continue;
            }}
            el.scrollIntoView({{ block: 'center', inline: 'center' }});
            const r = el.getBoundingClientRect();
            if (r.width < 2 || r.height < 2) {{
              rejections.push('tiny box ' + r.width + 'x' + r.height);
              continue;
            }}
            if ((el.width || 0) < 2 || (el.height || 0) < 2) {{
              rejections.push('empty backing store ' + el.width + 'x' + el.height);
              continue;
            }}
            const cx = r.left + r.width / 2;
            const cy = r.top + r.height / 2;
            const top = document.elementFromPoint(cx, cy);
            if (!top || (top !== el && !el.contains(top))) {{
              rejections.push('occluded');
              continue;
            }}
            // Direct pixel check via drawImage works for 2D canvases AND preserveDrawingBuffer WebGL
            // canvases without being fooled by parent CSS gradients/images.
            let handled2d = false;
            try {{
              const ctx2d = el.getContext('2d');
              const sw = Math.min(64, el.width);
              const sh = Math.min(64, el.height);
              const tmp = document.createElement('canvas');
              tmp.width = sw;
              tmp.height = sh;
              const tctx = tmp.getContext('2d');
              tctx.drawImage(el, 0, 0, sw, sh);
              const data = tctx.getImageData(0, 0, sw, sh).data;
              const colors = new Set();
              let nonTransparent = 0;
              for (let i = 0; i < data.length; i += 4) {{
                const a = data[i + 3];
                if (a > 0) nonTransparent++;
                const q = ((data[i] >> 3) << 15) | ((data[i+1] >> 3) << 10) | ((data[i+2] >> 3) << 5) | (a >> 3);
                colors.add(q);
                if (colors.size >= 4 && nonTransparent > 0) break;
              }}
              if (nonTransparent > 0 && colors.size > 1) {{
                return {{ status: 'pass' }};
              }}
              if (ctx2d) {{
                handled2d = true;
                rejections.push('2d blank (distinct=' + colors.size + ', nonTransparent=' + nonTransparent + ')');
                continue;
              }}
            }} catch (_e) {{
              handled2d = false;
            }}
            if (!handled2d) {{
              candidates.push({{
                idx,
                x: Math.max(0, r.left + window.scrollX),
                y: Math.max(0, r.top + window.scrollY),
                width: r.width,
                height: r.height,
              }});
            }}
          }}
          if (candidates.length === 0) {{
            return {{ status: 'error', reason: 'no non-blank visible canvas (' + rejections.join('; ') + ')' }};
          }}
          return {{ status: 'capture', candidates }};
        }})()"#
    );

    let deadline = tokio::time::Instant::now() + timeout;
    let res = conn
        .evaluate_js_with_timeout(&inspect_js, timeout, observer)
        .await?;
    match res.get("status").and_then(Value::as_str) {
        Some("pass") => return Ok(()),
        Some("error") => {
            let reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("canvas check failed");
            return Err(format!("canvas_blank: {reason}"));
        }
        Some("capture") => {}
        _ => return Err("canvas_blank: unexpected canvas inspection payload".into()),
    }

    let candidates = res
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut last_err = "canvas_blank: captured WebGL canvas is uniform/blank".to_string();

    // M4: Iterate ALL visible WebGL candidates within the timeout budget, and diff
    // compositor capture with the canvas visible vs temporarily hidden (`visibility: hidden`)
    // so a transparent blank WebGL canvas over a CSS gradient background never falsely passes!
    for cand in &candidates {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("canvas_blank: timed out sampling WebGL canvas".into());
        }
        let idx = cand.get("idx").and_then(Value::as_u64).unwrap_or(0);
        let x = cand.get("x").and_then(Value::as_f64).unwrap_or(0.0);
        let y = cand.get("y").and_then(Value::as_f64).unwrap_or(0.0);
        let width = cand.get("width").and_then(Value::as_f64).unwrap_or(0.0);
        let height = cand.get("height").and_then(Value::as_f64).unwrap_or(0.0);
        let max_dim = width.max(height).max(1.0);
        let scale = (512.0 / max_dim).min(1.0);
        let clip_params = json!({
            "format": "png",
            "fromSurface": true,
            "clip": {
                "x": x,
                "y": y,
                "width": width,
                "height": height,
                "scale": scale
            }
        });

        let shot_visible = conn
            .call_with_timeout(
                "Page.captureScreenshot",
                clip_params.clone(),
                remaining,
                observer,
            )
            .await?;
        let Some(b64_vis) = shot_visible.get("data").and_then(Value::as_str) else {
            last_err = "canvas_blank: Page.captureScreenshot returned no image data".into();
            continue;
        };

        let hide_js = format!(
            r#"(async () => {{
              const el = document.querySelectorAll({sel_json})[{idx}];
              if (!el) return '';
              const prev = el.style.visibility;
              el.style.visibility = 'hidden';
              await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
              return prev;
            }})()"#
        );
        let rem_hide = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem_hide.is_zero() {
            return Err("canvas_blank: timed out preparing WebGL diff".into());
        }
        let prev_vis = conn
            .evaluate_js_string_with_timeout(&hide_js, rem_hide, observer)
            .await
            .unwrap_or_default();

        let rem_bg = deadline.saturating_duration_since(tokio::time::Instant::now());
        let shot_bg_res = if rem_bg.is_zero() {
            Err("timed out capturing background clip".into())
        } else {
            conn.call_with_timeout("Page.captureScreenshot", clip_params, rem_bg, observer)
                .await
        };

        // Always restore exact inline visibility immediately.
        let prev_json = serde_json::to_string(&prev_vis).unwrap_or_else(|_| "\"\"".into());
        let restore_js = format!(
            r#"(() => {{
              const el = document.querySelectorAll({sel_json})[{idx}];
              if (el) el.style.visibility = {prev_json};
            }})()"#
        );
        let _ = conn
            .evaluate_js_with_timeout(&restore_js, Duration::from_secs(2), observer)
            .await;

        let Ok(shot_bg) = shot_bg_res else {
            return Err("canvas_blank: timed out sampling WebGL background diff".into());
        };
        let Some(b64_bg) = shot_bg.get("data").and_then(Value::as_str) else {
            last_err = "canvas_blank: background capture returned no image data".into();
            continue;
        };

        let b64_vis_json = serde_json::to_string(b64_vis).map_err(|e| e.to_string())?;
        let b64_bg_json = serde_json::to_string(b64_bg).map_err(|e| e.to_string())?;
        let sample_js = format!(
            r#"(async () => {{
              async function decodePixels(b64) {{
                const bin = atob(b64);
                const bytes = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                const blob = new Blob([bytes], {{ type: 'image/png' }});
                const bmp = await createImageBitmap(blob);
                const sw = Math.min(64, Math.max(8, bmp.width));
                const sh = Math.min(64, Math.max(8, bmp.height));
                const c = document.createElement('canvas');
                c.width = sw;
                c.height = sh;
                const ctx = c.getContext('2d');
                ctx.drawImage(bmp, 0, 0, sw, sh);
                bmp.close();
                return ctx.getImageData(0, 0, sw, sh).data;
              }}
              const vis = await decodePixels({b64_vis_json});
              const bg = await decodePixels({b64_bg_json});
              const len = Math.min(vis.length, bg.length);
              const drawnColors = new Set();
              let diffPixels = 0;
              let nonTransparent = 0;
              for (let i = 0; i < len; i += 4) {{
                const a = vis[i + 3];
                if (a > 0) nonTransparent++;
                const changed =
                  Math.abs(vis[i] - bg[i]) > 3 ||
                  Math.abs(vis[i+1] - bg[i+1]) > 3 ||
                  Math.abs(vis[i+2] - bg[i+2]) > 3 ||
                  Math.abs(a - bg[i+3]) > 3;
                if (changed) {{
                  diffPixels++;
                  const q = ((vis[i] >> 3) << 15) | ((vis[i+1] >> 3) << 10) | ((vis[i+2] >> 3) << 5) | (a >> 3);
                  drawnColors.add(q);
                }}
              }}
              return {{ distinctColors: drawnColors.size, diffPixels, nonTransparent }};
            }})()"#
        );
        let rem2 = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem2.is_zero() {
            return Err("canvas_blank: timed out decoding WebGL canvas screenshot".into());
        }
        let sample = conn
            .evaluate_js_with_timeout(&sample_js, rem2, observer)
            .await?;
        let distinct = sample
            .get("distinctColors")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let diff_pixels = sample
            .get("diffPixels")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let non_transparent = sample
            .get("nonTransparent")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if diff_pixels > 0 && non_transparent > 0 && distinct > 1 {
            return Ok(());
        }
        last_err = format!(
            "canvas_blank: captured WebGL canvas is uniform/blank (diffPixels={diff_pixels}, drawnDistinctColors={distinct})"
        );
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_tracks_eventsource_websocket_http_errors_and_caps_error_volume() {
        let mut obs = PageObserver::new(ObserverConfig {
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: vec!["/analytics/*".into()],
            max_request_ms: None,
        });

        // 1. Tracked 500 API response must be recorded and block idle until finished.
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({"requestId": "r1", "request": {"url": "http://127.0.0.1:3000/api/items", "method": "GET"}, "type": "Fetch"}),
        );
        assert!(!obs.is_network_idle(Duration::from_millis(0)));
        assert_eq!(obs.pending_blocking_urls(5).len(), 1);
        obs.on_event(
            "Network.responseReceived",
            &json!({"requestId": "r1", "response": {"url": "http://127.0.0.1:3000/api/items", "status": 500}, "type": "Fetch"}),
        );
        obs.on_event("Network.loadingFinished", &json!({"requestId": "r1"}));
        assert!(obs.is_network_idle(Duration::from_millis(0)));
        assert_eq!(obs.http_errors.len(), 1);

        // 2. Duplicate Log.entryAdded for the same URL is deduplicated, whereas a new URL is kept.
        obs.on_event(
            "Log.entryAdded",
            &json!({"entry": {"level": "error", "source": "network", "url": "http://127.0.0.1:3000/api/items", "text": "500"}}),
        );
        assert!(obs.console_errors.is_empty());
        obs.on_event(
            "Log.entryAdded",
            &json!({"entry": {"level": "error", "source": "network", "url": "http://127.0.0.1:3000/api/unseen", "text": "CORS blocked"}}),
        );
        assert_eq!(obs.console_errors.len(), 1);

        // 3. EventSource does not block idle, yet keeps metadata so loadingFailed preserves its URL.
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({"requestId": "sse1", "request": {"url": "http://127.0.0.1:3000/api/stream", "method": "GET"}, "type": "EventSource"}),
        );
        assert!(obs.is_network_idle(Duration::from_millis(0)));
        obs.on_event(
            "Network.loadingFailed",
            &json!({"requestId": "sse1", "canceled": false, "errorText": "net::ERR_CONNECTION_CLOSED"}),
        );
        assert_eq!(obs.failed_requests.len(), 1);
        assert_eq!(
            obs.failed_requests[0].url,
            "http://127.0.0.1:3000/api/stream"
        );

        // 4. WebSocket frame errors are recorded with URL.
        obs.on_event(
            "Network.webSocketCreated",
            &json!({"requestId": "ws1", "url": "ws://127.0.0.1:3000/ws"}),
        );
        obs.on_event(
            "Network.webSocketFrameError",
            &json!({"requestId": "ws1", "errorMessage": "Invalid frame header"}),
        );
        assert_eq!(obs.failed_requests.len(), 2);
        assert_eq!(obs.failed_requests[1].resource_type, "WebSocket");

        // 5. Ignored pattern and favicon must be skipped.
        obs.on_event(
            "Network.responseReceived",
            &json!({"requestId": "r2", "response": {"url": "http://127.0.0.1:3000/favicon.ico", "status": 404}, "type": "Other"}),
        );
        obs.on_event(
            "Network.responseReceived",
            &json!({"requestId": "r3", "response": {"url": "http://127.0.0.1:3000/analytics/ping", "status": 404}, "type": "Fetch"}),
        );
        assert_eq!(obs.http_errors.len(), 1);

        // 6. High-volume error capping prevents unbounded memory growth.
        for i in 0..100 {
            obs.push_console_error(format!("spam {i}"));
        }
        assert_eq!(obs.console_errors.len(), MAX_ERRORS_PER_CATEGORY);
        assert!(obs.omitted_console_errors > 0);
    }

    #[test]
    fn url_matches_pattern_handles_substrings_path_globs_and_wildcards() {
        assert!(url_matches_pattern(
            "http://127.0.0.1:3000/api/v1/health",
            "/api/v1/"
        ));
        assert!(url_matches_pattern(
            "http://127.0.0.1:3000/analytics/ping",
            "/analytics/*"
        ));
        assert!(!url_matches_pattern(
            "http://127.0.0.1:3000/other/analytics/ping",
            "/analytics/*"
        ));
        assert!(url_matches_pattern(
            "http://127.0.0.1:3000/api/v1/health",
            "*/api/*/health"
        ));
        assert!(!url_matches_pattern(
            "http://127.0.0.1:3000/api/v1/users",
            "*/health"
        ));
    }

    #[test]
    fn observer_tracks_request_waterfall_slow_requests_redacts_urls_and_ranks_top_n() {
        let mut obs = PageObserver::new(ObserverConfig {
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: vec!["/analytics/*".into()],
            max_request_ms: Some(150),
        });

        // 1. Fast request (50ms) -> recorded in top_slow_requests, NOT in slow_requests.
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "fast1",
                "timestamp": 100.000,
                "request": { "url": "http://127.0.0.1:3000/app.js", "method": "GET" },
                "type": "Script"
            }),
        );
        obs.on_event(
            "Network.responseReceived",
            &json!({
                "requestId": "fast1",
                "timestamp": 100.040,
                "response": { "url": "http://127.0.0.1:3000/app.js", "status": 200 },
                "type": "Script"
            }),
        );
        obs.on_event(
            "Network.loadingFinished",
            &json!({ "requestId": "fast1", "timestamp": 100.050 }),
        );

        // 2. Boundary request (exact 150ms) -> NOT exceeding max_request_ms.
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "exact1",
                "timestamp": 101.000,
                "request": { "url": "http://127.0.0.1:3000/api/exact", "method": "GET" },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.responseReceived",
            &json!({
                "requestId": "exact1",
                "response": { "url": "http://127.0.0.1:3000/api/exact", "status": 200 },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.loadingFinished",
            &json!({ "requestId": "exact1", "timestamp": 101.150 }),
        );

        // 3. Slow asset request (420ms) with credentials in userinfo & query -> MUST be redacted and violate max_request_ms!
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "slow1",
                "timestamp": 102.000,
                "request": {
                    "url": "http://alice:supersecretpass@127.0.0.1:3000/assets/model.glb?token=tok_secret_999&lod=high",
                    "method": "GET"
                },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.responseReceived",
            &json!({
                "requestId": "slow1",
                "response": {
                    "url": "http://alice:supersecretpass@127.0.0.1:3000/assets/model.glb?token=tok_secret_999&lod=high",
                    "status": 200
                },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.loadingFinished",
            &json!({ "requestId": "slow1", "timestamp": 102.420 }),
        );

        // 4. Slow failed request without response status (280ms) -> status: None, recorded as slow.
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "fail1",
                "timestamp": 103.000,
                "request": { "url": "http://127.0.0.1:3000/api/timeout", "method": "POST" },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.loadingFailed",
            &json!({
                "requestId": "fail1",
                "timestamp": 103.280,
                "canceled": false,
                "errorText": "net::ERR_TIMED_OUT"
            }),
        );

        // 5. Ignored analytics slow request & canceled request must NOT appear in slow_requests.
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "ign1",
                "timestamp": 104.000,
                "request": { "url": "http://127.0.0.1:3000/analytics/slow", "method": "GET" },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.loadingFinished",
            &json!({ "requestId": "ign1", "timestamp": 106.000 }),
        );
        obs.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "can1",
                "timestamp": 105.000,
                "request": { "url": "http://127.0.0.1:3000/api/canceled", "method": "GET" },
                "type": "Fetch"
            }),
        );
        obs.on_event(
            "Network.loadingFailed",
            &json!({ "requestId": "can1", "timestamp": 106.500, "canceled": true }),
        );

        // Verify slow_requests violations:
        let slow = obs.slow_requests();
        assert_eq!(slow.len(), 2, "{slow:?}");
        assert_eq!(slow[0].duration_ms, 420);
        assert_eq!(slow[0].status, Some(200));
        assert_eq!(slow[0].method, "GET");
        assert!(
            !slow[0].url.contains("supersecretpass") && !slow[0].url.contains("tok_secret_999"),
            "slow URL leaked credentials: {}",
            slow[0].url
        );
        assert!(
            slow[0].url.contains("/assets/model.glb") && slow[0].url.contains("lod=high"),
            "slow URL lost safe path/query: {}",
            slow[0].url
        );
        assert_eq!(slow[1].duration_ms, 280);
        assert_eq!(slow[1].status, None);
        assert_eq!(slow[1].method, "POST");

        // Verify collect_violations surfaces slow_request entries:
        let violations = obs.collect_violations();
        assert!(
            violations.iter().any(|v| v.contains("slow_request:")
                && v.contains("model.glb")
                && v.contains("420ms")),
            "{violations:?}"
        );

        // Verify top_slow_requests ordering (420 -> 280 -> 150 -> 50) and limit:
        let top3 = obs.top_slow_requests(3);
        assert_eq!(top3.len(), 3);
        assert_eq!(
            top3.iter().map(|r| r.duration_ms).collect::<Vec<_>>(),
            vec![420, 280, 150]
        );

        // Even when max_request_ms is None, top_slow_requests still records waterfall data!
        let mut obs_no_limit = PageObserver::new(ObserverConfig::default());
        obs_no_limit.on_event(
            "Network.requestWillBeSent",
            &json!({
                "requestId": "w1",
                "timestamp": 10.0,
                "request": { "url": "http://127.0.0.1:3000/bundle.js", "method": "GET" },
                "type": "Script"
            }),
        );
        obs_no_limit.on_event(
            "Network.loadingFinished",
            &json!({ "requestId": "w1", "timestamp": 10.350 }),
        );
        assert!(obs_no_limit.slow_requests().is_empty());
        assert!(obs_no_limit.collect_violations().is_empty());
        let top1 = obs_no_limit.top_slow_requests(5);
        assert_eq!(top1.len(), 1);
        assert_eq!(top1[0].duration_ms, 350);
    }

    #[test]
    fn redact_url_strips_userinfo_sensitive_query_and_fragment_tokens() {
        let u = redact_url(
            "https://bob:pw123456@example.com/v1/sk-proj-abcdefghijklmnopqrstuvwxyz012345/mesh?sig=abc&api_key=xyz&page=2#access_token=secret_frag",
        );
        assert!(!u.contains("bob:pw123456"), "{u}");
        assert!(!u.contains("pw123456"), "{u}");
        assert!(!u.contains("abcdefghijklmnopqrstuvwxyz012345"), "{u}");
        assert!(!u.contains("sig=abc"), "{u}");
        assert!(!u.contains("api_key=xyz"), "{u}");
        assert!(!u.contains("secret_frag"), "{u}");
        assert!(u.contains("page=2"), "{u}");
        assert!(u.contains(REDACTED), "{u}");
    }
}
