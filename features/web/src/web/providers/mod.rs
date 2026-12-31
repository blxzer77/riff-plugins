//! Search and fetch provider adapters.
//!
//! Provider calls receive only the model's query or the explicitly requested
//! URL. Keys are read from configured files (or `RIFF_KEY_<PROVIDER>`), never
//! from settings JSON or request input. Provider response bodies are parsed
//! into neutral types and raw error bodies never cross this boundary.
//!
//! Layout: `client` owns the wire (request bodies, auth, deadlines),
//! `parse` owns response shapes, `errors` owns status → [`ProviderError`].

use std::time::Duration;

use futures::future::BoxFuture;

use crate::settings::{ResolvedProvider, WebSettings};

use client::ProviderClient;

mod client;
mod errors;
mod parse;
#[cfg(test)]
mod tests;

/// Time-window filter for recency-sensitive searches (`--freshness`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    Day,
    Week,
    Month,
    Year,
}

impl Freshness {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "day" | "d" | "24h" | "pd" => Ok(Self::Day),
            "week" | "w" | "7d" | "pw" => Ok(Self::Week),
            "month" | "m" | "30d" | "31d" | "pm" => Ok(Self::Month),
            "year" | "y" | "365d" | "py" => Ok(Self::Year),
            other => Err(format!(
                "invalid --freshness `{other}`: expected `day`, `week`, `month`, or `year`"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    pub fn days(self) -> i64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 31,
            Self::Year => 365,
        }
    }
}

/// Microsecond-level deterministic CJK check replacing remote `web.query_kind`.
pub fn is_chinese_query(query: &str) -> bool {
    query.chars().any(|ch| {
        matches!(
            ch as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x20000..=0x2A6DF
        )
    })
}

