//! Response parsing for all ten providers.
//!
//! Every provider has its own envelope and snippet field; this module is the
//! only place that knows them. Snippets are capped at 500 chars here (the
//! rerank input size); the tool renders the first 300.

use serde_json::Value;

use super::{Hit, ProviderError, ProviderKind, ProviderPage};

const SNIPPET_CHARS: usize = 500;

pub(super) fn parse_hits(kind: ProviderKind, value: &Value) -> Result<Vec<Hit>, ProviderError> {
    let Some(items) = result_items(kind, value) else {
        if is_known_empty_envelope(kind, value) {
            return Ok(Vec::new());
        }
        return Err(ProviderError::Invalid);
    };
    let mut hits = Vec::new();
    for item in items {
        let Some(url) = item_url(kind, item).filter(|url| !url.is_empty()) else {
            continue;
        };
        let raw_title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str);
        let title = sanitize_title(raw_title, url);
        hits.push(Hit {
            title,
            url: url.to_string(),
            snippet: snippet(kind, item),
            published_at: published_at(kind, item),
            provider_rank: hits.len() + 1,
        });
    }
    Ok(hits)
}

fn item_url(kind: ProviderKind, item: &Value) -> Option<&str> {
    match kind {
        ProviderKind::Serper => item
            .get("link")
            .or_else(|| item.get("url"))
            .and_then(Value::as_str),
        _ => item.get("url").and_then(Value::as_str),
    }
}

/// Replaces empty, whitespace-only, or raw YAML frontmatter fence (`---` / `+++`)
/// titles with a readable fallback derived from the URL.
fn sanitize_title(raw_title: Option<&str>, fallback_url: &str) -> String {
    if let Some(title) = raw_title {
        let trimmed = title.trim();
        let is_frontmatter_fence = trimmed == "---"
            || trimmed == "+++"
            || trimmed.starts_with("status: ")
            || trimmed.starts_with("layout: ");
        if !trimmed.is_empty() && !is_frontmatter_fence {
            return trimmed.to_string();
        }
    }
    fallback_url.to_string()
}

fn result_items(kind: ProviderKind, value: &Value) -> Option<&Vec<Value>> {
    match kind {
        ProviderKind::Brave => value.pointer("/web/results").and_then(Value::as_array),
        ProviderKind::Firecrawl => {
            let data = value.get("data")?;
            data.as_array()
                .or_else(|| data.get("web").and_then(Value::as_array))
        }
        ProviderKind::AnySearch => value
            .pointer("/data/results")
            .and_then(Value::as_array)
            .or_else(|| value.get("results").and_then(Value::as_array)),
        ProviderKind::Jina => value
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| value.get("results").and_then(Value::as_array)),
        ProviderKind::Serper => value
            .get("organic")
            .and_then(Value::as_array)
            .or_else(|| value.get("results").and_then(Value::as_array)),
        ProviderKind::DeepSeek
        | ProviderKind::Exa
        | ProviderKind::Parallel
        | ProviderKind::Tavily
        | ProviderKind::TinyFish => value.get("results").and_then(Value::as_array),
    }
}

fn is_known_empty_envelope(kind: ProviderKind, value: &Value) -> bool {
    match kind {
        ProviderKind::Brave => {
            value.get("type").and_then(Value::as_str) == Some("search")
                || value.get("query").is_some_and(Value::is_object)
        }
        ProviderKind::Serper => value.get("searchParameters").is_some_and(Value::is_object),
        ProviderKind::Jina => {
            value.get("code").and_then(Value::as_u64) == Some(200)
                && matches!(value.get("data"), Some(Value::Null) | None)
        }
        ProviderKind::Firecrawl => {
            value.get("success").and_then(Value::as_bool) == Some(true)
                && matches!(
                    value.get("data"),
                    Some(Value::Null) | Some(Value::Object(_))
                )
        }
        _ => false,
    }
}

