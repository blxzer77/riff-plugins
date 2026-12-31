//! Deterministic multi-provider WebSearch aggregation.
//!
//! All configured search providers are queried in parallel. Provider order is
//! never a fallback signal; tiered weighted RRF, bounded primary-docs authority
//! scoring, deep URL canonicalization, and byte-order URL tie-breaks make the
//! final list reproducible before optional Qwen3 reranking.
//!
//! Pipeline: deterministic routing (`is_chinese` / `freshness`) → parallel
//! fan-out with quorum straggler cutoff → deep URL normalize + weighted RRF →
//! rerank (optional) → domain filter + cap → top N.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use futures::stream::{FuturesUnordered, StreamExt};

use crate::rerank::{self, RerankClient, RerankKind, RerankRequest};
use crate::runtime::AbortController;
use crate::settings::{WebSearchSettings, WebSettings};
use crate::web::budget;
use crate::web::provider_health::{self, Capability};
use crate::web::providers::{self, Freshness, Hit, ProviderError, SearchRequest};

/// Minimum number of successful providers required before straggler cutoff may arm.
const QUORUM_MIN_SUCCESSES: usize = 3;
/// Once this many distinct providers have succeeded, tighten any remaining
/// straggler wait so 6–10 provider setups do not stall on a single slow tail.
const SUPER_QUORUM_SUCCESSES: usize = 5;
/// Maximum additional wait (ms) once `SUPER_QUORUM_SUCCESSES` have returned.
const SUPER_QUORUM_MAX_GRACE_MS: u64 = 150;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchFailure {
    pub provider: String,
    pub reason: String,
    pub cooling_down: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub published_at: Option<String>,
    pub providers: Vec<String>,
    pub provider_count: usize,
    pub rrf_rank: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchOutcome {
    pub hits: Vec<SearchHit>,
    pub failures: Vec<SearchFailure>,
    pub providers_used: Vec<String>,
    pub all_failed: bool,
    pub reranked: bool,
    pub freshness: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchError {
    NoProviders,
    Budget(String),
    Unavailable(Vec<SearchFailure>),
    Cancelled,
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProviders => f.write_str("unavailable: no web search providers configured"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Budget(message) => f.write_str(message),
            Self::Unavailable(failures) => {
                let details = failures
                    .iter()
                    .map(|failure| {
                        if failure.cooling_down {
                            format!("{} {} (cooling down)", failure.provider, failure.reason)
                        } else {
                            format!("{} {}", failure.provider, failure.reason)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "unavailable: {details}")
            }
        }
    }
}

impl std::error::Error for SearchError {}

/// URLs from the most recent search, best first.
fn recent_candidates() -> &'static std::sync::Mutex<Vec<String>> {
    static CANDIDATES: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
        std::sync::OnceLock::new();
    CANDIDATES.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// `riff web reset` starts a new conversation, so old candidates are cleared.
pub fn clear_candidates() {
    remember_candidates(Vec::new());
}

pub fn remember_candidates(urls: Vec<String>) {
    if let Ok(mut candidates) = recent_candidates().lock() {
        *candidates = urls;
    }
}

/// The last search's candidates, best first, for the session file.
pub fn recent_candidate_list() -> Vec<String> {
    recent_candidates()
        .lock()
        .map(|candidates| candidates.clone())
        .unwrap_or_default()
}

/// The best recent candidate that is not `url` (comparing normalized URLs so
/// `github.com/.../blob/...` and `raw.githubusercontent.com/...` match).
pub fn next_candidate(url: &str) -> Option<String> {
    next_candidate_excluding(&[url])
}

/// The best recent candidate excluding any URL equivalent to `excluded`.
pub fn next_candidate_excluding(excluded: &[&str]) -> Option<String> {
    let excluded_norm: BTreeSet<String> = excluded
        .iter()
        .map(|u| normalize_url(u).unwrap_or_else(|| (*u).to_string()))
        .collect();
    recent_candidates()
        .lock()
        .ok()?
        .iter()
        .find(|candidate| {
            let norm = normalize_url(candidate).unwrap_or_else(|| (*candidate).clone());
            !excluded_norm.contains(&norm)
        })
        .cloned()
}

#[allow(clippy::too_many_arguments)]
pub async fn search(
    query: &str,
    allowed_domains: &[String],
    blocked_domains: &[String],
    max_results: usize,
    web: &WebSettings,
    rerank_client: Option<&RerankClient>,
    abort: &AbortController,
) -> Result<SearchOutcome, SearchError> {
    search_with_options(
        query,
        allowed_domains,
        blocked_domains,
        max_results,
        None,
        web,
        rerank_client,
        abort,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn search_with_options(
    query: &str,
    allowed_domains: &[String],
    blocked_domains: &[String],
    max_results: usize,
    freshness: Option<Freshness>,
    web: &WebSettings,
    rerank_client: Option<&RerankClient>,
    abort: &AbortController,
) -> Result<SearchOutcome, SearchError> {
    let (providers, build_failures) = providers::configured_providers(web);
    if providers.is_empty() {
        if !build_failures.is_empty() {
            return Err(SearchError::Unavailable(
                build_failures
                    .iter()
                    .map(|failure| SearchFailure {
                        provider: failure.provider.clone(),
                        reason: failure.error.code(),
                        cooling_down: false,
                    })
                    .collect(),
            ));
        }
        return Err(SearchError::NoProviders);
    }
    let search_settings = web.search();
    let max_results = if max_results == 0 {
        8
    } else {
        max_results.min(20)
    };
    if abort.is_aborted() {
        return Err(SearchError::Cancelled);
    }

    // The session deadline starts before queueing: time spent waiting for a
    // concurrency slot counts against the total deadline.
    let started = Instant::now();
    let total_deadline = Duration::from_millis(search_settings.deadline_ms());
    let _search_permit = budget::begin_search(&search_settings, total_deadline)
        .await
        .map_err(|error| SearchError::Budget(error.to_string()))?;
    if abort.is_aborted() {
        return Err(SearchError::Cancelled);
    }

    let request = SearchRequest::new(
        query.to_string(),
        search_settings.recall_depth() as usize,
        allowed_domains.to_vec(),
        blocked_domains.to_vec(),
        freshness,
    );
    let effective_freshness = request.freshness.map(Freshness::as_str);

    let per_provider_deadline = Duration::from_millis(search_settings.per_provider_deadline_ms())
        .min(total_deadline.saturating_sub(started.elapsed()));

    // When all configured commercial providers are in soft cooldown, release
    // one in round-robin order to probe recovery.
    let commercial_provider_names = providers
        .iter()
        .map(|provider| provider.as_search().name())
        .filter(|name| provider_health::is_commercial_provider(name))
        .collect::<Vec<_>>();
    let all_configured_soft_down = commercial_provider_names.len() >= 3
        && provider_health::are_all_in_soft_cooldown(
            &commercial_provider_names,
            Capability::Search,
        );
    let released_commercial = if all_configured_soft_down {
        provider_health::next_soft_down_provider(
            Capability::Search,
            &commercial_provider_names,
            Instant::now(),
        )
    } else {
        None
    };

    let total_providers = providers.len();
    let expected_names: BTreeSet<String> = providers
        .iter()
        .map(|p| p.as_search().name().to_string())
        .collect();
    let quorum_deadline = Duration::from_millis(search_settings.quorum_deadline_ms());
    let straggler_grace = Duration::from_millis(search_settings.straggler_grace_ms());
    let fanout_started = tokio::time::Instant::now();

    let mut in_flight = FuturesUnordered::new();
    for provider in &providers {
        let name = provider.as_search().name().to_string();
        let max_calls = web.provider(&name).max_calls_per_session;
        let request = request.clone();
        let fingerprint = provider.fingerprint();
        let is_released = released_commercial.as_deref() == Some(&name);
        in_flight.push(async move {
            let guard = if provider_health::is_commercial_provider(&name) {
                let permit = provider_health::acquire_permit_opt_release(
                    &name,
                    Capability::Search,
                    Some(&fingerprint),
                    is_released,
                );
                match permit {
                    provider_health::PermitOutcome::Allowed(guard)
                    | provider_health::PermitOutcome::Probe(guard) => Some(guard),
                    provider_health::PermitOutcome::Skipped { reason, .. } => {
                        return (name, Err((reason, true)));
                    }
                }
            } else {
                None
            };
            if let Err(error) = budget::reserve_provider(&name, max_calls) {
                crate::runtime::log_for_debugging(&format!("web search: {error}"));
                return (name, Err(("budget_exhausted".to_string(), false)));
            }
            let deadline = per_provider_deadline;
            let response =
                tokio::time::timeout(deadline, provider.as_search().search(request, deadline))
                    .await
                    .map_err(|_| ProviderError::Timeout)
                    .and_then(|result| result);
            match response {
                Ok(hits) => {
                    if let Some(guard) = guard {
                        guard.record_success();
                    }
                    (name, Ok(hits))
                }
                Err(error) => {
                    let code = error.code();
                    if let Some(guard) = guard {
                        guard.record_failure(&error);
                    }
                    (name, Err((code, false)))
                }
            }
        });
    }

    let mut responses = Vec::with_capacity(total_providers);
    let mut completed_names = BTreeSet::new();
    let mut succeeded_count = 0usize;
    let mut cutoff_at: Option<tokio::time::Instant> = None;
    let mut signal = abort.signal();

    loop {
        let next_item = match cutoff_at {
            Some(deadline) => tokio::select! {
                _ = signal.aborted() => return Err(SearchError::Cancelled),
                res = tokio::time::timeout_at(deadline, in_flight.next()) => match res {
                    Ok(Some(item)) => Some(item),
                    Ok(None) => None,
                    Err(_) => {
                        // Quorum cutoff reached: drop remaining futures without
                        // penalizing their provider_health streak.
                        drop(in_flight);
                        for pending in expected_names.difference(&completed_names) {
                            responses.push((
                                pending.clone(),
                                Err(("straggler_cutoff".to_string(), false)),
                            ));
                        }
                        break;
                    }
                }
            },
            None => tokio::select! {
                _ = signal.aborted() => return Err(SearchError::Cancelled),
                item = in_flight.next() => item,
            },
        };

        let Some((name, result)) = next_item else {
            break;
        };
        completed_names.insert(name.clone());
        if result.is_ok() {
            succeeded_count += 1;
            if total_providers > QUORUM_MIN_SUCCESSES && succeeded_count >= QUORUM_MIN_SUCCESSES {
                let now = tokio::time::Instant::now();
                if cutoff_at.is_none() {
                    let min_cutoff = fanout_started + quorum_deadline;
                    let grace_cutoff = now + straggler_grace;
                    cutoff_at = Some(min_cutoff.max(grace_cutoff));
                }
                if succeeded_count >= SUPER_QUORUM_SUCCESSES
                    && let Some(existing) = cutoff_at
                {
                    let super_grace =
                        (straggler_grace / 2).min(Duration::from_millis(SUPER_QUORUM_MAX_GRACE_MS));
                    cutoff_at = Some(existing.min(now + super_grace));
                }
            }
        }
        responses.push((name, result));
    }

    let mut providers_used = Vec::new();
    let mut failures = build_failures
        .iter()
        .map(|failure| SearchFailure {
            provider: failure.provider.clone(),
            reason: failure.error.code(),
            cooling_down: false,
        })
        .collect::<Vec<_>>();
    let mut all_hits = Vec::new();
    for (name, result) in responses {
        match result {
            Ok(hits) => {
                providers_used.push(name.clone());
                all_hits.extend(hits.into_iter().map(|hit| (name.clone(), hit)));
            }
            Err((reason, cooling_down)) => failures.push(SearchFailure {
                provider: name,
                reason,
                cooling_down,
            }),
        }
    }
    providers_used.sort();
    failures.sort_by(|left, right| left.provider.cmp(&right.provider));
    if providers_used.is_empty() {
        return Err(SearchError::Unavailable(failures));
    }

    // Apply domain policy before canonical URL rewriting (`raw.githubusercontent.com`
    // -> `github.com`) so `--allow-domain raw.githubusercontent.com` and
    // `--block-domain raw.githubusercontent.com` both match the provider's raw
    // host as well as the canonicalized host.
    all_hits.retain(|(_, hit)| {
        let canonical = normalize_url(&hit.url);
        domain_allowed_raw_or_canonical(
            &hit.url,
            canonical.as_deref(),
            allowed_domains,
            blocked_domains,
        )
    });

    let mut merged = merge_rrf(query, all_hits, search_settings.rrf_k() as f64);
    merged.truncate(search_settings.fusion_keep() as usize);

    let mut reranked = false;
    if web.search().rerank().enabled()
        && let Some(client) = rerank_client
        && rerank_hits(client, query, &mut merged, &web.search()).await
    {
        reranked = true;
    }

    let hits = cap_domains(merged, search_settings.domain_cap() as usize, max_results);
    remember_candidates(hits.iter().map(|hit| hit.url.clone()).collect());
    Ok(SearchOutcome {
        hits,
        failures,
        providers_used,
        all_failed: false,
        reranked,
        freshness: effective_freshness,
    })
}

fn is_placeholder_title(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("untitled")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
}

fn merge_rrf(query: &str, items: Vec<(String, Hit)>, k: f64) -> Vec<SearchHit> {
    #[derive(Default)]
    struct Aggregate {
        title: String,
        url: String,
        snippet: String,
        published_at: Option<String>,
        providers: BTreeSet<String>,
        score: f64,
    }

    let query_tokens = extract_query_tokens(query);
    let query_is_cjk = providers::is_chinese_query(query);
    let mut by_url: BTreeMap<String, Aggregate> = BTreeMap::new();

    for (provider, hit) in items {
        let Some(url) = normalize_url(&hit.url) else {
            continue;
        };
        let weight = providers::provider_weight(&provider);
        let entry = by_url.entry(url.clone()).or_insert_with(|| Aggregate {
            title: hit.title.clone(),
            url: url.clone(),
            ..Default::default()
        });
        entry.score += weight / (k + hit.provider_rank as f64);
        entry.providers.insert(provider);
        if hit.snippet.chars().count() > entry.snippet.chars().count() {
            entry.snippet = hit.snippet;
        }
        if (is_placeholder_title(&entry.title) && !is_placeholder_title(&hit.title))
            || (entry.title.is_empty() && !hit.title.is_empty())
        {
            entry.title = hit.title;
        }
        if entry.published_at.is_none() {
            entry.published_at = hit.published_at;
        }
    }

    let mut values = by_url
        .into_values()
        .map(|mut agg| {
            let authority = domain_authority_multiplier(&agg.url, query_is_cjk);
            let lexical = lexical_match_multiplier(&query_tokens, &agg.title, &agg.url);
            agg.score *= authority * lexical;
            agg
        })
        .collect::<Vec<_>>();

    values.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.url.cmp(&right.url))
    });
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| SearchHit {
            title: value.title,
            url: value.url,
            snippet: value.snippet.chars().take(300).collect(),
            published_at: value.published_at,
            provider_count: value.providers.len(),
            providers: value.providers.into_iter().collect(),
            rrf_rank: index + 1,
        })
        .collect()
}

fn extract_query_tokens(query: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "the", "and", "for", "with", "how", "what", "why", "from", "into", "that", "this", "are",
        "use", "using",
    ];
    query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .map(str::to_lowercase)
        .filter(|tok| tok.chars().count() >= 3 && !STOPWORDS.contains(&tok.as_str()))
        .take(12)
        .collect()
}