/// Conservative deterministic recency inference when `--freshness` was not
/// explicitly passed. Only triggers on unambiguous breaking-recency phrases so
/// versioned documentation queries are never over-restricted.
pub fn infer_freshness(query: &str) -> Option<Freshness> {
    let lower = query.to_lowercase();
    let day_cues = ["today's news", "breaking news", "今日新闻", "今天最新"];
    if day_cues.iter().any(|cue| lower.contains(cue)) {
        return Some(Freshness::Day);
    }
    let week_cues = ["this week", "本周最新"];
    if week_cues.iter().any(|cue| lower.contains(cue)) {
        return Some(Freshness::Week);
    }
    let month_cues = [
        "latest news",
        "recent news",
        "this month",
        "最新动态",
        "最新消息",
        "近期新闻",
    ];
    if month_cues.iter().any(|cue| lower.contains(cue)) {
        return Some(Freshness::Month);
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchRequest {
    pub query: String,
    pub max_results: usize,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub freshness: Option<Freshness>,
    pub is_chinese: bool,
}

impl SearchRequest {
    pub fn new(
        query: impl Into<String>,
        max_results: usize,
        allowed_domains: Vec<String>,
        blocked_domains: Vec<String>,
        freshness: Option<Freshness>,
    ) -> Self {
        let query = query.into();
        let is_chinese = is_chinese_query(&query);
        let freshness = freshness.or_else(|| infer_freshness(&query));
        Self {
            query,
            max_results,
            allowed_domains,
            blocked_domains,
            freshness,
            is_chinese,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub published_at: Option<String>,
    pub provider_rank: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderPage {
    pub url: String,
    pub final_url: String,
    pub title: Option<String>,
    pub content: String,
    pub status: u16,
    pub content_type: String,
    pub format: String,
    pub freshness: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderError {
    Timeout,
    QuotaExhausted,
    RateLimited,
    Auth,
    Http(u16),
    Invalid,
    Unsupported,
    Unavailable,
    Network,
    BudgetExhausted,
}

impl ProviderError {
    pub fn code(&self) -> String {
        match self {
            Self::Timeout => "timeout".to_string(),
            Self::QuotaExhausted => "quota_exhausted".to_string(),
            Self::BudgetExhausted => "budget_exhausted".to_string(),
            Self::RateLimited => "rate_limited".to_string(),
            Self::Auth => "auth_failed".to_string(),
            Self::Http(status) => format!("http_{status}"),
            Self::Invalid => "invalid_response".to_string(),
            Self::Unsupported => "unsupported".to_string(),
            Self::Unavailable => "unavailable".to_string(),
            Self::Network => "network_error".to_string(),
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code())
    }
}

impl std::error::Error for ProviderError {}

pub trait SearchProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn max_results(&self) -> usize;
    fn search<'a>(
        &'a self,
        request: SearchRequest,
        deadline: Duration,
    ) -> BoxFuture<'a, Result<Vec<Hit>, ProviderError>>;
}

pub trait FetchProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn fetch<'a>(
        &'a self,
        url: String,
        deadline: Duration,
    ) -> BoxFuture<'a, Result<ProviderPage, ProviderError>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    AnySearch,
    Brave,
    DeepSeek,
    Exa,
    Firecrawl,
    Jina,
    Parallel,
    Serper,
    Tavily,
    TinyFish,
}

impl ProviderKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::AnySearch => "anysearch",
            Self::Brave => "brave",
            Self::DeepSeek => "deepseek",
            Self::Exa => "exa",
            Self::Firecrawl => "firecrawl",
            Self::Jina => "jina",
            Self::Parallel => "parallel",
            Self::Serper => "serper",
            Self::Tavily => "tavily",
            Self::TinyFish => "tinyfish",
        }
    }

    pub(crate) fn default_base_url(self) -> &'static str {
        match self {
            Self::AnySearch => "https://api.anysearch.com/v1",
            Self::Brave => "https://api.search.brave.com/res/v1/web",
            Self::DeepSeek => "https://api.deepseek.com/v1/tools",
            Self::Exa => "https://api.exa.ai",
            Self::Firecrawl => "https://api.firecrawl.dev/v2",
            Self::Jina => "https://r.jina.ai",
            Self::Parallel => "https://api.parallel.ai/v1",
            Self::Serper => "https://google.serper.dev",
            Self::Tavily => "https://api.tavily.com",
            Self::TinyFish => "https://api.search.tinyfish.ai",
        }
    }

    /// Per-request result ceiling.
    pub(crate) fn max_results(self) -> usize {
        match self {
            Self::AnySearch | Self::Jina => 10,
            Self::Brave | Self::Parallel | Self::Serper | Self::Tavily | Self::TinyFish => 20,
            Self::DeepSeek => 50,
            Self::Exa | Self::Firecrawl => 100,
        }
    }

    pub(crate) fn requires_search_key(self) -> bool {
        let _ = self;
        true
    }

    pub(crate) fn requires_fetch_key(self) -> bool {
        self != Self::Jina
    }
}

/// Relative RRF fusion weight per provider, calibrated against 2026 developer
/// documentation benchmarks (Exa/Parallel 90/90 hit@1; Brave/Serper/TinyFish
/// strong primary-source recall; Tavily/Firecrawl weighted lower to prevent
/// secondary tutorial blogs from crowding out primary docs).
pub fn provider_weight(provider: &str) -> f64 {
    match provider {
        "exa" | "parallel" => 1.25,
        "brave" | "serper" | "tinyfish" => 1.15,
        "anysearch" | "deepseek" | "jina" => 1.00,
        "tavily" | "firecrawl" => 0.85,
        _ => 1.00,
    }
}

#[derive(Clone)]
struct GenericProvider {
    kind: ProviderKind,
    client: ProviderClient,
}

