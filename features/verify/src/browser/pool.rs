//! Shared single-process or CDP-attached Chrome pool with immediate RAII guards
//! (`ChromeProcessGuard` for spawned instances, non-destructive `AttachedChromeGuard`
//! and per-context `SocksBridgeGuard` for persistent headed CDP instances),
//! per-profile isolated `BrowserContext`s, origin-bound authentication bootstrap
//! (`login_http`, static cookies/headers/localStorage, or UI `login_steps`),
//! structured host/port/flow enforcement, Fetch-level request policy gating,
//! and deterministic launch/concurrency metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;

use riff_core::settings::{BrowserMode, BrowserSettings};

use crate::browser::actions::{FlowStep, navigate_and_settle_tab, url_origin_key};
use crate::browser::cdp::{CdpConn, NullEventSink};
use crate::browser::observer::{
    FetchPolicy, ObserverConfig, PageObserver, WEBGL_WATCH_INIT_SCRIPT,
};
use crate::browser::socks_bridge::{
    DEFAULT_HEADED_DOCKER_BRIDGE_IP, SocksBridgeGuard, has_default_headed_docker_bridge,
};
use crate::harness::is_loopback_host;
use crate::process::{allocate_ephemeral_port, build_loopback_http_client, reap_process_group};

const MAX_LOGIN_HTTP_BODY_BYTES: usize = 256 * 1024;
const DEFAULT_LOCAL_HEADED_CDP_URL: &str = "http://127.0.0.1:9222";
/// Restores `@media (hover: hover)` and `@media (pointer: fine)` to `true` on
/// Linux Chrome instances without a physical mouse device attached.
const DESKTOP_POINTER_BLINK_SETTINGS: &str = "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4";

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

/// Validates a target URL and additionally rejects requests targeting Chrome's
/// own loopback `--remote-debugging-port` (`blocked_loopback_port`).
pub fn validate_browser_url_not_cdp(
    raw: &str,
    settings: &BrowserSettings,
    is_mutating_action: bool,
    blocked_loopback_port: Option<u16>,
) -> Result<Url, String> {
    let parsed = validate_browser_url(raw, settings, is_mutating_action)?;
    if let Some(cdp_port) = blocked_loopback_port
        && parsed.host_str().is_some_and(is_loopback_host)
        && parsed.port_or_known_default() == Some(cdp_port)
    {
        return Err(format!(
            "browser URL `{raw}` is blocked from contacting Chrome CDP port {cdp_port}"
        ));
    }
    Ok(parsed)
}