fn lexical_match_multiplier(tokens: &[String], title: &str, url: &str) -> f64 {
    if tokens.is_empty() {
        return 1.0;
    }
    let haystack = format!("{} {}", title.to_lowercase(), url.to_lowercase());
    let matched = tokens
        .iter()
        .filter(|tok| haystack.contains(tok.as_str()))
        .count();
    if matched == 0 {
        1.0
    } else {
        // Gentle, bounded +5%..+8% lexical precision tie-breaker.
        1.04 + 0.04 * (matched as f64 / tokens.len() as f64)
    }
}

/// Bounded deterministic domain authority multiplier: boosts primary official
/// documentation & registries while demoting scraper content farms, mismatched
/// foreign locales on English queries, and third-party tutorial blogs competing
/// directly with official documentation.
fn domain_authority_multiplier(url: &str, query_is_cjk: bool) -> f64 {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return 1.0;
    };
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return 1.0;
    };
    let path_lower = parsed.path().to_ascii_lowercase();

    const CONTENT_FARMS: &[&str] = &[
        "csdn.net",
        "w3schools.in",
        "w3cschool.cn",
        "geek-docs.com",
        "javatpoint.com",
        "tutorialspoint.com",
        "it120.cc",
        "codegrepper.com",
        "gitmemory.com",
        "issueexplorer.com",
        "bleepcoder.com",
        "programmersought.com",
        "51cto.com",
    ];
    if CONTENT_FARMS.iter().any(|farm| host_matches(farm, &host)) {
        return 0.55;
    }

    // Foreign-language Wikipedia homograph guard (e.g. `de.wikipedia.org/wiki/Tokio`
    // outranking `docs.rs/tokio` on English technical queries).
    if host.ends_with(".wikipedia.org")
        && host != "en.wikipedia.org"
        && !(query_is_cjk && host == "zh.wikipedia.org")
    {
        return 0.72;
    }

    // Foreign-locale path guard on non-CJK queries (e.g. `docs.aws.amazon.com/ja_jp/...`).
    let foreign_locale_factor = if !query_is_cjk && has_foreign_locale_segment(&path_lower) {
        0.65
    } else {
        1.0
    };

    const PRIMARY_DOC_DOMAINS: &[&str] = &[
        "docs.rs",
        "crates.io",
        "rust-lang.org",
        "rust-lang.github.io",
        "tokio.rs",
        "serde.rs",
        "pkg.go.dev",
        "go.dev",
        "pypi.org",
        "python.org",
        "npmjs.com",
        "nodejs.org",
        "typescriptlang.org",
        "postgresql.org",
        "sqlite.org",
        "nginx.org",
        "redis.io",
        "react.dev",
        "nextjs.org",
        "vuejs.org",
        "git-scm.com",
        "kernel.org",
        "man7.org",
        "cppreference.com",
        "docker.com",
        "rfc-editor.org",
        "ietf.org",
        "w3.org",
        "whatwg.org",
        "kubernetes.io",
        "modelcontextprotocol.io",
        "learn.microsoft.com",
        "ai.google.dev",
        "cloud.google.com",
        "openai.com",
        "anthropic.com",
        "arxiv.org",
    ];
    let is_primary_doc_host = [
        "docs.",
        "doc.",
        "developer.",
        "developers.",
        "spec.",
        "specs.",
        "reference.",
        "manual.",
    ]
    .iter()
    .any(|prefix| host.starts_with(prefix))
        || PRIMARY_DOC_DOMAINS
            .iter()
            .any(|doc| host_matches(doc, &host));
    if is_primary_doc_host {
        return 1.35 * foreign_locale_factor;
    }

    if host_matches("github.com", &host) || host_matches("gitlab.com", &host) {
        return 1.08 * foreign_locale_factor;
    }

    // Mildly damp third-party tutorial blogs so official documentation beats
    // secondary blog posts when consensus is close (official project blogs like
    // `blog.rust-lang.org` / `blog.nginx.org` already matched PRIMARY_DOC_DOMAINS).
    if host.starts_with("blog.")
        || path_lower.starts_with("/blog/")
        || path_lower.contains("/blog/")
    {
        return 0.90 * foreign_locale_factor;
    }

    foreign_locale_factor
}

