//! `riff web search|fetch`: web search and verbatim page fetch for agents.
//!
//! A thin front end over `crate::web`, so ranking, SSRF policy, snapshots,
//! provider fallback and `range` continuation share one engine across CLI and
//! MCP. stdout carries only the result; every failure is one stderr line and a
//! distinct exit code.

use std::io::Write;
use std::time::Duration;

use serde_json::{Value, json};

use crate::runtime::AbortController;
use crate::settings::WebSettings;
use crate::web::providers::Freshness;
use crate::web::read_page::{Origin, PageRead, ReadError};
use crate::web::search::{SearchError, SearchOutcome};
use crate::web::snapshot::RangeSpec;

/// One stdout write stays under this many bytes; `--max-bytes` lowers it for
/// a host that cuts command output shorter (design 6.2).
pub(crate) const MAX_OUTPUT_BYTES: usize = 30_000;
/// Antigravity's `run_command` middle-truncates around 10 KB, so cap stdout to
/// stay inline even when `riff web` is called directly without PreToolUse.
pub(crate) const ANTIGRAVITY_MAX_OUTPUT_BYTES: usize = 8_000;
const MIN_OUTPUT_BYTES: usize = 2_000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TIMEOUT_SECS: f64 = 600.0;
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 20;

pub const HELP: &str = "\
Usage: riff web search <query...> [options]
       riff web fetch <url> [options]
       riff web reset [--session <id>]
       riff web doctor

Web search and verbatim page fetch, configured by $RIFF_HOME/config.json
(default ~/.riff; providers, rerank, key files) and the proxy environment.
Results go to stdout, errors to stderr.

Commands:
  search <query...>   Search every configured provider in parallel; words join by spaces
  fetch <url>         Print the page's original text, one segment at a time.
                      The output ends with the exact command for the next segment.
  reset               Clear this session's budgets and every provider cooldown
  doctor              Report configuration, keys, proxy and cooldowns

Options:
      --json             Print JSON instead of Markdown
      --timeout <secs>   Total time limit in seconds (default 15)
      --max-bytes <n>    Keep stdout under n bytes, 2000-30000 (default 30000;
                         8000 in Antigravity), for hosts that cut output shorter
      --limit <n>        search: maximum results, 1-20 (default 8)
      --freshness <w>    search: recency window (`day`, `week`, `month`, `year`)
      --allow-domain <d> search: only results from this domain (repeatable)
      --block-domain <d> search: never results from this domain (repeatable)
      --range <spec>     fetch: chars:START-[END], START-[END] or #heading
      --query <text>     fetch: what you are looking for (adds next-result hint if absent)
      --session <id>     The host agent's session id (default $RIFF_SESSION;
                         without one, a 6-hour window per working directory)
      --agent <name>     The calling host agent (`claude-code`, `antigravity`, `mcp`, ...)
  -h, --help             Show this help
      --                 Treat every later word as a query word or URL

Exit codes:
  0 success   1 other error   2 usage error (incl. invalid or out-of-range --range)
  3 configuration missing/invalid   4 refused (URL policy, session budget)
  5 network error or every provider failed   124 timeout