fn snippet(kind: ProviderKind, item: &Value) -> String {
    let text = match kind {
        ProviderKind::AnySearch | ProviderKind::TinyFish => {
            first_text(item, &["snippet", "content"])
        }
        ProviderKind::Brave => {
            let mut parts = vec![first_text(item, &["description"])];
            if let Some(extra) = item.get("extra_snippets").and_then(Value::as_array) {
                parts.extend(extra.iter().filter_map(Value::as_str).map(str::to_string));
            }
            parts.retain(|part| !part.is_empty());
            parts.join(" ")
        }
        ProviderKind::DeepSeek => first_text(item, &["snippet", "summary"]),
        ProviderKind::Exa => first_text(item, &["highlights", "summary", "text"]),
        ProviderKind::Firecrawl => first_text(item, &["description", "snippet", "markdown"]),
        ProviderKind::Jina => first_text(item, &["description", "content", "snippet"]),
        ProviderKind::Parallel => first_text(item, &["excerpts", "snippet", "content"]),
        ProviderKind::Serper => first_text(item, &["snippet", "description", "content"]),
        ProviderKind::Tavily => first_text(item, &["content", "snippet"]),
    };
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(SNIPPET_CHARS)
        .collect()
}

fn first_text(item: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| item.get(*key))
        .map(value_text)
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(values) => values
            .iter()
            .map(value_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" … "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn published_at(kind: ProviderKind, item: &Value) -> Option<String> {
    let keys: &[&str] = match kind {
        ProviderKind::Brave => &["page_age", "age"],
        ProviderKind::DeepSeek | ProviderKind::Firecrawl => &["date"],
        ProviderKind::Exa => &["publishedDate"],
        ProviderKind::Jina => &["publishedTime", "publishedDate", "date"],
        ProviderKind::Parallel => &["publish_date", "published_date", "date"],
        ProviderKind::Serper => &["date", "publishedDate"],
        ProviderKind::Tavily => &["published_date"],
        ProviderKind::AnySearch | ProviderKind::TinyFish => &["date", "published_date"],
    };
    keys.iter()
        .filter_map(|key| item.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|date| !date.is_empty())
        .map(str::to_string)
}

pub(super) fn parse_page(
    kind: ProviderKind,
    url: &str,
    value: Value,
) -> Result<ProviderPage, ProviderError> {
    let page = match kind {
        ProviderKind::Firecrawl => firecrawl_page(url, &value)?,
        ProviderKind::Exa => exa_page(url, &value)?,
        ProviderKind::Tavily => tavily_page(url, &value)?,
        ProviderKind::Jina => jina_page(url, &value)?,
        ProviderKind::Parallel => parallel_page(url, &value)?,
        ProviderKind::TinyFish => tinyfish_page(url, &value)?,
        ProviderKind::AnySearch => any_page(url, &value)?,
        ProviderKind::DeepSeek => any_page(url, &value)?,
        ProviderKind::Brave | ProviderKind::Serper => return Err(ProviderError::Unsupported),
    };
    if page.content.trim().is_empty() {
        return Err(ProviderError::Invalid);
    }
    Ok(page)
}

fn page(
    url: &str,
    content: &str,
    title: Option<&str>,
    content_type: &str,
    format: &str,
) -> ProviderPage {
    ProviderPage {
        url: url.to_string(),
        final_url: url.to_string(),
        title: title.map(str::to_string),
        content: content.to_string(),
        status: 200,
        content_type: content_type.to_string(),
        format: format.to_string(),
        freshness: Some("unknown".to_string()),
    }
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn firecrawl_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let data = value.get("data").unwrap_or(value);
    let content = str_at(data, "/markdown")
        .or_else(|| str_at(data, "/content"))
        .ok_or(ProviderError::Invalid)?;
    let mut result = page(
        url,
        content,
        str_at(data, "/metadata/title"),
        "text/markdown",
        "markdown",
    );
    if let Some(status) = data
        .pointer("/metadata/statusCode")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
    {
        result.status = status;
    }
    if let Some(content_type) = str_at(data, "/metadata/contentType") {
        result.content_type = content_type
            .split(';')
            .next()
            .unwrap_or(content_type)
            .trim()
            .to_ascii_lowercase();
    }
    if let Some(source) = str_at(data, "/metadata/sourceURL").filter(|source| is_http_url(source)) {
        result.final_url = source.to_string();
    }
    result.freshness = Some(match str_at(data, "/metadata/cachedAt") {
        Some(cached_at) => format!("cached:{cached_at}"),
        None => "live".to_string(),
    });
    Ok(result)
}

fn exa_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let item = value
        .get("results")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or(ProviderError::Invalid)?;
    let content = str_at(item, "/text")
        .or_else(|| str_at(item, "/content"))
        .ok_or(ProviderError::Invalid)?;
    let mut result = page(url, content, str_at(item, "/title"), "text/plain", "text");
    let cached = value
        .get("statuses")
        .and_then(Value::as_array)
        .and_then(|statuses| statuses.first())
        .and_then(|status| str_at(status, "/source"))
        .is_some_and(|source| source == "cached");
    result.freshness = Some(if cached { "cached" } else { "live" }.to_string());
    Ok(result)
}