fn has_foreign_locale_segment(path_lower: &str) -> bool {
    const NON_EN_LOCALES: &[&str] = &[
        "ja_jp", "ja-jp", "ja", "zh_cn", "zh-cn", "zh_tw", "zh-tw", "zh", "ko_kr", "ko-kr", "ko",
        "de_de", "de-de", "fr_fr", "fr-fr", "es_es", "es-es", "pt_br", "pt-br", "ru_ru", "ru-ru",
    ];
    path_lower
        .split('/')
        .any(|seg| NON_EN_LOCALES.contains(&seg))
}

async fn rerank_hits(
    client: &RerankClient,
    query: &str,
    hits: &mut [SearchHit],
    settings: &WebSearchSettings,
) -> bool {
    let request = RerankRequest {
        kind: RerankKind::Web,
        query: query.to_string(),
        documents: hits
            .iter()
            .map(|hit| {
                let snippet = hit
                    .snippet
                    .chars()
                    .take(settings.rerank().snippet_chars() as usize)
                    .collect::<String>();
                format!("{}\n{}", hit.title, snippet)
            })
            .collect(),
    };
    let Ok(outcome) = client
        .score(
            &request,
            Duration::from_millis(settings.rerank().timeout_ms()),
        )
        .await
    else {
        return false;
    };
    let order = rerank::order_by_score(&outcome.scores, |left, right| {
        hits[left].url.cmp(&hits[right].url)
    });
    let reordered = order
        .into_iter()
        .map(|index| hits[index].clone())
        .collect::<Vec<_>>();
    hits.clone_from_slice(&reordered);
    true
}

fn cap_domains(mut hits: Vec<SearchHit>, cap: usize, max_results: usize) -> Vec<SearchHit> {
    let mut seen = BTreeMap::<String, usize>::new();
    hits.retain(|hit| {
        let domain = reqwest::Url::parse(&hit.url)
            .ok()
            .and_then(|url| {
                url.host_str().map(|host| {
                    let lower = host.to_ascii_lowercase();
                    strip_www(&lower).to_string()
                })
            })
            .unwrap_or_default();
        let count = seen.entry(domain).or_default();
        if *count >= cap {
            false
        } else {
            *count += 1;
            true
        }
    });
    hits.truncate(max_results);
    hits
}

fn parse_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok().and_then(|parsed| {
        parsed
            .host_str()
            .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
    })
}

fn domain_allowed_raw_or_canonical(
    raw_url: &str,
    canonical_url: Option<&str>,
    allowed: &[String],
    blocked: &[String],
) -> bool {
    let Some(raw_host) = parse_host(raw_url) else {
        return false;
    };
    let canon_host = canonical_url.and_then(parse_host);
    let matches_any = |entries: &[String]| {
        entries.iter().any(|entry| {
            host_matches(entry, &raw_host)
                || canon_host
                    .as_deref()
                    .is_some_and(|ch| host_matches(entry, ch))
        })
    };
    if matches_any(blocked) {
        return false;
    }
    allowed.is_empty() || matches_any(allowed)
}

fn host_matches(entry: &str, domain: &str) -> bool {
    let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
    domain == entry || domain.ends_with(&format!(".{entry}"))
}

fn strip_www(host: &str) -> &str {
    match host.strip_prefix("www.") {
        Some(rest) if rest.contains('.') => rest,
        _ => host,
    }
}

