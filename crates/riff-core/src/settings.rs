//! riff configuration: `$RIFF_HOME/config.json`.
//!
//! The `web`, `decision` and rerank sections are nyan's `settings.nyan.web`,
//! `settings.nyan.decision` and `settings.nyan.retrieval.rerank` types (nyan
//! 3227f768e, `utils/settings/nyan.rs`). Every field is `Option` and the
//! design defaults live in accessors, as in nyan, so "unset" stays
//! distinguishable from "set to the default".

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

// ════════════════════════════════════════════════════════════
// Rerank
// ════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct RerankSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_n: Option<u32>,
    /// Characters of each document sent to the reranker. The caller's snippet
    /// is not shortened. Default stays inside the service's 4096-token limit
    /// at one token per character, with room for the template and the query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_document_chars: Option<u32>,
}

impl RerankSettings {
    pub fn url(&self) -> &str {
        self.url.as_deref().unwrap_or("http://10.144.0.11:8091")
    }
    pub fn model(&self) -> &str {
        self.model.as_deref().unwrap_or("qwen3-reranker-0.6b")
    }
    pub fn top_n(&self) -> u32 {
        // Eval 2026-11-01: top_n=10 beat 20 on Hit@5 and MRR at about 1/4 the latency.
        self.top_n.unwrap_or(10)
    }
    pub fn max_document_chars(&self) -> u32 {
        self.max_document_chars.unwrap_or(3_000)
    }
}

// ════════════════════════════════════════════════════════════
// Web (external search)
// ════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct WebSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub providers: Option<BTreeMap<String, ProviderConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<WebSearchSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch: Option<WebFetchSettings>,
    /// Provider fallback order for WebFetch (external search 4.6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_fallback: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_via: Option<FetchVia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ports: Option<Vec<u16>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Unicode scalars (external search 4.4); hard cap 40000.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_return_chars: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_retention_days: Option<u32>,
    /// Intercept the host agent's built-in web tools (design 7.1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intercept_builtin: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct ProviderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<String>,
    /// Test/mocking seam; absent means the provider's official URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// SearXNG only: the deployed instance URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_calls_per_session: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct WebSearchSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recall_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fusion_keep: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_cap: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rrf_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_provider_deadline_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// Soft quorum elapsed time (ms) after which straggler providers only get
    /// `straggler_grace_ms` once enough providers have already succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quorum_deadline_ms: Option<u64>,
    /// Extra grace window (ms) given to stragglers once quorum is met past `quorum_deadline_ms`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub straggler_grace_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_per_session: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_searches: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank: Option<WebRerankSettings>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct WebRerankSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Flat rerank endpoint URL (`web.search.rerank.url`), matching `docs/design.md`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_n: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_document_chars: Option<u32>,
    /// Legacy nested service block (`web.search.rerank.service.url`), retained
    /// for backward compatibility.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<RerankSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet_chars: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct WebFetchSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_redirects: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_per_session: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes_per_session: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_deadline_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchVia {
    Proxy,
    Direct,
}

/// Built-in provider defaults from external-search 2.2 / 5.
pub struct ProviderDefaults {
    pub name: &'static str,
    pub api_key_file: Option<&'static str>,
    pub max_calls_per_session: Option<u32>,
    pub url: Option<&'static str>,
}

pub const BUILTIN_PROVIDERS: &[ProviderDefaults] = &[
    ProviderDefaults {
        name: "anysearch",
        api_key_file: Some("$RIFF_HOME/keys/anysearch"),
        max_calls_per_session: Some(40),
        url: None,
    },
    ProviderDefaults {
        name: "brave",
        api_key_file: Some("$RIFF_HOME/keys/brave"),
        max_calls_per_session: Some(40),
        url: None,
    },
    ProviderDefaults {
        name: "deepseek",
        api_key_file: Some("$RIFF_HOME/keys/deepseek"),
        max_calls_per_session: Some(60),
        url: None,
    },
    ProviderDefaults {
        name: "exa",
        api_key_file: Some("$RIFF_HOME/keys/exa"),
        max_calls_per_session: Some(40),
        url: None,
    },
    ProviderDefaults {
        name: "firecrawl",
        api_key_file: Some("$RIFF_HOME/keys/firecrawl"),
        max_calls_per_session: Some(20),
        url: None,
    },
    ProviderDefaults {
        name: "jina",
        api_key_file: Some("$RIFF_HOME/keys/jina"),
        max_calls_per_session: Some(60),
        url: None,
    },
    ProviderDefaults {
        name: "parallel",
        api_key_file: Some("$RIFF_HOME/keys/parallel"),
        max_calls_per_session: Some(40),
        url: None,
    },
    ProviderDefaults {
        name: "serper",
        api_key_file: Some("$RIFF_HOME/keys/serper"),
        max_calls_per_session: Some(40),
        url: None,
    },
    ProviderDefaults {
        name: "tavily",
        api_key_file: Some("$RIFF_HOME/keys/tavily"),
        max_calls_per_session: Some(20),
        url: None,
    },
    ProviderDefaults {
        name: "tinyfish",
        api_key_file: Some("$RIFF_HOME/keys/tinyfish"),
        max_calls_per_session: Some(60),
        url: None,
    },
];

/// Legacy provider identifiers accepted and ignored in `$RIFF_HOME/config.json`
/// so existing installations do not break on upgrade.
pub const RETIRED_PROVIDERS: &[&str] = &["searxng"];

pub fn is_retired_provider(name: &str) -> bool {
    RETIRED_PROVIDERS.contains(&name)
}