fn tavily_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let item = value
        .get("results")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or(ProviderError::Invalid)?;
    let content = str_at(item, "/raw_content")
        .or_else(|| str_at(item, "/content"))
        .ok_or(ProviderError::Invalid)?;
    Ok(page(
        url,
        content,
        str_at(item, "/title"),
        "text/markdown",
        "markdown",
    ))
}

/// Jina Reader (`POST https://r.jina.ai/` with `Accept: application/json`):
/// `{code: 200, data: {title, url, finalUrl, content, warning?}}`.
fn jina_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let data = value.get("data").unwrap_or(value);
    let content = str_at(data, "/content")
        .or_else(|| str_at(data, "/text"))
        .or_else(|| str_at(data, "/markdown"))
        .ok_or(ProviderError::Invalid)?;
    let mut result = page(
        url,
        content,
        str_at(data, "/title"),
        "text/markdown",
        "markdown",
    );
    if let Some(status) = data
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .filter(|s| (100..=599).contains(s))
    {
        result.status = status;
    } else if let Some(warning) = str_at(data, "/warning")
        && let Some(status) = parse_jina_warning_status(warning)
    {
        result.status = status;
    }
    if let Some(final_url) = str_at(data, "/finalUrl")
        .or_else(|| str_at(data, "/url"))
        .filter(|u| is_http_url(u))
    {
        result.final_url = final_url.to_string();
    }
    result.freshness = Some("live".to_string());
    Ok(result)
}

fn parse_jina_warning_status(warning: &str) -> Option<u16> {
    let lower = warning.to_ascii_lowercase();
    let idx = lower.find("returned error ")?;
    let rest = &lower[idx + "returned error ".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse::<u16>()
        .ok()
        .filter(|code| (400..=599).contains(code))
}

/// Parallel Extract V1 GA (`/v1/extract`):
/// `{results: [{url, title, full_content?, excerpts?: [...]}]}`.
fn parallel_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let item = value
        .get("results")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or(ProviderError::Invalid)?;
    let content = if let Some(full) = str_at(item, "/full_content").filter(|s| !s.trim().is_empty())
    {
        full.to_string()
    } else if let Some(excerpts) = item.get("excerpts").and_then(Value::as_array) {
        let joined = excerpts
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if joined.is_empty() {
            return Err(ProviderError::Invalid);
        }
        joined
    } else {
        str_at(item, "/content")
            .ok_or(ProviderError::Invalid)?
            .to_string()
    };
    let mut result = page(
        url,
        &content,
        str_at(item, "/title"),
        "text/markdown",
        "markdown",
    );
    if let Some(final_url) = str_at(item, "/url").filter(|u| is_http_url(u)) {
        result.final_url = final_url.to_string();
    }
    Ok(result)
}