fn is_loopback_host(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn is_tracking_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.starts_with("utm_")
        || lower.starts_with("mc_")
        || matches!(
            lower.as_str(),
            "spm"
                | "fbclid"
                | "gclid"
                | "dclid"
                | "msclkid"
                | "twclid"
                | "igshid"
                | "yclid"
                | "policyid"
                | "ref_src"
                | "ref_url"
                | "_hsenc"
                | "_hsmi"
                | "mkt_tok"
                | "vero_id"
                | "oly_anon_id"
                | "oly_enc_id"
        )
}

/// Canonicalizes search result URLs so identical pages returned under slight
/// variations (`http` vs `https`, `www.`, trailing `/`, fragments, tracking
/// parameters, or `raw.githubusercontent.com` vs `github.com/.../blob/...`)
/// fuse into one multi-provider consensus hit instead of splitting RRF votes.
pub fn normalize_url(raw: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    if url.scheme() == "http" && url.port().is_none() && !is_loopback_host(&url) {
        let _ = url.set_scheme("https");
    }
    if let Some(url::Host::Domain(domain)) = url.host() {
        let lower = domain.trim_end_matches('.').to_ascii_lowercase();
        let clean = strip_www(&lower).to_string();
        if clean != domain {
            let _ = url.set_host(Some(&clean));
        }
    }
    // Canonicalize `raw.githubusercontent.com/<org>/<repo>/(refs/heads/|refs/tags/)?<ref>/<path>`
    // to `github.com/<org>/<repo>/blob/<ref>/<path>`.
    if url.host_str() == Some("raw.githubusercontent.com") && url.port().is_none() {
        let segments: Vec<&str> = url
            .path()
            .split('/')
            .filter(|seg| !seg.is_empty())
            .collect();
        let mapped = match segments.as_slice() {
            [owner, repo, "refs", "heads" | "tags", git_ref, rest @ ..] if !rest.is_empty() => {
                Some(format!("/{owner}/{repo}/blob/{git_ref}/{}", rest.join("/")))
            }
            [owner, repo, git_ref, rest @ ..] if !rest.is_empty() => {
                Some(format!("/{owner}/{repo}/blob/{git_ref}/{}", rest.join("/")))
            }
            _ => None,
        };
        if let Some(new_path) = mapped {
            let _ = url.set_host(Some("github.com"));
            url.set_path(&new_path);
        }
    }

    url.set_fragment(None);

    if url.query().is_some() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| !is_tracking_param(key))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (k, v) in kept {
                pairs.append_pair(&k, &v);
            }
        }
    }

    let path = url.path().to_string();
    if path.is_empty() {
        url.set_path("/");
    } else if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        url.set_path(if trimmed.is_empty() { "/" } else { trimmed });
    }
    Some(url.to_string())
}

/// Tool-facing rendering. Failures are named with their code; a spent provider
/// reads `budget exhausted`.
pub fn render_outcome(outcome: &SearchOutcome) -> String {
    if outcome.hits.is_empty() {
        if outcome.failures.is_empty() {
            return "No results found".to_string();
        }
        return format!(
            "No results found from: {}",
            render_failures(&outcome.failures)
        );
    }
    let mut output = String::new();
    for (index, hit) in outcome.hits.iter().enumerate() {
        output.push_str(&format!("{}. {}\n", index + 1, hit.title));
        output.push_str(&format!(
            "   {} ({} sources: {}{})\n",
            hit.url,
            hit.provider_count,
            hit.providers.join(", "),
            hit.published_at
                .as_deref()
                .map(|date| format!(" · published {date}"))
                .unwrap_or_default(),
        ));
        if !hit.snippet.is_empty() {
            output.push_str(&format!("   {}\n", hit.snippet));
        }
        output.push('\n');
    }
    if !outcome.providers_used.is_empty() || !outcome.failures.is_empty() {
        output.push_str("[searched: ");
        output.push_str(&outcome.providers_used.join(", "));
        if !outcome.failures.is_empty() {
            output.push_str(" — ");
            output.push_str(&render_failures(&outcome.failures));
        }
        output.push_str("]\n");
    }
    output.push_str("[Search results are leads, not sources. WebFetch a page before citing it.]");
    output
}

