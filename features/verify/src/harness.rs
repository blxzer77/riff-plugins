//! `.riff/verify.toml` declarative verification manifest, loopback safety
//! validation, `${VAR}` environment interpolation, and stack auto-detection.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;

pub const VERIFY_REL_PATH: &str = ".riff/verify.toml";

pub fn verify_toml_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(VERIFY_REL_PATH)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyManifest {
    pub version: u32,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub services: Vec<ServiceSpec>,
    #[serde(default)]
    pub probes: Vec<ProbeSpec>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Allocate an unused loopback port and export it under this env var name
    /// (e.g. `"PORT"`), making `${PORT}` available in service and probe fields.
    #[serde(default)]
    pub auto_port_var: Option<String>,
    /// Loopback HTTP URL polled for 2xx/3xx readiness.
    #[serde(default)]
    pub ready_url: Option<String>,
    /// Loopback TCP `host:port` polled for socket readiness.
    #[serde(default)]
    pub ready_tcp: Option<String>,
    #[serde(default)]
    pub ready_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeSpec {
    Command {
        id: String,
        cmd: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        expect_exit: Option<i32>,
        #[serde(default)]
        stdout_contains: Vec<String>,
        #[serde(default)]
        stdout_not_contains: Vec<String>,
        #[serde(default)]
        stderr_not_contains: Vec<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Http {
        id: String,
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        form: BTreeMap<String, String>,
        #[serde(default)]
        cookie_jar: Option<String>,
        #[serde(default)]
        follow_redirects: Option<bool>,
        #[serde(default)]
        expect_status: Option<u16>,
        #[serde(default)]
        body_contains: Vec<String>,
        #[serde(default)]
        body_not_contains: Vec<String>,
        #[serde(default)]
        json_pointer_equals: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Tcp {
        id: String,
        addr: String,
        #[serde(default)]
        send: Option<String>,
        #[serde(default)]
        expect_contains: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    File {
        id: String,
        path: String,
        #[serde(default)]
        exists: Option<bool>,
        #[serde(default)]
        non_empty: Option<bool>,
        #[serde(default)]
        contains: Vec<String>,
        #[serde(default)]
        not_contains: Vec<String>,
        #[serde(default)]
        json_pointer_equals: BTreeMap<String, serde_json::Value>,
    },
    Sqlite {
        id: String,
        db_path: String,
        sql: String,
        #[serde(default)]
        expect_contains: Vec<String>,
        #[serde(default)]
        expect_equals: Option<String>,
    },
    RestartService {
        id: String,
        service: String,
    },
    BrowserDom {
        id: String,
        url: String,
        #[serde(default)]
        wait_ms: Option<u64>,
        /// Optional JavaScript expression/async IIFE evaluated via CDP after load.
        /// May mutate the DOM, trigger UI interactions, and return a string/JSON summary.
        #[serde(default)]
        eval_js: Option<String>,
        /// Reload the page after `eval_js` and wait for load before evaluating
        /// `post_reload_js` and `expect_contains` (proves client-side persistence!).
        #[serde(default)]
        reload_after_eval: Option<bool>,
        #[serde(default)]
        post_reload_js: Option<String>,
        #[serde(default)]
        expect_contains: Vec<String>,
        #[serde(default)]
        expect_not_contains: Vec<String>,
        #[serde(default)]
        forbid_console_errors: Option<bool>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    Tla {
        id: String,
        spec: String,
        config: String,
        #[serde(default)]
        workers: Option<u32>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
}

impl ProbeSpec {
    pub fn id(&self) -> &str {
        match self {
            ProbeSpec::Command { id, .. }
            | ProbeSpec::Http { id, .. }
            | ProbeSpec::Tcp { id, .. }
            | ProbeSpec::File { id, .. }
            | ProbeSpec::Sqlite { id, .. }
            | ProbeSpec::RestartService { id, .. }
            | ProbeSpec::BrowserDom { id, .. }
            | ProbeSpec::Tla { id, .. } => id,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            ProbeSpec::Command { .. } => "command",
            ProbeSpec::Http { .. } => "http",
            ProbeSpec::Tcp { .. } => "tcp",
            ProbeSpec::File { .. } => "file",
            ProbeSpec::Sqlite { .. } => "sqlite",
            ProbeSpec::RestartService { .. } => "restart_service",
            ProbeSpec::BrowserDom { .. } => "browser_dom",
            ProbeSpec::Tla { .. } => "tla",
        }
    }
}

pub fn parse_manifest(text: &str) -> Result<VerifyManifest, String> {
    let manifest: VerifyManifest =
        toml::from_str(text).map_err(|e| format!("invalid `.riff/verify.toml`: {e}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

pub fn validate_manifest(manifest: &VerifyManifest) -> Result<(), String> {
    if manifest.version != 1 {
        return Err(format!(
            "unsupported `.riff/verify.toml` version {} (expected 1)",
            manifest.version
        ));
    }
    if manifest.probes.is_empty() {
        return Err("`.riff/verify.toml` must define at least one `[[probes]]` entry".into());
    }

    let mut auto_port_vars = BTreeSet::new();
    let mut service_names = BTreeSet::new();
    for svc in &manifest.services {
        if svc.name.trim().is_empty() {
            return Err("service `name` cannot be empty".into());
        }
        if !service_names.insert(svc.name.as_str()) {
            return Err(format!("duplicate service name `{}`", svc.name));
        }
        if let Some(ref cwd) = svc.cwd {
            validate_relative_path(cwd, &format!("service `{}` cwd", svc.name))?;
        }
        if let Some(ref port_var) = svc.auto_port_var {
            validate_env_key(port_var, &format!("service `{}` auto_port_var", svc.name))?;
            if !auto_port_vars.insert(port_var.to_ascii_uppercase()) {
                return Err(format!("duplicate auto_port_var `{port_var}`"));
            }
        }
        for key in svc.env.keys() {
            validate_env_key(key, &format!("service `{}` env", svc.name))?;
        }
    }

    for key in manifest.env.keys() {
        validate_env_key(key, "manifest [env]")?;
        if auto_port_vars.contains(&key.to_ascii_uppercase()) {
            return Err(format!(
                "manifest [env] key `{key}` collides with a service `auto_port_var`"
            ));
        }
    }

    let mut probe_ids = BTreeSet::new();
    for probe in &manifest.probes {
        if probe.id().trim().is_empty() {
            return Err("probe `id` cannot be empty".into());
        }
        if !probe_ids.insert(probe.id()) {
            return Err(format!("duplicate probe id `{}`", probe.id()));
        }
        match probe {
            ProbeSpec::Command { cwd, env, id, .. } => {
                if let Some(cwd) = cwd {
                    validate_relative_path(cwd, &format!("probe `{id}` cwd"))?;
                }
                for key in env.keys() {
                    validate_env_key(key, &format!("probe `{id}` env"))?;
                }
            }
            ProbeSpec::RestartService { id, service } => {
                if !service_names.contains(service.as_str()) {
                    return Err(format!(
                        "probe `{id}` references unknown service `{service}`"
                    ));
                }
            }
            ProbeSpec::Tla {
                id, spec, config, ..
            } => {
                validate_relative_path(spec, &format!("probe `{id}` spec"))?;
                validate_relative_path(config, &format!("probe `{id}` config"))?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Rejects dangerous dynamic-loader / shell-hook / reserved riff environment variables
/// inside `.riff/verify.toml` so harnesses cannot hijack process loading or riff state.
pub fn validate_env_key(key: &str, scope: &str) -> Result<(), String> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.contains('=') || trimmed.contains('\0') {
        return Err(format!("invalid env var name `{key}` in {scope}"));
    }
    let upper = trimmed.to_ascii_uppercase();
    let forbidden_exact = [
        "BASH_ENV",
        "ENV",
        "PROMPT_COMMAND",
        "GIT_SSH_COMMAND",
        "GIT_EXEC_PATH",
        "GIT_TEMPLATE_DIR",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "NODE_OPTIONS",
        "PYTHONSTARTUP",
        "RIFF_HOME",
        "RIFF_VERIFY_SCRATCH",
        "RIFF_WORKSPACE_ROOT",
        "RIFF_VERIFY_RUN",
        "RIFF_CHROME_BIN",
        "TLA2TOOLS",
    ];
    if upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || forbidden_exact.contains(&upper.as_str())
    {
        return Err(format!(
            "forbidden or reserved environment variable `{key}` in {scope}"
        ));
    }
    Ok(())
}

pub fn validate_relative_path(rel: &str, label: &str) -> Result<(), String> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!(
            "{label} `{rel}` must be relative to workspace root"
        ));
    }
    for comp in path.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(format!(
                "{label} `{rel}` cannot escape workspace root with `..`"
            ));
        }
    }
    Ok(())
}

/// Validates that an HTTP or Browser probe target points strictly to loopback
/// (`127.0.0.1`, `localhost`, `[::1]`) so untrusted manifests cannot trigger SSRF.
pub fn validate_loopback_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw).map_err(|e| format!("invalid URL `{raw}`: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "probe URL `{raw}` uses unsupported scheme `{other}` (only loopback http/https allowed)"
            ));
        }
    }
    let Some(host) = parsed.host_str() else {
        return Err(format!("probe URL `{raw}` has no host"));
    };
    if !is_loopback_host(host) {
        return Err(format!(
            "probe URL `{raw}` targets non-loopback host `{host}` (probes may only contact 127.0.0.1, localhost, or [::1])"
        ));
    }
    Ok(parsed)
}

pub fn validate_loopback_tcp_addr(raw: &str) -> Result<String, String> {
    // Use non-special `tcp://` scheme so `Url::port()` does not strip default port 80.
    let url = Url::parse(&format!("tcp://{raw}"))
        .map_err(|e| format!("invalid TCP address `{raw}`: {e}"))?;
    let Some(host) = url.host_str() else {
        return Err(format!("TCP address `{raw}` has no host"));
    };
    let Some(port) = url.port() else {
        return Err(format!("TCP address `{raw}` has no port"));
    };
    if !is_loopback_host(host) {
        return Err(format!(
            "TCP probe `{raw}` targets non-loopback host `{host}` (only 127.0.0.1, localhost, or [::1] allowed)"
        ));
    }
    Ok(format!("{host}:{port}"))
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Interpolates `${VAR}` placeholders from `vars` (leaves unknown placeholders intact).
pub fn interpolate(input: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && let Some(end) = input[i + 2..].find('}')
        {
            let key = &input[i + 2..i + 2 + end];
            if let Some(val) = vars.get(key) {
                out.push_str(val);
            } else {
                out.push_str(&input[i..i + 3 + end]);
            }
            i += 3 + end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Auto-detects the repository stack and generates a starter `.riff/verify.toml`.
pub fn detect_starter_manifest(workspace_root: &Path) -> String {
    if workspace_root.join("Cargo.toml").exists() {
        return r#"version = 1
timeout_secs = 180

[[probes]]
id = "cargo-test"
kind = "command"
cmd = "cargo test --workspace -j 4 -- --test-threads=4"
expect_exit = 0
"#
        .to_string();
    }
    if workspace_root.join("go.mod").exists() {
        return r#"version = 1
timeout_secs = 120

[[probes]]
id = "go-test"
kind = "command"
cmd = "go test ./..."
expect_exit = 0
"#
        .to_string();
    }
    if workspace_root.join("pyproject.toml").exists()
        || workspace_root.join("pytest.ini").exists()
        || workspace_root.join("setup.py").exists()
    {
        return r#"version = 1
timeout_secs = 120

[[probes]]
id = "pytest"
kind = "command"
cmd = "python3 -m pytest -q"
expect_exit = 0
"#
        .to_string();
    }
    if workspace_root.join("package.json").exists() {
        return r#"version = 1
timeout_secs = 120

[[probes]]
id = "npm-test"
kind = "command"
cmd = "npm test"
expect_exit = 0
"#
        .to_string();
    }
    r#"version = 1
timeout_secs = 60

[[probes]]
id = "smoke"
kind = "command"
cmd = "echo 'configure real verification probes in .riff/verify.toml'"
expect_exit = 0
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_validator_allows_localhost_and_rejects_external_or_private_lan_hosts() {
        assert!(validate_loopback_url("http://127.0.0.1:8080/health").is_ok());
        assert!(validate_loopback_url("http://localhost:3000/").is_ok());
        assert!(validate_loopback_url("http://[::1]:5000/api").is_ok());

        assert!(validate_loopback_url("https://example.com/hook").is_err());
        assert!(validate_loopback_url("http://10.144.0.3:8080/admin").is_err());
        assert!(validate_loopback_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_loopback_url("file:///etc/passwd").is_err());
        assert!(validate_loopback_tcp_addr("192.168.1.1:6379").is_err());
        assert!(validate_loopback_tcp_addr("127.0.0.1:6379").is_ok());
        assert_eq!(
            validate_loopback_tcp_addr("127.0.0.1:80").unwrap(),
            "127.0.0.1:80"
        );
    }

    #[test]
    fn manifest_rejects_dangerous_and_reserved_env_vars() {
        for bad in [
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "BASH_ENV",
            "RIFF_HOME",
            "GIT_SSH_COMMAND",
        ] {
            let src = format!(
                "version = 1\n[env]\n{bad} = \"x\"\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n"
            );
            assert!(parse_manifest(&src).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn manifest_interpolation_and_validation_work() {
        let mut vars = BTreeMap::new();
        vars.insert("PORT".into(), "43123".into());
        assert_eq!(
            interpolate("http://127.0.0.1:${PORT}/items", &vars),
            "http://127.0.0.1:43123/items"
        );

        let toml_src = r#"
version = 1
[[services]]
name = "api"
command = "python3 -m http.server ${PORT}"
auto_port_var = "PORT"
ready_url = "http://127.0.0.1:${PORT}/"

[[probes]]
id = "check-root"
kind = "http"
url = "http://127.0.0.1:${PORT}/"
expect_status = 200

[[probes]]
id = "restart-api"
kind = "restart_service"
service = "api"
"#;
        let parsed = parse_manifest(toml_src).unwrap();
        assert_eq!(parsed.services.len(), 1);
        assert_eq!(parsed.probes.len(), 2);
    }
}