pub fn provider_names() -> Vec<&'static str> {
    BUILTIN_PROVIDERS.iter().map(|p| p.name).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedProvider {
    pub enabled: bool,
    pub api_key_file: Option<String>,
    pub base_url: Option<String>,
    pub url: Option<String>,
    pub max_calls_per_session: Option<u32>,
}

impl WebSettings {
    pub fn provider(&self, name: &str) -> ResolvedProvider {
        let builtin = BUILTIN_PROVIDERS.iter().find(|p| p.name == name);
        let config = self
            .providers
            .as_ref()
            .and_then(|providers| providers.get(name));
        ResolvedProvider {
            enabled: config.and_then(|c| c.enabled).unwrap_or(true),
            api_key_file: config
                .and_then(|c| c.api_key_file.clone())
                .or_else(|| builtin.and_then(|b| b.api_key_file.map(str::to_owned))),
            base_url: config.and_then(|c| c.base_url.clone()),
            url: config
                .and_then(|c| c.url.clone())
                .or_else(|| builtin.and_then(|b| b.url.map(str::to_owned))),
            max_calls_per_session: config
                .and_then(|c| c.max_calls_per_session)
                .or_else(|| builtin.and_then(|b| b.max_calls_per_session)),
        }
    }

    pub fn search(&self) -> WebSearchSettings {
        self.search.clone().unwrap_or_default()
    }
    pub fn fetch(&self) -> WebFetchSettings {
        self.fetch.clone().unwrap_or_default()
    }
    pub fn fetch_via(&self) -> FetchVia {
        self.fetch_via.unwrap_or(FetchVia::Proxy)
    }
    pub fn fallback_order(&self) -> Vec<String> {
        match &self.fetch_fallback {
            Some(list) => list
                .iter()
                .filter(|name| !is_retired_provider(name.as_str()))
                .cloned()
                .collect(),
            None => [
                "parallel",
                "firecrawl",
                "jina",
                "exa",
                "tavily",
                "tinyfish",
                "anysearch",
                "deepseek",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        }
    }
    pub fn has_retired_providers(&self) -> bool {
        let in_map = self
            .providers
            .as_ref()
            .is_some_and(|m| m.keys().any(|k| is_retired_provider(k.as_str())));
        let in_fb = self
            .fetch_fallback
            .as_ref()
            .is_some_and(|fb| fb.iter().any(|k| is_retired_provider(k.as_str())));
        in_map || in_fb
    }
    pub fn allow_hosts(&self) -> &[String] {
        self.allow_hosts.as_deref().unwrap_or(&[])
    }
    pub fn deny_hosts(&self) -> &[String] {
        self.deny_hosts.as_deref().unwrap_or(&[])
    }
    pub fn allow_ports(&self) -> &[u16] {
        self.allow_ports.as_deref().unwrap_or(&[])
    }
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.unwrap_or(5_242_880)
    }
    pub fn max_return_chars(&self) -> u32 {
        self.max_return_chars.unwrap_or(20_000).min(40_000)
    }
    pub fn snapshot_retention_days(&self) -> u32 {
        self.snapshot_retention_days.unwrap_or(30)
    }
    pub fn intercept_builtin(&self) -> bool {
        self.intercept_builtin.unwrap_or(true)
    }
}

impl WebSearchSettings {
    pub fn recall_depth(&self) -> u32 {
        self.recall_depth.unwrap_or(20)
    }
    pub fn fusion_keep(&self) -> u32 {
        self.fusion_keep.unwrap_or(30)
    }
    pub fn domain_cap(&self) -> u32 {
        self.domain_cap.unwrap_or(3)
    }
    pub fn rrf_k(&self) -> u32 {
        self.rrf_k.unwrap_or(30)
    }
    pub fn per_provider_deadline_ms(&self) -> u64 {
        self.per_provider_deadline_ms.unwrap_or(8_000)
    }
    pub fn deadline_ms(&self) -> u64 {
        self.deadline_ms.unwrap_or(10_000)
    }
    pub fn quorum_deadline_ms(&self) -> u64 {
        self.quorum_deadline_ms.unwrap_or(1_100)
    }
    pub fn straggler_grace_ms(&self) -> u64 {
        self.straggler_grace_ms.unwrap_or(350)
    }
    pub fn max_per_session(&self) -> u32 {
        self.max_per_session.unwrap_or(40)
    }
    pub fn max_concurrent_searches(&self) -> u32 {
        self.max_concurrent_searches.unwrap_or(4)
    }
    pub fn rerank(&self) -> WebRerankSettings {
        self.rerank.clone().unwrap_or_default()
    }
}

impl WebRerankSettings {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms.unwrap_or(2_000)
    }
    pub fn snippet_chars(&self) -> u32 {
        self.snippet_chars.unwrap_or(500)
    }
    /// Resolves either flat `web.search.rerank.url` or legacy nested `service.url`.
    pub fn effective_service(&self) -> Option<RerankSettings> {
        let nested = self.service.as_ref();
        let url = self
            .url
            .clone()
            .or_else(|| nested.and_then(|s| s.url.clone()))?;
        Some(RerankSettings {
            url: Some(url),
            model: self
                .model
                .clone()
                .or_else(|| nested.and_then(|s| s.model.clone())),
            top_n: self.top_n.or_else(|| nested.and_then(|s| s.top_n)),
            max_document_chars: self
                .max_document_chars
                .or_else(|| nested.and_then(|s| s.max_document_chars)),
        })
    }
}

