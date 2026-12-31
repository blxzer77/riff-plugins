//! SSRF-checked WebFetch transport.
//!
//! Every redirect (including GitHub `blob` → `raw.githubusercontent.com` direct
//! raw-content rewrites) is normalized and validated against the SSRF host
//! guard, proxy mode is explicit, `Accept: text/markdown` negotiates native
//! Markdown on Cloudflare/Mintlify/Fumadocs endpoints, and HTML conversion uses
//! ATX `#` headings with navigation/footer clutter excluded.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt;

use crate::runtime::AbortController;
use crate::settings::{FetchVia, WebSettings};
use crate::web::host_guard::{self, HostGuardConfig, HostGuardError, ValidatedUrl};

const ACCEPT_HEADER: &str = "text/markdown, text/plain;q=0.9, text/html;q=0.8, application/json;q=0.8, application/xml;q=0.7, text/xml;q=0.7, application/pdf;q=0.7";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectHop {
    pub from: String,
    pub to: String,
    pub status: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedPage {
    pub original_url: String,
    pub final_url: String,
    pub redirects: Vec<RedirectHop>,
    pub status: u16,
    pub content_type: String,
    pub fetched_at: DateTime<Utc>,
    pub raw_body: Vec<u8>,
    pub text: String,
}

impl FetchedPage {
    pub fn bytes(&self) -> usize {
        self.raw_body.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    InvalidUrl,
    DeniedScheme,
    DeniedPort(u16),
    DeniedPrivateNetwork,
    DeniedHost,
    ProxyUnconfigured,
    TooManyRedirects,
    TooLarge,
    Timeout,
    Cancelled,
    HttpStatus(u16),
    ContentTypeDenied(String),
    PdfConversionUnavailable,
    PdfConversionFailed,
    ResolveFailed,
    ResolvePrivateNetwork,
    Network,
    InvalidResponse,
}

impl FetchError {
    pub fn code(&self) -> String {
        match self {
            Self::InvalidUrl => "denied_host".to_string(),
            Self::DeniedScheme => "denied_scheme".to_string(),
            Self::DeniedPort(_) => "denied_port".to_string(),
            Self::DeniedPrivateNetwork => "denied_private_network".to_string(),
            Self::DeniedHost => "denied_host".to_string(),
            Self::ProxyUnconfigured => "proxy_unconfigured".to_string(),
            Self::TooManyRedirects => "too_many_redirects".to_string(),
            Self::TooLarge => "too_large".to_string(),
            Self::Timeout => "timeout".to_string(),
            Self::Cancelled => "cancelled".to_string(),
            Self::HttpStatus(status) => format!("http_{status}"),
            Self::ContentTypeDenied(_)
            | Self::PdfConversionUnavailable
            | Self::PdfConversionFailed => "content_type_denied".to_string(),
            Self::ResolveFailed | Self::ResolvePrivateNetwork | Self::Network => {
                "network_error".to_string()
            }
            Self::InvalidResponse => "invalid_response".to_string(),
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("denied_host: invalid URL"),
            Self::DeniedScheme => f.write_str("denied_scheme"),
            Self::DeniedPort(port) => write!(f, "denied_port: {port}"),
            Self::DeniedPrivateNetwork => f.write_str("denied_private_network"),
            Self::DeniedHost => f.write_str("denied_host"),
            Self::ProxyUnconfigured => f.write_str("proxy_unconfigured"),
            Self::TooManyRedirects => f.write_str("too_many_redirects"),
            Self::TooLarge => f.write_str("too_large"),
            Self::Timeout => f.write_str("timeout"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::HttpStatus(status) => write!(f, "http_{status}"),
            Self::ContentTypeDenied(reason) => write!(f, "content_type_denied: {reason}"),
            Self::PdfConversionUnavailable => {
                f.write_str("content_type_denied: pdf conversion unavailable")
            }
            Self::PdfConversionFailed => f.write_str("content_type_denied: pdf conversion failed"),
            Self::ResolveFailed => f.write_str("network_error: DNS resolution failed"),
            Self::ResolvePrivateNetwork => f.write_str("denied_private_network"),
            Self::Network => f.write_str("network_error"),
            Self::InvalidResponse => f.write_str("invalid_response"),
        }
    }
}

impl std::error::Error for FetchError {}

#[derive(Clone, Debug)]
pub struct FetchConfig {
    pub via: FetchVia,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub max_redirects: usize,
    pub max_bytes: usize,
    pub host_guard: HostGuardConfig,
    #[cfg(test)]
    pub allow_private_for_tests: bool,
}

impl FetchConfig {
    pub fn from_settings(web: &WebSettings) -> Self {
        let fetch = web.fetch();
        Self {
            via: web.fetch_via(),
            timeout: Duration::from_millis(fetch.timeout_ms()),
            connect_timeout: Duration::from_millis(fetch.connect_timeout_ms()),
            max_redirects: fetch.max_redirects() as usize,
            max_bytes: web.max_bytes().min(usize::MAX as u64) as usize,
            host_guard: HostGuardConfig {
                allow_hosts: web.allow_hosts().to_vec(),
                deny_hosts: web.deny_hosts().to_vec(),
                allow_ports: web.allow_ports().to_vec(),
                #[cfg(test)]
                allow_private_for_tests: false,
            },
            #[cfg(test)]
            allow_private_for_tests: false,
        }
    }

    #[cfg(test)]
    pub fn for_local_mock() -> Self {
        let mut config = Self::from_settings(&WebSettings::default());
        config.allow_private_for_tests = true;
        config.host_guard.allow_private_for_tests = true;
        config.via = FetchVia::Direct;
        config
    }
}

pub fn validate_target(raw_url: &str, config: &FetchConfig) -> Result<ValidatedUrl, FetchError> {
    validate(raw_url, config)
}

/// Rewrites `https://github.com/<owner>/<repo>/blob/<ref>/<path>` to
/// `https://raw.githubusercontent.com/<owner>/<repo>/<ref>/<path>` so agents
/// receive the verbatim file instead of GitHub's 280 KB React HTML chrome.
pub fn rewrite_github_blob_url(url: &reqwest::Url) -> Option<reqwest::Url> {
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    if !url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
    {
        return None;
    }
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    let [owner, repo, "blob", git_ref, rest @ ..] = segments.as_slice() else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    reqwest::Url::parse(&format!(
        "https://raw.githubusercontent.com/{owner}/{repo}/{git_ref}/{}",
        rest.join("/")
    ))
    .ok()
}

pub async fn fetch_url(
    raw_url: &str,
    abort_controller: &AbortController,
    config: &FetchConfig,
) -> Result<FetchedPage, FetchError> {
    ensure_not_aborted(abort_controller)?;
    let initial = validate(raw_url, config)?;
    let original_url = initial.url.to_string();

    if let Some(raw_gh) = rewrite_github_blob_url(&initial.url)
        && let Ok(validated_raw) = validate(raw_gh.as_str(), config)
    {
        let hop = RedirectHop {
            from: original_url.clone(),
            to: validated_raw.url.to_string(),
            status: 307,
        };
        match fetch_from_validated(
            validated_raw,
            original_url.clone(),
            vec![hop],
            abort_controller,
            config,
        )
        .await
        {
            Ok(page) => return Ok(page),
            // A `/blob/<ref>/<dir>` URL 404s on `raw.githubusercontent.com`
            // while 302-redirecting to `/tree/<ref>/<dir>` on `github.com`;
            // likewise fall back if `raw.githubusercontent.com` is unreachable.
            Err(
                FetchError::HttpStatus(404)
                | FetchError::ResolveFailed
                | FetchError::Network
                | FetchError::Timeout,
            ) if !abort_controller.is_aborted() => {}
            Err(other) => return Err(other),
        }
    }

    fetch_from_validated(initial, original_url, Vec::new(), abort_controller, config).await
}

async fn fetch_from_validated(
    mut current: ValidatedUrl,
    original_url: String,
    mut redirects: Vec<RedirectHop>,
    abort_controller: &AbortController,
    config: &FetchConfig,
) -> Result<FetchedPage, FetchError> {
    loop {
        ensure_not_aborted(abort_controller)?;
        let client = build_client(&current, config).await?;
        let response =
            send_request(&client, &current.url, abort_controller, config.timeout).await?;
        let status = response.status();

        if status.is_redirection() {
            if redirects.len() >= config.max_redirects {
                return Err(FetchError::TooManyRedirects);
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(FetchError::InvalidResponse)?;
            let next_url = current
                .url
                .join(location)
                .map_err(|_| FetchError::InvalidResponse)?;
            let next = validate(next_url.as_str(), config)?;
            redirects.push(RedirectHop {
                from: current.url.to_string(),
                to: next.url.to_string(),
                status: status.as_u16(),
            });
            current = next;
            continue;
        }

        let status_code = status.as_u16();
        if !status.is_success() {
            return Err(FetchError::HttpStatus(status_code));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        if !is_allowed_content_type(&content_type) {
            return Err(FetchError::ContentTypeDenied(content_type));
        }
        if response
            .content_length()
            .is_some_and(|length| length > config.max_bytes as u64)
        {
            return Err(FetchError::TooLarge);
        }
        let raw_body = read_body(response, config.max_bytes, abort_controller).await?;
        let final_url = current.url.to_string();
        let text = convert_body(&content_type, &raw_body, Some(&final_url)).await?;
        return Ok(FetchedPage {
            original_url,
            final_url,
            redirects,
            status: status_code,
            content_type,
            fetched_at: Utc::now(),
            raw_body,
            text,
        });
    }
}

fn validate(raw_url: &str, config: &FetchConfig) -> Result<ValidatedUrl, FetchError> {
    #[cfg(test)]
    {
        let mut guard = config.host_guard.clone();
        guard.allow_private_for_tests |= config.allow_private_for_tests;
        host_guard::validate_url(raw_url, &guard).map_err(map_guard_error)
    }
    #[cfg(not(test))]
    host_guard::validate_url(raw_url, &config.host_guard).map_err(map_guard_error)
}

fn map_guard_error(error: HostGuardError) -> FetchError {
    match error {
        HostGuardError::InvalidUrl | HostGuardError::Credentials => FetchError::InvalidUrl,
        HostGuardError::DeniedScheme => FetchError::DeniedScheme,
        HostGuardError::DeniedPort(port) => FetchError::DeniedPort(port),
        HostGuardError::DeniedPrivateNetwork => FetchError::DeniedPrivateNetwork,
        HostGuardError::DeniedHost => FetchError::DeniedHost,
    }
}

async fn build_client(
    validated: &ValidatedUrl,
    config: &FetchConfig,
) -> Result<reqwest::Client, FetchError> {
    let env = crate::net::ProcessEnv;
    let proxy = match config.via {
        FetchVia::Proxy => {
            let Some(proxy_url) = crate::net::proxy_url(&env) else {
                return Err(FetchError::ProxyUnconfigured);
            };
            Some(proxy_url)
        }
        FetchVia::Direct => None,
    };
    let mut builder = crate::net::fetch_client_builder(&env, proxy.as_deref())
        .map_err(|_| FetchError::InvalidResponse)?
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(config.connect_timeout)
        .timeout(config.timeout)
        .pool_idle_timeout(Duration::from_secs(90));

    match config.via {
        FetchVia::Proxy => {}
        FetchVia::Direct => {
            #[cfg(test)]
            let pin = !config.allow_private_for_tests;
            #[cfg(not(test))]
            let pin = true;
            if pin {
                let addresses = resolve_public_addresses(validated).await?;
                builder = builder.resolve_to_addrs(&validated.host, &addresses);
            }
        }
    }

    builder.build().map_err(|_| FetchError::InvalidResponse)
}

async fn resolve_public_addresses(validated: &ValidatedUrl) -> Result<Vec<SocketAddr>, FetchError> {
    let addresses = tokio::net::lookup_host((validated.host.as_str(), validated.port))
        .await
        .map_err(|_| FetchError::ResolveFailed)?
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        return Err(FetchError::ResolveFailed);
    }
    if addresses
        .iter()
        .any(|address| host_guard::is_private_ip(&address.ip()))
    {
        return Err(FetchError::ResolvePrivateNetwork);
    }
    Ok(addresses)
}

async fn send_request(
    client: &reqwest::Client,
    url: &reqwest::Url,
    abort_controller: &AbortController,
    timeout: Duration,
) -> Result<reqwest::Response, FetchError> {
    let request = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, ACCEPT_HEADER)
        .header(reqwest::header::USER_AGENT, crate::net::user_agent())
        .send();
    let mut signal = abort_controller.signal();
    tokio::time::timeout(timeout, async {
        tokio::select! {
            result = request => result.map_err(|error| if error.is_timeout() { FetchError::Timeout } else { FetchError::Network }),
            _ = signal.aborted() => Err(FetchError::Cancelled),
        }
    })
    .await
    .map_err(|_| FetchError::Timeout)?
}

async fn read_body(
    response: reqwest::Response,
    max_bytes: usize,
    abort_controller: &AbortController,
) -> Result<Vec<u8>, FetchError> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    let mut signal = abort_controller.signal();
    while let Some(chunk) = tokio::select! {
        value = stream.next() => value,
        _ = signal.aborted() => return Err(FetchError::Cancelled),
    } {
        let chunk = chunk.map_err(|error| {
            if error.is_timeout() {
                FetchError::Timeout
            } else {
                FetchError::Network
            }
        })?;
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn is_allowed_content_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "text/html"
            | "text/plain"
            | "text/markdown"
            | "application/json"
            | "application/xml"
            | "text/xml"
            | "application/pdf"
    )
}

async fn convert_body(
    content_type: &str,
    body: &[u8],
    base_url: Option<&str>,
) -> Result<String, FetchError> {
    if content_type == "application/pdf" {
        return convert_pdf(body).await;
    }
    let decoded = String::from_utf8_lossy(body).into_owned();
    if content_type == "text/html" {
        Ok(html_to_markdown(&decoded, base_url))
    } else {
        Ok(decoded)
    }
}

/// Extracts the inner HTML of the primary `<main>...</main>` landmark (when
/// present) so header bars, login prompts, and mdBook keyboard-shortcut chrome
/// outside `<main>` do not pollute the converted Markdown.
fn extract_main_html(html: &str) -> Option<&str> {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<main") {
        let start = pos + rel;
        let after = bytes.get(start + 5).copied();
        if !matches!(after, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            pos = start + 5;
            continue;
        }
        let open_end = lower[start..].find('>')? + start + 1;
        let mut depth = 1usize;
        let mut cursor = open_end;
        while cursor < lower.len() {
            let next_open = lower[cursor..].find("<main").and_then(|o| {
                let idx = cursor + o;
                let ch = bytes.get(idx + 5).copied();
                matches!(ch, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')).then_some(idx)
            });
            let next_close = lower[cursor..].find("</main").map(|c| cursor + c);
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    cursor = o + 5;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&html[open_end..c]);
                    }
                    cursor = c + 7;
                }
                _ => return None,
            }
        }
        return None;
    }
    None
}