/// Parses and validates a host-configured CDP discovery URL (`http://127.0.0.1:9222`).
/// Strictly restricted to loopback HTTP without credentials, query parameters, or fragments.
pub fn parse_loopback_cdp_url(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid CDP URL `{trimmed}`: {e}"))?;
    if parsed.scheme() != "http" {
        return Err(format!(
            "CDP URL `{trimmed}` must use `http://` scheme (got `{}`)",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("CDP URL `{trimmed}` must not embed credentials"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!(
            "CDP URL `{trimmed}` must not contain query or fragment components"
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(format!("CDP URL `{trimmed}` has no host"));
    };
    if !is_loopback_host(host) {
        return Err(format!(
            "CDP URL `{trimmed}` targets non-loopback host `{host}` (only 127.0.0.1, localhost, or [::1] allowed)"
        ));
    }
    let port = parsed.port().unwrap_or(80);
    if port == 0 {
        return Err(format!("CDP URL `{trimmed}` has invalid port 0"));
    }
    let clean_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .to_string();
    Ok((clean_host, port))
}

pub fn has_local_gui_display() -> bool {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        return true;
    }
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BrowserBackendKind {
    AttachedHeaded,
    SpawnedHeaded,
    HeadlessDesktopParity,
}

impl BrowserBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AttachedHeaded => "attached-headed",
            Self::SpawnedHeaded => "spawned-headed",
            Self::HeadlessDesktopParity => "headless-desktop-parity",
        }
    }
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

/// Non-destructive RAII guard for an attached persistent Chrome CDP instance:
/// never terminates the external Chrome process or touches pre-existing tabs;
/// disposes only the isolated `BrowserContext`s and targets created by this pool
/// and shuts down the ephemeral SOCKS5 loopback/egress bridge on drop.
struct AttachedChromeGuard {
    cdp_host: String,
    debug_port: u16,
    control: Arc<Mutex<CdpConn>>,
    created_contexts: Arc<std::sync::Mutex<BTreeSet<String>>>,
    created_targets: Arc<std::sync::Mutex<BTreeSet<String>>>,
    socks_bridge: SocksBridgeGuard,
}

impl Drop for AttachedChromeGuard {
    fn drop(&mut self) {
        let targets: Vec<String> = {
            let mut g = self
                .created_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *g).into_iter().collect()
        };
        let contexts: Vec<String> = {
            let mut g = self
                .created_contexts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *g).into_iter().collect()
        };
        if targets.is_empty() && contexts.is_empty() {
            return;
        }
        let control = Arc::clone(&self.control);
        let cdp_host = self.cdp_host.clone();
        let debug_port = self.debug_port;
        riff_core::runtime::block_on(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), async move {
                let mut sink = NullEventSink;
                let mut used_existing = false;
                if let Ok(mut guard) =
                    tokio::time::timeout(Duration::from_millis(400), control.lock()).await
                {
                    let mut all_ok = true;
                    for tid in &targets {
                        if guard
                            .call_with_timeout(
                                "Target.closeTarget",
                                json!({ "targetId": tid }),
                                Duration::from_millis(400),
                                &mut sink,
                            )
                            .await
                            .is_err()
                        {
                            all_ok = false;
                            break;
                        }
                    }
                    if all_ok {
                        for cid in &contexts {
                            if guard
                                .call_with_timeout(
                                    "Target.disposeBrowserContext",
                                    json!({ "browserContextId": cid }),
                                    Duration::from_millis(400),
                                    &mut sink,
                                )
                                .await
                                .is_err()
                            {
                                all_ok = false;
                                break;
                            }
                        }
                    }
                    used_existing = all_ok;
                }

                if !used_existing
                    && let Ok((_, _, ws_path)) =
                        fetch_cdp_version_async(&cdp_host, debug_port, Duration::from_millis(600))
                            .await
                    && let Ok(mut fresh) = CdpConn::connect_host_with_timeout(
                        &cdp_host,
                        debug_port,
                        &ws_path,
                        Duration::from_millis(600),
                    )
                    .await
                {
                    for tid in &targets {
                        let _ = fresh
                            .call_with_timeout(
                                "Target.closeTarget",
                                json!({ "targetId": tid }),
                                Duration::from_millis(300),
                                &mut sink,
                            )
                            .await;
                    }
                    for cid in &contexts {
                        let _ = fresh
                            .call_with_timeout(
                                "Target.disposeBrowserContext",
                                json!({ "browserContextId": cid }),
                                Duration::from_millis(300),
                                &mut sink,
                            )
                            .await;
                    }
                }
            })
            .await;
        });
    }
}

enum ChromeGuard {
    Spawned(ChromeProcessGuard),
    Attached(Box<AttachedChromeGuard>),
}

struct ActiveChrome {
    guard: ChromeGuard,
    backend_kind: BrowserBackendKind,
    browser_version: String,
    normalized_desktop_ua: Option<String>,
    cdp_host: String,
    debug_port: u16,
    control: Arc<Mutex<CdpConn>>,
}