impl WebFetchSettings {
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms.unwrap_or(10_000)
    }
    pub fn connect_timeout_ms(&self) -> u64 {
        self.connect_timeout_ms.unwrap_or(5_000)
    }
    pub fn max_redirects(&self) -> u32 {
        self.max_redirects.unwrap_or(5)
    }
    pub fn max_per_session(&self) -> u32 {
        self.max_per_session.unwrap_or(60)
    }
    pub fn max_bytes_per_session(&self) -> u64 {
        self.max_bytes_per_session.unwrap_or(104_857_600)
    }
    pub fn fallback_deadline_ms(&self) -> u64 {
        self.fallback_deadline_ms.unwrap_or(30_000)
    }
}

// ════════════════════════════════════════════════════════════
// Verification & Delivery Gate
// ════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GateMode {
    Block,
    Warn,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewMode {
    #[default]
    Off,
    Advisory,
    Enforce,
}

impl ReviewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewMode::Off => "off",
            ReviewMode::Advisory => "advisory",
            ReviewMode::Enforce => "enforce",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(default)]
pub struct ReviewSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ReviewMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_tiers: Option<Vec<String>>,
}

impl ReviewSettings {
    pub fn mode(&self) -> ReviewMode {
        self.mode.unwrap_or_default()
    }

    pub fn command(&self) -> Option<&str> {
        self.command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs.unwrap_or(60).clamp(5, 600)
    }

    /// Risk tiers that trigger risk-gated independent review when enabled.
    /// Defaults to `["security_or_concurrency", "stateful_or_migration"]`.
    pub fn risk_tiers(&self) -> Vec<String> {
        self.risk_tiers.clone().unwrap_or_else(|| {
            vec![
                "security_or_concurrency".to_string(),
                "stateful_or_migration".to_string(),
            ]
        })
    }

    pub fn matches_risk_tier(&self, tier: crate::workspace::RiskTier) -> bool {
        let name = tier.as_str();
        self.risk_tiers()
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserMode {
    /// Automatically prefer a warm attached headed CDP browser (`headedCdpUrl` or
    /// local `br-headed0` stack), then a local GUI headed Chrome (`DISPLAY` /
    /// `WAYLAND_DISPLAY` on Linux, native macOS/Windows), falling back to
    /// desktop-parity headless Chrome (`--headless=new`) when no GUI/CDP target is available.
    #[default]
    Auto,
    /// Require a real headed Chrome (attached headed CDP or local desktop GUI Chrome);
    /// report `BLOCKED` if neither is available instead of silently downgrading to headless.
    Headed,
    /// Force spawned desktop-parity headless Chrome (`--headless=new`).
    Headless,
}

impl BrowserMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Headed => "headed",
            Self::Headless => "headless",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "headed" => Ok(Self::Headed),
            "headless" => Ok(Self::Headless),
            other => Err(format!(
                "invalid browser mode `{other}` (expected `auto`, `headed`, or `headless`)"
            )),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(default)]
pub struct BrowserSettings {
    /// Preferred browser execution mode (`auto` default, `headed`, or `headless`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<BrowserMode>,
    /// Optional loopback HTTP CDP endpoint of a persistent headed Chrome instance
    /// (for example `"http://127.0.0.1:9222"`). Strictly restricted to loopback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headed_cdp_url: Option<String>,
    /// Optional local host interface IP literal (for example `"172.24.40.1"` for a
    /// Docker bridge container or `"127.0.0.1"` for same-namespace Chrome) where
    /// `riff` binds its ephemeral per-run SOCKS5 loopback/egress bridge when attaching via CDP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headed_proxy_bind_ip: Option<String>,
    /// Additional non-loopback hostnames (or `host:port`) explicitly trusted on
    /// this machine for `browser_dom`/`browser_sweep`/`browser_flow` targets.
    /// Never read from workspace files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    /// Allow mutating `browser_flow` probes against allowlisted non-loopback hosts.
    /// Defaults to `false` (loopback-only for mutating flows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_remote_flows: Option<bool>,
    /// Maximum concurrent browser tabs per sweep (clamped `1..=6`, default `min(4, cpus)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_tabs: Option<usize>,
    /// Default viewport width in CSS pixels (clamped `320..=3840`, default `1440`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport_width: Option<u32>,
    /// Default viewport height in CSS pixels (clamped `240..=2160`, default `900`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport_height: Option<u32>,
}

impl BrowserSettings {
    pub fn mode(&self) -> BrowserMode {
        self.mode.unwrap_or_default()
    }