fn render_failures(failures: &[SearchFailure]) -> String {
    failures
        .iter()
        .map(|failure| {
            let reason = match failure.reason.as_str() {
                "budget_exhausted" => "budget exhausted".to_string(),
                reason => reason.to_string(),
            };
            if failure.cooling_down {
                format!("{} {reason} (cooling down)", failure.provider)
            } else {
                format!("{} {reason}", failure.provider)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::service_health::{ServiceHealth, ServiceKind};
    use crate::web::test_support::{Route, key_file, only_mocked_providers, serve};

    fn web(providers: Value, extra: Value) -> WebSettings {
        let mut value = json!({"providers": only_mocked_providers(providers)});
        if let Value::Object(extra) = extra {
            for (key, part) in extra {
                value[key] = part;
            }
        }
        serde_json::from_value(value).unwrap()
    }

    fn test_lock() -> (
        crate::test_env::TestEnvGuard<'static>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let env = crate::test_env::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        budget::reset();
        let health = provider_health::test_lock();
        (env, health)
    }

    fn provider(origin: &str, max_calls: Option<u32>) -> Value {
        let mut value = json!({"enabled": true, "baseUrl": origin, "apiKeyFile": key_file()});
        if let Some(max_calls) = max_calls {
            value["maxCallsPerSession"] = json!(max_calls);
        }
        value
    }

    fn search_route() -> Route {
        Route::new(
            200,
            "application/json",
            json!({"results": [{"title": "A", "url": "https://example.com/a", "content": "snippet"}]})
                .to_string(),
        )
    }

    async fn search_web(
        query: &str,
        web: &WebSettings,
        rerank: Option<&RerankClient>,
    ) -> Result<SearchOutcome, SearchError> {
        search_with_options(
            query,
            &[],
            &[],
            8,
            None,
            web,
            rerank,
            &AbortController::default(),
        )
        .await
    }

    fn rerank_client(url: &str, health: std::sync::Arc<ServiceHealth>) -> RerankClient {
        crate::net::install_crypto_provider();
        RerankClient::with_client(
            url,
            "qwen3-reranker-test",
            reqwest::Client::builder().no_proxy().build().unwrap(),
            health,
        )
    }

    fn fresh_health() -> std::sync::Arc<ServiceHealth> {
        std::sync::Arc::new(ServiceHealth::with_timeouts(
            ServiceKind::Rerank,
            Duration::from_millis(300),
            Duration::from_millis(1_000),
        ))
    }

    // ── fan-out across all 10 builtin providers ────────────────

    #[tokio::test]
    async fn every_enabled_provider_is_queried_with_its_own_cap_and_duplicates_merge() {
        let _lock = test_lock();
        let mut providers = serde_json::Map::new();
        let mut servers = Vec::new();
        let limits = [
            ("anysearch", 10),
            ("brave", 20),
            ("deepseek", 20),
            ("exa", 20),
            ("firecrawl", 20),
            ("jina", 10),
            ("parallel", 20),
            ("serper", 20),
            ("tavily", 20),
            ("tinyfish", 20),
        ];
        for (name, _) in limits {
            let results = (0..30)
                .map(|index| {
                    let url = format!("https://example.com/{name}/{index}");
                    json!({
                        "title": format!("{name} {index}"),
                        "url": url,
                        "link": url,
                        "content": "snippet",
                        "snippet": "snippet",
                        "description": "snippet",
                        "highlights": ["snippet"],
                        "excerpts": ["snippet"],
                    })
                })
                .collect::<Vec<_>>();
            let envelope = match name {
                "brave" => json!({"web": {"results": results}}),
                "firecrawl" => json!({"data": {"web": results}}),
                "jina" => json!({"data": results}),
                "serper" => json!({"organic": results}),
                _ => json!({"results": results}),
            };
            let server = serve(vec![(
                "/search",
                Route::new(200, "application/json", envelope.to_string()),
            )])
            .await;
            providers.insert(name.to_string(), provider(&server.origin, None));
            servers.push((name, server));
        }
        let settings = web(Value::Object(providers), json!({}));
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert_eq!(outcome.providers_used.len(), 10);
        assert_eq!(
            outcome.providers_used,
            [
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
            ]
        );
        assert!(outcome.failures.is_empty());
        for (name, cap) in limits {
            let (_, server) = servers
                .iter()
                .find(|(server_name, _)| *server_name == name)
                .unwrap();
            assert_eq!(server.hits("/search"), 1, "{name}");
            let seen = &server.seen()[0];
            let count = match name {
                "brave" => {
                    let url =
                        reqwest::Url::parse(&format!("{}{}", server.origin, seen.target)).unwrap();
                    url.query_pairs()
                        .find(|(key, _)| key == "count")
                        .map(|(_, value)| value.parse::<usize>().unwrap())
                }
                "jina" | "tinyfish" => Some(cap),
                "parallel" => {
                    let body: Value = serde_json::from_str(&seen.body).unwrap();
                    body["advanced_settings"]["max_results"]
                        .as_u64()
                        .map(|v| v as usize)
                }
                "serper" => {
                    let body: Value = serde_json::from_str(&seen.body).unwrap();
                    body["num"].as_u64().map(|v| v as usize)
                }
                _ => {
                    let body: Value = serde_json::from_str(&seen.body).unwrap();
                    let key = match name {
                        "anysearch" | "tavily" => "max_results",
                        "deepseek" => "count",
                        "exa" => "numResults",
                        _ => "limit",
                    };
                    body[key].as_u64().map(|value| value as usize)
                }
            };
            assert_eq!(count, Some(cap), "{name} recall");
        }
        assert_eq!(outcome.hits.len(), 3);
    }

    #[tokio::test]
    async fn a_page_hit_by_two_providers_under_tracking_and_www_variants_merges() {
        let _lock = test_lock();
        let one = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"results":[{"title":"Shared","url":"http://www.example.com/shared/?utm_source=x","content":"a"}]})
                    .to_string(),
            ),
        )])
        .await;
        let two = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"data":{"web":[{"title":"Shared","url":"https://example.com/shared#frag","description":"b"}]}})
                    .to_string(),
            ),
        )])
        .await;
        let settings = web(
            json!({"exa": provider(&one.origin, None), "firecrawl": provider(&two.origin, None)}),
            json!({}),
        );
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].url, "https://example.com/shared");
        assert_eq!(outcome.hits[0].provider_count, 2);
        assert_eq!(outcome.hits[0].providers, ["exa", "firecrawl"]);
    }

    // ── quorum straggler cutoff ────────────────────────────────

    #[tokio::test]
    async fn quorum_cutoff_bounds_tail_latency_without_penalizing_straggler_health() {
        let _lock = test_lock();
        let fast_a = serve(vec![("/search", search_route())]).await;
        let fast_b = serve(vec![("/search", search_route())]).await;
        let fast_c = serve(vec![("/search", search_route())]).await;
        let straggler = serve(vec![(
            "/search",
            search_route().delayed(Duration::from_millis(2_000)),
        )])
        .await;
        let settings = web(
            json!({
                "anysearch": provider(&fast_a.origin, None),
                "exa": provider(&fast_b.origin, None),
                "parallel": provider(&fast_c.origin, None),
                "tavily": provider(&straggler.origin, None),
            }),
            json!({
                "search": {
                    "quorumDeadlineMs": 80,
                    "stragglerGraceMs": 40,
                    "perProviderDeadlineMs": 3000,
                    "deadlineMs": 3000,
                }
            }),
        );
        let started = Instant::now();
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "quorum cutoff should not wait 2s for straggler: {:?}",
            started.elapsed()
        );
        assert_eq!(outcome.providers_used, ["anysearch", "exa", "parallel"]);
        assert_eq!(
            outcome.failures,
            vec![SearchFailure {
                provider: "tavily".into(),
                reason: "straggler_cutoff".into(),
                cooling_down: false,
            }]
        );
        assert_eq!(
            provider_health::shared().soft_streak("tavily", Capability::Search),
            0,
            "straggler cut off after quorum must not be penalized in provider_health"
        );
    }

    #[tokio::test]
    async fn super_quorum_tightens_cutoff_when_five_providers_already_succeeded() {
        let _lock = test_lock();
        let fast_a = serve(vec![("/search", search_route())]).await;
        let fast_b = serve(vec![("/search", search_route())]).await;
        let fast_c = serve(vec![("/search", search_route())]).await;
        let fast_d = serve(vec![("/search", search_route())]).await;
        let fast_e = serve(vec![("/search", search_route())]).await;
        let straggler = serve(vec![(
            "/search",
            search_route().delayed(Duration::from_millis(2_500)),
        )])
        .await;
        let settings = web(
            json!({
                "anysearch": provider(&fast_a.origin, None),
                "deepseek": provider(&fast_b.origin, None),
                "exa": provider(&fast_c.origin, None),
                "parallel": provider(&fast_d.origin, None),
                "tavily": provider(&fast_e.origin, None),
                "tinyfish": provider(&straggler.origin, None),
            }),
            json!({
                "search": {
                    "quorumDeadlineMs": 1_100,
                    "stragglerGraceMs": 350,
                    "perProviderDeadlineMs": 3_000,
                    "deadlineMs": 3_000,
                }
            }),
        );
        let started = Instant::now();
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "5-provider super-quorum should cut off slow tail well before quorumDeadlineMs: {:?}",
            started.elapsed()
        );
        assert_eq!(outcome.providers_used.len(), 5);
        assert_eq!(
            outcome.failures,
            vec![SearchFailure {
                provider: "tinyfish".into(),
                reason: "straggler_cutoff".into(),
                cooling_down: false,
            }]
        );
    }

    // ── partial failure ────────────────────────────────────────

    #[tokio::test]
    async fn one_provider_failing_is_named_and_the_rest_still_return() {
        let _lock = test_lock();
        let ok = serve(vec![("/search", search_route())]).await;
        let broken = serve(vec![("/search", Route::new(402, "application/json", "{}"))]).await;
        let slow = serve(vec![(
            "/search",
            search_route().delayed(Duration::from_millis(800)),
        )])
        .await;
        let limited = serve(vec![("/search", Route::new(429, "application/json", "{}"))]).await;
        let settings = web(
            json!({
                "exa": provider(&ok.origin, None),
                "firecrawl": provider(&broken.origin, None),
                "tavily": provider(&limited.origin, None),
                "deepseek": provider(&slow.origin, None),
            }),
            json!({"search": {"perProviderDeadlineMs": 250, "deadlineMs": 2000}}),
        );
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert_eq!(outcome.providers_used, ["exa"]);
        let failures = outcome
            .failures
            .iter()
            .map(|failure| (failure.provider.as_str(), failure.reason.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            failures,
            [
                ("deepseek", "timeout"),
                ("firecrawl", "quota_exhausted"),
                ("tavily", "rate_limited"),
            ]
        );
        let rendered = render_outcome(&outcome);
        assert!(rendered.contains(
            "[searched: exa — deepseek timeout, firecrawl quota_exhausted, tavily rate_limited]"
        ));
        assert!(rendered.contains("https://example.com/a"));
    }

    #[tokio::test]
    async fn an_aborted_search_sends_nothing_and_reports_cancelled() {
        let _lock = test_lock();
        let server = serve(vec![("/search", search_route())]).await;
        let settings = web(json!({"exa": provider(&server.origin, None)}), json!({}));
        let abort = AbortController::default();
        abort.abort();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            search_with_options("q", &[], &[], 8, None, &settings, None, &abort),
        )
        .await
        .expect("the abort check must not wait on anything")
        .unwrap_err();
        assert_eq!(error, SearchError::Cancelled);
        assert!(server.seen().is_empty());
        assert_eq!(budget::snapshot().0, 0, "a cancelled search is not charged");
    }

    #[tokio::test]
    async fn queue_time_counts_against_the_total_deadline() {
        let _lock = test_lock();
        let server = serve(vec![("/search", search_route())]).await;
        let settings = web(
            json!({"exa": provider(&server.origin, None)}),
            json!({"search": {"maxConcurrentSearches": 1, "deadlineMs": 300, "perProviderDeadlineMs": 5000}}),
        );
        let held = crate::settings::WebSearchSettings {
            max_concurrent_searches: Some(1),
            ..Default::default()
        };
        let permit = budget::begin_search(&held, Duration::from_secs(5))
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(permit);
        });
        let error = search_web("q", &settings, None).await.unwrap_err();
        release.await.unwrap();
        assert!(
            matches!(&error, SearchError::Budget(message)
                if message.contains("concurrency deadline")),
            "{error}"
        );
        assert!(server.seen().is_empty());
    }

    #[tokio::test]
    async fn zero_results_from_a_successful_provider_names_the_failed_ones() {
        let _lock = test_lock();
        let empty = serve(vec![(
            "/search",
            Route::new(200, "application/json", json!({"results": []}).to_string()),
        )])
        .await;
        let broken = serve(vec![("/search", Route::new(402, "application/json", "{}"))]).await;
        let settings = web(
            json!({"exa": provider(&empty.origin, None), "firecrawl": provider(&broken.origin, None)}),
            json!({}),
        );
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert!(outcome.hits.is_empty());
        assert_eq!(
            render_outcome(&outcome),
            "No results found from: firecrawl quota_exhausted"
        );
    }

    #[test]
    fn a_budget_failure_renders_as_budget_exhausted() {
        let outcome = SearchOutcome {
            hits: Vec::new(),
            failures: vec![SearchFailure {
                provider: "exa".into(),
                reason: "budget_exhausted".into(),
                cooling_down: false,
            }],
            providers_used: Vec::new(),
            all_failed: false,
            reranked: false,
            freshness: None,
        };
        assert_eq!(
            render_outcome(&outcome),
            "No results found from: exa budget exhausted"
        );
    }

    #[test]
    fn the_next_candidate_skips_the_current_page_and_clear_forgets_all() {
        remember_candidates(vec![
            "https://example.com/a".to_string(),
            "https://example.com/b".to_string(),
        ]);
        assert_eq!(
            next_candidate("https://example.com/a").as_deref(),
            Some("https://example.com/b")
        );
        assert_eq!(
            next_candidate("https://example.com/other").as_deref(),
            Some("https://example.com/a")
        );
        clear_candidates();
        assert_eq!(next_candidate("https://example.com/a"), None);

        remember_candidates(vec![
            "https://github.com/tokio-rs/tokio/blob/master/README.md".to_string(),
            "https://docs.rs/tokio".to_string(),
        ]);
        assert_eq!(
            next_candidate_excluding(&[
                "https://github.com/tokio-rs/tokio/blob/master/README.md",
                "https://raw.githubusercontent.com/tokio-rs/tokio/master/README.md",
            ])
            .as_deref(),
            Some("https://docs.rs/tokio")
        );
        clear_candidates();
    }

    #[tokio::test]
    async fn every_provider_failing_is_unavailable_not_empty_results() {
        let _lock = test_lock();
        let auth = serve(vec![("/search", Route::new(401, "application/json", "{}"))]).await;
        let quota = serve(vec![("/search", Route::new(432, "application/json", "{}"))]).await;
        let settings = web(
            json!({
                "exa": provider(&auth.origin, None),
                "tavily": provider(&quota.origin, None),
            }),
            json!({}),
        );
        let error = search_web("q", &settings, None).await.unwrap_err();
        assert_eq!(
            error,
            SearchError::Unavailable(vec![
                SearchFailure {
                    provider: "exa".into(),
                    reason: "auth_failed".into(),
                    cooling_down: false,
                },
                SearchFailure {
                    provider: "tavily".into(),
                    reason: "quota_exhausted".into(),
                    cooling_down: false,
                },
            ])
        );
    }

    #[tokio::test]
    async fn no_providers_and_unbuildable_providers_are_distinguished() {
        let _lock = test_lock();
        let settings = web(json!({}), json!({}));
        assert_eq!(
            search_web("q", &settings, None).await.unwrap_err(),
            SearchError::NoProviders
        );
        let settings = web(
            json!({"exa": {"enabled": true, "apiKeyFile": "/nonexistent/dir/key"}}),
            json!({}),
        );
        let error = search_web("q", &settings, None).await.unwrap_err();
        assert_eq!(
            error,
            SearchError::Unavailable(vec![SearchFailure {
                provider: "exa".into(),
                reason: "auth_failed".into(),
                cooling_down: false,
            }])
        );
    }

    // ── deterministic routing (CJK + freshness) ────────────────

    #[tokio::test]
    async fn deterministic_chinese_and_freshness_routing_applies_without_remote_classifier() {
        let _lock = test_lock();
        let any = serve(vec![("/search", search_route())]).await;
        let serper = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"organic": [{"title": "S", "link": "https://example.com/s", "snippet": "sn"}]})
                    .to_string(),
            ),
        )])
        .await;
        let settings = web(
            json!({
                "anysearch": provider(&any.origin, None),
                "serper": provider(&serper.origin, None),
            }),
            json!({}),
        );
        let outcome = search_with_options(
            "大模型 压缩",
            &[],
            &[],
            8,
            Some(Freshness::Week),
            &settings,
            None,
            &AbortController::default(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.freshness, Some("week"));
        let any_body: Value = serde_json::from_str(&any.seen()[0].body).unwrap();
        assert_eq!(any_body["zone"], "cn");
        let serper_body: Value = serde_json::from_str(&serper.seen()[0].body).unwrap();
        assert_eq!(serper_body["hl"], "zh-cn");
        assert_eq!(serper_body["tbs"], "qdr:w");
    }

    // ── budgets ────────────────────────────────────────────────

    #[tokio::test]
    async fn a_spent_provider_is_skipped_and_rendered_as_budget_exhausted() {
        let _lock = test_lock();
        let spent = serve(vec![("/search", search_route())]).await;
        let other = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"results":[{"title":"B","url":"https://other.example/b","content":"s"}]})
                    .to_string(),
            ),
        )])
        .await;
        let settings = web(
            json!({
                "exa": provider(&spent.origin, Some(1)),
                "tavily": provider(&other.origin, None),
            }),
            json!({}),
        );
        let first = search_web("q", &settings, None).await.unwrap();
        assert!(first.failures.is_empty());
        let second = search_web("q", &settings, None).await.unwrap();
        assert_eq!(spent.hits("/search"), 1);
        assert_eq!(
            second.failures,
            vec![SearchFailure {
                provider: "exa".into(),
                reason: "budget_exhausted".into(),
                cooling_down: false,
            }]
        );
        assert!(render_outcome(&second).contains("exa budget exhausted"));
    }

    #[tokio::test]
    async fn the_session_search_cap_stops_requests_with_a_named_error() {
        let _lock = test_lock();
        let server = serve(vec![("/search", search_route())]).await;
        let settings = web(
            json!({"exa": provider(&server.origin, None)}),
            json!({"search": {"maxPerSession": 1}}),
        );
        assert!(search_web("q", &settings, None).await.is_ok());
        let error = search_web("q", &settings, None).await.unwrap_err();
        assert!(matches!(&error, SearchError::Budget(message)
            if message == "budget_exhausted: web search limit (1 per session) reached"));
        assert_eq!(server.hits("/search"), 1);
    }

    // ── filters and caps ───────────────────────────────────────

    #[tokio::test]
    async fn domain_filters_and_the_domain_cap_apply_after_fusion() {
        let _lock = test_lock();
        let results = vec![
            json!({"title":"A","url":"https://docs.example.com/a","content":"s"}),
            json!({"title":"B","url":"https://docs.example.com/b","content":"s"}),
            json!({"title":"C","url":"https://docs.example.com/c","content":"s"}),
            json!({"title":"D","url":"https://blog.example.com/d","content":"s"}),
            json!({"title":"E","url":"https://blocked.example/e","content":"s"}),
        ];
        let server = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"results": results}).to_string(),
            ),
        )])
        .await;
        let settings = web(
            json!({"exa": provider(&server.origin, None)}),
            json!({"search": {"domainCap": 2}}),
        );
        let outcome = search_with_options(
            "q",
            &[],
            &["blocked.example".to_string()],
            10,
            None,
            &settings,
            None,
            &AbortController::default(),
        )
        .await
        .unwrap();
        let urls = outcome
            .hits
            .iter()
            .map(|hit| hit.url.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            urls,
            [
                "https://docs.example.com/a",
                "https://docs.example.com/b",
                "https://blog.example.com/d"
            ]
        );
        let outcome = search_with_options(
            "q",
            &["blog.example.com".to_string()],
            &[],
            10,
            None,
            &settings,
            None,
            &AbortController::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome
                .hits
                .iter()
                .map(|hit| hit.url.as_str())
                .collect::<Vec<_>>(),
            ["https://blog.example.com/d"]
        );
    }

    // ── rerank ─────────────────────────────────────────────────

    #[tokio::test]
    async fn rerank_scores_set_the_final_order_and_ties_use_the_url() {
        let _lock = test_lock();
        let server = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"results":[
                    {"title":"A","url":"https://example.com/a","content":"alpha"},
                    {"title":"B","url":"https://example.com/b","content":"beta"}
                ]})
                .to_string(),
            ),
        )])
        .await;
        let rerank = serve(vec![(
            "/score",
            Route::new(
                200,
                "application/json",
                json!({"data":[{"score":0.1},{"score":0.9}]}).to_string(),
            ),
        )])
        .await;
        let settings = web(
            json!({"exa": provider(&server.origin, None)}),
            json!({"search": {"rerank": {"enabled": true}}}),
        );
        let client = rerank_client(&rerank.origin, fresh_health());
        let outcome = search_web("q", &settings, Some(&client)).await.unwrap();
        assert!(outcome.reranked);
        assert_eq!(
            outcome
                .hits
                .iter()
                .map(|hit| hit.url.as_str())
                .collect::<Vec<_>>(),
            ["https://example.com/b", "https://example.com/a"]
        );
    }

    #[tokio::test]
    async fn rerank_failure_keeps_the_rrf_order_and_the_service_goes_down() {
        let _lock = test_lock();
        let server = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"results":[
                    {"title":"A","url":"https://example.com/a","content":"alpha"},
                    {"title":"B","url":"https://example.com/b","content":"beta"}
                ]})
                .to_string(),
            ),
        )])
        .await;
        let rerank = serve(vec![("/score", Route::new(500, "application/json", "{}"))]).await;
        let settings = web(
            json!({"exa": provider(&server.origin, None)}),
            json!({"search": {"rerank": {"enabled": true, "timeoutMs": 500}}}),
        );
        let health = fresh_health();
        let client = rerank_client(&rerank.origin, std::sync::Arc::clone(&health));
        let outcome = search_web("q", &settings, Some(&client)).await.unwrap();
        assert!(!outcome.reranked);
        assert!(outcome.failures.is_empty());
        assert_eq!(
            outcome
                .hits
                .iter()
                .map(|hit| hit.url.as_str())
                .collect::<Vec<_>>(),
            ["https://example.com/a", "https://example.com/b"]
        );
        assert!(health.is_down());
        let outcome = search_web("q", &settings, Some(&client)).await.unwrap();
        assert!(!outcome.reranked);
        assert_eq!(rerank.hits("/score"), 1);
    }

    // ── pure helpers: URL canonicalization & weighted RRF ──────

    #[test]
    fn url_normalization_canonicalizes_scheme_www_tracking_trailing_slash_and_github_raw() {
        assert_eq!(
            normalize_url("HTTPS://Example.com#part").as_deref(),
            Some("https://example.com/")
        );
        assert_eq!(
            normalize_url(
                "http://www.docs.rs/tokio/latest/tokio/?utm_source=x&fbclid=1&q=select#m"
            )
            .as_deref(),
            Some("https://docs.rs/tokio/latest/tokio?q=select")
        );
        assert_eq!(
            normalize_url(
                "https://raw.githubusercontent.com/tokio-rs/tokio/refs/heads/master/README.md"
            )
            .as_deref(),
            Some("https://github.com/tokio-rs/tokio/blob/master/README.md")
        );
        assert_eq!(
            normalize_url("https://raw.githubusercontent.com/tokio-rs/tokio/master/README.md")
                .as_deref(),
            Some("https://github.com/tokio-rs/tokio/blob/master/README.md")
        );
        assert!(normalize_url("file:///tmp/a").is_none());
    }

    #[test]
    fn rrf_merges_sources_boosts_official_docs_and_demotes_foreign_wiki_and_farms() {
        let hits = merge_rrf(
            "tokio select",
            vec![
                (
                    "tavily".to_string(),
                    Hit {
                        title: "Tokio – Wikipedia".to_string(),
                        url: "https://de.wikipedia.org/wiki/Tokio".to_string(),
                        snippet: "German city article".to_string(),
                        published_at: None,
                        provider_rank: 1,
                    },
                ),
                (
                    "firecrawl".to_string(),
                    Hit {
                        title: "tokio select tutorial".to_string(),
                        url: "https://blog.csdn.net/foo/article/123".to_string(),
                        snippet: "scraper article".to_string(),
                        published_at: None,
                        provider_rank: 1,
                    },
                ),
                (
                    "exa".to_string(),
                    Hit {
                        title: "select! in tokio - Rust".to_string(),
                        url: "https://docs.rs/tokio/latest/tokio/macro.select.html".to_string(),
                        snippet: "official docs".to_string(),
                        published_at: None,
                        provider_rank: 1,
                    },
                ),
            ],
            30.0,
        );
        assert_eq!(
            hits[0].url,
            "https://docs.rs/tokio/latest/tokio/macro.select.html"
        );
        assert_eq!(hits[2].url, "https://blog.csdn.net/foo/article/123");
    }

    #[test]
    fn domain_cap_is_deterministic() {
        let hits = (0..4)
            .map(|index| SearchHit {
                title: index.to_string(),
                url: format!("https://same.example/{index}"),
                snippet: String::new(),
                published_at: None,
                providers: vec!["x".to_string()],
                provider_count: 1,
                rrf_rank: index,
            })
            .collect();
        assert_eq!(cap_domains(hits, 2, 8).len(), 2);
    }

    // ── Commercial Provider Health ─────────────────────────────

    #[tokio::test]
    async fn acceptance_1_soft_failure_timeout_enters_down_on_consecutive_two_and_resets_on_success()
     {
        let _lock = test_lock();
        let timeout_server =
            serve(vec![("/search", Route::new(500, "application/json", "{}"))]).await;
        let settings = web(
            json!({"exa": provider(&timeout_server.origin, None)}),
            json!({}),
        );

        let err1 = search_web("q", &settings, None).await.unwrap_err();
        assert!(matches!(err1, SearchError::Unavailable(_)));
        assert_eq!(timeout_server.hits("/search"), 1);
        assert!(!provider_health::is_soft_cooling_down_at(
            "exa",
            Capability::Search,
            Instant::now()
        ));

        let err2 = search_web("q", &settings, None).await.unwrap_err();
        assert!(matches!(err2, SearchError::Unavailable(_)));
        assert_eq!(timeout_server.hits("/search"), 2);
        assert!(provider_health::is_soft_cooling_down_at(
            "exa",
            Capability::Search,
            Instant::now()
        ));

        let err3 = search_web("q", &settings, None).await.unwrap_err();
        assert_eq!(timeout_server.hits("/search"), 2);
        match err3 {
            SearchError::Unavailable(failures) => {
                assert_eq!(failures.len(), 1);
                assert_eq!(failures[0].provider, "exa");
                assert_eq!(failures[0].reason, "http_500");
                assert!(failures[0].cooling_down);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        provider_health::reset();
        let fail_server = serve(vec![("/search", Route::new(500, "application/json", "{}"))]).await;
        let success_server = serve(vec![("/search", search_route())]).await;
        let fail_settings = web(
            json!({"exa": provider(&fail_server.origin, None)}),
            json!({}),
        );
        let success_settings = web(
            json!({"exa": provider(&success_server.origin, None)}),
            json!({}),
        );

        let _ = search_web("q", &fail_settings, None).await;
        assert_eq!(
            provider_health::shared().soft_streak("exa", Capability::Search),
            1
        );
        let _ = search_web("q", &success_settings, None).await;
        assert_eq!(
            provider_health::shared().soft_streak("exa", Capability::Search),
            0
        );
        let _ = search_web("q", &fail_settings, None).await;
        assert_eq!(
            provider_health::shared().soft_streak("exa", Capability::Search),
            1
        );
    }

    #[tokio::test]
    async fn acceptance_2_rate_limit_enters_down_on_first_failure() {
        let _lock = test_lock();
        let server = serve(vec![("/search", Route::new(429, "application/json", "{}"))]).await;
        let settings = web(json!({"brave": provider(&server.origin, None)}), json!({}));

        let _ = search_web("q", &settings, None).await;
        assert_eq!(server.hits("/search"), 1);
        assert!(provider_health::is_soft_cooling_down_at(
            "brave",
            Capability::Search,
            Instant::now()
        ));

        let err = search_web("q", &settings, None).await.unwrap_err();
        assert_eq!(server.hits("/search"), 1);
        match err {
            SearchError::Unavailable(failures) => {
                assert_eq!(failures[0].provider, "brave");
                assert_eq!(failures[0].reason, "rate_limited");
                assert!(failures[0].cooling_down);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn acceptance_3_quota_exhausted_enters_down_immediately_and_renders_suffix() {
        let _lock = test_lock();
        let server = serve(vec![("/search", Route::new(432, "application/json", "{}"))]).await;
        let settings = web(json!({"tavily": provider(&server.origin, None)}), json!({}));

        let _ = search_web("q", &settings, None).await;
        assert_eq!(server.hits("/search"), 1);
        assert!(provider_health::is_hard_cooling_down_at(
            "tavily",
            Capability::Search,
            Instant::now()
        ));

        let err = search_web("q", &settings, None).await.unwrap_err();
        assert_eq!(server.hits("/search"), 1);
        assert_eq!(
            err.to_string(),
            "unavailable: tavily quota_exhausted (cooling down)"
        );
    }

    #[tokio::test]
    async fn acceptance_6_outer_timeout_records_failure_at_call_site() {
        let _lock = test_lock();
        let mut delayed_route = Route::new(200, "application/json", "{}");
        delayed_route.delay = Duration::from_millis(500);
        let server = serve(vec![("/search", delayed_route)]).await;
        let settings = web(
            json!({"exa": provider(&server.origin, None)}),
            json!({"search": {"perProviderDeadlineMs": 50, "deadlineMs": 500}}),
        );

        let err = search_web("q", &settings, None).await.unwrap_err();
        assert!(matches!(err, SearchError::Unavailable(_)));
        assert_eq!(
            provider_health::shared().soft_streak("exa", Capability::Search),
            1
        );
    }

    #[tokio::test]
    async fn acceptance_8_subset_configured_in_soft_down_releases_one_and_hard_down_skips_all() {
        let _lock = test_lock();

        // Configure only 3 providers (not all 10!) and put all 3 into soft Down:
        // subset soft-down detection must still release one to probe.
        let now = Instant::now();
        for name in ["anysearch", "exa", "parallel"] {
            provider_health::record_failure_at(
                name,
                Capability::Search,
                &ProviderError::RateLimited,
                now,
            );
        }
        let commercial_server = serve(vec![("/search", search_route())]).await;
        let settings = web(
            json!({
                "anysearch": provider(&commercial_server.origin, None),
                "exa": provider(&commercial_server.origin, None),
                "parallel": provider(&commercial_server.origin, None),
            }),
            json!({}),
        );

        let outcome = search_web("q", &settings, None).await.unwrap();
        assert_eq!(
            outcome.providers_used.len(),
            1,
            "exactly one configured soft-down provider is released"
        );

        // Put all 3 into HARD Down: none may be released.
        provider_health::reset();
        let now = Instant::now();
        for name in ["anysearch", "exa", "parallel"] {
            provider_health::record_failure_at(
                name,
                Capability::Search,
                &ProviderError::QuotaExhausted,
                now,
            );
        }
        let err = search_web("q", &settings, None).await.unwrap_err();
        assert!(matches!(err, SearchError::Unavailable(ref f) if f.len() == 3));
        assert_eq!(commercial_server.hits("/search"), 1);
    }

    #[tokio::test]
    async fn acceptance_10_skipped_calls_do_not_consume_budget_but_failed_calls_do() {
        let _lock = test_lock();
        let server = serve(vec![("/search", Route::new(500, "application/json", "{}"))]).await;
        let settings = web(json!({"exa": provider(&server.origin, Some(5))}), json!({}));

        provider_health::record_failure_at(
            "exa",
            Capability::Search,
            &ProviderError::RateLimited,
            Instant::now(),
        );
        let _ = search_web("q", &settings, None).await;
        assert_eq!(budget::snapshot().3.get("exa").copied().unwrap_or(0), 0);

        provider_health::reset();
        let _ = search_web("q", &settings, None).await;
        assert_eq!(budget::snapshot().3.get("exa").copied().unwrap_or(0), 1);
    }

    #[tokio::test]
    async fn acceptance_7_key_change_clears_cooldown_immediately() {
        let _lock = test_lock();
        let server = serve(vec![("/search", search_route())]).await;
        let dir = crate::test_env::scratch_root()
            .join(format!("riff-health-key-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("key");
        std::fs::write(&key_path, "first-key\n").unwrap();

        let mut provider_json = provider(&server.origin, None);
        provider_json["apiKeyFile"] = json!(key_path.to_string_lossy());
        let settings = web(json!({"exa": provider_json}), json!({}));

        provider_health::record_failure_at(
            "exa",
            Capability::Search,
            &ProviderError::QuotaExhausted,
            Instant::now(),
        );
        let _ = search_web("q", &settings, None).await;
        assert_eq!(server.hits("/search"), 0);

        std::fs::write(&key_path, "second-key\n").unwrap();
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert_eq!(outcome.providers_used, ["exa"]);
        assert_eq!(server.hits("/search"), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clear_resets_provider_health_cooldowns() {
        let _lock = test_lock();
        let server = serve(vec![("/search", search_route())]).await;
        let settings = web(json!({"exa": provider(&server.origin, None)}), json!({}));

        provider_health::record_failure_at(
            "exa",
            Capability::Search,
            &ProviderError::QuotaExhausted,
            Instant::now(),
        );
        crate::web::reset_session();
        let outcome = search_web("q", &settings, None).await.unwrap();
        assert_eq!(outcome.providers_used, ["exa"]);
    }
}