";

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Command {
    Search {
        query: String,
        limit: usize,
        freshness: Option<Freshness>,
        allowed_domains: Vec<String>,
        blocked_domains: Vec<String>,
    },
    Fetch {
        url: String,
        range: Option<RangeSpec>,
        query: Option<String>,
    },
    Reset,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Invocation {
    pub command: Command,
    pub json: bool,
    pub timeout: Duration,
    pub max_bytes: Option<usize>,
    pub session: Option<String>,
    pub agent: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Parsed {
    Help,
    Run(Invocation),
}

/// Exit codes, documented in [`HELP`].
pub mod exit {
    pub const OTHER: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const CONFIG: i32 = 3;
    pub const REFUSED: i32 = 4;
    pub const NETWORK: i32 = 5;
    pub const TIMEOUT: i32 = 124;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub code: i32,
    pub message: String,
}

impl Failure {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// `args` are the words after `web`.
pub(crate) fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut json = false;
    let mut help = false;
    let mut timeout = DEFAULT_TIMEOUT;
    let mut max_bytes = None;
    let mut limit = None;
    let mut freshness = None;
    let mut range = None;
    let mut query = None;
    let mut session = None;
    let mut agent = None;
    let mut allowed_domains = Vec::new();
    let mut blocked_domains = Vec::new();
    let mut positional = Vec::new();
    let mut options = true;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if !options || !arg.starts_with('-') || arg == "-" {
            positional.push(arg.to_string());
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg, None),
        };
        let mut value = || -> Result<String, String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            let value = args
                .get(index)
                .ok_or_else(|| format!("{flag} requires a value"))?;
            index += 1;
            Ok(value.clone())
        };
        match flag {
            "--" => options = false,
            "-h" | "--help" if inline.is_none() => help = true,
            "--json" if inline.is_none() => json = true,
            "--timeout" => timeout = parse_timeout(&value()?)?,
            "--max-bytes" => max_bytes = Some(parse_max_bytes(&value()?)?),
            "--limit" => limit = Some(parse_limit(&value()?)?),
            "--freshness" => freshness = Some(Freshness::parse_str(&value()?)?),
            "--range" => range = Some(parse_range(&value()?)?),
            "--query" => query = Some(non_empty("--query", value()?)?),
            "--session" => session = Some(non_empty("--session", value()?)?),
            "--agent" => agent = Some(non_empty("--agent", value()?)?),
            "--allow-domain" => allowed_domains.push(parse_domain("--allow-domain", &value()?)?),
            "--block-domain" => blocked_domains.push(parse_domain("--block-domain", &value()?)?),
            _ => return Err(format!("unknown option `{arg}`")),
        }
    }
    if help {
        return Ok(Parsed::Help);
    }
    let mut positional = positional.into_iter();
    let command = match positional.next().as_deref() {
        Some("search") => {
            if range.is_some() {
                return Err("--range only applies to `fetch`".to_string());
            }
            if query.is_some() {
                return Err("--query only applies to `fetch`".to_string());
            }
            let query = positional.collect::<Vec<_>>().join(" ");
            if query.trim().is_empty() {
                return Err("`search` requires a <query>".to_string());
            }
            Command::Search {
                query,
                limit: limit.unwrap_or(DEFAULT_LIMIT),
                freshness,
                allowed_domains,
                blocked_domains,
            }
        }
        Some("fetch") => {
            if limit.is_some() {
                return Err("--limit only applies to `search`".to_string());
            }
            if freshness.is_some() {
                return Err("--freshness only applies to `search`".to_string());
            }
            if !allowed_domains.is_empty() || !blocked_domains.is_empty() {
                return Err("--allow-domain / --block-domain only apply to `search`".to_string());
            }
            let Some(url) = positional.next() else {
                return Err("`fetch` requires a <url>".to_string());
            };
            if let Some(extra) = positional.next() {
                return Err(format!("unexpected argument `{extra}`"));
            }
            if reqwest::Url::parse(&url).is_err() {
                return Err(format!("invalid URL `{url}`"));
            }
            Command::Fetch { url, range, query }
        }
        Some("reset") => {
            if let Some(extra) = positional.next() {
                return Err(format!("unexpected argument `{extra}`"));
            }
            if limit.is_some()
                || freshness.is_some()
                || range.is_some()
                || query.is_some()
                || max_bytes.is_some()
                || json
            {
                return Err("`reset` takes only --session".to_string());
            }
            Command::Reset
        }
        Some("decisions") => {
            return Err("`decisions` has been removed (Decision Provider retired)".to_string());
        }
        Some(other) => {
            return Err(format!(
                "unknown command `{other}`: expected `search`, `fetch` or `reset`"
            ));
        }
        None => {
            return Err("missing command: expected `search`, `fetch` or `reset`".to_string());
        }
    };
    Ok(Parsed::Run(Invocation {
        command,
        json,
        timeout,
        max_bytes,
        session,
        agent,
    }))
}

pub(crate) fn resolve_max_bytes(explicit: Option<usize>, agent: Option<&str>) -> usize {
    if let Some(bytes) = explicit {
        return bytes;
    }
    match agent {
        Some("antigravity") => ANTIGRAVITY_MAX_OUTPUT_BYTES,
        Some(_) => MAX_OUTPUT_BYTES,
        None if in_antigravity_env() => ANTIGRAVITY_MAX_OUTPUT_BYTES,
        None => MAX_OUTPUT_BYTES,
    }
}

fn in_antigravity_env() -> bool {
    env_non_empty("ANTIGRAVITY_AGENT")
        && !env_non_empty("CLAUDECODE")
        && !env_non_empty("CODEX_SESSION_ID")
        && !env_non_empty("RIFF_SESSION")
}

fn env_non_empty(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
}

fn non_empty(flag: &str, value: String) -> Result<String, String> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(format!("{flag} requires a non-empty value"));
    }
    Ok(value)
}

fn parse_domain(flag: &str, raw: &str) -> Result<String, String> {
    let domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let valid = !domain.is_empty()
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    if !valid {
        return Err(format!(
            "invalid {flag} `{raw}`: expected a domain like example.com"
        ));
    }
    Ok(domain)
}

fn parse_timeout(raw: &str) -> Result<Duration, String> {
    match raw.parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs > 0.0 && secs <= MAX_TIMEOUT_SECS => {
            Ok(Duration::from_secs_f64(secs))
        }
        _ => Err(format!(
            "invalid --timeout `{raw}`: expected seconds in (0, {MAX_TIMEOUT_SECS}]"
        )),
    }
}

fn parse_max_bytes(raw: &str) -> Result<usize, String> {
    match raw.parse::<usize>() {
        Ok(bytes) if bytes >= MIN_OUTPUT_BYTES => Ok(bytes.min(MAX_OUTPUT_BYTES)),
        _ => Err(format!(
            "invalid --max-bytes `{raw}`: expected {MIN_OUTPUT_BYTES}-{MAX_OUTPUT_BYTES}"
        )),
    }
}

fn parse_limit(raw: &str) -> Result<usize, String> {
    match raw.parse::<usize>() {
        Ok(limit) if (1..=MAX_LIMIT).contains(&limit) => Ok(limit),
        _ => Err(format!("invalid --limit `{raw}`: expected 1-{MAX_LIMIT}")),
    }
}

fn parse_range(raw: &str) -> Result<RangeSpec, String> {
    let spec = if raw.starts_with(|c: char| c.is_ascii_digit()) {
        format!("chars:{raw}")
    } else {
        raw.to_string()
    };
    match crate::web::snapshot::parse_range(Some(&spec)) {
        Ok(Some(range)) => Ok(range),
        _ => Err(format!(
            "invalid --range `{raw}`: expected chars:START-[END], START-[END] or #heading"
        )),
    }
}