    pub fn headed_cdp_url(&self) -> Option<&str> {
        self.headed_cdp_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn headed_proxy_bind_ip(&self) -> Result<Option<IpAddr>, String> {
        let Some(raw) = self
            .headed_proxy_bind_ip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let ip: IpAddr = raw.parse().map_err(|_| {
            format!(
                "invalid `verify.browser.headedProxyBindIp` `{raw}` (must be a local IPv4/IPv6 literal, not a hostname)"
            )
        })?;
        if ip.is_unspecified() || ip.is_multicast() {
            return Err(format!(
                "`verify.browser.headedProxyBindIp` `{raw}` must be a specific unicast interface IP, not unspecified (`0.0.0.0`/`::`) or multicast"
            ));
        }
        Ok(Some(ip))
    }
    pub fn allowed_hosts(&self) -> Vec<String> {
        self.allowed_hosts
            .as_ref()
            .map(|hosts| {
                hosts
                    .iter()
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn allow_remote_flows(&self) -> bool {
        self.allow_remote_flows.unwrap_or(false)
    }

    pub fn max_parallel_tabs(&self) -> usize {
        let default_tabs = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2)
            .min(4);
        self.max_parallel_tabs.unwrap_or(default_tabs).clamp(1, 6)
    }

    pub fn viewport_width(&self) -> u32 {
        self.viewport_width.unwrap_or(1440).clamp(320, 3840)
    }

    pub fn viewport_height(&self) -> u32 {
        self.viewport_height.unwrap_or(900).clamp(240, 2160)
    }

    /// Returns `true` if `host` (and optional effective `port`) matches an entry
    /// in `allowed_hosts`. Entries are parsed structurally into normalized host
    /// (`IpAddr` or ASCII domain) + optional explicit port so IPv6 addresses
    /// like `[2001:db8::1:443]` can never alias `[2001:db8::1]` on port `443`.
    pub fn is_host_allowed(&self, host: &str, port: Option<u16>) -> bool {
        let Some(target_host) = normalize_host_literal(host) else {
            return false;
        };
        self.allowed_hosts().iter().any(|entry| {
            let Some((allowed_host, allowed_port)) = parse_allowed_host_entry(entry) else {
                return false;
            };
            allowed_host == target_host
                && match allowed_port {
                    Some(p) => port == Some(p),
                    None => true,
                }
        })
    }

    /// Returns deduplicated normalized hostnames/IP literals (without port or
    /// brackets) safe to embed in Chrome `--host-resolver-rules` `EXCLUDE` clauses.
    pub fn normalized_resolver_hosts(&self) -> Vec<String> {
        let mut out = Vec::new();
        for entry in self.allowed_hosts() {
            if let Some((host, _)) = parse_allowed_host_entry(&entry) {
                let literal = match host {
                    NormalizedHost::Ip(ip) => ip.to_string(),
                    NormalizedHost::Domain(d) => d,
                };
                if !out.contains(&literal) {
                    out.push(literal);
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NormalizedHost {
    Ip(IpAddr),
    Domain(String),
}

fn normalize_host_literal(raw: &str) -> Option<NormalizedHost> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return Some(NormalizedHost::Ip(ip));
    }
    let lower = unbracketed.to_ascii_lowercase();
    if lower
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        && !lower.contains("..")
    {
        return Some(NormalizedHost::Domain(lower));
    }
    None
}

/// Parses an `allowedHosts` entry into `(NormalizedHost, Option<u16>)`.
/// Supports:
/// - `staging.example.internal` / `staging.example.internal:8443`
/// - `10.144.0.3` / `10.144.0.3:8080`
/// - `[2001:db8::1]` / `[2001:db8::1]:8443` / bare `2001:db8::1`
///
/// Rejects malformed or ambiguous entries (e.g. invalid ports or control chars).
fn parse_allowed_host_entry(raw: &str) -> Option<(NormalizedHost, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr_part, after_bracket) = rest.split_once(']')?;
        let ip: IpAddr = addr_part.parse().ok()?;
        if !ip.is_ipv6() {
            return None;
        }
        if after_bracket.is_empty() {
            return Some((NormalizedHost::Ip(ip), None));
        }
        let port_str = after_bracket.strip_prefix(':')?;
        let port: u16 = port_str.parse().ok()?;
        return (port > 0).then_some((NormalizedHost::Ip(ip), Some(port)));
    }
    // Unbracketed IPv6 literal (has >= 2 colons): no port permitted without brackets.
    if trimmed.bytes().filter(|&b| b == b':').count() >= 2 {
        let ip: IpAddr = trimmed.parse().ok()?;
        return Some((NormalizedHost::Ip(ip), None));
    }
    if let Some((host_part, port_str)) = trimmed.rsplit_once(':') {
        let port: u16 = port_str.parse().ok()?;
        if port == 0 {
            return None;
        }
        let host = normalize_host_literal(host_part)?;
        return Some((host, Some(port)));
    }
    let host = normalize_host_literal(trimmed)?;
    Some((host, None))
}

/// Validates an SSH host target (`host` or `user@host`) using a strict allowlist.
/// Rejects empty inputs, leading `-` (SSH option injection), whitespace, control
/// characters, and shell metacharacters (`;|&$`'"<>\`, etc.).
pub fn validate_ssh_host(raw: &str) -> Result<&str, String> {
    if raw.is_empty() {
        return Err("SSH host cannot be empty".into());
    }
    if raw.len() > 253 {
        return Err(format!("SSH host `{raw}` exceeds maximum length (253)"));
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err(format!(
            "invalid SSH host `{raw}`: must not contain whitespace or control characters"
        ));
    }
    if raw.starts_with('-') {
        return Err(format!("invalid SSH host `{raw}`: must not start with `-`"));
    }
    let (user_opt, host_part) = match raw.split_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, raw),
    };
    if let Some(user) = user_opt {
        if user.is_empty() || user.starts_with('-') {
            return Err(format!(
                "invalid SSH host `{raw}`: user part must be non-empty and not start with `-`"
            ));
        }
        if !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(format!(
                "invalid SSH host `{raw}`: user part contains disallowed characters"
            ));
        }
    }
    if host_part.is_empty() || host_part.starts_with('-') {
        return Err(format!(
            "invalid SSH host `{raw}`: host part must be non-empty and not start with `-`"
        ));
    }
    if host_part.contains('@') {
        return Err(format!(
            "invalid SSH host `{raw}`: must contain at most one `@`"
        ));
    }
    if host_part.contains(':') {
        let valid_ipv6 = host_part.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6());
        if !valid_ipv6 {
            return Err(format!(
                "invalid SSH host `{raw}`: colons are permitted only for valid IPv6 literals"
            ));
        }
        return Ok(raw);
    }
    if host_part == "."
        || host_part == ".."
        || host_part.contains("..")
        || !host_part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(format!(
            "invalid SSH host `{raw}`: contains disallowed characters"
        ));
    }
    Ok(raw)
}