fn html_to_markdown(html: &str, base_url: Option<&str>) -> String {
    let clean_options = supermarkdown::Options::new()
        .exclude_selectors(
            [
                "script",
                "style",
                "noscript",
                "template",
                "svg",
                "nav",
                "footer",
                "aside",
                "[role=\"navigation\"]",
                "[role=\"contentinfo\"]",
                "[aria-hidden=\"true\"]",
            ]
            .map(str::to_string)
            .to_vec(),
        )
        .heading_style(supermarkdown::HeadingStyle::Atx)
        .bullet_marker('*')
        .link_style(supermarkdown::LinkStyle::Inline)
        .base_url(base_url.map(str::to_string));

    if let Some(main_html) = extract_main_html(html) {
        let main_md = supermarkdown::convert_with_options(main_html, &clean_options);
        if main_md.trim().chars().count() >= 400 {
            return main_md;
        }
    }

    let converted = supermarkdown::convert_with_options(html, &clean_options);
    if converted.trim().chars().count() >= 80 {
        return converted;
    }
    // Fallback for minimal HTML stubs whose sole content lived inside a chrome tag.
    let minimal_options = supermarkdown::Options::new()
        .exclude_selectors(
            ["script", "style", "noscript", "template", "svg"]
                .map(str::to_string)
                .to_vec(),
        )
        .heading_style(supermarkdown::HeadingStyle::Atx)
        .bullet_marker('*')
        .link_style(supermarkdown::LinkStyle::Inline)
        .base_url(base_url.map(str::to_string));
    let fallback = supermarkdown::convert_with_options(html, &minimal_options);
    if fallback.trim().chars().count() > converted.trim().chars().count() {
        fallback
    } else {
        converted
    }
}