impl GenericProvider {
    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn search<'a>(
        &'a self,
        request: SearchRequest,
        deadline: Duration,
    ) -> BoxFuture<'a, Result<Vec<Hit>, ProviderError>> {
        Box::pin(async move {
            let value = self.client.search(&request, deadline).await?;
            let mut hits = parse::parse_hits(self.kind, &value)?;
            hits.truncate(request.max_results.min(self.kind.max_results()));
            Ok(hits)
        })
    }

    fn fetch<'a>(
        &'a self,
        url: String,
        deadline: Duration,
    ) -> BoxFuture<'a, Result<ProviderPage, ProviderError>> {
        Box::pin(async move {
            let value = self.client.fetch(&url, deadline).await?;
            parse::parse_page(self.kind, &url, value)
        })
    }
}

macro_rules! provider_type {
    ($name:ident, $kind:ident) => {
        #[derive(Clone)]
        pub struct $name {
            inner: GenericProvider,
        }

        impl $name {
            pub fn from_settings(web: &WebSettings) -> Result<Self, ProviderError> {
                let resolved = web.provider(ProviderKind::$kind.name());
                Ok(Self {
                    inner: GenericProvider {
                        kind: ProviderKind::$kind,
                        client: ProviderClient::from_resolved(ProviderKind::$kind, &resolved)?,
                    },
                })
            }

            pub fn with_base_url(
                base_url: impl Into<String>,
                api_key: Option<String>,
            ) -> Result<Self, ProviderError> {
                Ok(Self {
                    inner: GenericProvider {
                        kind: ProviderKind::$kind,
                        client: ProviderClient::with_base_url(
                            ProviderKind::$kind,
                            base_url.into(),
                            api_key,
                        )?,
                    },
                })
            }
        }

        impl SearchProvider for $name {
            fn name(&self) -> &'static str {
                self.inner.name()
            }
            fn max_results(&self) -> usize {
                self.inner.kind.max_results()
            }
            fn search<'a>(
                &'a self,
                request: SearchRequest,
                deadline: Duration,
            ) -> BoxFuture<'a, Result<Vec<Hit>, ProviderError>> {
                self.inner.search(request, deadline)
            }
        }
    };
}

provider_type!(AnySearchProvider, AnySearch);
provider_type!(BraveProvider, Brave);
provider_type!(DeepSeekProvider, DeepSeek);
provider_type!(ExaProvider, Exa);
provider_type!(FirecrawlProvider, Firecrawl);
provider_type!(JinaProvider, Jina);
provider_type!(ParallelProvider, Parallel);
provider_type!(SerperProvider, Serper);
provider_type!(TavilyProvider, Tavily);
provider_type!(TinyFishProvider, TinyFish);

macro_rules! fetch_impl {
    ($name:ident) => {
        impl FetchProvider for $name {
            fn name(&self) -> &'static str {
                self.inner.name()
            }
            fn fetch<'a>(
                &'a self,
                url: String,
                deadline: Duration,
            ) -> BoxFuture<'a, Result<ProviderPage, ProviderError>> {
                self.inner.fetch(url, deadline)
            }
        }
    };
}

fetch_impl!(AnySearchProvider);
fetch_impl!(DeepSeekProvider);
fetch_impl!(ExaProvider);
fetch_impl!(FirecrawlProvider);
fetch_impl!(JinaProvider);
fetch_impl!(ParallelProvider);
fetch_impl!(TavilyProvider);
fetch_impl!(TinyFishProvider);

pub enum ConfiguredSearchProvider {
    AnySearch(AnySearchProvider),
    Brave(BraveProvider),
    DeepSeek(DeepSeekProvider),
    Exa(ExaProvider),
    Firecrawl(FirecrawlProvider),
    Jina(JinaProvider),
    Parallel(ParallelProvider),
    Serper(SerperProvider),
    Tavily(TavilyProvider),
    TinyFish(TinyFishProvider),
}

impl ConfiguredSearchProvider {
    pub fn as_search(&self) -> &dyn SearchProvider {
        match self {
            Self::AnySearch(value) => value,
            Self::Brave(value) => value,
            Self::DeepSeek(value) => value,
            Self::Exa(value) => value,
            Self::Firecrawl(value) => value,
            Self::Jina(value) => value,
            Self::Parallel(value) => value,
            Self::Serper(value) => value,
            Self::Tavily(value) => value,
            Self::TinyFish(value) => value,
        }
    }