#[derive(Clone)]
pub struct PoolEndpoint {
    pub control: Arc<Mutex<CdpConn>>,
    pub cdp_host: String,
    pub debug_port: u16,
    pub normalized_desktop_ua: Option<String>,
    pub tracker: TabTracker,
    created_targets: Option<Arc<std::sync::Mutex<BTreeSet<String>>>>,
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

/// Shared Chrome pool for one verification run (`auto` headed-first, `headed`, or `headless`).
pub struct BrowserPool {
    scratch_dir: PathBuf,
    settings: BrowserSettings,
    require_explicit_cdp: bool,
    state: Option<ActiveChrome>,
    profiles: BTreeMap<String, PreparedProfile>,
    launch_count: usize,
    last_pgid: Option<i32>,
    last_backend: Option<BrowserBackendKind>,
    last_browser_version: Option<String>,
    last_block_reason: Option<String>,
    contacted_non_loopback: Arc<AtomicBool>,
    tracker: TabTracker,
}

pub struct BrowserTab {
    pub target_id: String,
    pub debug_port: u16,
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
            require_explicit_cdp: false,
            state: None,
            profiles: BTreeMap::new(),
            launch_count: 0,
            last_pgid: None,
            last_backend: None,
            last_browser_version: None,
            last_block_reason: None,
            contacted_non_loopback: Arc::new(AtomicBool::new(false)),
            tracker: TabTracker::new(),
        }
    }

    /// Marks `settings.headed_cdp_url` as an explicit CLI `--cdp-url` override so
    /// connection failures fail fast instead of falling back in `Auto` mode.
    pub fn with_explicit_cdp_required(mut self, required: bool) -> Self {
        self.require_explicit_cdp = required;
        self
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

    pub fn backend_kind(&self) -> Option<BrowserBackendKind> {
        self.last_backend
    }

    pub fn browser_version(&self) -> Option<&str> {
        self.last_browser_version.as_deref()
    }

    pub fn contacted_non_loopback(&self) -> bool {
        self.contacted_non_loopback.load(Ordering::SeqCst)
    }

    pub fn block_reason(&self) -> &str {
        self.last_block_reason.as_deref().unwrap_or(
            "Chrome/Chromium not found (install google-chrome/chromium or set RIFF_CHROME_BIN)",
        )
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

    /// Discards the active Chrome connection/process, clears cached profile
    /// contexts, and resets live tab tracking so the next probe starts cleanly.
    pub fn invalidate(&mut self) {
        self.state = None;
        self.profiles.clear();
        self.tracker.reset_active();
    }

    /// Lazily connects or spawns one Chrome instance for the whole run according
    /// to `BrowserSettings::mode()` (`Auto` headed-first, `Headed`, or `Headless`).
    /// Returns `Ok(false)` when the required browser/display environment is unavailable (`BLOCKED`).
    pub fn ensure_started(&mut self, startup_timeout: Duration) -> Result<bool, String> {
        if let Some(ref mut active) = self.state {
            if let ChromeGuard::Spawned(ref mut proc_guard) = active.guard
                && let Some(ref mut child) = proc_guard.child
                && let Ok(Some(_)) = child.try_wait()
            {
                self.invalidate();
            } else {
                return Ok(true);
            }
        }

        self.last_block_reason = None;

        // Validate host settings upfront so invalid IPs or non-loopback CDP URLs fail loudly.
        let explicit_proxy_ip = self.settings.headed_proxy_bind_ip()?;
        let configured_cdp = match self.settings.headed_cdp_url() {
            Some(raw) => Some((raw.to_string(), parse_loopback_cdp_url(raw)?)),
            None => None,
        };

        if self.require_explicit_cdp {
            let Some((raw_url, (host, port))) = configured_cdp else {
                return Err("`--cdp-url` override was requested without a URL".into());
            };
            let require_headed = self.settings.mode() == BrowserMode::Headed;
            return match self.try_attach_cdp(
                &raw_url,
                &host,
                port,
                explicit_proxy_ip,
                require_headed,
                startup_timeout.clamp(Duration::from_secs(2), Duration::from_secs(15)),
            ) {
                Ok(()) => Ok(true),
                Err(e) => Err(e),
            };
        }

        match self.settings.mode() {
            BrowserMode::Headless => self.try_spawn_chrome(true, startup_timeout),
            BrowserMode::Headed => {
                if let Some((raw_url, (host, port))) = configured_cdp {
                    return match self.try_attach_cdp(
                        &raw_url,
                        &host,
                        port,
                        explicit_proxy_ip,
                        true,
                        Duration::from_secs(3).min(startup_timeout.max(Duration::from_secs(1))),
                    ) {
                        Ok(()) => Ok(true),
                        Err(e) => {
                            self.last_block_reason =
                                Some(format!("Headed Chrome CDP `{raw_url}` unavailable: {e}"));
                            Ok(false)
                        }
                    };
                }

                if !has_local_gui_display() && has_default_headed_docker_bridge() {
                    let (host, port) = parse_loopback_cdp_url(DEFAULT_LOCAL_HEADED_CDP_URL)?;
                    if self
                        .try_attach_cdp(
                            DEFAULT_LOCAL_HEADED_CDP_URL,
                            &host,
                            port,
                            explicit_proxy_ip.or(Some(DEFAULT_HEADED_DOCKER_BRIDGE_IP)),
                            true,
                            Duration::from_millis(1200),
                        )
                        .is_ok()
                    {
                        return Ok(true);
                    }
                }

                if has_local_gui_display() {
                    return self.try_spawn_chrome(false, startup_timeout);
                }

                self.last_block_reason = Some(
                    "Headed Chrome unavailable: no reachable `headedCdpUrl` and neither `DISPLAY` nor `WAYLAND_DISPLAY` is set".into(),
                );
                Ok(false)
            }
            BrowserMode::Auto => {
                // 1. Prefer warm attached headed CDP when configured or when the local
                //    `br-headed0` Docker headed-browser stack is online.
                if let Some((raw_url, (host, port))) = configured_cdp {
                    if self
                        .try_attach_cdp(
                            &raw_url,
                            &host,
                            port,
                            explicit_proxy_ip,
                            false,
                            Duration::from_millis(1200),
                        )
                        .is_ok()
                    {
                        return Ok(true);
                    }
                } else if !has_local_gui_display()
                    && has_default_headed_docker_bridge()
                    && let Ok((host, port)) = parse_loopback_cdp_url(DEFAULT_LOCAL_HEADED_CDP_URL)
                    && self
                        .try_attach_cdp(
                            DEFAULT_LOCAL_HEADED_CDP_URL,
                            &host,
                            port,
                            explicit_proxy_ip.or(Some(DEFAULT_HEADED_DOCKER_BRIDGE_IP)),
                            true,
                            Duration::from_millis(800),
                        )
                        .is_ok()
                {
                    return Ok(true);
                }

                // 2. On interactive desktop hosts (Wayland/X11/macOS/Windows), spawn real
                //    headed Chrome; if the GUI display is stale/disconnected, fall back to
                //    desktop-parity headless instead of failing the run.
                if has_local_gui_display() {
                    match self.try_spawn_chrome(false, startup_timeout) {
                        Ok(true) => return Ok(true),
                        Ok(false) => return Ok(false),
                        Err(_) => {}
                    }
                }

                // 3. Fallback: desktop-parity `--headless=new` (hover/pointer:fine, WebGL2
                //    SwiftShader, normalized desktop UA, and focus emulation).
                self.try_spawn_chrome(true, startup_timeout)
            }
        }
    }

    fn try_attach_cdp(
        &mut self,
        display_url: &str,
        cdp_host: &str,
        debug_port: u16,
        explicit_proxy_ip: Option<IpAddr>,
        require_headed_ua: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout.max(Duration::from_millis(300));
        let (browser_version, raw_ua, ws_path) =
            riff_core::runtime::block_on(fetch_cdp_version_async(cdp_host, debug_port, timeout))
                .map_err(|e| format!("cannot query `{display_url}/json/version`: {e}"))?;

        if require_headed_ua && raw_ua.contains("HeadlessChrome/") {
            return Err(format!(
                "CDP endpoint `{display_url}` reports HeadlessChrome (`{browser_version}`), but headed Chrome is required"
            ));
        }

        let bind_ip = match explicit_proxy_ip {
            Some(ip) => ip,
            None if has_default_headed_docker_bridge() => DEFAULT_HEADED_DOCKER_BRIDGE_IP,
            None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let socks_bridge = SocksBridgeGuard::start(
            bind_ip,
            debug_port,
            self.settings.clone(),
            Some(Arc::clone(&self.contacted_non_loopback)),
        )?;

        let hs_timeout = deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(500), Duration::from_secs(10));
        let conn = riff_core::runtime::block_on(CdpConn::connect_host_with_timeout(
            cdp_host, debug_port, &ws_path, hs_timeout,
        ))?;

        let control = Arc::new(Mutex::new(conn));
        let normalized_desktop_ua = raw_ua
            .contains("HeadlessChrome/")
            .then(|| raw_ua.replace("HeadlessChrome/", "Chrome/"));
        let attached = AttachedChromeGuard {
            cdp_host: cdp_host.to_string(),
            debug_port,
            control: Arc::clone(&control),
            created_contexts: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            created_targets: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            socks_bridge,
        };

        self.last_pgid = None;
        self.last_backend = Some(BrowserBackendKind::AttachedHeaded);
        self.last_browser_version = Some(browser_version.clone());
        self.launch_count += 1;
        self.state = Some(ActiveChrome {
            guard: ChromeGuard::Attached(Box::new(attached)),
            backend_kind: BrowserBackendKind::AttachedHeaded,
            browser_version,
            normalized_desktop_ua,
            cdp_host: cdp_host.to_string(),
            debug_port,
            control,
        });
        Ok(())
    }

    fn try_spawn_chrome(
        &mut self,
        headless: bool,
        startup_timeout: Duration,
    ) -> Result<bool, String> {
        let Some(chrome_bin) = find_chrome_binary() else {
            self.last_block_reason = Some(
                "Chrome/Chromium not found (install google-chrome/chromium or set RIFF_CHROME_BIN)"
                    .into(),
            );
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
        if headless {
            cmd.arg("--headless=new");
        }
        cmd.args([
            "--enable-unsafe-swiftshader",
            DESKTOP_POINTER_BLINK_SETTINGS,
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
        cmd.arg(format!(
            "--window-size={},{}",
            self.settings.viewport_width(),
            self.settings.viewport_height()
        ));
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
        let (browser_version, raw_ua, ws_url) = wait_for_browser_version_info(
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

        let backend_kind = if headless {
            BrowserBackendKind::HeadlessDesktopParity
        } else {
            BrowserBackendKind::SpawnedHeaded
        };
        let normalized_desktop_ua = raw_ua
            .contains("HeadlessChrome/")
            .then(|| raw_ua.replace("HeadlessChrome/", "Chrome/"));

        self.last_backend = Some(backend_kind);
        self.last_browser_version = Some(browser_version.clone());
        self.launch_count += 1;
        self.state = Some(ActiveChrome {
            guard: ChromeGuard::Spawned(guard),
            backend_kind,
            browser_version,
            normalized_desktop_ua,
            cdp_host: "127.0.0.1".into(),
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

    pub fn endpoint(&self) -> Result<PoolEndpoint, String> {
        let active = self
            .state
            .as_ref()
            .ok_or_else(|| "browser pool is not started".to_string())?;
        let _ = active.backend_kind;
        let _ = &active.browser_version;
        let created_targets = match active.guard {
            ChromeGuard::Spawned(_) => None,
            ChromeGuard::Attached(ref att) => Some(Arc::clone(&att.created_targets)),
        };
        Ok(PoolEndpoint {
            control: Arc::clone(&active.control),
            cdp_host: active.cdp_host.clone(),
            debug_port: active.debug_port,
            normalized_desktop_ua: active.normalized_desktop_ua.clone(),
            tracker: self.tracker.clone(),
            created_targets,
        })
    }

    pub fn create_context(&mut self) -> Result<String, String> {
        let active = self
            .state
            .as_ref()
            .ok_or_else(|| "browser pool is not started".to_string())?;
        let control = Arc::clone(&active.control);
        let (dispose_on_detach, proxy_url, created_contexts) = match active.guard {
            ChromeGuard::Spawned(_) => (false, None, None),
            ChromeGuard::Attached(ref att) => (
                true,
                Some(att.socks_bridge.proxy_url().to_string()),
                Some(Arc::clone(&att.created_contexts)),
            ),
        };

        let res = riff_core::runtime::block_on(async move {
            let mut guard = control.lock().await;
            let mut sink = NullEventSink;
            let mut params = json!({ "disposeOnDetach": dispose_on_detach });
            if let Some(prx) = proxy_url {
                params["proxyServer"] = json!(prx);
                params["proxyBypassList"] = json!("<-loopback>");
            }
            let val = guard
                .call_with_timeout(
                    "Target.createBrowserContext",
                    params,
                    Duration::from_secs(10),
                    &mut sink,
                )
                .await?;
            let cid = val
                .get("browserContextId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    "Target.createBrowserContext returned no browserContextId".to_string()
                })?;
            if let Some(ref set) = created_contexts {
                set.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(cid.clone());
            }
            Ok::<String, String>(cid)
        });
        if res.is_err() {
            self.invalidate();
        }
        res
    }

    pub fn dispose_context(&mut self, context_id: &str) {
        let Some(ref active) = self.state else {
            return;
        };
        let control = Arc::clone(&active.control);
        let created_contexts = match active.guard {
            ChromeGuard::Spawned(_) => None,
            ChromeGuard::Attached(ref att) => Some(Arc::clone(&att.created_contexts)),
        };
        let id = context_id.to_string();
        let failed = riff_core::runtime::block_on(async move {
            let mut guard = control.lock().await;
            let mut sink = NullEventSink;
            let ok = guard
                .call_with_timeout(
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": id }),
                    Duration::from_secs(5),
                    &mut sink,
                )
                .await
                .is_ok();
            if ok && let Some(ref set) = created_contexts {
                set.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            }
            !ok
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
        let blocked_port = self.debug_port().ok();
        if let Some(ref base) = spec.base_url {
            validate_browser_url_not_cdp(
                base,
                &self.settings,
                !spec.login_steps.is_empty(),
                blocked_port,
            )?;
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
            validate_browser_url_not_cdp(
                &login_url,
                &self.settings,
                is_mutating_http,
                blocked_port,
            )?;
        }
        for (idx, step) in spec.login_steps.iter().enumerate() {
            step.validate(&format!("profile `{}` login_steps[{idx}]", spec.name))?;
            if let FlowStep::Goto { url, .. } = step {
                let full = resolve_target_url(spec.base_url.as_deref(), url)?;
                validate_browser_url_not_cdp(&full, &self.settings, true, blocked_port)?;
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

        let blocked_port = self.debug_port().ok();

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
            let valid_login = validate_browser_url_not_cdp(
                &login_url,
                &self.settings,
                is_mutating_http,
                blocked_port,
            )?;
            let (http_cookies, extracted_storage, extracted_secrets) = execute_login_http(
                &valid_login,
                &method_upper,
                login,
                &self.settings,
                blocked_port,
            )?;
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
                Some(u) => Some(
                    validate_browser_url_not_cdp(u, &self.settings, false, blocked_port)?
                        .to_string(),
                ),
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
            let valid_origin =
                validate_browser_url_not_cdp(origin_url, &self.settings, false, blocked_port)?;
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

            let endpoint = self.endpoint()?;
            let ctx_id = context_id.to_string();
            let headers = spec.headers.clone();
            let vp = viewport.clone();
            let settings = self.settings.clone();
            let orig_opt = profile_origin
                .map(str::to_string)
                .or(Some(expected_origin_key.clone()));

            let (ls_res, ls_closed) = riff_core::runtime::block_on(async move {
                let mut tab = match open_tab_async(
                    &endpoint,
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
                        max_request_ms: None,
                    },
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
                let closed = close_tab_async(&endpoint, &tab.target_id).await;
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
                validate_browser_url_not_cdp(base, &self.settings, true, blocked_port)?;
            }
            for step in &spec.login_steps {
                if let FlowStep::Goto { url, .. } = step {
                    let full = resolve_target_url(spec.base_url.as_deref(), url)?;
                    validate_browser_url_not_cdp(&full, &self.settings, true, blocked_port)?;
                }
            }

            let endpoint = self.endpoint()?;
            let ctx_id = context_id.to_string();
            let headers = spec.headers.clone();
            let base_url = spec.base_url.clone();
            let steps = spec.login_steps.clone();
            let settings = self.settings.clone();
            let vp = viewport.clone();
            let orig_opt = profile_origin.map(str::to_string);

            let (login_res, login_closed) = riff_core::runtime::block_on(async move {
                let login_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                let mut tab = match open_tab_async(
                    &endpoint,
                    Some(&ctx_id),
                    &vp,
                    &settings,
                    true,
                    orig_opt.as_deref(),
                    &headers,
                    ObserverConfig::default(),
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
                let closed = close_tab_async(&endpoint, &tab.target_id).await;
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
    endpoint: &PoolEndpoint,
    context_id: Option<&str>,
    viewport: &Viewport,
    settings: &BrowserSettings,
    is_mutating_flow: bool,
    profile_origin: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    observer_cfg: ObserverConfig,
    open_timeout: Duration,
) -> Result<BrowserTab, String> {
    let deadline = tokio::time::Instant::now() + open_timeout.max(Duration::from_millis(200));
    let rem_create = deadline.saturating_duration_since(tokio::time::Instant::now());
    let target_id = {
        let mut guard = tokio::time::timeout(rem_create, endpoint.control.lock())
            .await
            .map_err(|_| {
                "timed out acquiring CDP control lock for Target.createTarget".to_string()
            })?;
        let mut sink = NullEventSink;
        // `background: true` avoids raising/stealing OS or tab focus in headed Chrome
        // while `Emulation.setFocusEmulationEnabled` keeps `document.visibilityState === "visible"`
        // and `document.hasFocus() === true` at >2x lower per-tab latency.
        let mut params = json!({ "url": "about:blank", "background": true });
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
        let tid = res
            .get("targetId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "Target.createTarget returned no targetId".to_string())?;
        if let Some(ref set) = endpoint.created_targets {
            set.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tid.clone());
        }
        tid
    };

    endpoint.tracker.record_open();

    let rem_ws = deadline.saturating_duration_since(tokio::time::Instant::now());
    let page_path = format!("/devtools/page/{target_id}");
    let mut conn = if rem_ws.is_zero() {
        close_tab_async(endpoint, &target_id).await;
        return Err(format!("timed out connecting to page target `{target_id}`"));
    } else {
        match CdpConn::connect_host_with_timeout(
            &endpoint.cdp_host,
            endpoint.debug_port,
            &page_path,
            rem_ws,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                close_tab_async(endpoint, &target_id).await;
                return Err(format!("cannot connect to page target `{target_id}`: {e}"));
            }
        }
    };
    // Enable full Fetch interception when origin-scoped headers or non-loopback
    // `allowedHosts` are configured; otherwise, whenever SOCKS5 context-level
    // port blocking is not active (spawned Chrome or `context_id: None`), enable
    // narrow port-scoped Fetch interception strictly on `endpoint.debug_port` so
    // subresources and 30x redirects cannot probe Chrome's own CDP endpoint while
    // normal application requests pay zero extra CDP RPC round-trips.
    let full_fetch_intercept = !extra_headers.is_empty() || !settings.allowed_hosts().is_empty();
    let socks_protects_tab = endpoint.created_targets.is_some() && context_id.is_some();
    let cdp_port_fetch_guard = !full_fetch_intercept && !socks_protects_tab;
    let fetch_intercept_enabled = full_fetch_intercept || cdp_port_fetch_guard;
    let mut observer = if fetch_intercept_enabled {
        PageObserver::new(observer_cfg).with_fetch_policy(FetchPolicy {
            settings: settings.clone(),
            allow_mutating_doc: is_mutating_flow,
            profile_origin: profile_origin.map(str::to_string),
            profile_headers: extra_headers.clone(),
            blocked_loopback_port: Some(endpoint.debug_port),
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
        let _ = conn
            .call_with_timeout(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
                step_rem("Emulation.setFocusEmulationEnabled")?,
                &mut observer,
            )
            .await;
        if let Some(ref ua) = endpoint.normalized_desktop_ua {
            conn.call_with_timeout(
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": ua }),
                step_rem("Emulation.setUserAgentOverride")?,
                &mut observer,
            )
            .await?;
        }
        conn.call_with_timeout(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": WEBGL_WATCH_INIT_SCRIPT }),
            step_rem("Page.addScriptToEvaluateOnNewDocument")?,
            &mut observer,
        )
        .await?;
        if fetch_intercept_enabled {
            let patterns = if full_fetch_intercept || matches!(endpoint.debug_port, 80 | 443) {
                json!([{ "urlPattern": "*", "requestStage": "Request" }])
            } else {
                let p = endpoint.debug_port;
                json!([
                    { "urlPattern": format!("*://*:{p}/*"), "requestStage": "Request" },
                    { "urlPattern": format!("*://*:{p}"), "requestStage": "Request" },
                    { "urlPattern": format!("*://*:{p}?*"), "requestStage": "Request" },
                ])
            };
            conn.call_with_timeout(
                "Fetch.enable",
                json!({ "patterns": patterns }),
                step_rem("Fetch.enable")?,
                &mut observer,
            )
            .await?;
        }
        Ok::<(), String>(())
    }
    .await;

    if let Err(e) = init_res {
        close_tab_async(endpoint, &target_id).await;
        return Err(e);
    }

    Ok(BrowserTab {
        target_id,
        debug_port: endpoint.debug_port,
        conn,
        observer,
        settings: settings.clone(),
        is_mutating_flow,
        profile_origin: profile_origin.map(str::to_string),
        profile_headers: extra_headers.clone(),
        fetch_intercept_enabled,
    })
}

pub async fn close_tab_async(endpoint: &PoolEndpoint, target_id: &str) -> bool {
    let ok = match tokio::time::timeout(Duration::from_secs(3), endpoint.control.lock()).await {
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
        if let Some(ref set) = endpoint.created_targets {
            set.lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(target_id);
        }
        endpoint.tracker.record_close();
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
    blocked_port: Option<u16>,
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
            let _ =
                validate_browser_url_not_cdp(joined.as_str(), &settings_cl, false, blocked_port)?;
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

async fn fetch_cdp_version_async(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(String, String, String), String> {
    let client = build_loopback_http_client(timeout)?;
    let clean_host = host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host.trim());
    let host_hdr = if clean_host.contains(':') {
        format!("[{clean_host}]:{port}")
    } else {
        format!("{clean_host}:{port}")
    };
    let ver_url = format!("http://{host_hdr}/json/version");
    let resp = client
        .get(&ver_url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let info: Value = resp.json().await.map_err(|e| e.to_string())?;
    let ws = info
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing `webSocketDebuggerUrl` in /json/version".to_string())?;
    let parsed_ws =
        Url::parse(ws).map_err(|e| format!("invalid browser CDP ws url `{ws}`: {e}"))?;
    let ws_path = match parsed_ws.query() {
        Some(q) => format!("{}?{q}", parsed_ws.path()),
        None => parsed_ws.path().to_string(),
    };
    let browser_ver = info
        .get("Browser")
        .and_then(Value::as_str)
        .unwrap_or("Chrome")
        .to_string();
    let user_agent = info
        .get("User-Agent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((browser_ver, user_agent, ws_path))
}

fn wait_for_browser_version_info(
    port: u16,
    timeout: Duration,
    mut child: Option<&mut Child>,
    stderr_log: &Path,
) -> Result<(String, String, String), String> {
    let client = build_loopback_http_client(Duration::from_millis(800))?;
    let ver_url = format!("http://127.0.0.1:{port}/json/version");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ch) = child.as_deref_mut()
            && let Ok(Some(status)) = ch.try_wait()
        {
            return Err(format!(
                "Chrome exited early with {status} before exposing CDP on 127.0.0.1:{port}{}",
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
            let browser_ver = info
                .get("Browser")
                .and_then(Value::as_str)
                .unwrap_or("Chrome")
                .to_string();
            let user_agent = info
                .get("User-Agent")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return Ok((browser_ver, user_agent, ws.to_string()));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Err(format!(
        "Chrome CDP on 127.0.0.1:{port} did not expose /json/version within {}ms{}",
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
