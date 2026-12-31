//! Provider wire layer: request bodies, auth headers, and deadlines.
//!
//! Request construction is split from sending so each provider's body, URL,
//! and headers can be asserted without opening a socket ([`search_call`], [`fetch_call`]).

use std::time::Duration;

use chrono::{NaiveDate, Utc};
use futures::StreamExt;
use reqwest::{Method, Url};
use serde_json::{Value, json};

use super::{Freshness, ProviderError, ProviderKind, SearchRequest, errors, read_key};
use crate::settings::ResolvedProvider;
use crate::web::provider_health::Capability;

/// Provider responses are JSON search results or one converted page; anything
/// beyond this is not a response we want to buffer.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct ProviderClient {
    kind: ProviderKind,
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

/// One outgoing provider request, before auth headers.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Call {
    Get {
        url: Url,
        headers: Vec<(&'static str, &'static str)>,
    },
    Post {
        url: Url,
        body: Value,
        headers: Vec<(&'static str, &'static str)>,
    },
}

impl Call {
    fn get(url: Url) -> Self {
        Self::Get {
            url,
            headers: Vec::new(),
        }
    }

    fn get_with_headers(url: Url, headers: Vec<(&'static str, &'static str)>) -> Self {
        Self::Get { url, headers }
    }

    fn post(url: Url, body: Value) -> Self {
        Self::Post {
            url,
            body,
            headers: Vec::new(),
        }
    }

    fn post_with_headers(
        url: Url,
        body: Value,
        headers: Vec<(&'static str, &'static str)>,
    ) -> Self {
        Self::Post { url, body, headers }
    }
}

impl ProviderClient {
    pub(super) fn from_resolved(
        kind: ProviderKind,
        resolved: &ResolvedProvider,
    ) -> Result<Self, ProviderError> {
        let base_url = resolved
            .base_url
            .as_deref()
            .or(resolved.url.as_deref())
            .unwrap_or(kind.default_base_url())
            .to_string();
        let api_key = read_key(kind.name(), resolved.api_key_file.as_deref())?;
        Self::new(kind, base_url, api_key)
    }

    pub(super) fn with_base_url(
        kind: ProviderKind,
        base_url: String,
        api_key: Option<String>,
    ) -> Result<Self, ProviderError> {
        Self::new(kind, base_url, api_key)
    }

    pub fn fingerprint(&self) -> String {
        crate::web::provider_health::compute_fingerprint(&self.base_url, self.api_key.as_deref())
    }

    fn new(
        kind: ProviderKind,
        base_url: String,
        api_key: Option<String>,
    ) -> Result<Self, ProviderError> {
        crate::net::install_crypto_provider();
        let parsed = Url::parse(&base_url).map_err(|_| ProviderError::Invalid)?;
        let env = crate::net::ProcessEnv;
        let builder = if is_loopback(&parsed) {
            crate::net::direct_client_builder(&env)
        } else {
            crate::net::api_client_builder(&env)
        }
        .map_err(|_| ProviderError::Network)?;
        let http = builder.build().map_err(|_| ProviderError::Network)?;
        Ok(Self {
            kind,
            base_url,
            api_key,
            http,
        })
    }

    pub async fn search(
        &self,
        request: &SearchRequest,
        deadline: Duration,
    ) -> Result<Value, ProviderError> {
        let call = search_call(self.kind, &self.base_url, request, Utc::now().date_naive())?;
        self.send(call, deadline, Capability::Search).await
    }

    pub async fn fetch(&self, url: &str, deadline: Duration) -> Result<Value, ProviderError> {
        let call = fetch_call(self.kind, &self.base_url, url)?;
        self.send(call, deadline, Capability::Fetch).await
    }

