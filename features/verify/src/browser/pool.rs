//! Shared single-process Headless Chrome pool with immediate PGID RAII guard,
//! per-profile isolated `BrowserContext`s, origin-bound authentication bootstrap
//! (`login_http`, static cookies/headers/localStorage, or UI `login_steps`),
//! structured host/port/flow enforcement, Fetch-level request policy gating,
//! and deterministic launch/concurrency metrics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;

use riff_core::settings::BrowserSettings;

use crate::browser::actions::{FlowStep, navigate_and_settle_tab, url_origin_key};
use crate::browser::cdp::{CdpConn, NullEventSink};
use crate::browser::observer::{
    FetchPolicy, ObserverConfig, PageObserver, WEBGL_WATCH_INIT_SCRIPT,
};
use crate::harness::is_loopback_host;
use crate::process::{allocate_ephemeral_port, build_loopback_http_client, reap_process_group};

const MAX_LOGIN_HTTP_BODY_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotPolicy {
    #[default]
    Failure,
    Always,
    Never,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileCookieSpec {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub http_only: Option<bool>,
    #[serde(default)]
    pub secure: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileLoginHttpSpec {
    pub url: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub form: BTreeMap<String, String>,
    #[serde(default)]
    pub expect_status: Option<u16>,
    /// Map of `localStorage key -> JSON pointer` extracted from the login JSON response.
    #[serde(default)]
    pub local_storage_from_json: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserProfileSpec {
    pub name: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies: Vec<ProfileCookieSpec>,
    #[serde(default)]
    pub local_storage: BTreeMap<String, String>,
    #[serde(default)]
    pub login_http: Option<ProfileLoginHttpSpec>,
    #[serde(default)]
    pub login_steps: Vec<FlowStep>,
}

#[derive(Clone, Debug, Default)]
pub struct ResolvedProfileSpec {
    pub name: String,
    pub base_url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub cookies: Vec<ProfileCookieSpec>,
    pub local_storage: BTreeMap<String, String>,
    pub login_http: Option<ProfileLoginHttpSpec>,
    pub login_steps: Vec<FlowStep>,
}

#[derive(Clone, Debug)]
pub struct PreparedProfile {
    pub context_id: String,
    pub headers: BTreeMap<String, String>,
    pub base_url: Option<String>,
    pub origin_key: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

impl Viewport {
    pub fn from_settings(
        width: Option<u32>,
        height: Option<u32>,
        settings: &BrowserSettings,
    ) -> Self {
        Self {
            width: width
                .unwrap_or_else(|| settings.viewport_width())
                .clamp(320, 3840),
            height: height
                .unwrap_or_else(|| settings.viewport_height())
                .clamp(240, 2160),
        }
    }
}

pub fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("RIFF_CHROME_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ];
    for cand in candidates {
        let path = Path::new(cand);
        if path.is_absolute() {
            if path.is_file() {
                return Some(path.to_path_buf());
            }
        } else if let Some(found) = which_in_path(cand) {
            return Some(found);
        }
    }
    None
}

fn which_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

fn should_use_no_sandbox() -> bool {
    if riff_core::runtime::config()
        .and_then(|c| c.verify.as_ref().map(|v| v.chrome_no_sandbox()))
        .unwrap_or(false)
    {
        return true;
    }
    #[cfg(unix)]
    {
        // Chromium refuses to launch as UID 0 on Linux without `--no-sandbox` (crbug.com/638180).
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }
    }
    false
}

/// Host-enforced browser target URL validator.
///
/// Loopback URLs (`127.0.0.1`, `localhost`, `[::1]`) are always permitted.
/// Non-loopback URLs require explicit structural `(host, port)` authorization
/// in `$RIFF_HOME/config.json` (`verify.browser.allowedHosts`); mutating
/// actions (`browser_flow`, `login_steps`, mutating `login_http`, JS `eval`)
/// against non-loopback targets additionally require `allowRemoteFlows = true`.
pub fn validate_browser_url(
    raw: &str,
    settings: &BrowserSettings,
    is_mutating_action: bool,
) -> Result<Url, String> {
    let parsed = Url::parse(raw).map_err(|e| format!("invalid browser URL `{raw}`: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "browser URL `{raw}` uses unsupported scheme `{other}` (only http/https allowed)"
            ));
        }
    }
    let Some(host) = parsed.host_str() else {
        return Err(format!("browser URL `{raw}` has no host"));
    };
    if is_loopback_host(host) {
        return Ok(parsed);
    }
    let port = parsed.port_or_known_default();
    if !settings.is_host_allowed(host, port) {
        return Err(format!(
            "browser URL `{raw}` targets non-loopback host `{host}` (port {:?}) not listed in `$RIFF_HOME/config.json` `verify.browser.allowedHosts`",
            port
        ));
    }
    if is_mutating_action && !settings.allow_remote_flows() {
        return Err(format!(
            "mutating browser action against non-loopback host `{host}` is disabled (`verify.browser.allowRemoteFlows = false` in `$RIFF_HOME/config.json`)"
        ));
    }
    Ok(parsed)
}

/// Resolves a route or full URL against an optional `base_url`.
/// Relative routes must stay on the exact same origin (`scheme://host:port`) as
/// `base_url`, blocking WHATWG `\` / `\t` / `//` authority-escape payloads.
pub fn resolve_target_url(base_url: Option<&str>, route_or_url: &str) -> Result<String, String> {
    let trimmed = route_or_url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    let Some(base) = base_url.map(str::trim).filter(|b| !b.is_empty()) else {
        return Err(format!(
            "relative route `{trimmed}` requires `base_url` on the probe or profile"
        ));
    };
    let base_parsed = Url::parse(base).map_err(|e| format!("invalid base_url `{base}`: {e}"))?;
    let joined = base_parsed
        .join(trimmed)
        .map_err(|e| format!("cannot join route `{trimmed}` onto `{base}`: {e}"))?;
    if url_origin_key(&joined) != url_origin_key(&base_parsed) {
        return Err(format!(
            "relative route `{trimmed}` escaped base_url origin (`{}` -> `{}`)",
            url_origin_key(&base_parsed),
            url_origin_key(&joined)
        ));
    }
    Ok(joined.to_string())
}

pub fn build_host_resolver_rules(settings: &BrowserSettings) -> String {
    let mut rules =
        String::from("MAP * ^NOTFOUND , EXCLUDE 127.0.0.1 , EXCLUDE localhost , EXCLUDE ::1");
    for host in settings.normalized_resolver_hosts() {
        rules.push_str(" , EXCLUDE ");
        rules.push_str(&host);
    }
    rules
}

/// Immediate RAII guard installed the instant `Command::spawn` succeeds so any
/// subsequent discovery/URL/handshake failure reaps the Chrome process group
/// and deletes the temporary profile directory unconditionally.
struct ChromeProcessGuard {
    pgid: Option<i32>,
    child: Option<Child>,
    profile_dir: PathBuf,
}

impl Drop for ChromeProcessGuard {
    fn drop(&mut self) {
        reap_process_group(self.pgid.take(), self.child.take());
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

struct ActiveChrome {
    guard: ChromeProcessGuard,
    debug_port: u16,
    control: Arc<Mutex<CdpConn>>,
}

#[derive(Clone)]
pub struct TabTracker {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

impl TabTracker {
    fn new() -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn record_open(&self) {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
    }

    pub fn record_close(&self) {
        let mut cur = self.active.load(Ordering::SeqCst);
        while cur > 0 {
            match self.active.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }

    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    pub fn peak_count(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    pub fn reset_active(&self) {
        self.active.store(0, Ordering::SeqCst);
    }
}

/// Shared Headless Chrome pool for one verification run.
pub struct BrowserPool {
    scratch_dir: PathBuf,
    settings: BrowserSettings,
    state: Option<ActiveChrome>,
    profiles: BTreeMap<String, PreparedProfile>,
    launch_count: usize,
    last_pgid: Option<i32>,
    tracker: TabTracker,
}

pub struct BrowserTab {
    pub target_id: String,
    pub conn: CdpConn,
    pub observer: PageObserver,
    pub settings: BrowserSettings,
    pub is_mutating_flow: bool,
    pub profile_origin: Option<String>,
    pub profile_headers: BTreeMap<String, String>,
    pub fetch_intercept_enabled: bool,
}

impl BrowserPool {
    pub fn new(scratch_dir: PathBuf, settings: BrowserSettings) -> Self {
        Self {
            scratch_dir,
            settings,
            state: None,
            profiles: BTreeMap::new(),
            launch_count: 0,
            last_pgid: None,
            tracker: TabTracker::new(),
        }
    }

    pub fn settings(&self) -> &BrowserSettings {
        &self.settings
    }

    pub fn launch_count(&self) -> usize {
        self.launch_count
    }

    pub fn last_pgid(&self) -> Option<i32> {
        self.last_pgid
    }

    pub fn active_tabs(&self) -> usize {
        self.tracker.active_count()
    }

    pub fn peak_concurrent_tabs(&self) -> usize {
        self.tracker.peak_count()
    }

    pub fn tab_tracker(&self) -> TabTracker {
        self.tracker.clone()
    }

    /// Discards the active Chrome process (reaping PGID), clears cached profile
    /// contexts, and resets live tab tracking so the next probe launches cleanly.
    pub fn invalidate(&mut self) {
        self.state = None;
        self.profiles.clear();
        self.tracker.reset_active();
    }

    /// Lazily spawns one Headless Chrome instance for the whole run.
    /// Returns `Ok(false)` when Chrome is not installed (`BLOCKED` semantics).
    pub fn ensure_started(&mut self, startup_timeout: Duration) -> Result<bool, String> {
        if let Some(ref mut active) = self.state {
            // Check process liveness before reusing cached control connection.
            if let Some(ref mut child) = active.guard.child
                && let Ok(Some(_)) = child.try_wait()
            {
                self.invalidate();
            } else {
                return Ok(true);
            }
        }

        let Some(chrome_bin) = find_chrome_binary() else {
            return Ok(false);
        };

        let debug_port =
            allocate_ephemeral_port().map_err(|e| format!("cannot allocate CDP port: {e}"))?;
        let profile_dir = self
            .scratch_dir
            .join(format!("chrome-pool-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&profile_dir)
            .map_err(|e| format!("cannot create chrome profile dir: {e}"))?;

        let resolver_rules = build_host_resolver_rules(&self.settings);
        let mut cmd = Command::new(&chrome_bin);
        cmd.args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-extensions",
            "--disable-sync",
            "--disable-dev-shm-usage",
            "--proxy-server=direct://",
        ]);
        cmd.arg(format!("--host-resolver-rules={resolver_rules}"));
        if should_use_no_sandbox() {
            cmd.arg("--no-sandbox");
        }
        cmd.arg(format!("--remote-debugging-port={debug_port}"));
        cmd.arg(format!("--user-data-dir={}", profile_dir.display()));
        cmd.arg("about:blank");

        let stderr_log = profile_dir.join("chrome-stderr.log");
        let stderr_stdio = std::fs::File::create(&stderr_log)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr_stdio);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch {}: {e}", chrome_bin.display()))?;
        #[cfg(unix)]
        let pgid = i32::try_from(child.id()).ok();
        #[cfg(not(unix))]
        let pgid = None;

        // Immediately wrap the spawned child in an RAII PGID guard before ANY fallible operation.
        let mut guard = ChromeProcessGuard {
            pgid,
            child: Some(child),
            profile_dir,
        };
        self.last_pgid = pgid;

        let clamped_timeout =
            startup_timeout.clamp(Duration::from_secs(15), Duration::from_secs(60));
        let deadline = Instant::now() + clamped_timeout;
        let ws_url = wait_for_browser_ws_url(
            debug_port,
            clamped_timeout,
            guard.child.as_mut(),
            &stderr_log,
        )?;

        let parsed_ws = Url::parse(&ws_url)
            .map_err(|e| format!("invalid browser CDP ws url `{ws_url}`: {e}"))?;
        let ws_path = match parsed_ws.query() {
            Some(q) => format!("{}?{q}", parsed_ws.path()),
            None => parsed_ws.path().to_string(),
        };

        let hs_timeout = deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_secs(3), Duration::from_secs(15));
        let conn = riff_core::runtime::block_on(CdpConn::connect_with_timeout(
            debug_port, &ws_path, hs_timeout,
        ))?;

        self.launch_count += 1;
        self.state = Some(ActiveChrome {
            guard,
            debug_port,
            control: Arc::new(Mutex::new(conn)),
        });
        Ok(true)
    }

    pub fn debug_port(&self) -> Result<u16, String> {
        self.state
            .as_ref()
            .map(|s| s.debug_port)
            .ok_or_else(|| "browser pool is not started".into())
    }

    pub fn control_handle(&self) -> Result<Arc<Mutex<CdpConn>>, String> {
        self.state
            .as_ref()
            .map(|s| Arc::clone(&s.control))
            .ok_or_else(|| "browser pool is not started".into())
    }

    pub fn create_context(&mut self) -> Result<String, String> {
        let control = self.control_handle()?;
        let res = riff_core::runtime::block_on(async move {
            let mut guard = control.lock().await;
            let mut sink = NullEventSink;
            let val = guard
                .call_with_timeout(
                    "Target.createBrowserContext",
                    json!({ "disposeOnDetach": false }),
                    Duration::from_secs(10),
                    &mut sink,
                )
                .await?;
            val.get("browserContextId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    "Target.createBrowserContext returned no browserContextId".to_string()
                })
        });
        if res.is_err() {
            self.invalidate();
        }
        res
    }

    pub fn dispose_context(&mut self, context_id: &str) {
        let Ok(control) = self.control_handle() else {
            return;
        };
        let id = context_id.to_string();
        let failed = riff_core::runtime::block_on(async move {
            let mut guard = control.lock().await;
            let mut sink = NullEventSink;
            guard
                .call_with_timeout(
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": id }),
                    Duration::from_secs(5),
                    &mut sink,
                )
                .await
                .is_err()
        });
        if failed {
            self.invalidate();
        }
    }

    /// Lazily prepares and caches a named authentication profile (once per run),
    /// recording any extracted auth cookies/tokens into `discovered_secrets`.
    pub fn prepare_profile(
        &mut self,
        spec: &ResolvedProfileSpec,
        viewport: &Viewport,
        fresh: bool,
        discovered_secrets: &mut Vec<String>,
    ) -> Result<PreparedProfile, String> {
        if !fresh && let Some(cached) = self.profiles.get(&spec.name) {
            return Ok(cached.clone());
        }

        let origin_key = spec
            .base_url
            .as_deref()
            .and_then(|b| Url::parse(b).ok())
            .map(|u| url_origin_key(&u));

        // N7: Require explicit `base_url` whenever a profile sets `headers` so
        // origin-scoped header enforcement never silently drops headers.
        if !spec.headers.is_empty() && spec.base_url.is_none() {
            return Err(format!(
                "profile `{}` declares `headers` and must set `base_url` to scope allowed header origins",
                spec.name
            ));
        }

        // Validate all profile URLs, interpolated login_steps, and remote-flow policy
        // BEFORE creating a BrowserContext so unauthorized/invalid configs fail fast.
        if let Some(ref base) = spec.base_url {
            validate_browser_url(base, &self.settings, !spec.login_steps.is_empty())?;
        }
        if let Some(ref login) = spec.login_http {
            let method_upper = login
                .method
                .as_deref()
                .unwrap_or("POST")
                .trim()
                .to_ascii_uppercase();
            let is_mutating_http = !matches!(method_upper.as_str(), "GET" | "HEAD");
            let login_url = resolve_target_url(spec.base_url.as_deref(), &login.url)?;
            validate_browser_url(&login_url, &self.settings, is_mutating_http)?;
        }
        for (idx, step) in spec.login_steps.iter().enumerate() {
            step.validate(&format!("profile `{}` login_steps[{idx}]", spec.name))?;
            if let FlowStep::Goto { url, .. } = step {
                let full = resolve_target_url(spec.base_url.as_deref(), url)?;
                validate_browser_url(&full, &self.settings, true)?;
            }
        }

        // Record credential-like static header/cookie/localStorage values as secrets.
        for v in spec
            .headers
            .values()
            .chain(spec.local_storage.values())
            .chain(spec.cookies.iter().map(|c| &c.value))
        {
            record_secret(discovered_secrets, v);
        }

        let context_id = self.create_context()?;
        let prepared = match self.bootstrap_context_auth(
            &context_id,
            spec,
            viewport,
            origin_key.as_deref(),
            discovered_secrets,
        ) {
            Ok(()) => PreparedProfile {
                context_id,
                headers: spec.headers.clone(),
                base_url: spec.base_url.clone(),
                origin_key,
            },
            Err(e) => {
                self.dispose_context(&context_id);
                return Err(format!("profile `{}` bootstrap failed: {e}", spec.name));
            }
        };

        if !fresh {
            self.profiles.insert(spec.name.clone(), prepared.clone());
        }
        Ok(prepared)
    }

    fn bootstrap_context_auth(
        &mut self,
        context_id: &str,
        spec: &ResolvedProfileSpec,
        viewport: &Viewport,
        profile_origin: Option<&str>,
        discovered_secrets: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut cookies_to_set: Vec<Value> = Vec::new();
        let mut storage_to_set: BTreeMap<String, String> = spec.local_storage.clone();

        // 1. Optional fast HTTP API login -> extract Set-Cookie headers & JSON localStorage fields.
        if let Some(ref login) = spec.login_http {
            let method_upper = login
                .method
                .as_deref()
                .unwrap_or("POST")
                .trim()
                .to_ascii_uppercase();
            let is_mutating_http = !matches!(method_upper.as_str(), "GET" | "HEAD");
            let login_url = resolve_target_url(spec.base_url.as_deref(), &login.url)?;
            let valid_login = validate_browser_url(&login_url, &self.settings, is_mutating_http)?;
            let (http_cookies, extracted_storage, extracted_secrets) =
                execute_login_http(&valid_login, &method_upper, login, &self.settings)?;
            for s in extracted_secrets {
                record_secret(discovered_secrets, &s);
            }
            cookies_to_set.extend(http_cookies);
            for (k, v) in extracted_storage {
                record_secret(discovered_secrets, &v);
                storage_to_set.insert(k, v);
            }
        }

        // 2. Static cookies declared in profile.
        for c in &spec.cookies {
            let cookie_url = match c.url.as_deref().or(spec.base_url.as_deref()) {
                Some(u) => Some(validate_browser_url(u, &self.settings, false)?.to_string()),
                None => None,
            };
            let mut obj = json!({
                "name": c.name,
                "value": c.value,
            });
            if let Some(u) = cookie_url {
                obj["url"] = json!(u);
            }
            if let Some(ref d) = c.domain {
                obj["domain"] = json!(d);
            }
            if let Some(ref p) = c.path {
                obj["path"] = json!(p);
            }
            if let Some(ho) = c.http_only {
                obj["httpOnly"] = json!(ho);
            }
            if let Some(sec) = c.secure {
                obj["secure"] = json!(sec);
            }
            cookies_to_set.push(obj);
        }

        // Apply collected cookies directly to the isolated BrowserContext via Storage.setCookies.
        if !cookies_to_set.is_empty() {
            let control = self.control_handle()?;
            let ctx_id = context_id.to_string();
            let set_res = riff_core::runtime::block_on(async move {
                let mut guard = control.lock().await;
                let mut sink = NullEventSink;
                guard
                    .call_with_timeout(
                        "Storage.setCookies",
                        json!({
                            "browserContextId": ctx_id,
                            "cookies": cookies_to_set,
                        }),
                        Duration::from_secs(10),
                        &mut sink,
                    )
                    .await
                    .map(|_| ())
            });
            if set_res.is_err() {
                self.invalidate();
            }
            set_res?;
        }

        // 3. Seed localStorage strictly on the exact verified target origin (never after
        //    a cross-origin or cross-port redirect!).
        if !storage_to_set.is_empty() {
            let origin_url = spec
                .base_url
                .as_deref()
                .or_else(|| spec.login_http.as_ref().map(|l| l.url.as_str()))
                .ok_or_else(|| {
                    "profile `local_storage` requires `base_url` (or `login_http.url`) to establish origin"
                        .to_string()
                })?;
            let valid_origin = validate_browser_url(origin_url, &self.settings, false)?;
            let expected_origin_key = url_origin_key(&valid_origin);
            let seed_url = format!(
                "{}://{}{}/",
                valid_origin.scheme(),
                valid_origin.host_str().unwrap_or("127.0.0.1"),
                valid_origin
                    .port()
                    .map(|p| format!(":{p}"))
                    .unwrap_or_default()
            );

            let control = self.control_handle()?;
            let port = self.debug_port()?;
            let ctx_id = context_id.to_string();
            let headers = spec.headers.clone();
            let vp = viewport.clone();
            let settings = self.settings.clone();
            let tracker = self.tracker.clone();
            let orig_opt = profile_origin
                .map(str::to_string)
                .or(Some(expected_origin_key.clone()));

            let (ls_res, ls_closed) = riff_core::runtime::block_on(async move {
                let mut tab = match open_tab_async(
                    Arc::clone(&control),
                    port,
                    Some(&ctx_id),
                    &vp,
                    &settings,
                    false,
                    orig_opt.as_deref(),
                    &headers,
                    ObserverConfig {
                        forbid_console_errors: false,
                        forbid_http_status_gte: None,
                        forbid_failed_requests: false,
                        ignore_url_patterns: Vec::new(),
                    },
                    &tracker,
                    Duration::from_secs(10),
                )
                .await
                {
                    Ok(t) => t,
                    Err(e) => return (Err(e), true),
                };

                let res = async {
                    let final_url = navigate_and_settle_tab(
                        &mut tab,
                        &seed_url,
                        0,
                        0,
                        Duration::from_secs(15),
                    )
                    .await?;
                    let actual_origin = Url::parse(&final_url)
                        .map(|u| url_origin_key(&u))
                        .unwrap_or_default();
                    if actual_origin != expected_origin_key {
                        return Err(format!(
                            "refusing to inject localStorage after cross-origin redirect (`{expected_origin_key}` -> `{actual_origin}`)"
                        ));
                    }
                    // C1: Perform origin verification AND localStorage.setItem atomically
                    // inside the same JS evaluation so a concurrent redirect cannot cause TOCTOU.
                    let map_json = serde_json::to_string(&storage_to_set)
                        .map_err(|e| format!("cannot encode localStorage map: {e}"))?;
                    let expected_js_origin = format!(
                        "{}://{}{}",
                        valid_origin.scheme(),
                        valid_origin.host_str().unwrap_or("127.0.0.1"),
                        valid_origin
                            .port()
                            .map(|p| format!(":{p}"))
                            .unwrap_or_default()
                    );
                    let exp_origin_json =
                        serde_json::to_string(&expected_js_origin).map_err(|e| e.to_string())?;
                    let js = format!(
                        "(() => {{ if (window.location.origin !== {exp_origin_json}) return {{ ok: false, actual: window.location.origin || '' }}; const m = {map_json}; for (const [k, v] of Object.entries(m)) {{ localStorage.setItem(k, String(v)); }} return {{ ok: true }}; }})()"
                    );
                    let val = tab
                        .conn
                        .evaluate_js_with_timeout(&js, Duration::from_secs(5), &mut tab.observer)
                        .await?;
                    if val.get("ok").and_then(Value::as_bool) != Some(true) {
                        let got = val
                            .get("actual")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        return Err(format!(
                            "refusing to inject localStorage after cross-origin redirect (`{expected_js_origin}` -> `{got}`)"
                        ));
                    }
                    Ok::<(), String>(())
                }
                .await;
                let closed = close_tab_async(control, &tab.target_id, &tracker).await;
                (res, closed)
            });
            if !ls_closed {
                self.invalidate();
                return Err("failed to close localStorage bootstrap tab".into());
            }
            ls_res?;
        }

        // 4. Optional UI login steps: treated as mutating actions (`is_mutating_flow = true`)
        //    so `allowRemoteFlows = false` blocks remote clicks/fills/JS unconditionally.
        if !spec.login_steps.is_empty() {
            if let Some(ref base) = spec.base_url {
                validate_browser_url(base, &self.settings, true)?;
            }
            for step in &spec.login_steps {
                if let FlowStep::Goto { url, .. } = step {
                    let full = resolve_target_url(spec.base_url.as_deref(), url)?;
                    validate_browser_url(&full, &self.settings, true)?;
                }
            }

            let control = self.control_handle()?;
            let port = self.debug_port()?;
            let ctx_id = context_id.to_string();
            let headers = spec.headers.clone();
            let base_url = spec.base_url.clone();
            let steps = spec.login_steps.clone();
            let settings = self.settings.clone();
            let vp = viewport.clone();
            let tracker = self.tracker.clone();
            let orig_opt = profile_origin.map(str::to_string);

            let (login_res, login_closed) = riff_core::runtime::block_on(async move {
                let login_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                let mut tab = match open_tab_async(
                    Arc::clone(&control),
                    port,
                    Some(&ctx_id),
                    &vp,
                    &settings,
                    true,
                    orig_opt.as_deref(),
                    &headers,
                    ObserverConfig::default(),
                    &tracker,
                    Duration::from_secs(10),
                )
                .await
                {
                    Ok(t) => t,
                    Err(e) => return (Err(e), true),
                };
                let step_budget = login_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .max(Duration::from_secs(1));
                let mut res = crate::browser::flow::run_steps_on_tab(
                    &mut tab,
                    &steps,
                    base_url.as_deref(),
                    None,
                    step_budget,
                )
                .await
                .map(|_| ())
                .map_err(|e| e.message);

                // N5: Wait for in-flight login requests to settle AND check observer
                // violations (HTTP 4xx/5xx, failed requests, JS exceptions) BEFORE caching
                // the profile context!
                if res.is_ok() {
                    let settle_rem = login_deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .clamp(Duration::from_millis(500), Duration::from_secs(5));
                    if let Err(idle_err) = crate::browser::actions::wait_for_network_idle_strict(
                        &mut tab, 250, settle_rem,
                    )
                    .await
                    {
                        res = Err(format!("login_steps network settle failed: {idle_err}"));
                    }
                }
                if res.is_ok() {
                    let violations = tab.observer.collect_violations();
                    if !violations.is_empty() {
                        res = Err(format!(
                            "login_steps observed {} error(s): {}",
                            violations.len(),
                            violations.join("; ")
                        ));
                    }
                }
                let closed = close_tab_async(control, &tab.target_id, &tracker).await;
                (res, closed)
            });
            if !login_closed {
                self.invalidate();
                return Err("failed to close login_steps bootstrap tab".into());
            }
            login_res?;
        }

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn open_tab_async(
    control: Arc<Mutex<CdpConn>>,
    debug_port: u16,
    context_id: Option<&str>,
    viewport: &Viewport,
    settings: &BrowserSettings,
    is_mutating_flow: bool,
    profile_origin: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    observer_cfg: ObserverConfig,
    tracker: &TabTracker,
    open_timeout: Duration,
) -> Result<BrowserTab, String> {
    let deadline = tokio::time::Instant::now() + open_timeout.max(Duration::from_millis(200));
    let rem_create = deadline.saturating_duration_since(tokio::time::Instant::now());
    let target_id = {
        let mut guard = tokio::time::timeout(rem_create, control.lock())
            .await
            .map_err(|_| {
                "timed out acquiring CDP control lock for Target.createTarget".to_string()
            })?;
        let mut sink = NullEventSink;
        let mut params = json!({ "url": "about:blank" });
        if let Some(ctx) = context_id {
            params["browserContextId"] = json!(ctx);
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timed out before Target.createTarget".into());
        }
        let res = guard
            .call_with_timeout("Target.createTarget", params, rem, &mut sink)
            .await?;
        res.get("targetId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "Target.createTarget returned no targetId".to_string())?
    };

    tracker.record_open();

    let rem_ws = deadline.saturating_duration_since(tokio::time::Instant::now());
    let page_path = format!("/devtools/page/{target_id}");
    let mut conn = if rem_ws.is_zero() {
        close_tab_async(control, &target_id, tracker).await;
        return Err(format!("timed out connecting to page target `{target_id}`"));
    } else {
        match CdpConn::connect_with_timeout(debug_port, &page_path, rem_ws).await {
            Ok(c) => c,
            Err(e) => {
                close_tab_async(control, &target_id, tracker).await;
                return Err(format!("cannot connect to page target `{target_id}`: {e}"));
            }
        }
    };
    // Enable Fetch request interception whenever origin-scoped headers are configured
    // or non-loopback hosts are allowlisted (enforcing per-hop port/origin boundaries).
    let fetch_intercept_enabled = !extra_headers.is_empty() || !settings.allowed_hosts().is_empty();
    let mut observer = if fetch_intercept_enabled {
        PageObserver::new(observer_cfg).with_fetch_policy(FetchPolicy {
            settings: settings.clone(),
            allow_mutating_doc: is_mutating_flow,
            profile_origin: profile_origin.map(str::to_string),
            profile_headers: extra_headers.clone(),
        })
    } else {
        PageObserver::new(observer_cfg)
    };

    let init_res = async {
        let step_rem = |method: &'static str| -> Result<Duration, String> {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                Err(format!("timed out during tab init `{method}`"))
            } else {
                Ok(rem)
            }
        };
        conn.call_with_timeout(
            "Page.enable",
            json!({}),
            step_rem("Page.enable")?,
            &mut observer,
        )
        .await?;
        conn.call_with_timeout(
            "Runtime.enable",
            json!({}),
            step_rem("Runtime.enable")?,
            &mut observer,
        )
        .await?;
        conn.call_with_timeout(
            "Log.enable",
            json!({}),
            step_rem("Log.enable")?,
            &mut observer,
        )
        .await?;
        conn.call_with_timeout(
            "Network.enable",
            json!({}),
            step_rem("Network.enable")?,
            &mut observer,
        )
        .await?;
        conn.call_with_timeout(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": viewport.width,
                "height": viewport.height,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
            step_rem("Emulation.setDeviceMetricsOverride")?,
            &mut observer,
        )
        .await?;
        conn.call_with_timeout(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": WEBGL_WATCH_INIT_SCRIPT }),
            step_rem("Page.addScriptToEvaluateOnNewDocument")?,
            &mut observer,
        )
        .await?;
        if fetch_intercept_enabled {
            conn.call_with_timeout(
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
                step_rem("Fetch.enable")?,
                &mut observer,
            )
            .await?;
        }
        Ok::<(), String>(())
    }
    .await;

    if let Err(e) = init_res {
        close_tab_async(control, &target_id, tracker).await;
        return Err(e);
    }

    Ok(BrowserTab {
        target_id,
        conn,
        observer,
        settings: settings.clone(),
        is_mutating_flow,
        profile_origin: profile_origin.map(str::to_string),
        profile_headers: extra_headers.clone(),
        fetch_intercept_enabled,
    })
}

pub async fn close_tab_async(
    control: Arc<Mutex<CdpConn>>,
    target_id: &str,
    tracker: &TabTracker,
) -> bool {
    let ok = match tokio::time::timeout(Duration::from_secs(3), control.lock()).await {
        Ok(mut guard) => {
            let mut sink = NullEventSink;
            guard
                .call_with_timeout(
                    "Target.closeTarget",
                    json!({ "targetId": target_id }),
                    Duration::from_secs(5),
                    &mut sink,
                )
                .await
                .is_ok()
        }
        Err(_) => false,
    };
    if ok {
        tracker.record_close();
    }
    ok
}

/// Records runtime-discovered auth values (session cookies, JWTs, API keys,
/// bearer headers, short mixed tokens >= 6 chars) for automatic redaction while
/// skipping short plain lowercase words (e.g. `"member"`, `"admin"`, `"guest"`)
/// that would collide with probe IDs or UI labels.
fn record_secret(sink: &mut Vec<String>, val: &str) {
    let trimmed = val.trim();
    if trimmed.len() < 6 {
        return;
    }
    let is_short_plain_word = trimmed.len() <= 8
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'-' || b == b'_');
    if is_short_plain_word {
        return;
    }
    if !sink.iter().any(|existing| existing == trimmed) {
        sink.push(trimmed.to_string());
    }
}

type LoginHttpOutput = (Vec<Value>, BTreeMap<String, String>, Vec<String>);

fn execute_login_http(
    valid_url: &Url,
    method_upper: &str,
    spec: &ProfileLoginHttpSpec,
    settings: &BrowserSettings,
) -> Result<LoginHttpOutput, String> {
    let timeout = Duration::from_millis(spec.timeout_ms.unwrap_or(15_000));
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("failed to build login HTTP client: {e}"))?;

    let method = reqwest::Method::from_bytes(method_upper.as_bytes())
        .map_err(|e| format!("invalid login_http method: {e}"))?;

    let url_str = valid_url.to_string();
    let headers = spec.headers.clone();
    let body = spec.body.clone();
    let form = spec.form.clone();
    let expect_status = spec.expect_status.unwrap_or(200);
    let ls_map = spec.local_storage_from_json.clone();
    let settings_cl = settings.clone();

    riff_core::runtime::block_on(async move {
        let mut req = client.request(method, &url_str);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        if !form.is_empty() {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in &form {
                ser.append_pair(k, v);
            }
            req = req
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(ser.finish());
        } else if let Some(b) = body {
            req = req.body(b);
        }

        let mut resp = req
            .send()
            .await
            .map_err(|e| format!("login_http request to `{url_str}` failed: {e}"))?;
        let status = resp.status().as_u16();

        if (300..400).contains(&status)
            && let Some(loc) = resp.headers().get(reqwest::header::LOCATION)
            && let Ok(loc_str) = loc.to_str()
            && let Ok(joined) = Url::parse(&url_str).and_then(|u| u.join(loc_str))
        {
            let _ = validate_browser_url(joined.as_str(), &settings_cl, false)?;
        }

        let mut cookies = Vec::new();
        let mut secrets = Vec::new();
        for header_val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(raw) = header_val.to_str()
                && let Some((cookie_json, cookie_val)) = parse_set_cookie_to_cdp(raw, &url_str)
            {
                record_secret(&mut secrets, &cookie_val);
                cookies.push(cookie_json);
            }
        }

        if status != expect_status {
            return Err(format!(
                "login_http `{url_str}` returned HTTP {status}, expected {expect_status}"
            ));
        }

        // Read response body ONLY when `local_storage_from_json` is configured,
        // and enforce a hard 256 KiB cap so oversized responses cannot OOM.
        let mut extracted = BTreeMap::new();
        if !ls_map.is_empty() {
            let mut buf = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| format!("login_http body read failed: {e}"))?
            {
                if buf.len().saturating_add(chunk.len()) > MAX_LOGIN_HTTP_BODY_BYTES {
                    return Err(format!(
                        "login_http response body exceeded {MAX_LOGIN_HTTP_BODY_BYTES} bytes limit"
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            let parsed: Value = serde_json::from_slice(&buf).map_err(|e| {
                format!("login_http response is not valid JSON for local_storage_from_json: {e}")
            })?;
            for (ls_key, ptr) in &ls_map {
                let val = parsed.pointer(ptr).ok_or_else(|| {
                    format!("login_http JSON missing pointer `{ptr}` for localStorage `{ls_key}`")
                })?;
                let str_val = match val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                record_secret(&mut secrets, &str_val);
                extracted.insert(ls_key.clone(), str_val);
            }
        }

        Ok((cookies, extracted, secrets))
    })
}

fn parse_set_cookie_to_cdp(raw: &str, url: &str) -> Option<(Value, String)> {
    let mut parts = raw.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let val_trim = value.trim().to_string();
    let mut obj = json!({
        "name": name,
        "value": val_trim,
        "url": url,
    });
    for attr in parts {
        let attr = attr.trim();
        if attr.eq_ignore_ascii_case("httponly") {
            obj["httpOnly"] = json!(true);
        } else if attr.eq_ignore_ascii_case("secure") {
            obj["secure"] = json!(true);
        } else if let Some((k, v)) = attr.split_once('=') {
            let k_low = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_low == "path" && !v_trim.is_empty() {
                obj["path"] = json!(v_trim);
            } else if k_low == "domain" && !v_trim.is_empty() {
                obj["domain"] = json!(v_trim);
            } else if k_low == "samesite" {
                let ss = match v_trim.to_ascii_lowercase().as_str() {
                    "strict" => Some("Strict"),
                    "lax" => Some("Lax"),
                    "none" => Some("None"),
                    _ => None,
                };
                if let Some(s) = ss {
                    obj["sameSite"] = json!(s);
                }
            }
        }
    }
    Some((obj, val_trim))
}

fn read_chrome_stderr_tail(path: &Path) -> String {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(500)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("; chrome stderr: {tail}")
}

fn wait_for_browser_ws_url(
    port: u16,
    timeout: Duration,
    mut child: Option<&mut Child>,
    stderr_log: &Path,
) -> Result<String, String> {
    let client = build_loopback_http_client(Duration::from_millis(800))?;
    let ver_url = format!("http://127.0.0.1:{port}/json/version");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ch) = child.as_deref_mut()
            && let Ok(Some(status)) = ch.try_wait()
        {
            return Err(format!(
                "Headless Chrome exited early with {status} before exposing CDP on 127.0.0.1:{port}{}",
                read_chrome_stderr_tail(stderr_log)
            ));
        }
        let client_cl = client.clone();
        let url_cl = ver_url.clone();
        if let Ok(resp) =
            riff_core::runtime::block_on(async move { client_cl.get(&url_cl).send().await })
            && let Ok(info) =
                riff_core::runtime::block_on(async move { resp.json::<Value>().await })
            && let Some(ws) = info.get("webSocketDebuggerUrl").and_then(Value::as_str)
        {
            return Ok(ws.to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Err(format!(
        "Headless Chrome CDP on 127.0.0.1:{port} did not expose /json/version within {}ms{}",
        timeout.as_millis(),
        read_chrome_stderr_tail(stderr_log)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_browser_url_enforces_loopback_allowlist_and_remote_flow_guard() {
        let default_cfg = BrowserSettings::default();
        assert!(validate_browser_url("http://127.0.0.1:3000/app", &default_cfg, false).is_ok());
        assert!(validate_browser_url("http://localhost:5173/", &default_cfg, true).is_ok());
        assert!(validate_browser_url("https://staging.example.com/", &default_cfg, false).is_err());

        let remote_read_only = BrowserSettings {
            allowed_hosts: Some(vec!["staging.example.internal:8443".into()]),
            allow_remote_flows: Some(false),
            ..Default::default()
        };
        assert!(
            validate_browser_url(
                "https://staging.example.internal:8443/app",
                &remote_read_only,
                false
            )
            .is_ok()
        );
        // Port restriction must be enforced strictly!
        assert!(
            validate_browser_url(
                "https://staging.example.internal:443/app",
                &remote_read_only,
                false
            )
            .is_err()
        );
        assert!(
            validate_browser_url(
                "https://staging.example.internal:8443/app",
                &remote_read_only,
                true
            )
            .is_err()
        );

        let remote_full = BrowserSettings {
            allowed_hosts: Some(vec!["staging.example.internal".into()]),
            allow_remote_flows: Some(true),
            ..Default::default()
        };
        assert!(
            validate_browser_url("https://staging.example.internal/app", &remote_full, true)
                .is_ok()
        );
    }

    #[test]
    fn build_host_resolver_rules_preserves_ipv6_and_drops_malformed_entries() {
        let cfg = BrowserSettings {
            allowed_hosts: Some(vec![
                "staging.internal:8443".into(),
                "[2001:db8::2]:8443".into(),
                "bad host;inject".into(),
            ]),
            ..Default::default()
        };
        let rules = build_host_resolver_rules(&cfg);
        assert!(rules.contains("EXCLUDE 127.0.0.1"));
        assert!(rules.contains("EXCLUDE staging.internal"));
        assert!(rules.contains("EXCLUDE 2001:db8::2"));
        assert!(!rules.contains("inject"));
    }
}
