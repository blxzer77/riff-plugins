//! Per-provider HTTP error classification.
//!
//! A quota error is not a rate limit. Each provider signals "out of credits"
//! differently, so status alone is not enough. Raw response bodies never leave
//! this module: they are redacted and logged for debugging only, and the caller
//! gets a named [`ProviderError`].

use reqwest::header::HeaderMap;
use serde_json::Value;

use super::{ProviderError, ProviderKind};
use crate::web::redact::redact_error;

const EXA_QUOTA_CODES: [&str; 3] = [
    "NO_MORE_CREDITS",
    "API_KEY_BUDGET_EXCEEDED",
    "TEAM_BUDGET_EXCEEDED",
];

pub(super) fn classify(
    kind: ProviderKind,
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
) -> ProviderError {
    match status {
        401 | 403 => ProviderError::Auth,
        // Exa also uses 402 for non-credit problems; only the documented
        // credit codes are a quota failure.
        402 if kind == ProviderKind::Exa && !exa_quota_code(body) => ProviderError::Http(402),
        402 => ProviderError::QuotaExhausted,
        // Tavily's "plan usage limit exceeded".
        432 if kind == ProviderKind::Tavily => ProviderError::QuotaExhausted,
        429 if kind == ProviderKind::Brave && brave_monthly_exhausted(headers) => {
            ProviderError::QuotaExhausted
        }
        // TinyFish distinguishes per-minute rate limit (with Retry-After) from
        // daily/hourly free allowance exhaustion (`free_allowance_exhausted`).
        429 if kind == ProviderKind::TinyFish
            && !headers.contains_key("retry-after")
            && tinyfish_allowance_exhausted(body) =>
        {
            ProviderError::QuotaExhausted
        }
        429 => ProviderError::RateLimited,
        status => ProviderError::Http(status),
    }
}

/// Brave sends `x-ratelimit-limit` and `x-ratelimit-remaining` as
/// `<per-second>, <monthly>`; the last window is the monthly one.
pub(super) fn brave_monthly_exhausted(headers: &HeaderMap) -> bool {
    let monthly = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit(',').next())
            .and_then(|window| window.trim().parse::<u64>().ok())
    };
    monthly("x-ratelimit-remaining") == Some(0) && monthly("x-ratelimit-limit") != Some(0)
}

fn exa_quota_code(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let mut codes = Vec::new();
    for key in ["code", "tag", "errorCode"] {
        codes.extend(value.get(key).and_then(Value::as_str));
        codes.extend(
            value
                .pointer(&format!("/error/{key}"))
                .and_then(Value::as_str),
        );
    }
    codes.iter().any(|code| EXA_QUOTA_CODES.contains(code))
}

fn tinyfish_allowance_exhausted(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("free_allowance_exhausted") || text.contains("insufficient_credits")
}

/// Debug-log a failed response without ever surfacing it.
pub(super) fn log_failure(kind: ProviderKind, status: u16, body: &[u8], api_key: Option<&str>) {
    if kind == ProviderKind::AnySearch && status == 402 {
        crate::runtime::log_for_debugging("web provider anysearch: HTTP 402 (body withheld)");
        return;
    }
    let secrets = api_key.map(str::to_string).into_iter().collect::<Vec<_>>();
    crate::runtime::log_for_debugging(&format!(
        "web provider {}: HTTP {status}: {}",
        kind.name(),
        redact_error(&String::from_utf8_lossy(body), &secrets)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(remaining: Option<&str>) -> HeaderMap {
        let mut map = HeaderMap::new();
        if let Some(value) = remaining {
            map.insert("x-ratelimit-remaining", value.parse().unwrap());
        }
        map
    }

    #[test]
    fn tinyfish_429_allowance_exhausted_is_quota_while_retry_after_is_rate_limit() {
        let exhausted =
            br#"{"error":{"code":"RATE_LIMIT","details":{"reason":"free_allowance_exhausted"}}}"#;
        assert_eq!(
            classify(ProviderKind::TinyFish, 429, &headers(None), exhausted),
            ProviderError::QuotaExhausted
        );
        let mut retry_hdrs = HeaderMap::new();
        retry_hdrs.insert("retry-after", "3".parse().unwrap());
        assert_eq!(
            classify(ProviderKind::TinyFish, 429, &retry_hdrs, exhausted),
            ProviderError::RateLimited
        );
    }
}