    async fn send(
        &self,
        call: Call,
        deadline: Duration,
        capability: Capability,
    ) -> Result<Value, ProviderError> {
        // Never leak a query or URL to an endpoint that requires a key when no
        // key is loaded. Only Jina Reader (`r.jina.ai`, fetch) explicitly serves
        // anonymous callers on its free keyless tier.
        let needs_key = match capability {
            Capability::Search => self.kind.requires_search_key(),
            Capability::Fetch => self.kind.requires_fetch_key(),
        };
        if needs_key && self.api_key.is_none() {
            return Err(ProviderError::Auth);
        }
        let (mut request, extra_headers) = match call {
            Call::Get { url, headers } => (self.http.request(Method::GET, url), headers),
            Call::Post { url, body, headers } => {
                (self.http.request(Method::POST, url).json(&body), headers)
            }
        };
        request = request.header(reqwest::header::ACCEPT, "application/json");
        for (name, value) in extra_headers {
            request = request.header(name, value);
        }
        if let Some(key) = self.api_key.as_deref() {
            request = match self.kind {
                ProviderKind::Brave => request.header("X-Subscription-Token", key),
                ProviderKind::Exa | ProviderKind::Parallel => request.header("x-api-key", key),
                ProviderKind::Serper => request.header("X-API-KEY", key),
                ProviderKind::TinyFish => request.header("X-API-Key", key),
                ProviderKind::AnySearch
                | ProviderKind::DeepSeek
                | ProviderKind::Firecrawl
                | ProviderKind::Jina
                | ProviderKind::Tavily => request.bearer_auth(key),
            };
        }
        tokio::time::timeout(deadline, self.exchange(request, capability))
            .await
            .map_err(|_| ProviderError::Timeout)?
    }

    async fn exchange(
        &self,
        request: reqwest::RequestBuilder,
        capability: Capability,
    ) -> Result<Value, ProviderError> {
        let response = request.send().await.map_err(transport_error)?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = read_capped(response).await?;
        if !status.is_success() {
            errors::log_failure(self.kind, status.as_u16(), &body, self.api_key.as_deref());
            if capability == Capability::Fetch && status.as_u16() == 403 {
                return Err(ProviderError::Http(403));
            }
            return Err(errors::classify(
                self.kind,
                status.as_u16(),
                &headers,
                &body,
            ));
        }
        if self.kind == ProviderKind::Brave && errors::brave_monthly_exhausted(&headers) {
            return Err(ProviderError::QuotaExhausted);
        }
        serde_json::from_slice(&body).map_err(|_| ProviderError::Invalid)
    }
}

fn transport_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Network
    }
}