    pub fn as_fetch(&self) -> Result<&dyn FetchProvider, ProviderError> {
        match self {
            Self::AnySearch(value) => Ok(value),
            Self::Brave(_) | Self::Serper(_) => Err(ProviderError::Unsupported),
            Self::DeepSeek(value) => Ok(value),
            Self::Exa(value) => Ok(value),
            Self::Firecrawl(value) => Ok(value),
            Self::Jina(value) => Ok(value),
            Self::Parallel(value) => Ok(value),
            Self::Tavily(value) => Ok(value),
            Self::TinyFish(value) => Ok(value),
        }
    }

    pub fn fingerprint(&self) -> String {
        match self {
            Self::AnySearch(value) => value.inner.client.fingerprint(),
            Self::Brave(value) => value.inner.client.fingerprint(),
            Self::DeepSeek(value) => value.inner.client.fingerprint(),
            Self::Exa(value) => value.inner.client.fingerprint(),
            Self::Firecrawl(value) => value.inner.client.fingerprint(),
            Self::Jina(value) => value.inner.client.fingerprint(),
            Self::Parallel(value) => value.inner.client.fingerprint(),
            Self::Serper(value) => value.inner.client.fingerprint(),
            Self::Tavily(value) => value.inner.client.fingerprint(),
            Self::TinyFish(value) => value.inner.client.fingerprint(),
        }
    }
}

/// An enabled provider that could not be constructed (for example an
/// unreadable or empty key file). Reported as a named failure, never dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderBuildFailure {
    pub provider: String,
    pub error: ProviderError,
}

pub const PROVIDER_ORDER: [&str; 10] = [
    "anysearch",
    "brave",
    "deepseek",
    "exa",
    "firecrawl",
    "jina",
    "parallel",
    "serper",
    "tavily",
    "tinyfish",
];

pub fn configured_search_providers(web: &WebSettings) -> Vec<ConfiguredSearchProvider> {
    configured_providers(web).0
}

fn build_named_provider(
    name: &str,
    web: &WebSettings,
) -> Option<Result<ConfiguredSearchProvider, ProviderError>> {
    Some(match name {
        "anysearch" => {
            AnySearchProvider::from_settings(web).map(ConfiguredSearchProvider::AnySearch)
        }
        "brave" => BraveProvider::from_settings(web).map(ConfiguredSearchProvider::Brave),
        "deepseek" => DeepSeekProvider::from_settings(web).map(ConfiguredSearchProvider::DeepSeek),
        "exa" => ExaProvider::from_settings(web).map(ConfiguredSearchProvider::Exa),
        "firecrawl" => {
            FirecrawlProvider::from_settings(web).map(ConfiguredSearchProvider::Firecrawl)
        }
        "jina" => JinaProvider::from_settings(web).map(ConfiguredSearchProvider::Jina),
        "parallel" => ParallelProvider::from_settings(web).map(ConfiguredSearchProvider::Parallel),
        "serper" => SerperProvider::from_settings(web).map(ConfiguredSearchProvider::Serper),
        "tavily" => TavilyProvider::from_settings(web).map(ConfiguredSearchProvider::Tavily),
        "tinyfish" => TinyFishProvider::from_settings(web).map(ConfiguredSearchProvider::TinyFish),
        _ => return None,
    })
}

/// Builtin search providers automatically activate whenever a valid key is
/// present in `$RIFF_HOME/keys/<name>` or `RIFF_KEY_<NAME>` (unless explicitly
/// disabled with `enabled: false`), even when `web.providers` is omitted.
///
/// Providers without a key that were NOT explicitly configured in `web.providers`
/// stay silent instead of spamming `auth_failed` on every query. Providers that
/// the user explicitly configured in `web.providers` (with `enabled != false`)
/// are always built so broken/missing explicit key configurations surface clearly.
pub fn configured_providers(
    web: &WebSettings,
) -> (Vec<ConfiguredSearchProvider>, Vec<ProviderBuildFailure>) {
    configured_providers_with_mode(web, false)
}