/// TinyFetch (`POST https://api.fetch.tinyfish.ai`):
/// `{results: [{url, final_url, title, format, text}], errors: []}`.
fn tinyfish_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let item = value
        .get("results")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or(ProviderError::Invalid)?;
    let content = str_at(item, "/text")
        .or_else(|| str_at(item, "/markdown"))
        .or_else(|| str_at(item, "/content"))
        .ok_or(ProviderError::Invalid)?;
    let format = str_at(item, "/format").unwrap_or("markdown");
    let mut result = page(
        url,
        content,
        str_at(item, "/title"),
        "text/markdown",
        format,
    );
    if let Some(final_url) = str_at(item, "/final_url")
        .or_else(|| str_at(item, "/url"))
        .filter(|u| is_http_url(u))
    {
        result.final_url = final_url.to_string();
    }
    result.freshness = Some("live".to_string());
    Ok(result)
}

fn any_page(url: &str, value: &Value) -> Result<ProviderPage, ProviderError> {
    let value = value
        .get("data")
        .filter(|data| data.get("content").is_some())
        .unwrap_or(value);
    let node = if value.get("content").is_some() {
        value
    } else {
        value
            .get("results")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .ok_or(ProviderError::Invalid)?
    };
    let content = str_at(node, "/content")
        .or_else(|| str_at(node, "/raw_content"))
        .ok_or(ProviderError::Invalid)?;
    Ok(page(
        url,
        content,
        str_at(node, "/title"),
        "text/markdown",
        "markdown",
    ))
}