async fn read_capped(response: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(ProviderError::Invalid);
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(transport_error)?;
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(ProviderError::Invalid);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn endpoint(base: &str, path: &str) -> Result<Url, ProviderError> {
    let base = base.trim_end_matches('/');
    if path.is_empty() {
        Url::parse(base).map_err(|_| ProviderError::Invalid)
    } else {
        Url::parse(&format!("{base}/{path}")).map_err(|_| ProviderError::Invalid)
    }
}

fn after_date_iso(today: NaiveDate, freshness: Freshness) -> String {
    (today - chrono::Duration::days(freshness.days()))
        .format("%Y-%m-%d")
        .to_string()
}

// ════════════════════════════════════════════════════════════
// Search requests
// ════════════════════════════════════════════════════════════

pub(super) fn search_call(
    kind: ProviderKind,
    base_url: &str,
    request: &SearchRequest,
    today: NaiveDate,
) -> Result<Call, ProviderError> {
    let count = request.max_results.clamp(1, kind.max_results());
    let allowed = clean_domains(&request.allowed_domains);
    let blocked = clean_domains(&request.blocked_domains);

    Ok(match kind {
        ProviderKind::AnySearch => {
            let mut body = json!({"query": request.query, "max_results": count});
            if request.is_chinese {
                body["zone"] = json!("cn");
            }
            Call::post(endpoint(base_url, "search")?, body)
        }
        ProviderKind::Brave => {
            let mut url = endpoint(base_url, "search")?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs
                    .append_pair("q", &with_site_operators(&request.query, request))
                    .append_pair("count", &count.to_string())
                    .append_pair("extra_snippets", "true");
                if let Some(freshness) = request.freshness {
                    let code = match freshness {
                        Freshness::Day => "pd",
                        Freshness::Week => "pw",
                        Freshness::Month => "pm",
                        Freshness::Year => "py",
                    };
                    pairs.append_pair("freshness", code);
                }
                if request.is_chinese {
                    pairs.append_pair("search_lang", "zh-hans");
                }
            }
            Call::get(url)
        }
        ProviderKind::DeepSeek => {
            let mut query = with_site_operators(&request.query, request);
            if let Some(freshness) = request.freshness {
                query.push_str(&format!(" after:{}", after_date_iso(today, freshness)));
            }
            Call::post(
                endpoint(base_url, "search")?,
                json!({"query": query, "count": count}),
            )
        }
        ProviderKind::Exa => {
            let mut body = json!({
                "query": request.query,
                "numResults": count,
                "type": "auto",
                "contents": {"highlights": {"maxCharacters": 500}},
            });
            if !allowed.is_empty() {
                body["includeDomains"] = json!(allowed);
            }
            if !blocked.is_empty() {
                body["excludeDomains"] = json!(blocked);
            }
            if let Some(freshness) = request.freshness {
                body["startPublishedDate"] = json!(format!(
                    "{}T00:00:00.000Z",
                    after_date_iso(today, freshness)
                ));
            }
            Call::post(endpoint(base_url, "search")?, body)
        }
        ProviderKind::Firecrawl => Call::post(
            endpoint(base_url, "search")?,
            json!({"query": with_site_operators(&request.query, request), "limit": count}),
        ),
        ProviderKind::Jina => {
            let trimmed = base_url.trim_end_matches('/');
            let mut url = if trimmed == ProviderKind::Jina.default_base_url() {
                Url::parse("https://s.jina.ai/").map_err(|_| ProviderError::Invalid)?
            } else {
                endpoint(base_url, "search")?
            };
            url.query_pairs_mut()
                .append_pair("q", &with_site_operators(&request.query, request));
            Call::get_with_headers(url, vec![("X-Respond-With", "no-content")])
        }
        ProviderKind::Parallel => {
            // Parallel V1 GA `/v1/search` (`docs.parallel.ai/search/search-migration-guide`).
            let mut advanced = json!({
                "max_results": count,
            });
            let mut source_policy = serde_json::Map::new();
            if !allowed.is_empty() {
                source_policy.insert("include_domains".into(), json!(allowed));
            }
            if !blocked.is_empty() {
                source_policy.insert("exclude_domains".into(), json!(blocked));
            }
            if let Some(freshness) = request.freshness {
                source_policy.insert("after_date".into(), json!(after_date_iso(today, freshness)));
            }
            if !source_policy.is_empty() {
                advanced["source_policy"] = Value::Object(source_policy);
            }
            let body = json!({
                "objective": format!(
                    "Find official documentation and primary authoritative sources answering: {}",
                    request.query
                ),
                "search_queries": [request.query],
                "mode": "fast",
                "advanced_settings": advanced,
            });
            Call::post(endpoint(base_url, "search")?, body)
        }
        ProviderKind::Serper => {
            let mut body = json!({
                "q": with_site_operators(&request.query, request),
                "num": count,
            });
            if request.is_chinese {
                body["hl"] = json!("zh-cn");
            }
            if let Some(freshness) = request.freshness {
                let tbs = match freshness {
                    Freshness::Day => "qdr:d",
                    Freshness::Week => "qdr:w",
                    Freshness::Month => "qdr:m",
                    Freshness::Year => "qdr:y",
                };
                body["tbs"] = json!(tbs);
            }
            Call::post(endpoint(base_url, "search")?, body)
        }
        ProviderKind::Tavily => {
            let mut body = json!({
                "query": request.query,
                "max_results": count,
                "include_answer": false,
                "include_raw_content": false,
            });
            if !allowed.is_empty() {
                body["include_domains"] = json!(allowed);
            }
            if !blocked.is_empty() {
                body["exclude_domains"] = json!(blocked);
            }
            if let Some(freshness) = request.freshness {
                body["time_range"] = json!(freshness.as_str());
            }
            Call::post(endpoint(base_url, "search")?, body)
        }
        ProviderKind::TinyFish => {
            let trimmed = base_url.trim_end_matches('/');
            let mut url = if trimmed == ProviderKind::TinyFish.default_base_url() {
                Url::parse("https://api.search.tinyfish.ai").map_err(|_| ProviderError::Invalid)?
            } else {
                endpoint(base_url, "search")?
            };
            {
                let mut pairs = url.query_pairs_mut();
                pairs
                    .append_pair("query", &request.query)
                    .append_pair("purpose", "Find official documentation or primary source");
                if !allowed.is_empty() {
                    pairs.append_pair("include_domains", &allowed.join(","));
                }
                if !blocked.is_empty() {
                    pairs.append_pair("exclude_domains", &blocked.join(","));
                }
                if request.is_chinese {
                    pairs.append_pair("language", "zh");
                }
                if let Some(freshness) = request.freshness {
                    pairs.append_pair("after_date", &after_date_iso(today, freshness));
                }
            }
            Call::get(url)
        }
    })
}

