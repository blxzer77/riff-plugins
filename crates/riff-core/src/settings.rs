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
    /// The rerank service (`/score`). nyan kept it under
    /// `nyan.retrieval.rerank`; riff has no retrieval (design 3.2). Absent
    /// means web rerank is unavailable and search keeps the RRF order.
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
        max_calls_per_session: Some(30),
        url: None,
    },
    ProviderDefaults {
        name: "firecrawl",
        api_key_file: Some("$RIFF_HOME/keys/firecrawl"),
        max_calls_per_session: Some(20),
        url: None,
    },
    ProviderDefaults {
        name: "tavily",
        api_key_file: Some("$RIFF_HOME/keys/tavily"),
        max_calls_per_session: Some(20),
        url: None,
    },
    ProviderDefaults {
        name: "searxng",
        api_key_file: None,
        max_calls_per_session: None,
        url: Some("http://10.144.0.3:8454"),
    },
];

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
        self.fetch_fallback.clone().unwrap_or_else(|| {
            ["firecrawl", "anysearch", "exa", "deepseek", "tavily"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        })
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
        self.rrf_k.unwrap_or(60)
    }
    pub fn per_provider_deadline_ms(&self) -> u64 {
        self.per_provider_deadline_ms.unwrap_or(8_000)
    }
    pub fn deadline_ms(&self) -> u64 {
        self.deadline_ms.unwrap_or(10_000)
    }
    pub fn max_per_session(&self) -> u32 {
        self.max_per_session.unwrap_or(40)
    }
    pub fn max_concurrent_searches(&self) -> u32 {
        self.max_concurrent_searches.unwrap_or(2)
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
// Decision Provider
// ════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct DecisionSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emrank: Option<EmrankSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<DecisionDeadlineSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_batch: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_calls_per_session: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens_per_session: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points: Option<BTreeMap<String, DecisionPointConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_retention_days: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct EmrankSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<String>,
    /// `fast` / `accurate` → model ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_idle_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct DecisionDeadlineSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub critical: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct DecisionPointConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<DecisionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<DecisionModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_prob: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_at_least: Option<u32>,
    /// Optional per-point wall-clock timeout in milliseconds, decoupling slow or
    /// cold-start background classifiers (e.g. `verify.risk_tier`) from shared budgets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionMode {
    Off,
    Shadow,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionModel {
    Fast,
    Accurate,
}

/// Built-in mode/model/threshold per decision point (decision-provider 4 /
/// 8). The table is the source of truth for both the settings schema's key
/// set and the decision module's closed enum.
pub struct BuiltinDecisionPoint {
    pub name: &'static str,
    pub mode: DecisionMode,
    pub model: DecisionModel,
    pub min_confidence: f64,
    pub max_prob: Option<f64>,
    pub keep_at_least: Option<u32>,
}

pub const BUILTIN_DECISION_POINTS: &[BuiltinDecisionPoint] = &[
    BuiltinDecisionPoint {
        name: "web.answers",
        mode: DecisionMode::Active,
        model: DecisionModel::Fast,
        min_confidence: 0.6,
        max_prob: None,
        keep_at_least: None,
    },
    BuiltinDecisionPoint {
        name: "web.page_answers",
        mode: DecisionMode::Active,
        model: DecisionModel::Fast,
        min_confidence: 0.7,
        max_prob: None,
        keep_at_least: None,
    },
    BuiltinDecisionPoint {
        name: "web.fetch_fallback",
        mode: DecisionMode::Active,
        model: DecisionModel::Accurate,
        min_confidence: 0.8,
        max_prob: None,
        keep_at_least: None,
    },
    BuiltinDecisionPoint {
        name: "web.query_kind",
        mode: DecisionMode::Active,
        model: DecisionModel::Fast,
        min_confidence: 0.7,
        max_prob: None,
        keep_at_least: None,
    },
    BuiltinDecisionPoint {
        name: "web.prune",
        mode: DecisionMode::Shadow,
        model: DecisionModel::Fast,
        min_confidence: 0.7,
        max_prob: Some(0.05),
        keep_at_least: Some(5),
    },
    BuiltinDecisionPoint {
        name: "verify.risk_tier",
        mode: DecisionMode::Shadow,
        model: DecisionModel::Fast,
        min_confidence: 0.75,
        max_prob: None,
        keep_at_least: None,
    },
];

pub fn decision_point_names() -> Vec<&'static str> {
    BUILTIN_DECISION_POINTS.iter().map(|p| p.name).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedDecisionPoint {
    pub name: String,
    pub mode: DecisionMode,
    pub model: DecisionModel,
    pub min_confidence: f64,
    pub max_prob: Option<f64>,
    pub keep_at_least: Option<u32>,
}

impl DecisionSettings {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
    pub fn emrank(&self) -> EmrankSettings {
        self.emrank.clone().unwrap_or_default()
    }
    pub fn max_batch(&self) -> u32 {
        self.max_batch.unwrap_or(30)
    }
    pub fn max_calls_per_session(&self) -> u32 {
        self.max_calls_per_session.unwrap_or(600)
    }
    pub fn max_input_tokens_per_session(&self) -> u64 {
        self.max_input_tokens_per_session.unwrap_or(3_000_000)
    }
    pub fn log_retention_days(&self) -> u32 {
        self.log_retention_days.unwrap_or(30)
    }
    pub fn deadline(&self, critical: bool) -> std::time::Duration {
        let deadlines = self.deadline_ms.clone().unwrap_or_default();
        let millis = if critical {
            deadlines.critical.unwrap_or(800)
        } else {
            deadlines.background.unwrap_or(2_000)
        };
        std::time::Duration::from_millis(millis)
    }
    /// Resolves the wall-clock deadline for a specific decision point.
    ///
    /// Precedence:
    /// 1. Explicit per-point `decision.points.<name>.timeoutMs`
    /// 2. Explicit `decision.deadlineMs.{critical|background}`
    /// 3. Built-in per-point default (`verify.risk_tier` gets 5,000 ms to cover
    ///    cold CLI TLS handshakes without hitting `timeout`/`budget_exhausted`;
    ///    critical web points keep 800 ms; other background points keep 2,000 ms).
    pub fn deadline_for_point(&self, name: &str) -> std::time::Duration {
        if let Some(ms) = self
            .points
            .as_ref()
            .and_then(|pts| pts.get(name))
            .and_then(|cfg| cfg.timeout_ms)
            .filter(|&ms| ms > 0)
        {
            return std::time::Duration::from_millis(ms);
        }
        let critical = Self::is_critical_point(name);
        let explicit = self
            .deadline_ms
            .as_ref()
            .and_then(|d| if critical { d.critical } else { d.background });
        if let Some(ms) = explicit {
            return std::time::Duration::from_millis(ms);
        }
        if name == "verify.risk_tier" {
            return std::time::Duration::from_millis(5_000);
        }
        self.deadline(critical)
    }
    /// Built-in defaults overlaid with the user's per-point config.
    pub fn resolved_point(&self, name: &str) -> Option<ResolvedDecisionPoint> {
        let builtin = BUILTIN_DECISION_POINTS.iter().find(|p| p.name == name)?;
        let config = self.points.as_ref().and_then(|points| points.get(name));
        Some(ResolvedDecisionPoint {
            name: name.to_string(),
            mode: config.and_then(|c| c.mode).unwrap_or(builtin.mode),
            model: config.and_then(|c| c.model).unwrap_or(builtin.model),
            min_confidence: config
                .and_then(|c| c.min_confidence)
                .unwrap_or(builtin.min_confidence),
            max_prob: config.and_then(|c| c.max_prob).or(builtin.max_prob),
            keep_at_least: config
                .and_then(|c| c.keep_at_least)
                .or(builtin.keep_at_least),
        })
    }
    /// Every web point sits on the critical path (decision-provider 5.2).
    pub fn is_critical_point(name: &str) -> bool {
        name.starts_with("web.")
    }
}

impl EmrankSettings {
    pub fn url(&self) -> &str {
        self.url
            .as_deref()
            .unwrap_or("https://emrank.tech/v1/decisions")
    }
    pub fn api_key_file(&self) -> &str {
        self.api_key_file
            .as_deref()
            .unwrap_or("$RIFF_HOME/keys/emrank")
    }
    pub fn model_id(&self, alias: DecisionModel) -> String {
        let fallback = match alias {
            // `typesafe/jev-1.14.0` (decision-provider 5.1) is no longer
            // listed by EMRank; clef is the one decision model that answered
            // both point shapes correctly (design 5, 2026-11-19).
            DecisionModel::Fast => "cloudflare/clef",
            DecisionModel::Accurate => "cloudflare/clef",
        };
        let key = match alias {
            DecisionModel::Fast => "fast",
            DecisionModel::Accurate => "accurate",
        };
        self.models
            .as_ref()
            .and_then(|models| models.get(key))
            .cloned()
            .unwrap_or_else(|| fallback.to_string())
    }
    pub fn pool_idle_timeout_ms(&self) -> u64 {
        self.pool_idle_timeout_ms.unwrap_or(90_000)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<DecisionSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifySettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetrySettings>,
}

impl Config {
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
    fn verify_risk_tier_deadline_is_decoupled_and_respects_overrides() {
        let defaults = DecisionSettings::default();
        assert_eq!(
            defaults.deadline_for_point("web.answers"),
            std::time::Duration::from_millis(800)
        );
        assert_eq!(
            defaults.deadline_for_point("verify.risk_tier"),
            std::time::Duration::from_millis(5_000)
        );

        let with_bg = DecisionSettings {
            deadline_ms: Some(DecisionDeadlineSettings {
                critical: Some(900),
                background: Some(3_500),
            }),
            ..Default::default()
        };
        assert_eq!(
            with_bg.deadline_for_point("verify.risk_tier"),
            std::time::Duration::from_millis(3_500)
        );
        assert_eq!(
            with_bg.deadline_for_point("web.answers"),
            std::time::Duration::from_millis(900)
        );

        let with_point = DecisionSettings {
            deadline_ms: Some(DecisionDeadlineSettings {
                critical: None,
                background: Some(3_500),
            }),
            points: Some(BTreeMap::from([(
                "verify.risk_tier".to_string(),
                DecisionPointConfig {
                    timeout_ms: Some(7_500),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        assert_eq!(
            with_point.deadline_for_point("verify.risk_tier"),
            std::time::Duration::from_millis(7_500)
        );
    }
}