fn is_http_url(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn each_provider_envelope_and_snippet_field_is_read() {
        let cases = [
            (
                ProviderKind::AnySearch,
                json!({"results":[{"title":"A","url":"https://a","snippet":"anysnip","content":"x"}]}),
                "anysnip",
                None,
            ),
            (
                ProviderKind::Brave,
                json!({"web":{"results":[{"title":"A","url":"https://a","description":"desc","extra_snippets":["more","even more"],"page_age":"2026-09-12T00:00:00","age":"1 day ago"}]}}),
                "desc more even more",
                Some("2026-09-12T00:00:00"),
            ),
            (
                ProviderKind::DeepSeek,
                json!({"results":[{"title":"A","url":"https://a","snippet":"","summary":"sum text","date":"2026-09-01"}]}),
                "sum text",
                Some("2026-09-01"),
            ),
            (
                ProviderKind::Exa,
                json!({"results":[{"title":"A","url":"https://a","highlights":["first","second"],"publishedDate":"2026-08-01"}]}),
                "first … second",
                Some("2026-08-01"),
            ),
            (
                ProviderKind::Firecrawl,
                json!({"data":{"web":[{"title":"A","url":"https://a","description":"fcdesc"}]}}),
                "fcdesc",
                None,
            ),
            (
                ProviderKind::Jina,
                json!({"code":200,"data":[{"title":"A","url":"https://a","description":"jdesc","publishedTime":"2026-11-01"}]}),
                "jdesc",
                Some("2026-11-01"),
            ),
            (
                ProviderKind::Parallel,
                json!({"results":[{"title":"A","url":"https://a","excerpts":["ex1","ex2"],"publish_date":"2026-12-01"}]}),
                "ex1 … ex2",
                Some("2026-12-01"),
            ),
            (
                ProviderKind::Serper,
                json!({"organic":[{"title":"A","link":"https://a","snippet":"gserp","date":"2 days ago"}]}),
                "gserp",
                Some("2 days ago"),
            ),
            (
                ProviderKind::Tavily,
                json!({"results":[{"title":"A","url":"https://a","content":"tav","published_date":"2026-07-01"}]}),
                "tav",
                Some("2026-07-01"),
            ),
            (
                ProviderKind::TinyFish,
                json!({"results":[{"title":"A","url":"https://a","snippet":"tinysnip","date":"2026-12-18"}]}),
                "tinysnip",
                Some("2026-12-18"),
            ),
        ];
        for (kind, value, snippet, published) in cases {
            let hits = parse_hits(kind, &value).unwrap();
            assert_eq!(hits.len(), 1, "{kind:?}");
            assert_eq!(hits[0].url, "https://a", "{kind:?}");
            assert_eq!(hits[0].snippet, snippet, "{kind:?}");
            assert_eq!(hits[0].published_at.as_deref(), published, "{kind:?}");
            assert_eq!(hits[0].provider_rank, 1, "{kind:?}");
        }
    }

    #[test]
    fn frontmatter_fence_titles_fall_back_to_url() {
        let hits = parse_hits(
            ProviderKind::DeepSeek,
            &json!({"results":[
                {"title": "---", "url": "https://raw.githubusercontent.com/org/repo/main/doc.md", "snippet": "s"},
                {"title": "status: accepted", "url": "https://raw.githubusercontent.com/org/repo/main/adr.md", "snippet": "s"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            hits[0].title,
            "https://raw.githubusercontent.com/org/repo/main/doc.md"
        );
        assert_eq!(
            hits[1].title,
            "https://raw.githubusercontent.com/org/repo/main/adr.md"
        );
    }

    #[test]
    fn new_fetch_provider_envelopes_parse_cleanly() {
        let url = "https://example.com/doc";
        let jina = parse_page(
            ProviderKind::Jina,
            url,
            json!({"code":200,"data":{"title":"Jina T","url":url,"finalUrl":"https://example.com/final","content":"# Jina MD"}}),
        )
        .unwrap();
        assert_eq!(jina.content, "# Jina MD");
        assert_eq!(jina.final_url, "https://example.com/final");
        assert_eq!(jina.title.as_deref(), Some("Jina T"));

        let parallel = parse_page(
            ProviderKind::Parallel,
            url,
            json!({"results":[{"url":url,"title":"Par T","full_content":"# Full Par"}]}),
        )
        .unwrap();
        assert_eq!(parallel.content, "# Full Par");
        assert_eq!(parallel.title.as_deref(), Some("Par T"));

        let parallel_excerpts = parse_page(
            ProviderKind::Parallel,
            url,
            json!({"results":[{"url":url,"excerpts":["part 1","part 2"]}]}),
        )
        .unwrap();
        assert_eq!(parallel_excerpts.content, "part 1\n\npart 2");

        let tiny = parse_page(
            ProviderKind::TinyFish,
            url,
            json!({"results":[{"url":url,"final_url":"https://example.com/t","title":"Tiny T","format":"markdown","text":"# Tiny MD"}],"errors":[]}),
        )
        .unwrap();
        assert_eq!(tiny.content, "# Tiny MD");
        assert_eq!(tiny.final_url, "https://example.com/t");

        for kind in [ProviderKind::Brave, ProviderKind::Serper] {
            assert_eq!(
                parse_page(kind, url, json!({"content":"x"})),
                Err(ProviderError::Unsupported)
            );
        }

        let jina_blocked = parse_page(
            ProviderKind::Jina,
            url,
            json!({
                "code": 200,
                "data": {
                    "url": url,
                    "title": "Forbidden",
                    "content": "403 Forbidden",
                    "warning": "Target URL returned error 403: Forbidden"
                }
            }),
        )
        .unwrap();
        assert_eq!(jina_blocked.status, 403);
    }

    #[test]
    fn zero_result_envelopes_from_jina_serper_brave_and_firecrawl_return_empty_vec() {
        assert_eq!(
            parse_hits(
                ProviderKind::Jina,
                &json!({"code": 200, "status": 20000, "data": null})
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            parse_hits(
                ProviderKind::Serper,
                &json!({"searchParameters": {"q": "none"}})
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            parse_hits(
                ProviderKind::Brave,
                &json!({"type": "search", "query": {"original": "none"}})
            ),
            Ok(Vec::new())
        );
        assert_eq!(
            parse_hits(
                ProviderKind::Firecrawl,
                &json!({"success": true, "data": {}})
            ),
            Ok(Vec::new())
        );
    }
}