async fn convert_pdf(body: &[u8]) -> Result<String, FetchError> {
    let snapshots = crate::home::riff_home().join("web-snapshots");
    let directory = snapshots.join("tmp");
    std::fs::create_dir_all(&directory).map_err(|_| FetchError::PdfConversionFailed)?;
    set_private_directory(&snapshots);
    set_private_directory(&directory);
    let path = directory.join(format!("{}.pdf", uuid::Uuid::new_v4().simple()));
    std::fs::write(&path, body).map_err(|_| FetchError::PdfConversionFailed)?;
    set_private_permissions(&path);
    let output = tokio::process::Command::new("pdftotext")
        .arg("-enc")
        .arg("UTF-8")
        .arg(&path)
        .arg("-")
        .output()
        .await;
    let _ = std::fs::remove_file(&path);
    let output = output.map_err(|_| FetchError::PdfConversionUnavailable)?;
    if !output.status.success() {
        return Err(FetchError::PdfConversionFailed);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn set_private_directory(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn set_private_permissions(path: &PathBuf) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn ensure_not_aborted(abort_controller: &AbortController) -> Result<(), FetchError> {
    if abort_controller.is_aborted() {
        Err(FetchError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    #[test]
    fn content_type_allowlist_is_closed() {
        assert!(is_allowed_content_type("text/html"));
        assert!(is_allowed_content_type("text/markdown"));
        assert!(is_allowed_content_type("application/pdf"));
        assert!(!is_allowed_content_type("image/png"));
        assert!(!is_allowed_content_type("application/octet-stream"));
    }

    #[test]
    fn github_blob_urls_rewrite_to_raw_githubusercontent() {
        let blob =
            reqwest::Url::parse("https://github.com/tokio-rs/tokio/blob/master/tokio/src/lib.rs")
                .unwrap();
        assert_eq!(
            rewrite_github_blob_url(&blob).unwrap().as_str(),
            "https://raw.githubusercontent.com/tokio-rs/tokio/master/tokio/src/lib.rs"
        );
        let non_blob = reqwest::Url::parse("https://github.com/tokio-rs/tokio/issues/1").unwrap();
        assert!(rewrite_github_blob_url(&non_blob).is_none());
    }

    #[test]
    fn html_conversion_emits_atx_headings_and_strips_header_nav_footer_chrome() {
        let html = format!(
            "<html><body><header><div>Keyboard shortcuts</div><a href=\"/login\">Sign In</a></header><nav><a href=\"/menu\">Menu</a></nav><main><h1>Overview</h1><h2>Usage</h2><p>{}</p></main><footer>Copyright 2026</footer></body></html>",
            "Detailed API usage guide explaining parameters and return types. ".repeat(10)
        );
        let md = html_to_markdown(&html, Some("https://docs.example.com/guide"));
        assert!(md.starts_with("# Overview"), "{md}");
        assert!(md.contains("## Usage"), "{md}");
        assert!(!md.contains("Keyboard shortcuts"), "{md}");
        assert!(!md.contains("Sign In"), "{md}");
        assert!(!md.contains("Copyright 2026"), "{md}");
    }

    #[tokio::test]
    async fn proxy_mode_without_proxy_is_named_and_does_not_connect() {
        let _lock = crate::test_env::TEST_ENV_LOCK.lock().unwrap();
        let _http = crate::test_env::EnvVarGuard::unset("http_proxy");
        let _https = crate::test_env::EnvVarGuard::unset("https_proxy");
        let _http_upper = crate::test_env::EnvVarGuard::unset("HTTP_PROXY");
        let _https_upper = crate::test_env::EnvVarGuard::unset("HTTPS_PROXY");
        let config = FetchConfig::from_settings(&WebSettings::default());
        let error = fetch_url("https://example.com", &AbortController::default(), &config)
            .await
            .unwrap_err();
        assert_eq!(error, FetchError::ProxyUnconfigured);
    }

    #[test]
    fn the_temporary_pdf_is_made_private() {
        let path = crate::test_env::scratch_dir("fetch-pdf-private").join("page.pdf");
        std::fs::write(&path, b"%PDF-").unwrap();
        set_private_permissions(&path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod network_tests {
    use super::*;
    use crate::test_env::TEST_ENV_LOCK;
    use crate::web::test_support::{Route, serve};

    fn config() -> FetchConfig {
        let mut config = FetchConfig::for_local_mock();
        config.timeout = Duration::from_secs(5);
        config
    }

    async fn fetch(url: &str, config: &FetchConfig) -> Result<FetchedPage, FetchError> {
        fetch_url(url, &AbortController::default(), config).await
    }

    #[tokio::test]
    async fn html_is_converted_with_atx_headings_and_accept_prefers_markdown() {
        let html = "<html><body><h1>Title</h1><p>Hello <b>world</b></p><script>evil()</script></body></html>";
        let server = serve(vec![("/page", Route::html(html))]).await;
        let page = fetch(&server.url("/page"), &config()).await.unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.content_type, "text/html");
        assert_eq!(page.raw_body, html.as_bytes());
        assert!(page.text.contains("# Title"), "{}", page.text);
        assert!(page.text.contains("**world**") || page.text.contains("world"));
        assert!(!page.text.contains("evil()"), "{}", page.text);
        assert!(page.redirects.is_empty());
        let seen = &server.seen()[0];
        assert!(
            seen.header("accept")
                .unwrap()
                .starts_with("text/markdown, "),
            "{:?}",
            seen.header("accept")
        );
        assert_eq!(seen.header("user-agent").unwrap(), crate::net::user_agent());
    }

    #[tokio::test]
    async fn redirects_are_followed_across_paths_and_recorded() {
        let server = serve(vec![
            ("/a", Route::redirect(301, "/b")),
            ("/b", Route::redirect(302, "/c")),
            ("/c", Route::text("final body")),
        ])
        .await;
        let page = fetch(&server.url("/a"), &config()).await.unwrap();
        assert_eq!(page.text, "final body");
        assert_eq!(page.final_url, server.url("/c"));
        assert_eq!(page.original_url, server.url("/a"));
        assert_eq!(
            page.redirects
                .iter()
                .map(|hop| (hop.status, hop.to.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (301, server.url("/b").as_str()),
                (302, server.url("/c").as_str())
            ]
        );
    }

    #[tokio::test]
    async fn the_sixth_redirect_is_too_many() {
        let routes = vec![
            ("/0", Route::redirect(302, "/1")),
            ("/1", Route::redirect(302, "/2")),
            ("/2", Route::redirect(302, "/3")),
            ("/3", Route::redirect(302, "/4")),
            ("/4", Route::redirect(302, "/5")),
            ("/5", Route::redirect(302, "/6")),
            ("/6", Route::text("unreachable")),
        ];
        let server = serve(routes).await;
        let mut limited = config();
        limited.max_redirects = 5;
        assert_eq!(
            fetch(&server.url("/0"), &limited).await.unwrap_err(),
            FetchError::TooManyRedirects
        );
        assert_eq!(server.hits("/6"), 0);
        assert_eq!(
            fetch(&server.url("/1"), &limited).await.unwrap().text,
            "unreachable"
        );
    }

    #[tokio::test]
    async fn a_redirect_into_a_private_network_is_denied_on_that_hop() {
        let production = FetchConfig::from_settings(&WebSettings::default());
        for target in [
            "https://127.0.0.1/admin",
            "https://[::ffff:127.0.0.1]/",
            "https://169.254.169.254/latest/meta-data",
            "https://100.80.19.12:443/",
            "https://printer.local/",
        ] {
            assert_eq!(
                validate_target(target, &production).unwrap_err(),
                FetchError::DeniedPrivateNetwork,
                "{target}"
            );
        }
        let server = serve(vec![(
            "/start",
            Route::redirect(302, "https://denied.example/secret"),
        )])
        .await;
        let mut guarded = config();
        guarded.host_guard.deny_hosts = vec!["denied.example".to_string()];
        assert_eq!(
            fetch(&server.url("/start"), &guarded).await.unwrap_err(),
            FetchError::DeniedHost
        );
    }

    #[tokio::test]
    async fn a_redirect_without_a_location_is_invalid() {
        let mut route = Route::new(302, "text/plain", "");
        route.headers.retain(|(name, _)| name != "location");
        let server = serve(vec![("/x", route)]).await;
        assert_eq!(
            fetch(&server.url("/x"), &config()).await.unwrap_err(),
            FetchError::InvalidResponse
        );
    }

    #[tokio::test]
    async fn http_errors_and_content_types_are_named() {
        let server = serve(vec![
            ("/forbidden", Route::new(403, "text/html", "no")),
            ("/limited", Route::new(429, "text/html", "slow down")),
            ("/gone", Route::new(404, "text/html", "gone")),
            (
                "/image",
                Route::new(200, "image/png", vec![0x89, b'P', b'N', b'G']),
            ),
            ("/blob", Route::new(200, "application/octet-stream", "x")),
            ("/none", Route::new(200, "", "x")),
            (
                "/json",
                Route::new(200, "application/json; charset=utf-8", r#"{"a":1}"#),
            ),
        ])
        .await;
        let cfg = config();
        assert_eq!(
            fetch(&server.url("/forbidden"), &cfg).await.unwrap_err(),
            FetchError::HttpStatus(403)
        );
        assert_eq!(
            fetch(&server.url("/limited"), &cfg).await.unwrap_err(),
            FetchError::HttpStatus(429)
        );
        assert_eq!(
            fetch(&server.url("/gone"), &cfg).await.unwrap_err(),
            FetchError::HttpStatus(404)
        );
        assert!(matches!(
            fetch(&server.url("/image"), &cfg).await.unwrap_err(),
            FetchError::ContentTypeDenied(kind) if kind == "image/png"
        ));
        assert!(matches!(
            fetch(&server.url("/blob"), &cfg).await.unwrap_err(),
            FetchError::ContentTypeDenied(_)
        ));
        assert!(matches!(
            fetch(&server.url("/none"), &cfg).await.unwrap_err(),
            FetchError::ContentTypeDenied(_)
        ));
        assert_eq!(
            fetch(&server.url("/json"), &cfg).await.unwrap().text,
            r#"{"a":1}"#
        );
    }

    #[tokio::test]
    async fn oversized_bodies_are_rejected_not_truncated() {
        let server = serve(vec![("/big", Route::text(&"x".repeat(2048)))]).await;
        let mut small = config();
        small.max_bytes = 1024;
        assert_eq!(
            fetch(&server.url("/big"), &small).await.unwrap_err(),
            FetchError::TooLarge
        );
        small.max_bytes = 4096;
        assert_eq!(
            fetch(&server.url("/big"), &small)
                .await
                .unwrap()
                .raw_body
                .len(),
            2048
        );
    }

    #[tokio::test]
    async fn a_slow_response_times_out_by_name() {
        let server = serve(vec![(
            "/slow",
            Route::text("late").delayed(Duration::from_millis(700)),
        )])
        .await;
        let mut quick = config();
        quick.timeout = Duration::from_millis(150);
        assert_eq!(
            fetch(&server.url("/slow"), &quick).await.unwrap_err(),
            FetchError::Timeout
        );
    }

    #[tokio::test]
    async fn an_aborted_fetch_is_cancelled_before_any_request() {
        let server = serve(vec![("/x", Route::text("body"))]).await;
        let abort = AbortController::default();
        abort.abort();
        assert_eq!(
            fetch_url(&server.url("/x"), &abort, &config())
                .await
                .unwrap_err(),
            FetchError::Cancelled
        );
        assert!(server.seen().is_empty());
    }

    #[tokio::test]
    async fn pdf_is_converted_by_pdftotext_and_leaves_no_temp_file() {
        let pdf = tiny_pdf("Hello from the PDF fixture");
        let home = crate::test_env::scratch_root()
            .join(format!("riff-pdf-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).unwrap();
        let _lock = TEST_ENV_LOCK.lock().unwrap();
        let _home = crate::test_env::HomeGuard::set(&home);
        let server = serve(vec![(
            "/doc.pdf",
            Route::new(200, "application/pdf", pdf.clone()),
        )])
        .await;
        let result = fetch(&server.url("/doc.pdf"), &config()).await;
        let leftovers = std::fs::read_dir(home.join("web-snapshots/tmp"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        let _ = std::fs::remove_dir_all(&home);
        match result {
            Ok(page) => {
                assert_eq!(page.content_type, "application/pdf");
                assert_eq!(page.raw_body, pdf);
                assert!(
                    page.text.contains("Hello from the PDF fixture"),
                    "{}",
                    page.text
                );
            }
            Err(FetchError::PdfConversionUnavailable) => {
                eprintln!("skipped: pdftotext is not installed");
            }
            Err(error) => panic!("unexpected pdf failure: {error}"),
        }
        assert_eq!(leftovers, 0, "temporary PDF was not removed");
    }

    fn tiny_pdf(text: &str) -> Vec<u8> {
        let stream = format!("BT /F1 18 Tf 20 100 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }
}