/// `riff web …`: `args` are the words after `web`.
pub fn run(args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("doctor") {
        if args.len() > 1 {
            eprintln!("riff web: `doctor` takes no arguments");
            return exit::USAGE;
        }
        return super::doctor::doctor();
    }
    let mut invocation = match parse(args) {
        Ok(Parsed::Help) => {
            print!("{HELP}");
            return 0;
        }
        Ok(Parsed::Run(invocation)) => invocation,
        Err(message) => {
            eprintln!("riff web: {message}\nRun `riff web --help` for usage.");
            return exit::USAGE;
        }
    };
    invocation.max_bytes = Some(resolve_max_bytes(
        invocation.max_bytes,
        invocation.agent.as_deref(),
    ));
    crate::net::install_crypto_provider();
    let config = match crate::home::load_config(None) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("riff web: {error}");
            return exit::CONFIG;
        }
    };
    let Some(web) = config.web.clone() else {
        eprintln!(
            "riff web: no `web` section in {}",
            crate::home::config_path().display()
        );
        return exit::CONFIG;
    };
    crate::runtime::set_config(Some(config));
    crate::service_health::set_inline_probes(true);
    let cwd = std::env::current_dir().unwrap_or_default();
    let id = crate::state::SessionId::resolve(
        invocation.session.as_deref(),
        &cwd,
        std::time::SystemTime::now(),
    );
    let session = match crate::state::Session::load(id) {
        Ok(session) => session,
        Err(error) => {
            eprintln!(
                "riff web: cannot open session state under {}: {error}",
                crate::state::state_dir().display()
            );
            return exit::OTHER;
        }
    };
    if invocation.command == Command::Reset {
        return match session.reset() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("riff web: cannot reset session state: {error}");
                exit::OTHER
            }
        };
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("riff web: cannot start the async runtime: {error}");
            return exit::OTHER;
        }
    };
    let result = runtime.block_on(execute(&invocation, &web, None));
    runtime.shutdown_background();
    if let Err(error) = session.store() {
        eprintln!("riff web: cannot store session state: {error}");
    }
    match result {
        Ok(output) => {
            let mut stdout = std::io::stdout().lock();
            if stdout
                .write_all(output.as_bytes())
                .and_then(|()| stdout.flush())
                .is_err()
            {
                return exit::OTHER;
            }
            0
        }
        Err(failure) => {
            eprintln!("riff web: {}", failure.message);
            failure.code
        }
    }
}

/// Executes a `riff web search|fetch` invocation in-process on the shared
/// persistent runtime and returns its rendered text (used by `riff mcp`).
pub fn run_capture(args: &[String]) -> Result<String, (i32, String)> {
    run_capture_with_structured(args).map(|(text, _)| text)
}

/// Executes a `riff web search|fetch` invocation in-process on the shared
/// persistent runtime and returns both Markdown text and structured JSON output
/// for MCP `structuredContent` without performing duplicate network I/O.
pub fn run_capture_with_structured(
    args: &[String],
) -> Result<(String, Option<Value>), (i32, String)> {
    let mut invocation = match parse(args) {
        Ok(Parsed::Help) => return Ok((HELP.to_string(), None)),
        Ok(Parsed::Run(inv)) => inv,
        Err(msg) => return Err((exit::USAGE, msg)),
    };
    invocation.max_bytes = Some(resolve_max_bytes(
        invocation.max_bytes,
        invocation.agent.as_deref(),
    ));
    crate::net::install_crypto_provider();
    let config = crate::home::load_config(None).map_err(|e| (exit::CONFIG, e.to_string()))?;
    let Some(web) = config.web.clone() else {
        return Err((
            exit::CONFIG,
            format!(
                "no `web` section in {}",
                crate::home::config_path().display()
            ),
        ));
    };
    crate::runtime::set_config(Some(config));
    crate::service_health::set_inline_probes(true);
    let cwd = std::env::current_dir().unwrap_or_default();
    let id = crate::state::SessionId::resolve(
        invocation.session.as_deref(),
        &cwd,
        std::time::SystemTime::now(),
    );
    let session = crate::state::Session::load(id).map_err(|e| (exit::OTHER, e.to_string()))?;
    if invocation.command == Command::Reset {
        session.reset().map_err(|e| (exit::OTHER, e.to_string()))?;
        return Ok((String::new(), Some(json!({"reset": true}))));
    }
    let result = riff_core::runtime::block_on(execute_with_structured(&invocation, &web, None));
    let _ = session.store();
    result.map_err(|f| (f.code, f.message))
}

#[derive(Clone, Copy)]
struct Format {
    json: bool,
    max_bytes: usize,
}

pub(crate) async fn execute(
    invocation: &Invocation,
    web: &WebSettings,
    test_config: Option<crate::web::fetcher::FetchConfig>,
) -> Result<String, Failure> {
    execute_with_structured(invocation, web, test_config)
        .await
        .map(|(text, _)| text)
}

