//! Path-routed local HTTP mock for fetcher / fallback / tool tests.
//!
//! test-only. Serves plain HTTP on `127.0.0.1:<random>`; the fetcher's
//! test seam (`allow_private_for_tests`) is what lets it reach this address.
//! Absolute-form request targets (what an HTTP proxy receives) are routed by
//! their path, so the same server can stand in for a proxy.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Installs a `web` configuration for one test, in a fresh `$RIFF_HOME`.
/// Holds the env lock so nothing resets the configuration underneath it;
/// dropping it clears both.
pub(crate) struct WebSettingsGuard {
    _home: crate::test_env::TempHome,
    _lock: crate::test_env::TestEnvGuard<'static>,
}

impl WebSettingsGuard {
    /// No configuration loaded at all.
    #[allow(dead_code)]
    pub fn none() -> Self {
        let lock = crate::test_env::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::runtime::set_config(None);
        Self {
            _home: crate::test_env::TempHome::new("web-none"),
            _lock: lock,
        }
    }

    pub fn install(web: crate::settings::WebSettings) -> Self {
        let lock = crate::test_env::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::runtime::set_config(Some(crate::settings::Config {
            web: Some(web),
            ..Default::default()
        }));
        Self {
            _home: crate::test_env::TempHome::new("web"),
            _lock: lock,
        }
    }
}

impl Drop for WebSettingsGuard {
    fn drop(&mut self) {
        crate::runtime::set_config(None);
    }
}

/// Tests name the providers they mock. Every other builtin starts disabled so
/// it is not built against the real endpoint.
pub(crate) fn only_mocked_providers(partial: Value) -> Value {
    let mut providers = serde_json::Map::new();
    for name in crate::settings::provider_names() {
        providers.insert(name.to_string(), json!({"enabled": false}));
    }
    if let Some(given) = partial.as_object() {
        for (name, config) in given {
            providers.insert(name.clone(), config.clone());
        }
    }
    Value::Object(providers)
}

/// A key file with a fake key, shared by the process. Providers refuse to send
/// without a key, so mock-backed provider tests point `apiKeyFile` here.
pub(crate) fn key_file() -> String {
    static PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let dir = crate::test_env::scratch_root()
            .join(format!("riff-test-keys-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        std::fs::write(&path, "test-key-not-real\n").unwrap();
        path
    })
    .to_string_lossy()
    .into_owned()
}

#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub target: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Clone)]
pub(crate) struct Route {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Duration,
}

impl Route {
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("content-type".to_string(), content_type.to_string())],
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    pub fn html(body: &str) -> Self {
        Self::new(200, "text/html; charset=utf-8", body)
    }

    pub fn text(body: &str) -> Self {
        Self::new(200, "text/plain", body)
    }

    pub fn redirect(status: u16, location: &str) -> Self {
        let mut route = Self::new(status, "text/plain", "");
        route
            .headers
            .push(("location".to_string(), location.to_string()));
        route
    }

    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

pub(crate) struct Server {
    pub origin: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    pub fn hits(&self, path: &str) -> usize {
        self.seen().iter().filter(|seen| seen.path == path).count()
    }
}

pub(crate) async fn serve(routes: Vec<(&'static str, Route)>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let log = Arc::clone(&log);
            let routes = Arc::clone(&routes);
            tokio::spawn(async move {
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                let path = request.path.clone();
                log.lock().unwrap().push(request);
                let route = routes
                    .iter()
                    .find(|(route_path, _)| *route_path == path)
                    .map(|(_, route)| route.clone())
                    .unwrap_or_else(|| Route::new(404, "text/plain", "not found"));
                tokio::time::sleep(route.delay).await;
                let mut head = format!(
                    "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    route.status,
                    route.body.len()
                );
                for (name, value) in &route.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&route.body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Server {
        origin: format!("http://{address}"),
        seen,
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Seen> {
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
    let target = lines.next()?.split_whitespace().nth(1)?.to_string();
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
    Some(Seen {
        path: path_of(&target),
        target,
        headers,
        body: String::from_utf8_lossy(&buffer[header_end..]).to_string(),
    })
}

/// `http://host:port/a?b` and `/a?b` both route as `/a`.
fn path_of(target: &str) -> String {
    let path = match target.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |index| &rest[index..]),
        None => target,
    };
    path.split('?').next().unwrap_or("/").to_string()
}
