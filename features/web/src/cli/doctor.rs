//! `riff web doctor` (design §4.1, §8).

use std::path::Path;
use std::time::Duration;

/// One line of `riff web doctor`.
struct Check {
    ok: bool,
    label: String,
    detail: String,
}

impl Check {
    fn new(ok: bool, label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            ok,
            label: label.into(),
            detail: detail.into(),
        }
    }
}

/// `riff web doctor`: what riff would use, and what is missing. Exit 0 when
/// riff can search and fetch, 3 when it cannot. Reachability is a TCP connect
/// only (no API request, no quota spent); the hosts behind a proxy are not
/// probed, the proxy is.
pub fn doctor() -> i32 {
    let mut checks = Vec::new();
    let path = crate::home::config_path();
    let config = match crate::home::load_config(None) {
        Ok(config) => {
            let mut detail = path.display().to_string();
            let mut retired = Vec::new();
            if config.has_retired_decision() {
                retired.push("decision");
            }
            if config
                .web
                .as_ref()
                .and_then(|w| w.providers.as_ref())
                .is_some_and(|m| m.contains_key("searxng"))
            {
                retired.push("web.providers.searxng");
            }
            if !retired.is_empty() {
                detail.push_str(&format!(" (ignoring retired: {})", retired.join(", ")));
            }
            checks.push(Check::new(true, "config", detail));
            config
        }
        Err(error) => {
            checks.push(Check::new(false, "config", error.to_string()));
            print(&checks);
            return super::web::exit::CONFIG;
        }
    };
    let web = config.web.clone().unwrap_or_default();

    let usable = crate::web::usable_search_providers(&web);
    let configured_map = web.providers.as_ref();
    for name in crate::settings::provider_names() {
        let resolved = web.provider(name);
        let explicit_entry = configured_map.and_then(|m| m.get(name));
        let explicit = explicit_entry.is_some();
        let explicit_api_key_file = explicit_entry
            .and_then(|c| c.api_key_file.as_ref())
            .is_some();
        let key_hint = format!(
            "{} or {}",
            resolved
                .api_key_file
                .as_deref()
                .map(|p| crate::home::expand_path(p).display().to_string())
                .unwrap_or_default(),
            crate::web::providers::key_env_var(name)
        );
        let (ok, detail) = if !resolved.enabled {
            (true, "disabled".to_string())
        } else if usable.contains(&name) {
            (true, "key found".to_string())
        } else if name == "jina" && !explicit_api_key_file {
            (
                true,
                format!(
                    "keyless fetch fallback ready (add key in {key_hint} for search + 500 RPM)"
                ),
            )
        } else if !explicit && !usable.is_empty() {
            (
                true,
                format!("optional (not configured; add key in {key_hint})"),
            )
        } else {
            (false, format!("no key: put it in {key_hint}"))
        };
        checks.push(Check::new(ok, format!("provider {name}"), detail));
    }
    checks.push(Check::new(
        !usable.is_empty(),
        "search",
        if usable.is_empty() {
            "no provider can be asked".to_string()
        } else {
            format!("{} provider(s): {}", usable.len(), usable.join(", "))
        },
    ));

    let proxy = crate::net::proxy_url(&crate::net::ProcessEnv);
    match web.fetch_via() {
        crate::settings::FetchVia::Proxy => checks.push(Check::new(
            proxy.is_some(),
            "fetch",
            match &proxy {
                Some(url) => format!("via proxy {} ({})", redact_userinfo(url), reachable(url)),
                None => {
                    "fetchVia is proxy but no https_proxy/HTTPS_PROXY/http_proxy/HTTP_PROXY is set"
                        .to_string()
                }
            },
        )),
        crate::settings::FetchVia::Direct => {
            checks.push(Check::new(true, "fetch", "direct (DNS-pinned)"));
        }
    }
    let pdftotext = which("pdftotext");
    checks.push(Check::new(
        true,
        "pdf",
        match pdftotext {
            Some(path) => format!("pdftotext at {}", path.display()),
            None => "pdftotext not found: PDF pages will be refused".to_string(),
        },
    ));

    let rerank = web.search().rerank();
    let effective_rerank = rerank.effective_service();
    checks.push(Check::new(
        true,
        "rerank",
        match (&effective_rerank, rerank.enabled()) {
            (_, false) => "disabled".to_string(),
            (Some(service), true) => {
                format!("{} ({})", service.url(), reachable(service.url()))
            }
            _ => "not configured (results keep the fused order)".to_string(),
        },
    ));

    let health = crate::state::peek(&crate::state::SessionId::cwd_window(
        Path::new("/"),
        std::time::SystemTime::now(),
    ))
    .health;
    let now = crate::state::unix_now();
    let cooling = health
        .providers
        .iter()
        .filter(|entry| crate::web::provider_health::is_commercial_provider(&entry.provider))
        .filter_map(|entry| {
            let until = entry.down_until.filter(|until| *until > now)?;
            Some(format!(
                "{} {} {} ({}s left)",
                entry.provider,
                entry.capability,
                entry.last_reason.as_deref().unwrap_or("down"),
                until - now
            ))
        })
        .chain(
            health
                .services
                .iter()
                .filter(|entry| entry.kind == "rerank")
                .filter_map(|entry| {
                    let until = entry.down_until.filter(|until| *until > now)?;
                    Some(format!(
                        "{} {} ({}s left)",
                        entry.kind,
                        entry.last_failure.as_deref().unwrap_or("down"),
                        until - now
                    ))
                }),
        )
        .collect::<Vec<_>>();
    checks.push(Check::new(
        true,
        "cooldowns",
        if cooling.is_empty() {
            "none".to_string()
        } else {
            format!("{} (clear with `riff web reset`)", cooling.join("; "))
        },
    ));
    checks.push(Check::new(
        true,
        "intercept",
        if web.intercept_builtin() {
            "built-in web tools are redirected to riff"
        } else {
            "off (web.interceptBuiltin = false)"
        },
    ));

    print(&checks);
    if usable.is_empty() || (web.fetch_via() == crate::settings::FetchVia::Proxy && proxy.is_none())
    {
        super::web::exit::CONFIG
    } else {
        0
    }
}

fn print(checks: &[Check]) {
    let width = checks
        .iter()
        .map(|check| check.label.len())
        .max()
        .unwrap_or(0);
    for check in checks {
        println!(
            "{} {:width$}  {}",
            if check.ok { "ok  " } else { "FAIL" },
            check.label,
            check.detail
        );
    }
}

fn redact_userinfo(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        _ => url.to_string(),
    }
}

fn reachable(url: &str) -> &'static str {
    let Ok(parsed) = url::Url::parse(url) else {
        return "invalid url";
    };
    let Some(host) = parsed.host_str() else {
        return "invalid url";
    };
    let Some(port) = parsed.port_or_known_default().or(match parsed.scheme() {
        "socks5" | "socks5h" => Some(1080),
        _ => None,
    }) else {
        return "no port";
    };
    use std::net::ToSocketAddrs;
    let Ok(addresses) = (host, port).to_socket_addrs() else {
        return "unresolvable";
    };
    for address in addresses {
        if std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).is_ok() {
            return "reachable";
        }
    }
    "unreachable"
}

fn which(program: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(if cfg!(windows) { ';' } else { ':' })
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_is_never_shown() {
        assert_eq!(
            redact_userinfo("http://alice:s3cret@proxy:8080"),
            "http://proxy:8080/"
        );
        assert_eq!(redact_userinfo("http://proxy:8080"), "http://proxy:8080");
    }
}
