//! Provider contract tests against a local mock.
//!
//! Nothing here touches a real provider or a real key.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDate;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::client::{Call, fetch_call, search_call};
use super::*;
use crate::web::test_support::key_file;

// ════════════════════════════════════════════════════════════
// Mock server
// ════════════════════════════════════════════════════════════

#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, &'static str)>,
    pub body: String,
    pub delay: Duration,
}

impl Reply {
    pub fn ok(body: Value) -> Self {
        Self::status(200, body.to_string())
    }

    pub fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    #[allow(dead_code)]
    pub fn header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    #[allow(dead_code)]
    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

pub(crate) struct Mock {
    pub url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Mock {
    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    pub fn only_request(&self) -> Recorded {
        let requests = self.requests();
        assert_eq!(requests.len(), 1, "expected exactly one request");
        requests.into_iter().next().unwrap()
    }
}

pub(crate) async fn mock(replies: Vec<Reply>) -> Mock {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let replies = Arc::new(replies);
    tokio::spawn(async move {
        let mut served = 0usize;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let log = Arc::clone(&log);
            let reply_index = served.min(replies.len() - 1);
            served += 1;
            let replies = Arc::clone(&replies);
            tokio::spawn(async move {
                let Some(recorded) = read_request(&mut stream).await else {
                    return;
                };
                log.lock().unwrap().push(recorded);
                let reply = &replies[reply_index];
                tokio::time::sleep(reply.delay).await;
                let mut head = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(reply.body.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Mock { url, requests }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 4096];
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect::<Vec<_>>();
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() - header_end < length {
        let mut chunk = [0u8; 4096];
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
    Some(Recorded {
        method,
        target,
        headers,
        body: String::from_utf8_lossy(&buffer[header_end..]).to_string(),
    })
}

fn request(query: &str, max_results: usize) -> SearchRequest {
    SearchRequest::new(query, max_results, Vec::new(), Vec::new(), None)
}

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, 29).unwrap()
}

fn post_body(call: Call) -> (String, Value) {
    match call {
        Call::Post { url, body, .. } => (url.to_string(), body),
        Call::Get { url, .. } => panic!("expected POST, got GET {url}"),
    }
}

fn get_url(call: Call) -> reqwest::Url {
    match call {
        Call::Get { url, .. } => url,
        Call::Post { url, .. } => panic!("expected GET, got POST {url}"),
    }
}

fn query_pairs(url: &reqwest::Url) -> Vec<(String, String)> {
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

#[test]
fn search_bodies_cap_the_count_per_provider() {
    let wanted = request("rust reqwest", 500);
    let cases = [
        (ProviderKind::AnySearch, "/search", 10),
        (ProviderKind::DeepSeek, "/search", 50),
        (ProviderKind::Exa, "/search", 100),
        (ProviderKind::Firecrawl, "/search", 100),
        (ProviderKind::Parallel, "/search", 20),
        (ProviderKind::Serper, "/search", 20),
        (ProviderKind::Tavily, "/search", 20),
    ];
    for (kind, suffix, cap) in cases {
        let (url, body) =
            post_body(search_call(kind, "https://api.test/v1/", &wanted, today()).unwrap());
        assert_eq!(url, format!("https://api.test/v1{suffix}"), "{kind:?}");
        let actual = match kind {
            ProviderKind::AnySearch | ProviderKind::Tavily => body["max_results"].as_u64(),
            ProviderKind::DeepSeek => body["count"].as_u64(),
            ProviderKind::Exa => body["numResults"].as_u64(),
            ProviderKind::Firecrawl => body["limit"].as_u64(),
            ProviderKind::Parallel => body["advanced_settings"]["max_results"].as_u64(),
            ProviderKind::Serper => body["num"].as_u64(),
            _ => unreachable!(),
        };
        assert_eq!(actual, Some(cap), "{kind:?}");
    }

    let brave_url =
        get_url(search_call(ProviderKind::Brave, "https://api.test", &wanted, today()).unwrap());
    assert_eq!(param(&query_pairs(&brave_url), "count"), Some("20"));

    // TinyFish default URL hits root `https://api.search.tinyfish.ai?query=...`
    let tiny_default = get_url(
        search_call(
            ProviderKind::TinyFish,
            ProviderKind::TinyFish.default_base_url(),
            &wanted,
            today(),
        )
        .unwrap(),
    );
    assert_eq!(tiny_default.path(), "/");
    assert_eq!(
        param(&query_pairs(&tiny_default), "query"),
        Some("rust reqwest")
    );
}

#[test]
fn deterministic_cjk_and_freshness_populate_provider_parameters() {
    let chinese = request("微信小程序 Skyline 兼容性", 10);
    assert!(chinese.is_chinese);
    let (_, any) = post_body(
        search_call(ProviderKind::AnySearch, "https://a.test", &chinese, today()).unwrap(),
    );
    assert_eq!(any["zone"], "cn");
    let (_, serper) =
        post_body(search_call(ProviderKind::Serper, "https://s.test", &chinese, today()).unwrap());
    assert_eq!(serper["hl"], "zh-cn");

    let recent = SearchRequest::new(
        "rust release",
        10,
        Vec::new(),
        Vec::new(),
        Some(Freshness::Month),
    );
    let brave = query_pairs(&get_url(
        search_call(ProviderKind::Brave, "https://b.test", &recent, today()).unwrap(),
    ));
    assert_eq!(param(&brave, "freshness"), Some("pm"));
    let (_, exa) =
        post_body(search_call(ProviderKind::Exa, "https://e.test", &recent, today()).unwrap());
    assert_eq!(exa["startPublishedDate"], "2026-09-28T00:00:00.000Z");
    assert_eq!(exa["contents"]["highlights"]["maxCharacters"], 500);
    let (_, tavily) =
        post_body(search_call(ProviderKind::Tavily, "https://t.test", &recent, today()).unwrap());
    assert_eq!(tavily["time_range"], "month");
    let (_, parallel) =
        post_body(search_call(ProviderKind::Parallel, "https://p.test", &recent, today()).unwrap());
    assert_eq!(
        parallel["advanced_settings"]["source_policy"]["after_date"],
        "2026-09-28"
    );
    let (_, serper_recent) =
        post_body(search_call(ProviderKind::Serper, "https://s.test", &recent, today()).unwrap());
    assert_eq!(serper_recent["tbs"], "qdr:m");
    let tiny = query_pairs(&get_url(
        search_call(ProviderKind::TinyFish, "https://tf.test", &recent, today()).unwrap(),
    ));
    assert_eq!(param(&tiny, "after_date"), Some("2026-09-28"));
}

#[test]
fn domain_filters_use_native_fields_or_site_operators() {
    let wanted = SearchRequest::new(
        "docs",
        10,
        vec!["Docs.Rs".to_string(), "doc.rust-lang.org".to_string()],
        vec!["spam.example".to_string(), "bad domain; drop".to_string()],
        None,
    );

    let (_, exa) =
        post_body(search_call(ProviderKind::Exa, "https://e.test", &wanted, today()).unwrap());
    assert_eq!(
        exa["includeDomains"],
        json!(["docs.rs", "doc.rust-lang.org"])
    );
    assert_eq!(exa["excludeDomains"], json!(["spam.example"]));

    let (_, parallel) =
        post_body(search_call(ProviderKind::Parallel, "https://p.test", &wanted, today()).unwrap());
    assert_eq!(
        parallel["advanced_settings"]["source_policy"]["include_domains"],
        json!(["docs.rs", "doc.rust-lang.org"])
    );
    assert_eq!(
        parallel["advanced_settings"]["source_policy"]["exclude_domains"],
        json!(["spam.example"])
    );

    let tiny = query_pairs(&get_url(
        search_call(ProviderKind::TinyFish, "https://tf.test", &wanted, today()).unwrap(),
    ));
    assert_eq!(
        param(&tiny, "include_domains"),
        Some("docs.rs,doc.rust-lang.org")
    );
    assert_eq!(param(&tiny, "exclude_domains"), Some("spam.example"));

    let (_, serper) =
        post_body(search_call(ProviderKind::Serper, "https://s.test", &wanted, today()).unwrap());
    assert_eq!(
        serper["q"],
        "docs (site:docs.rs OR site:doc.rust-lang.org) -site:spam.example"
    );
}

#[test]
fn fetch_bodies_request_live_markdown_pages() {
    let target = "https://doc.rust-lang.org/std/collections/struct.HashMap.html";
    let cases = [
        (ProviderKind::AnySearch, "extract", json!({"url": target})),
        (ProviderKind::Tavily, "extract", json!({"urls": [target]})),
        (ProviderKind::DeepSeek, "fetch", json!({"url": target})),
        (
            ProviderKind::Exa,
            "contents",
            json!({"urls": [target], "text": true, "maxAgeHours": 0}),
        ),
        (
            ProviderKind::Firecrawl,
            "scrape",
            json!({"url": target, "formats": ["markdown"], "maxAge": 0}),
        ),
        (ProviderKind::Jina, "reader", json!({"url": target})),
        (
            ProviderKind::Parallel,
            "extract",
            json!({"urls": [target], "advanced_settings": {"full_content": true}}),
        ),
        (ProviderKind::TinyFish, "fetch", json!({"urls": [target]})),
    ];
    for (kind, path, expected) in cases {
        let (url, body) = post_body(fetch_call(kind, "https://api.test/base/", target).unwrap());
        assert_eq!(url, format!("https://api.test/base/{path}"), "{kind:?}");
        assert_eq!(body, expected, "{kind:?}");
    }
    for kind in [ProviderKind::Brave, ProviderKind::Serper] {
        assert_eq!(
            fetch_call(kind, "https://api.test", target),
            Err(ProviderError::Unsupported)
        );
    }
}

const DEADLINE: Duration = Duration::from_secs(5);

fn hit_envelope(kind: &str) -> Value {
    let item = json!({
        "title": "T",
        "url": "https://example.com/a",
        "link": "https://example.com/a",
        "snippet": "s",
        "description": "s",
        "content": "s",
        "highlights": ["s"],
        "excerpts": ["s"]
    });
    match kind {
        "brave" => json!({"web": {"results": [item]}}),
        "firecrawl" => json!({"data": {"web": [item]}}),
        "jina" => json!({"code": 200, "data": [item]}),
        "serper" => json!({"organic": [item]}),
        _ => json!({"results": [item]}),
    }
}

type ProviderCtor = fn(&str, Option<String>) -> Result<Box<dyn SearchProvider>, ProviderError>;

#[tokio::test]
async fn every_provider_sends_its_auth_header_and_parses_hits() {
    let cases: [(&str, ProviderCtor, &str, &str, &str); 10] = [
        (
            "anysearch",
            |u, k| Ok(Box::new(AnySearchProvider::with_base_url(u, k)?)),
            "authorization",
            "Bearer sekret",
            "POST",
        ),
        (
            "brave",
            |u, k| Ok(Box::new(BraveProvider::with_base_url(u, k)?)),
            "x-subscription-token",
            "sekret",
            "GET",
        ),
        (
            "deepseek",
            |u, k| Ok(Box::new(DeepSeekProvider::with_base_url(u, k)?)),
            "authorization",
            "Bearer sekret",
            "POST",
        ),
        (
            "exa",
            |u, k| Ok(Box::new(ExaProvider::with_base_url(u, k)?)),
            "x-api-key",
            "sekret",
            "POST",
        ),
        (
            "firecrawl",
            |u, k| Ok(Box::new(FirecrawlProvider::with_base_url(u, k)?)),
            "authorization",
            "Bearer sekret",
            "POST",
        ),
        (
            "jina",
            |u, k| Ok(Box::new(JinaProvider::with_base_url(u, k)?)),
            "authorization",
            "Bearer sekret",
            "GET",
        ),
        (
            "parallel",
            |u, k| Ok(Box::new(ParallelProvider::with_base_url(u, k)?)),
            "x-api-key",
            "sekret",
            "POST",
        ),
        (
            "serper",
            |u, k| Ok(Box::new(SerperProvider::with_base_url(u, k)?)),
            "x-api-key",
            "sekret",
            "POST",
        ),
        (
            "tavily",
            |u, k| Ok(Box::new(TavilyProvider::with_base_url(u, k)?)),
            "authorization",
            "Bearer sekret",
            "POST",
        ),
        (
            "tinyfish",
            |u, k| Ok(Box::new(TinyFishProvider::with_base_url(u, k)?)),
            "x-api-key",
            "sekret",
            "GET",
        ),
    ];
    for (name, build, header, expected, method) in cases {
        let server = mock(vec![Reply::ok(hit_envelope(name))]).await;
        let provider = build(&server.url, Some("sekret".to_string())).unwrap();
        assert_eq!(provider.name(), name);
        let hits = provider.search(request("rust", 5), DEADLINE).await.unwrap();
        assert_eq!(hits.len(), 1, "{name}");
        assert_eq!(hits[0].url, "https://example.com/a", "{name}");

        let seen = server.only_request();
        assert_eq!(seen.header(header), Some(expected), "{name}");
        assert!(
            seen.target.starts_with("/search"),
            "{name}: {}",
            seen.target
        );
        assert_eq!(seen.method, method, "{name}");
    }
}

#[tokio::test]
async fn jina_reader_allows_keyless_fetch_while_jina_search_requires_a_key() {
    let fetch_server = mock(vec![Reply::ok(json!({
        "code": 200,
        "data": {"title": "Doc", "url": "https://example.com", "content": "# Markdown body"}
    }))])
    .await;
    let provider = JinaProvider::with_base_url(&fetch_server.url, None).unwrap();
    // Search without key fails immediately without hitting network.
    assert_eq!(
        provider.search(request("secret", 5), DEADLINE).await,
        Err(ProviderError::Auth)
    );
    assert!(fetch_server.requests().is_empty());

    // Fetch without key succeeds via keyless Jina Reader tier.
    let page = provider
        .fetch("https://example.com/?a=1&b=2".to_string(), DEADLINE)
        .await
        .unwrap();
    assert_eq!(page.content, "# Markdown body");
    let seen = fetch_server.only_request();
    assert!(seen.header("authorization").is_none());
    assert_eq!(seen.header("x-retain-images"), Some("none"));
    assert_eq!(seen.json()["url"], "https://example.com/?a=1&b=2");
}

#[test]
fn auto_enables_providers_with_keys_and_skips_unmentioned_keyless_ones() {
    let _lock = crate::test_env::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let temp = crate::test_env::TempHome::new("auto-keys");
    std::fs::create_dir_all(temp.path.join("keys")).unwrap();
    std::fs::write(temp.path.join("keys/exa"), "exa-k\n").unwrap();
    std::fs::write(temp.path.join("keys/tinyfish"), "tf-k\n").unwrap();

    // Even when `web.providers` is completely omitted, keyed providers auto-activate!
    let web: crate::settings::WebSettings = serde_json::from_value(json!({})).unwrap();
    let (search_provs, failures) = configured_providers(&web);
    assert!(failures.is_empty());
    let search_names: Vec<&str> = search_provs.iter().map(|p| p.as_search().name()).collect();
    assert_eq!(search_names, ["exa", "tinyfish"]);

    // Fetch fallback also includes keyless `jina` automatically unless disabled.
    let (fetch_provs, fetch_failures) = configured_fetch_providers(&web);
    assert!(fetch_failures.is_empty());
    let fetch_names: Vec<&str> = fetch_provs.iter().map(|p| p.as_search().name()).collect();
    assert_eq!(fetch_names, ["exa", "jina", "tinyfish"]);

    // Explicit keyless `jina` tuning (e.g. `maxCallsPerSession`) must NOT
    // activate Jina Search without a key, while remaining active for Fetch.
    let tuned_jina: crate::settings::WebSettings = serde_json::from_value(json!({
        "providers": {
            "jina": {"enabled": true, "maxCallsPerSession": 20}
        }
    }))
    .unwrap();
    let (tuned_search, _) = configured_providers(&tuned_jina);
    let tuned_search_names: Vec<&str> = tuned_search.iter().map(|p| p.as_search().name()).collect();
    assert_eq!(tuned_search_names, ["exa", "tinyfish"]);
    let (tuned_fetch, _) = configured_fetch_providers(&tuned_jina);
    let tuned_fetch_names: Vec<&str> = tuned_fetch.iter().map(|p| p.as_search().name()).collect();
    assert_eq!(tuned_fetch_names, ["exa", "jina", "tinyfish"]);
}

#[test]
fn capabilities_match_the_ten_provider_table() {
    let key = key_file();
    let keyed = json!({"apiKeyFile": key});
    let web: crate::settings::WebSettings = serde_json::from_value(json!({"providers": {
        "anysearch": keyed, "brave": keyed, "deepseek": keyed, "exa": keyed,
        "firecrawl": keyed, "jina": keyed, "parallel": keyed, "serper": keyed,
        "tavily": keyed, "tinyfish": keyed,
    }}))
    .unwrap();
    let (providers, failures) = configured_providers(&web);
    assert!(failures.is_empty());
    let capabilities = providers
        .iter()
        .map(|provider| {
            (
                provider.as_search().name(),
                provider.as_search().max_results(),
                provider.as_fetch().is_ok(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        capabilities,
        [
            ("anysearch", 10, true),
            ("brave", 20, false),
            ("deepseek", 50, true),
            ("exa", 100, true),
            ("firecrawl", 100, true),
            ("jina", 10, true),
            ("parallel", 20, true),
            ("serper", 20, false),
            ("tavily", 20, true),
            ("tinyfish", 20, true),
        ]
    );
}