async fn execute_with_structured(
    invocation: &Invocation,
    web: &WebSettings,
    test_config: Option<crate::web::fetcher::FetchConfig>,
) -> Result<(String, Option<Value>), Failure> {
    let abort = AbortController::default();
    let format = Format {
        json: invocation.json,
        max_bytes: invocation.max_bytes.unwrap_or(MAX_OUTPUT_BYTES),
    };
    let work = async {
        match &invocation.command {
            Command::Search {
                query,
                limit,
                freshness,
                allowed_domains,
                blocked_domains,
            } => {
                search(
                    query,
                    *limit,
                    *freshness,
                    allowed_domains,
                    blocked_domains,
                    web,
                    &abort,
                    format,
                )
                .await
            }
            Command::Fetch { url, range, query } => {
                fetch(
                    url,
                    range.as_ref(),
                    query.as_deref(),
                    web,
                    &abort,
                    test_config,
                    format,
                )
                .await
            }
            Command::Reset => Ok((String::new(), Some(json!({"reset": true})))),
        }
    };
    match tokio::time::timeout(invocation.timeout, work).await {
        Ok(result) => result,
        Err(_) => {
            abort.abort();
            Err(Failure::new(
                exit::TIMEOUT,
                format!(
                    "timeout: no result within {}s (raise it with --timeout)",
                    invocation.timeout.as_secs_f64()
                ),
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn search(
    query: &str,
    limit: usize,
    freshness: Option<Freshness>,
    allowed_domains: &[String],
    blocked_domains: &[String],
    web: &WebSettings,
    abort: &AbortController,
    format: Format,
) -> Result<(String, Option<Value>), Failure> {
    let rerank = crate::web::rerank_client(web);
    let outcome = crate::web::search::search_with_options(
        query,
        allowed_domains,
        blocked_domains,
        limit,
        freshness,
        web,
        rerank.as_ref(),
        abort,
    )
    .await
    .map_err(search_failure)?;
    let rendered = render_search(query, &outcome, format.json, format.max_bytes);
    let structured = search_value(query, &outcome, outcome.hits.len(), 0);
    Ok((rendered, Some(structured)))
}

fn search_failure(error: SearchError) -> Failure {
    let code = match &error {
        SearchError::NoProviders => exit::CONFIG,
        SearchError::Budget(_) => exit::REFUSED,
        SearchError::Unavailable(_) => exit::NETWORK,
        SearchError::Cancelled => exit::OTHER,
    };
    let message = match &error {
        SearchError::Unavailable(_) => format!("all search providers failed: {error}"),
        _ => error.to_string(),
    };
    Failure::new(code, message)
}

pub(crate) fn render_search(
    query: &str,
    outcome: &SearchOutcome,
    json: bool,
    max_bytes: usize,
) -> String {
    let mut shown = outcome.hits.len();
    loop {
        let omitted = outcome.hits.len() - shown;
        let output = if json {
            search_json(query, outcome, shown, omitted)
        } else {
            search_markdown(outcome, shown, omitted, max_bytes)
        };
        if output.len() <= max_bytes || shown == 0 {
            return output;
        }
        shown -= 1;
    }
}

fn search_markdown(
    outcome: &SearchOutcome,
    shown: usize,
    omitted: usize,
    max_bytes: usize,
) -> String {
    let mut output = String::new();
    if outcome.hits.is_empty() {
        output.push_str("No results found.\n");
    }
    for (index, hit) in outcome.hits.iter().take(shown).enumerate() {
        output.push_str(&format!(
            "{}. **{}**\n   {}\n",
            index + 1,
            hit.title,
            hit.url
        ));
        let mut meta = format!("   sources: {}", hit.providers.join(", "));
        if let Some(date) = &hit.published_at {
            meta.push_str(&format!(" · published {date}"));
        }
        output.push_str(&meta);
        output.push('\n');
        if !hit.snippet.is_empty() {
            output.push_str(&format!("   {}\n", hit.snippet));
        }
        output.push('\n');
    }
    if omitted > 0 {
        output.push_str(&format!(
            "[{omitted} more results omitted to stay under {max_bytes} bytes]\n"
        ));
    }
    output.push_str(&format!("[searched: {}", outcome.providers_used.join(", ")));
    if !outcome.failures.is_empty() {
        let failures = outcome
            .failures
            .iter()
            .map(|failure| {
                let cooling = if failure.cooling_down {
                    " (cooling down)"
                } else {
                    ""
                };
                format!("{} {}{cooling}", failure.provider, failure.reason)
            })
            .collect::<Vec<_>>();
        output.push_str(&format!(" — failed: {}", failures.join(", ")));
    }
    output.push_str("]\n");
    output
}

fn search_value(query: &str, outcome: &SearchOutcome, shown: usize, omitted: usize) -> Value {
    let results = outcome
        .hits
        .iter()
        .take(shown)
        .map(|hit| {
            json!({
                "title": hit.title,
                "url": hit.url,
                "snippet": hit.snippet,
                "published_at": hit.published_at,
                "providers": hit.providers,
            })
        })
        .collect::<Vec<_>>();
    let failures = outcome
        .failures
        .iter()
        .map(|failure| {
            json!({
                "provider": failure.provider,
                "reason": failure.reason,
                "cooling_down": failure.cooling_down,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "query": query,
        "results": results,
        "omitted": omitted,
        "providers_used": outcome.providers_used,
        "failures": failures,
        "reranked": outcome.reranked,
        "freshness": outcome.freshness,
    })
}

fn search_json(query: &str, outcome: &SearchOutcome, shown: usize, omitted: usize) -> String {
    let value = search_value(query, outcome, shown, omitted);
    format!("{value}\n")
}

async fn fetch(
    url: &str,
    range: Option<&RangeSpec>,
    query: Option<&str>,
    web: &WebSettings,
    abort: &AbortController,
    test_config: Option<crate::web::fetcher::FetchConfig>,
    format: Format,
) -> Result<(String, Option<Value>), Failure> {
    let mut page = crate::web::read_page::read_page(url, range, web, abort, test_config)
        .await
        .map_err(read_failure)?;
    if let Some(query) = query {
        page.next_hint = deterministic_page_hint(query, &page);
    }
    render_fetch_with_structured(url, &page, format.json, format.max_bytes)
}

/// Zero-latency lexical check replacing remote `web.page_answers`: when a fresh
/// page contains none of the query's significant keywords (`>= 3` chars),
/// points to the next search candidate as a non-binding hint.
fn deterministic_page_hint(query: &str, page: &PageRead) -> Option<String> {
    if page.origin != Origin::Fresh {
        return None;
    }
    let tokens: Vec<String> = query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .map(str::to_lowercase)
        .filter(|tok| tok.chars().count() >= 3)
        .take(8)
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let body_lower = page.selected.text.to_lowercase();
    if tokens.iter().any(|tok| body_lower.contains(tok.as_str())) {
        return None;
    }
    crate::web::search::next_candidate_excluding(&[
        &page.snapshot.metadata.url,
        &page.snapshot.metadata.final_url,
    ])
}

fn read_failure(error: ReadError) -> Failure {
    let code = match &error {
        ReadError::Target(_) | ReadError::Budget(_) => exit::REFUSED,
        ReadError::Range(_) => exit::USAGE,
        ReadError::Fetch(failure) if !failure.attempts.is_empty() => exit::NETWORK,
        ReadError::Fetch(failure) => {
            let reason = failure.direct.as_str();
            if reason.starts_with("proxy_unconfigured") {
                exit::CONFIG
            } else if [
                "denied_",
                "content_type_denied",
                "too_large",
                "too_many_redirects",
            ]
            .iter()
            .any(|prefix| reason.starts_with(prefix))
            {
                exit::REFUSED
            } else if reason.starts_with("snapshot_error") || reason == "cancelled" {
                exit::OTHER
            } else {
                exit::NETWORK
            }
        }
    };
    Failure::new(code, error.to_string())
}

fn render_fetch_with_structured(
    url: &str,
    page: &PageRead,
    json: bool,
    max_bytes: usize,
) -> Result<(String, Option<Value>), Failure> {
    let chars = page.selected.text.chars().collect::<Vec<_>>();
    let mut len = chars.len();
    loop {
        let body = chars[..len].iter().collect::<String>();
        let end = page.selected.start + len;
        let structured = fetch_value(url, page, &body, end, max_bytes);
        let output = if json {
            format!("{structured}\n")
        } else {
            fetch_markdown(url, page, &body, end, max_bytes)
        };
        if output.len() <= max_bytes && (len > 0 || chars.is_empty()) {
            return Ok((output, Some(structured)));
        }
        if len == 0 {
            return Err(Failure::new(
                exit::USAGE,
                format!(
                    "max_bytes_too_small: the header and continuation command for this URL take {} bytes, leaving no room for page text under {max_bytes}",
                    output.len()
                ),
            ));
        }
        let scaled = (len as u128 * max_bytes as u128 / output.len() as u128) as usize;
        len = scaled.min(len - 1);
    }
}

fn origin_name(origin: Origin) -> &'static str {
    match origin {
        Origin::Fresh => "fresh",
        Origin::Cached => "cached",
        Origin::Continuation => "continuation",
    }
}

pub(crate) fn next_command(url: &str, end: usize, json: bool, max_bytes: usize) -> String {
    let mut command = format!(
        "riff web fetch {} --range {end}-",
        crate::runtime::shell_quote(url)
    );
    if max_bytes < MAX_OUTPUT_BYTES {
        command.push_str(&format!(" --max-bytes {max_bytes}"));
    }
    if json {
        command.push_str(" --json");
    }
    command
}

fn fetch_markdown(url: &str, page: &PageRead, body: &str, end: usize, max_bytes: usize) -> String {
    let metadata = &page.snapshot.metadata;
    let total = page.selected.total;
    let mut output = format!(
        "{}  (fetched {} by {}; status {}; {}; {})\n",
        metadata.final_url,
        metadata.fetched_at.to_rfc3339(),
        metadata.fetched_by,
        metadata.status,
        metadata.content_type,
        origin_name(page.origin),
    );
    if let Some(reason) = &page.direct_reason {
        output.push_str(&format!("[direct fetch failed: {reason}]\n"));
    }
    if page.challenge_fallback_failed {
        output.push_str("[provider fallback failed; serving the direct fetch]\n");
    }
    if let Some(section) = &page.selected.section {
        output.push_str(&format!("[section: {section}]\n"));
    }
    output.push_str(&format!(
        "[chars {}–{end} of {total}]\n\n<web_content source=\"{}\">\n{body}\n</web_content>\n\n",
        page.selected.start, metadata.final_url,
    ));
    if end < total {
        output.push_str(&format!(
            "[next segment: {}]\n",
            next_command(url, end, false, max_bytes)
        ));
    } else {
        output.push_str("[end of page]\n");
    }
    if let Some(next) = &page.next_hint {
        output.push_str(&format!(
            "[page may not answer the query — consider fetching: {next}]\n"
        ));
    }
    output
}

fn fetch_value(url: &str, page: &PageRead, body: &str, end: usize, max_bytes: usize) -> Value {
    let metadata = &page.snapshot.metadata;
    let total = page.selected.total;
    let next = (end < total).then(|| {
        json!({
            "range": format!("{end}-"),
            "command": next_command(url, end, true, max_bytes),
        })
    });
    json!({
        "url": url,
        "final_url": metadata.final_url,
        "status": metadata.status,
        "content_type": metadata.content_type,
        "fetched_at": metadata.fetched_at.to_rfc3339(),
        "fetched_by": metadata.fetched_by,
        "origin": origin_name(page.origin),
        "direct_fetch_failed": page.direct_reason,
        "provider_fallback_failed": page.challenge_fallback_failed,
        "section": page.selected.section,
        "total_chars": total,
        "start": page.selected.start,
        "end": end,
        "content": body,
        "next": next,
        "may_not_answer_next": page.next_hint,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::web::search::{SearchFailure, SearchHit};
    use crate::web::test_support::{
        Route, WebSettingsGuard, key_file, only_mocked_providers, serve,
    };
    use crate::web::{budget, fetcher::FetchConfig, provider_health};

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    fn run_of(words: &[&str]) -> Invocation {
        match parse(&args(words)) {
            Ok(Parsed::Run(invocation)) => invocation,
            other => panic!("{words:?}: {other:?}"),
        }
    }

    #[test]
    fn search_joins_query_words_and_supports_freshness() {
        let invocation = run_of(&["search", "rust", "async", "book"]);
        assert_eq!(
            invocation,
            Invocation {
                command: Command::Search {
                    query: "rust async book".to_string(),
                    limit: 8,
                    freshness: None,
                    allowed_domains: Vec::new(),
                    blocked_domains: Vec::new(),
                },
                json: false,
                timeout: Duration::from_secs(15),
                max_bytes: None,
                session: None,
                agent: None,
            }
        );

        let with_freshness = run_of(&["search", "rust", "release", "--freshness", "month"]);
        assert!(matches!(
            with_freshness.command,
            Command::Search {
                freshness: Some(Freshness::Month),
                ..
            }
        ));
    }

    #[test]
    fn max_bytes_lowers_the_cap_and_never_raises_it() {
        assert_eq!(
            run_of(&["search", "q", "--max-bytes", "8000"]).max_bytes,
            Some(8_000)
        );
        assert_eq!(
            run_of(&["fetch", "https://e.com/", "--max-bytes=2000"]).max_bytes,
            Some(2_000)
        );
        assert_eq!(
            run_of(&["search", "q", "--max-bytes", "64000"]).max_bytes,
            Some(MAX_OUTPUT_BYTES)
        );
        for bad in ["1999", "0", "-1", "8k", ""] {
            let error = parse(&args(&["search", "q", "--max-bytes", bad])).unwrap_err();
            assert!(error.contains("expected 2000-30000"), "{bad}: {error}");
        }
        assert!(parse(&args(&["reset", "--max-bytes", "8000"])).is_err());
    }

    #[test]
    fn resolve_max_bytes_caps_antigravity_without_affecting_nested_hosts() {
        use crate::test_env::{EnvVarGuard, TEST_ENV_LOCK};
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _agy = EnvVarGuard::unset("ANTIGRAVITY_AGENT");
        let _claude = EnvVarGuard::unset("CLAUDECODE");
        let _codex = EnvVarGuard::unset("CODEX_SESSION_ID");
        let _riff = EnvVarGuard::unset("RIFF_SESSION");

        assert_eq!(resolve_max_bytes(None, None), MAX_OUTPUT_BYTES);
        assert_eq!(
            resolve_max_bytes(None, Some("antigravity")),
            ANTIGRAVITY_MAX_OUTPUT_BYTES
        );
        assert_eq!(
            resolve_max_bytes(None, Some("claude-code")),
            MAX_OUTPUT_BYTES
        );
        assert_eq!(resolve_max_bytes(Some(12_000), Some("antigravity")), 12_000);

        {
            let _agy = EnvVarGuard::set("ANTIGRAVITY_AGENT", "1");
            assert_eq!(resolve_max_bytes(None, None), ANTIGRAVITY_MAX_OUTPUT_BYTES);
            assert_eq!(resolve_max_bytes(Some(20_000), None), 20_000);
            assert_eq!(resolve_max_bytes(None, Some("pi")), MAX_OUTPUT_BYTES);
            {
                let _claude = EnvVarGuard::set("CLAUDECODE", "1");
                assert_eq!(resolve_max_bytes(None, None), MAX_OUTPUT_BYTES);
            }
            {
                let _codex = EnvVarGuard::set("CODEX_SESSION_ID", "t-1");
                assert_eq!(resolve_max_bytes(None, None), MAX_OUTPUT_BYTES);
            }
            {
                let _riff = EnvVarGuard::set("RIFF_SESSION", "s-1");
                assert_eq!(resolve_max_bytes(None, None), MAX_OUTPUT_BYTES);
            }
        }
        assert_eq!(resolve_max_bytes(None, None), MAX_OUTPUT_BYTES);
    }

    #[test]
    fn options_are_accepted_anywhere_in_both_forms() {
        let invocation = run_of(&["--json", "search", "q", "--limit", "3", "--timeout=2.5"]);
        assert!(invocation.json);
        assert_eq!(invocation.timeout, Duration::from_millis(2500));
        assert_eq!(
            invocation.command,
            Command::Search {
                query: "q".to_string(),
                limit: 3,
                freshness: None,
                allowed_domains: Vec::new(),
                blocked_domains: Vec::new(),
            }
        );

        let invocation = run_of(&["fetch", "https://example.com/a", "--range", "100-200"]);
        assert_eq!(
            invocation.command,
            Command::Fetch {
                url: "https://example.com/a".to_string(),
                range: Some(RangeSpec::Chars {
                    start: 100,
                    end: Some(200)
                }),
                query: None,
            }
        );
    }

    #[test]
    fn the_option_terminator_keeps_dashed_words_in_the_query() {
        let invocation = run_of(&["search", "--", "--json", "-x"]);
        assert!(!invocation.json);
        assert_eq!(
            invocation.command,
            Command::Search {
                query: "--json -x".to_string(),
                limit: 8,
                freshness: None,
                allowed_domains: Vec::new(),
                blocked_domains: Vec::new(),
            }
        );
    }

    #[test]
    fn domain_session_agent_and_query_options_parse() {
        let invocation = run_of(&[
            "search",
            "q",
            "--allow-domain",
            "Docs.RS.",
            "--allow-domain=crates.io",
            "--block-domain",
            "pinterest.com",
            "--session",
            "abc",
            "--agent",
            "claude-code",
        ]);
        assert_eq!(
            invocation.command,
            Command::Search {
                query: "q".to_string(),
                limit: 8,
                freshness: None,
                allowed_domains: vec!["docs.rs".to_string(), "crates.io".to_string()],
                blocked_domains: vec!["pinterest.com".to_string()],
            }
        );
        assert_eq!(invocation.session.as_deref(), Some("abc"));
        assert_eq!(invocation.agent.as_deref(), Some("claude-code"));

        let invocation = run_of(&["fetch", "https://e.com/", "--query", "how to pin a version"]);
        assert!(matches!(
            invocation.command,
            Command::Fetch { query: Some(ref q), .. } if q == "how to pin a version"
        ));
        assert_eq!(run_of(&["reset", "--session", "x"]).command, Command::Reset);
    }

    #[test]
    fn new_options_are_rejected_where_they_do_not_apply() {
        for (words, expected) in [
            (vec!["search", "q", "--query", "x"], "--query only applies"),
            (
                vec!["fetch", "https://e.com/", "--freshness", "day"],
                "--freshness only applies",
            ),
            (
                vec!["search", "q", "--freshness", "decade"],
                "invalid --freshness",
            ),
            (
                vec!["fetch", "https://e.com/", "--allow-domain", "a.com"],
                "only apply to `search`",
            ),
            (
                vec!["search", "q", "--allow-domain", "https://a.com/x"],
                "invalid --allow-domain",
            ),
            (vec!["search", "q", "--session", " "], "non-empty"),
            (vec!["reset", "--json"], "takes only --session"),
            (vec!["reset", "extra"], "unexpected argument"),
            (vec!["decisions"], "has been removed"),
        ] {
            let error = parse(&args(&words)).unwrap_err();
            assert!(error.contains(expected), "{words:?}: {error}");
        }
    }

    #[test]
    fn help_wins_over_everything_else() {
        for words in [
            vec!["--help"],
            vec!["-h"],
            vec!["search", "--help"],
            vec!["fetch", "-h"],
            vec![],
        ] {
            let parsed = parse(&args(&words));
            if words.is_empty() {
                assert!(parsed.is_err());
            } else {
                assert_eq!(parsed, Ok(Parsed::Help), "{words:?}");
            }
        }
        assert!(HELP.contains("--freshness"));
    }

    #[test]
    fn a_usage_error_exits_two_before_any_setup() {
        assert_eq!(run(&args(&["search"])), exit::USAGE);
        assert_eq!(run(&args(&["search", "q", "--nope"])), exit::USAGE);
        assert_eq!(run(&args(&["decisions"])), exit::USAGE);
        assert_eq!(run(&args(&["--help"])), 0);
    }

    // ── search rendering ───────────────────────────────────────

    fn hit(index: usize, snippet: &str) -> SearchHit {
        SearchHit {
            title: format!("Title {index}"),
            url: format!("https://example.com/{index}"),
            snippet: snippet.to_string(),
            published_at: (index == 1).then(|| "2026-08-01".to_string()),
            providers: vec!["exa".to_string(), "tavily".to_string()],
            provider_count: 2,
            rrf_rank: index,
        }
    }

    fn outcome(hits: Vec<SearchHit>) -> SearchOutcome {
        SearchOutcome {
            hits,
            failures: vec![SearchFailure {
                provider: "brave".to_string(),
                reason: "rate_limited".to_string(),
                cooling_down: true,
            }],
            providers_used: vec!["exa".to_string(), "tavily".to_string()],
            all_failed: false,
            reranked: false,
            freshness: Some("week"),
        }
    }

    #[test]
    fn search_markdown_lists_title_url_sources_and_snippet() {
        let rendered = render_search(
            "q",
            &outcome(vec![hit(1, "first"), hit(2, "")]),
            false,
            MAX_OUTPUT_BYTES,
        );
        assert_eq!(
            rendered,
            "1. **Title 1**\n   https://example.com/1\n   sources: exa, tavily · published 2026-08-01\n   first\n\n\
             2. **Title 2**\n   https://example.com/2\n   sources: exa, tavily\n\n\
             [searched: exa, tavily — failed: brave rate_limited (cooling down)]\n"
        );
        let empty = render_search("q", &outcome(Vec::new()), false, MAX_OUTPUT_BYTES);
        assert!(empty.starts_with("No results found.\n"), "{empty}");
    }

    #[test]
    fn search_json_has_results_and_provider_status() {
        let rendered = render_search("q", &outcome(vec![hit(1, "first")]), true, MAX_OUTPUT_BYTES);
        let value: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["query"], "q");
        assert_eq!(value["omitted"], 0);
        assert_eq!(value["freshness"], "week");
        assert_eq!(
            value["results"][0],
            json!({
                "title": "Title 1",
                "url": "https://example.com/1",
                "snippet": "first",
                "published_at": "2026-08-01",
                "providers": ["exa", "tavily"],
            })
        );
        assert_eq!(value["providers_used"], json!(["exa", "tavily"]));
        assert_eq!(
            value["failures"],
            json!([{"provider": "brave", "reason": "rate_limited", "cooling_down": true}])
        );
    }

    #[test]
    fn search_output_drops_trailing_hits_to_stay_under_the_cap() {
        let big = "x".repeat(4_000);
        let hits = (1..=20).map(|index| hit(index, &big)).collect::<Vec<_>>();
        for json in [false, true] {
            let rendered = render_search("q", &outcome(hits.clone()), json, MAX_OUTPUT_BYTES);
            assert!(rendered.len() <= MAX_OUTPUT_BYTES, "{}", rendered.len());
        }
    }

    // ── against local mocks ────────────────────────────────────

    struct Env {
        _health: std::sync::MutexGuard<'static, ()>,
        _settings: WebSettingsGuard,
    }

    fn env(_name: &str, web: &WebSettings) -> Env {
        let settings = WebSettingsGuard::install(web.clone());
        let health = provider_health::test_lock();
        budget::reset();
        Env {
            _health: health,
            _settings: settings,
        }
    }

    fn settings(value: Value) -> WebSettings {
        serde_json::from_value(value).unwrap()
    }

    async fn exec(words: &[&str], web: &WebSettings) -> Result<String, Failure> {
        execute(&run_of(words), web, Some(FetchConfig::for_local_mock())).await
    }

    fn page_text() -> String {
        (0..50)
            .map(|line| format!("line {line:04} {}\n", "y".repeat(39)))
            .collect()
    }

    #[tokio::test]
    async fn fetch_reads_segment_by_segment_to_the_end_and_supports_html_heading_range() {
        let web = settings(json!({"maxReturnChars": 1000, "fetchFallback": []}));
        let _env = env("segments", &web);
        let text = page_text();
        let total = text.chars().count();
        let html = format!(
            "<html><body><h1>Overview</h1><p>Intro body</p><h2>API Reference</h2><p>{}</p><h2>Footer</h2><p>End</p></body></html>",
            "Exact API details. ".repeat(15)
        );
        let server = serve(vec![
            ("/doc", Route::text(&text)),
            ("/html", Route::html(&html)),
        ])
        .await;
        let url = server.url("/doc");

        let first = exec(&["fetch", &url], &web).await.unwrap();
        assert!(first.contains(&format!("[chars 0–1000 of {total}]")));
        let middle = exec(&["fetch", &url, "--range", "1000-"], &web)
            .await
            .unwrap();
        assert!(middle.contains("continuation"));
        let last = exec(&["fetch", &url, "--range", "2000-"], &web)
            .await
            .unwrap();
        assert!(last.ends_with("[end of page]\n"));
        assert_eq!(server.hits("/doc"), 1);

        // Verify HTML -> ATX Markdown -> `--range #api-reference` works end-to-end!
        let html_url = server.url("/html");
        let _ = exec(&["fetch", &html_url], &web).await.unwrap();
        let section = exec(&["fetch", &html_url, "--range", "#api-reference"], &web)
            .await
            .unwrap();
        assert!(section.contains("[section: API Reference]"), "{section}");
        assert!(section.contains("Exact API details"), "{section}");
        assert!(!section.contains("Intro body"), "{section}");
    }

    #[tokio::test]
    async fn fetch_failures_have_distinct_exit_codes_and_reasons() {
        let web = settings(json!({"fetchFallback": []}));
        let _env = env("errors", &web);
        let server = serve(vec![
            ("/missing", Route::new(404, "text/plain", "gone")),
            (
                "/slow",
                Route::text(&page_text()).delayed(Duration::from_secs(5)),
            ),
        ])
        .await;

        let missing = exec(&["fetch", &server.url("/missing")], &web)
            .await
            .unwrap_err();
        assert_eq!(missing.code, exit::NETWORK);
        assert_eq!(missing.message, "fetch_failed: riff http_404");

        let refused = execute(
            &run_of(&["fetch", "https://127.0.0.1/x"]),
            &web,
            Some(FetchConfig::from_settings(&web)),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, exit::REFUSED);

        let slow = exec(&["fetch", &server.url("/slow"), "--timeout", "0.3"], &web)
            .await
            .unwrap_err();
        assert_eq!(slow.code, exit::TIMEOUT);
    }

    fn provider(origin: &str) -> Value {
        json!({"enabled": true, "baseUrl": origin, "apiKeyFile": key_file()})
    }

    #[tokio::test]
    async fn search_runs_the_configured_providers() {
        let server = serve(vec![(
            "/search",
            Route::new(
                200,
                "application/json",
                json!({"results": [{"title": "Mock", "url": "https://example.com/m", "highlights": ["hello"]}]})
                    .to_string(),
            ),
        )])
        .await;
        let web = settings(
            json!({"providers": only_mocked_providers(json!({"exa": provider(&server.origin)}))}),
        );
        let _env = env("search", &web);
        let markdown = exec(&["search", "mock", "query"], &web).await.unwrap();
        assert!(
            markdown
                .starts_with("1. **Mock**\n   https://example.com/m\n   sources: exa\n   hello\n"),
            "{markdown}"
        );
        assert!(markdown.ends_with("[searched: exa]\n"), "{markdown}");
    }

    #[test]
    fn the_next_command_is_shell_quoted() {
        assert_eq!(
            next_command("https://e.com/a?b=1&c='x'", 40, false, MAX_OUTPUT_BYTES),
            "riff web fetch 'https://e.com/a?b=1&c='\\''x'\\''' --range 40-"
        );
        assert_eq!(
            next_command("https://e.com/a", 7, true, 8_000),
            "riff web fetch https://e.com/a --range 7- --max-bytes 8000 --json"
        );
    }
}