/// Providers eligible for `riff web fetch` fallback. Identical to
/// [`configured_providers`], except `jina` (`r.jina.ai`) is also active without
/// a key (free 20 RPM keyless tier) unless explicitly disabled (`enabled: false`)
/// or restricted to an explicit test provider map that disabled/omitted keyless defaults.
pub fn configured_fetch_providers(
    web: &WebSettings,
) -> (Vec<ConfiguredSearchProvider>, Vec<ProviderBuildFailure>) {
    configured_providers_with_mode(web, true)
}

fn configured_providers_with_mode(
    web: &WebSettings,
    include_keyless_jina: bool,
) -> (Vec<ConfiguredSearchProvider>, Vec<ProviderBuildFailure>) {
    let configured_map = web.providers.as_ref();
    let mut providers = Vec::new();
    let mut failures = Vec::new();
    for name in PROVIDER_ORDER {
        let explicit = configured_map.and_then(|m| m.get(name));
        if explicit.and_then(|config| config.enabled) == Some(false) {
            continue;
        }
        let resolved = web.provider(name);
        let key_state = read_key(name, resolved.api_key_file.as_deref());
        let should_build = match &key_state {
            // An existing but empty/unreadable key file is always a named auth failure.
            Err(_) => true,
            // Key present on disk or in env: auto-enable!
            Ok(Some(_)) => true,
            // No key present: build if explicitly requested in `web.providers`, or
            // if this is the fetch fallback path and Jina's free keyless tier applies.
            // For Jina Search (`!include_keyless_jina`), a keyless `jina` config block
            // (e.g. `maxCallsPerSession` or `enabled: true` for Jina Reader) must stay
            // silent during search so it does not emit `auth_failed` and poison Fetch.
            Ok(None) => {
                if name == "jina" {
                    if include_keyless_jina {
                        explicit.is_some()
                            || web.fetch_fallback.is_none()
                            || web
                                .fetch_fallback
                                .as_ref()
                                .is_some_and(|fb| fb.iter().any(|p| p == "jina"))
                    } else {
                        explicit.and_then(|c| c.api_key_file.as_ref()).is_some()
                    }
                } else {
                    explicit.is_some()
                }
            }
        };
        if !should_build {
            continue;
        }
        let Some(built) = build_named_provider(name, web) else {
            continue;
        };
        match built {
            Ok(provider) => providers.push(provider),
            Err(error) => failures.push(ProviderBuildFailure {
                provider: name.to_string(),
                error,
            }),
        }
    }
    (providers, failures)
}

/// The key file wins; `RIFF_KEY_<PROVIDER>` is the fallback when the file does
/// not exist (design 3.2). `Ok(None)` when neither is present; an unreadable
/// or empty file is an auth failure.
fn read_key(provider: &str, path: Option<&str>) -> Result<Option<String>, ProviderError> {
    if let Some(path) = path {
        match std::fs::read_to_string(crate::home::expand_path(path)) {
            Ok(value) => {
                let value = value.trim().to_string();
                if value.is_empty() {
                    return Err(ProviderError::Auth);
                }
                return Ok(Some(value));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ProviderError::Auth),
        }
    }
    Ok(std::env::var(key_env_var(provider))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

/// Whether `read_key` would find a key, without reporting which.
pub fn has_key(provider: &str, resolved: &ResolvedProvider) -> bool {
    matches!(
        read_key(provider, resolved.api_key_file.as_deref()),
        Ok(Some(_))
    )
}

pub fn key_env_var(provider: &str) -> String {
    format!("RIFF_KEY_{}", provider.to_ascii_uppercase())
}