fn deserialize_ssh_host<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    validate_ssh_host(&raw).map_err(serde::de::Error::custom)?;
    Ok(raw)
}

/// Validates a remote path or binary argument configured on [`RemoteRunnerSettings`].
pub fn validate_remote_path_arg<'a>(
    field: &str,
    raw: &'a str,
    forbid_root: bool,
) -> Result<&'a str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("`{field}` cannot be empty"));
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "invalid `{field}` `{trimmed}`: must not start with `-`"
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err(format!(
            "invalid `{field}` `{trimmed}`: must not contain whitespace or control characters"
        ));
    }
    let check_body = trimmed.strip_prefix("~/").unwrap_or(trimmed);
    if !check_body
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-~".contains(&b))
    {
        return Err(format!(
            "invalid `{field}` `{trimmed}`: contains disallowed characters"
        ));
    }
    if check_body.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "invalid `{field}` `{trimmed}`: must not contain `..` traversal segments"
        ));
    }
    if forbid_root && (trimmed == "/" || trimmed == "~" || trimmed == "~/") {
        return Err(format!(
            "invalid `{field}` `{trimmed}`: must be a dedicated subdirectory, not `/` or `~`"
        ));
    }
    Ok(trimmed)
}

/// Configuration for SSH remote verification offload (`verify.remoteRunner`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteRunnerSettings {
    /// SSH host alias or `[user@]hostname` target (for example `"corp-pc"`).
    #[serde(deserialize_with = "deserialize_ssh_host")]
    pub host: String,
    /// Path or binary name of `riff` on the remote host (default `"~/.local/bin/riff"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_riff_bin: Option<String>,
    /// Base staging directory on the remote host (default `"/tmp/riff-remote-verify"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_root_dir: Option<String>,
    /// Overall SSH verification timeout in seconds (default `600`, clamped `30..=3600`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl RemoteRunnerSettings {
    pub const DEFAULT_REMOTE_RIFF_BIN: &'static str = "~/.local/bin/riff";
    pub const DEFAULT_REMOTE_ROOT_DIR: &'static str = "/tmp/riff-remote-verify";
    pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

    pub fn host(&self) -> &str {
        self.host.as_str()
    }

    pub fn remote_riff_bin(&self) -> &str {
        self.remote_riff_bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::DEFAULT_REMOTE_RIFF_BIN)
    }

    pub fn remote_root_dir(&self) -> &str {
        self.remote_root_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::DEFAULT_REMOTE_ROOT_DIR)
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs
            .unwrap_or(Self::DEFAULT_TIMEOUT_SECS)
            .clamp(30, 3_600)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_ssh_host(&self.host)?;
        validate_remote_path_arg("remoteRiffBin", self.remote_riff_bin(), false)?;
        validate_remote_path_arg("remoteRootDir", self.remote_root_dir(), true)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(default)]
pub struct VerifySettings {
    /// Pass `--no-sandbox` when spawning headless Chrome for `browser_dom`
    /// probes (only for unprivileged container/root dev hosts; off by default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chrome_no_sandbox: Option<bool>,
    /// Default verification timeout in seconds when omitted from `.riff/verify.toml`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_timeout_secs: Option<u64>,
    /// Retention days for local telemetry events in `$RIFF_HOME/state/telemetry/`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_retention_days: Option<u32>,
    /// Maximum concurrent stateless probes in Phase 1 (clamped to `1..=4`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_parallel_probes: Option<usize>,
    /// Maximum concurrent heavy verification jobs allowed on this host
    /// (clamped to `1..=8`, default `1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heavy_slots: Option<u32>,
    /// Optional SSH remote verification offload configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_runner: Option<RemoteRunnerSettings>,
    /// Optional risk-gated independent review settings (default `mode = "off"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewSettings>,
    /// Optional host-level browser verification settings (remote host allowlist,
    /// tab concurrency cap, default viewport).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserSettings>,
}

impl VerifySettings {
    pub fn chrome_no_sandbox(&self) -> bool {
        self.chrome_no_sandbox.unwrap_or(false)
    }
    pub fn default_timeout_secs(&self) -> u64 {
        self.default_timeout_secs.unwrap_or(120).clamp(5, 3_600)
    }
    pub fn telemetry_retention_days(&self) -> u32 {
        self.telemetry_retention_days.unwrap_or(30)
    }
    pub fn max_parallel_probes(&self) -> usize {
        let default_par = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(3);
        self.max_parallel_probes.unwrap_or(default_par).clamp(1, 4)
    }
    pub fn heavy_slots(&self) -> usize {
        self.heavy_slots.unwrap_or(1).clamp(1, 8) as usize
    }
    pub fn remote_runner(&self) -> Option<&RemoteRunnerSettings> {
        self.remote_runner.as_ref()
    }
    pub fn review(&self) -> ReviewSettings {
        self.review.clone().unwrap_or_default()
    }
    pub fn browser(&self) -> BrowserSettings {
        self.browser.clone().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(default)]
pub struct GateSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<GateMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_stop_blocks_per_digest: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_stop_blocks: Option<u32>,
}