/// Domains for provider-side filters. Only plain host characters survive, so a
/// model-supplied domain cannot smuggle query operators.
fn clean_domains(domains: &[String]) -> Vec<String> {
    domains
        .iter()
        .map(|domain| domain.trim().trim_matches('.').to_ascii_lowercase())
        .filter(|domain| {
            !domain.is_empty()
                && domain
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
        .collect()
}

/// `site:` / `-site:` operators for providers without a structured filter field.
fn with_site_operators(query: &str, request: &SearchRequest) -> String {
    let allowed = clean_domains(&request.allowed_domains);
    let blocked = clean_domains(&request.blocked_domains);
    let mut result = query.to_string();
    match allowed.as_slice() {
        [] => {}
        [only] => result.push_str(&format!(" site:{only}")),
        many => result.push_str(&format!(
            " ({})",
            many.iter()
                .map(|domain| format!("site:{domain}"))
                .collect::<Vec<_>>()
                .join(" OR ")
        )),
    }
    for domain in blocked {
        result.push_str(&format!(" -site:{domain}"));
    }
    result
}

// ════════════════════════════════════════════════════════════
// Fetch requests
// ════════════════════════════════════════════════════════════

pub(super) fn fetch_call(
    kind: ProviderKind,
    base_url: &str,
    target: &str,
) -> Result<Call, ProviderError> {
    let trimmed = base_url.trim_end_matches('/');
    match kind {
        ProviderKind::AnySearch => Ok(Call::post(
            endpoint(base_url, "extract")?,
            json!({"url": target}),
        )),
        ProviderKind::Tavily => Ok(Call::post(
            endpoint(base_url, "extract")?,
            json!({"urls": [target]}),
        )),
        ProviderKind::DeepSeek => Ok(Call::post(
            endpoint(base_url, "fetch")?,
            json!({"url": target}),
        )),
        ProviderKind::Exa => Ok(Call::post(
            endpoint(base_url, "contents")?,
            json!({"urls": [target], "text": true, "maxAgeHours": 0}),
        )),
        ProviderKind::Firecrawl => Ok(Call::post(
            endpoint(base_url, "scrape")?,
            json!({"url": target, "formats": ["markdown"], "maxAge": 0}),
        )),
        ProviderKind::Jina => {
            // POST JSON avoids URL-in-path query-string corruption (`?a=1&b=2`).
            let url = if trimmed == ProviderKind::Jina.default_base_url() {
                Url::parse("https://r.jina.ai/").map_err(|_| ProviderError::Invalid)?
            } else {
                endpoint(base_url, "reader")?
            };
            Ok(Call::post_with_headers(
                url,
                json!({"url": target}),
                vec![("X-Retain-Images", "none")],
            ))
        }
        ProviderKind::Parallel => Ok(Call::post(
            endpoint(base_url, "extract")?,
            json!({
                "urls": [target],
                "advanced_settings": {
                    "full_content": true,
                }
            }),
        )),
        ProviderKind::TinyFish => {
            let url = if trimmed == ProviderKind::TinyFish.default_base_url() {
                Url::parse("https://api.fetch.tinyfish.ai").map_err(|_| ProviderError::Invalid)?
            } else {
                endpoint(base_url, "fetch")?
            };
            Ok(Call::post(url, json!({"urls": [target]})))
        }
        ProviderKind::Brave | ProviderKind::Serper => Err(ProviderError::Unsupported),
    }
}