impl GateSettings {
    pub fn mode(&self) -> GateMode {
        self.mode.unwrap_or(GateMode::Block)
    }
    pub fn max_stop_blocks_per_digest(&self) -> u32 {
        self.max_stop_blocks_per_digest.unwrap_or(2).clamp(1, 8)
    }
    pub fn max_total_stop_blocks(&self) -> u32 {
        self.max_total_stop_blocks.unwrap_or(4).clamp(1, 16)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[serde(default)]
pub struct TelemetrySettings {
    /// Privacy-safe short machine label stamped onto local telemetry events
    /// and multi-machine exports (defaults to sanitized local hostname).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
    /// Retention days for local telemetry events in `$RIFF_HOME/state/telemetry/`
    /// (falls back to `verify.telemetryRetentionDays`, default `30`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// Record privacy-safe `skill_read` events when hooks observe skill reads
    /// (default `true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_skill_reads: Option<bool>,
    /// Record per-turn `turn_summary` telemetry on turn completion (default `true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_turn_summary: Option<bool>,
}

impl TelemetrySettings {
    pub fn machine_name(&self) -> Option<&str> {
        self.machine_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    pub fn retention_days(&self) -> Option<u32> {
        self.retention_days.map(|d| d.clamp(1, 365))
    }
    pub fn record_skill_reads(&self) -> bool {
        self.record_skill_reads.unwrap_or(true)
    }
    pub fn record_turn_summary(&self) -> bool {
        self.record_turn_summary.unwrap_or(true)
    }
}

// ════════════════════════════════════════════════════════════
// Config file
// ════════════════════════════════════════════════════════════

/// `$RIFF_HOME/config.json`. Unknown keys are rejected so a typo does not
/// silently fall back to a default (nyan's settings schema was strict too).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web: Option<WebSettings>,
    /// Legacy `decision` section accepted and ignored for backward compatibility
    /// with existing `$RIFF_HOME/config.json` files after Decision Provider retirement.
    #[serde(default, skip_serializing)]
    pub decision: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifySettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetrySettings>,
}

impl Config {
    pub fn has_retired_decision(&self) -> bool {
        self.decision.is_some()
    }

    pub fn telemetry_settings(&self) -> TelemetrySettings {
        self.telemetry.clone().unwrap_or_default()
    }

    pub fn effective_telemetry_retention_days(&self) -> u32 {
        self.telemetry
            .as_ref()
            .and_then(TelemetrySettings::retention_days)
            .or_else(|| self.verify.as_ref().map(|v| v.telemetry_retention_days()))
            .unwrap_or(30)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_settings_max_parallel_probes_defaults_and_clamps() {
        let expected_default = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(3);
        let default_settings = VerifySettings::default();
        assert_eq!(default_settings.max_parallel_probes(), expected_default);

        let low = VerifySettings {
            max_parallel_probes: Some(0),
            ..Default::default()
        };
        assert_eq!(low.max_parallel_probes(), 1);

        let mid = VerifySettings {
            max_parallel_probes: Some(2),
            ..Default::default()
        };
        assert_eq!(mid.max_parallel_probes(), 2);

        let high = VerifySettings {
            max_parallel_probes: Some(16),
            ..Default::default()
        };
        assert_eq!(high.max_parallel_probes(), 4);

        let parsed: VerifySettings = serde_json::from_str(r#"{"maxParallelProbes": 4}"#).unwrap();
        assert_eq!(parsed.max_parallel_probes(), 4);
    }

    #[test]
    fn review_settings_defaults_roundtrip_and_deny_unknown_fields() {
        let default_verify = VerifySettings::default();
        assert_eq!(default_verify.review, None);
        let review = default_verify.review();
        assert_eq!(review.mode(), ReviewMode::Off);
        assert_eq!(review.command(), None);
        assert_eq!(review.timeout_secs(), 60);
        assert_eq!(
            review.risk_tiers(),
            vec!["security_or_concurrency", "stateful_or_migration"]
        );
        assert!(review.matches_risk_tier(crate::workspace::RiskTier::SecurityOrConcurrency));
        assert!(review.matches_risk_tier(crate::workspace::RiskTier::StatefulOrMigration));
        assert!(!review.matches_risk_tier(crate::workspace::RiskTier::StandardCode));

        // Omitted when None
        let serialized_default = serde_json::to_string(&default_verify).unwrap();
        assert_eq!(serialized_default, "{}");

        // Timeout clamping & blank command trimming
        let clamped = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            command: Some("   ".into()),
            timeout_secs: Some(1),
            risk_tiers: Some(vec!["security_or_concurrency".into()]),
        };
        assert_eq!(clamped.command(), None);
        assert_eq!(clamped.timeout_secs(), 5);
        assert!(clamped.matches_risk_tier(crate::workspace::RiskTier::SecurityOrConcurrency));
        assert!(!clamped.matches_risk_tier(crate::workspace::RiskTier::StatefulOrMigration));

        let high_timeout = ReviewSettings {
            timeout_secs: Some(9_999),
            ..Default::default()
        };
        assert_eq!(high_timeout.timeout_secs(), 600);

        // Full config JSON roundtrip
        let cfg: Config = serde_json::from_str(
            r#"{
                "verify": {
                    "review": {
                        "mode": "enforce",
                        "command": "custom-reviewer --json",
                        "timeoutSecs": 90,
                        "riskTiers": ["security_or_concurrency"]
                    }
                }
            }"#,
        )
        .unwrap();
        let parsed_review = cfg.verify.as_ref().unwrap().review();
        assert_eq!(parsed_review.mode(), ReviewMode::Enforce);
        assert_eq!(parsed_review.command(), Some("custom-reviewer --json"));
        assert_eq!(parsed_review.timeout_secs(), 90);
        assert_eq!(parsed_review.risk_tiers(), vec!["security_or_concurrency"]);

        // Unknown fields inside `verify.review` must be rejected
        let bad = serde_json::from_str::<Config>(
            r#"{"verify": {"review": {"mode": "advisory", "unknownKey": true}}}"#,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn telemetry_settings_defaults_roundtrip_and_deny_unknown_fields() {
        let cfg = Config::default();
        let ts = cfg.telemetry_settings();
        assert_eq!(ts.machine_name(), None);
        assert_eq!(ts.retention_days(), None);
        assert!(ts.record_skill_reads());
        assert!(ts.record_turn_summary());
        assert_eq!(cfg.effective_telemetry_retention_days(), 30);

        let parsed: Config = serde_json::from_str(
            r#"{
                "telemetry": {
                    "machineName": "nyan-dev",
                    "retentionDays": 60,
                    "recordSkillReads": true,
                    "recordTurnSummary": false
                }
            }"#,
        )
        .unwrap();
        let pts = parsed.telemetry_settings();
        assert_eq!(pts.machine_name(), Some("nyan-dev"));
        assert_eq!(pts.retention_days(), Some(60));
        assert!(pts.record_skill_reads());
        assert!(!pts.record_turn_summary());
        assert_eq!(parsed.effective_telemetry_retention_days(), 60);

        let bad = serde_json::from_str::<Config>(r#"{"telemetry": {"unknownField": 1}}"#);
        assert!(bad.is_err());
    }

    #[test]
    fn browser_settings_defaults_clamping_allowlist_and_deny_unknown_fields() {
        let default_browser = VerifySettings::default().browser();
        assert!(default_browser.allowed_hosts().is_empty());
        assert!(!default_browser.allow_remote_flows());
        assert!((1..=6).contains(&default_browser.max_parallel_tabs()));
        assert_eq!(default_browser.viewport_width(), 1440);
        assert_eq!(default_browser.viewport_height(), 900);

        let cfg: Config = serde_json::from_str(
            r#"{
                "verify": {
                    "browser": {
                        "allowedHosts": ["staging.example.internal", "10.144.0.3:8080"],
                        "allowRemoteFlows": true,
                        "maxParallelTabs": 12,
                        "viewportWidth": 1920,
                        "viewportHeight": 1080
                    }
                }
            }"#,
        )
        .unwrap();
        let b = cfg.verify.as_ref().unwrap().browser();
        assert!(b.is_host_allowed("staging.example.internal", Some(443)));
        assert!(b.is_host_allowed("10.144.0.3", Some(8080)));
        assert!(!b.is_host_allowed("10.144.0.3", Some(9090)));
        assert!(!b.is_host_allowed("evil.example.com", Some(443)));
        assert!(b.allow_remote_flows());
        assert_eq!(b.max_parallel_tabs(), 6);
        assert_eq!(b.viewport_width(), 1920);
        assert_eq!(b.viewport_height(), 1080);

        let bad = serde_json::from_str::<Config>(r#"{"verify": {"browser": {"bogusKey": 1}}}"#);
        assert!(bad.is_err());

        // IPv6 structured comparison: `[2001:db8::1:443]` must NEVER match `[2001:db8::1]` on port 443,
        // and `[2001:db8::2]:8443` must match only port 8443.
        let ipv6_cfg = BrowserSettings {
            allowed_hosts: Some(vec![
                "[2001:db8::1:443]".into(),
                "[2001:db8::2]:8443".into(),
                "2001:db8::3".into(),
            ]),
            ..Default::default()
        };
        assert!(ipv6_cfg.is_host_allowed("2001:db8::1:443", Some(443)));
        assert!(ipv6_cfg.is_host_allowed("[2001:db8::1:443]", Some(8080)));
        assert!(!ipv6_cfg.is_host_allowed("2001:db8::1", Some(443)));
        assert!(!ipv6_cfg.is_host_allowed("[2001:db8::1]", Some(443)));
        assert!(ipv6_cfg.is_host_allowed("[2001:db8::2]", Some(8443)));
        assert!(!ipv6_cfg.is_host_allowed("[2001:db8::2]", Some(443)));
        assert!(ipv6_cfg.is_host_allowed("2001:db8::0:3", Some(443)));
        let resolver_hosts = ipv6_cfg.normalized_resolver_hosts();
        assert!(resolver_hosts.contains(&"2001:db8::1:443".to_string()));
        assert!(resolver_hosts.contains(&"2001:db8::2".to_string()));
        assert!(resolver_hosts.contains(&"2001:db8::3".to_string()));
    }

    #[test]
    fn flat_and_nested_web_rerank_settings_resolve_identically() {
        let flat: WebRerankSettings =
            serde_json::from_str(r#"{"enabled": true, "url": "http://127.0.0.1:8091"}"#).unwrap();
        let nested: WebRerankSettings = serde_json::from_str(
            r#"{"enabled": true, "service": {"url": "http://127.0.0.1:8091"}}"#,
        )
        .unwrap();
        assert_eq!(
            flat.effective_service().unwrap().url(),
            "http://127.0.0.1:8091"
        );
        assert_eq!(flat.effective_service(), nested.effective_service());
    }

    #[test]
    fn web_v2_defaults_prioritize_parallel_fallback_and_tight_quorum() {
        let web = WebSettings::default();
        assert_eq!(
            web.fallback_order(),
            vec![
                "parallel",
                "firecrawl",
                "jina",
                "exa",
                "tavily",
                "tinyfish",
                "anysearch",
                "deepseek",
            ]
        );
        assert_eq!(web.search().quorum_deadline_ms(), 1_100);
        assert_eq!(web.search().straggler_grace_ms(), 350);
    }

    #[test]
    fn verify_settings_heavy_slots_defaults_clamps_and_parses_camelcase() {
        let defaults = VerifySettings::default();
        assert_eq!(defaults.heavy_slots, None);
        assert_eq!(defaults.heavy_slots(), 1);
        assert_eq!(defaults.remote_runner(), None);

        let zero = VerifySettings {
            heavy_slots: Some(0),
            ..Default::default()
        };
        assert_eq!(zero.heavy_slots(), 1);

        let mid = VerifySettings {
            heavy_slots: Some(4),
            ..Default::default()
        };
        assert_eq!(mid.heavy_slots(), 4);

        let high = VerifySettings {
            heavy_slots: Some(64),
            ..Default::default()
        };
        assert_eq!(high.heavy_slots(), 8);

        let cfg: Config = serde_json::from_str(r#"{"verify": {"heavySlots": 3}}"#).unwrap();
        assert_eq!(cfg.verify.as_ref().unwrap().heavy_slots(), 3);
    }

    #[test]
    fn remote_runner_settings_defaults_clamping_validation_and_deny_unknown_fields() {
        let minimal: Config = serde_json::from_str(
            r#"{
                "verify": {
                    "remoteRunner": {
                        "host": "corp-pc"
                    }
                }
            }"#,
        )
        .unwrap();
        let rr = minimal.verify.as_ref().unwrap().remote_runner().unwrap();
        assert_eq!(rr.host(), "corp-pc");
        assert_eq!(rr.remote_riff_bin(), "~/.local/bin/riff");
        assert_eq!(rr.remote_root_dir(), "/tmp/riff-remote-verify");
        assert_eq!(rr.timeout_secs(), 600);
        assert!(rr.validate().is_ok());

        let full: Config = serde_json::from_str(
            r#"{
                "verify": {
                    "heavySlots": 4,
                    "remoteRunner": {
                        "host": "dev@10.144.0.9",
                        "remoteRiffBin": "/usr/local/bin/riff",
                        "remoteRootDir": "~/riff-staging",
                        "timeoutSecs": 900
                    }
                }
            }"#,
        )
        .unwrap();
        let v = full.verify.as_ref().unwrap();
        assert_eq!(v.heavy_slots(), 4);
        let rr_full = v.remote_runner().unwrap();
        assert_eq!(rr_full.host(), "dev@10.144.0.9");
        assert_eq!(rr_full.remote_riff_bin(), "/usr/local/bin/riff");
        assert_eq!(rr_full.remote_root_dir(), "~/riff-staging");
        assert_eq!(rr_full.timeout_secs(), 900);
        assert!(rr_full.validate().is_ok());

        // Clamping timeout_secs to 30..=3600
        let low = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: None,
            remote_root_dir: None,
            timeout_secs: Some(5),
        };
        assert_eq!(low.timeout_secs(), 30);

        let high = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: None,
            remote_root_dir: None,
            timeout_secs: Some(99_999),
        };
        assert_eq!(high.timeout_secs(), 3_600);

        // Unknown fields must be rejected
        assert!(
            serde_json::from_str::<Config>(
                r#"{"verify": {"remoteRunner": {"host": "corp-pc", "extraKey": true}}}"#
            )
            .is_err()
        );
        // Missing host must be rejected
        assert!(serde_json::from_str::<Config>(r#"{"verify": {"remoteRunner": {}}}"#).is_err());

        // SSH host validation accepts safe aliases, user@host, IPv4, IPv6
        for ok_host in [
            "corp-pc",
            "nyan_dev.internal",
            "alice@corp-pc",
            "deploy-1@10.144.0.2",
            "2001:db8::1",
            "user@2001:db8::1",
        ] {
            assert!(
                validate_ssh_host(ok_host).is_ok(),
                "expected valid SSH host: {ok_host}"
            );
        }

        // Rejects leading `-`, empty, whitespace, and shell metacharacters
        for bad_host in [
            "",
            "   ",
            "-oProxyCommand=id",
            "-corp-pc",
            "user@-corp-pc",
            "-user@corp-pc",
            "corp pc",
            "corp\tpc",
            "corp\nid",
            "corp;id",
            "corp|cat",
            "corp&id",
            "corp$(id)",
            "corp`id`",
            "corp'x",
            "corp\"x",
            "corp<x",
            "corp>x",
            "corp\\x",
            "a@b@c",
            "@corp-pc",
            "user@",
            "../etc",
            "corp:22",
        ] {
            assert!(
                validate_ssh_host(bad_host).is_err(),
                "expected invalid SSH host to be rejected: {bad_host:?}"
            );
            let json = serde_json::json!({"verify": {"remoteRunner": {"host": bad_host}}});
            assert!(
                serde_json::from_value::<Config>(json).is_err(),
                "serde must reject invalid SSH host: {bad_host:?}"
            );
        }

        // Rejects unsafe remoteRootDir and remoteRiffBin
        let root_dir = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: None,
            remote_root_dir: Some("/".into()),
            timeout_secs: None,
        };
        assert!(root_dir.validate().is_err());

        let traversal_dir = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: None,
            remote_root_dir: Some("/tmp/../etc".into()),
            timeout_secs: None,
        };
        assert!(traversal_dir.validate().is_err());

        let injected_bin = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: Some("riff;id".into()),
            remote_root_dir: None,
            timeout_secs: None,
        };
        assert!(injected_bin.validate().is_err());

        // Real-world directory names containing `~` (e.g. `antigravity~5x`) are allowed
        let tilde_mid_path = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: Some("/opt/tool~1/bin/riff".into()),
            remote_root_dir: Some("/tmp/ws~1/remote".into()),
            timeout_secs: None,
        };
        assert!(tilde_mid_path.validate().is_ok());
    }
}
