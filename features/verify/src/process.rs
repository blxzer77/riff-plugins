//! Process-group service lifecycle manager, orphan reaper (`SIGTERM -> SIGKILL`
//! until `ESRCH`), readiness polling, and timeout-bounded command execution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use riff_core::workspace::ensure_confined_path;

use crate::harness::{
    ServiceSpec, interpolate_with_secrets, is_loopback_host, validate_loopback_tcp_addr,
    validate_loopback_url,
};

pub fn sanitize_filename_token(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "item".into()
    } else {
        sanitized
    }
}

pub fn resolve_env_map(
    base: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut ignored = Vec::new();
    resolve_env_map_with_secrets(base, overrides, &mut ignored)
}

pub fn resolve_env_map_with_secrets(
    base: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let mut vars = base.clone();
    for (k, v) in overrides {
        vars.insert(k.clone(), v.clone());
    }
    // Multi-pass fixed-point expansion so `[env]` key order never matters.
    let max_passes = overrides.len().max(1) + 1;
    for _ in 0..max_passes {
        let mut changed = false;
        let snapshot = vars.clone();
        for key in overrides.keys() {
            if let Some(cur) = snapshot.get(key) {
                let next = interpolate_with_secrets(cur, &snapshot, secrets);
                if next != *cur {
                    vars.insert(key.clone(), next);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    vars
}

pub fn allocate_ephemeral_port() -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

#[derive(Clone, Debug)]
pub struct CommandOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `sh -c <cmd>` inside a dedicated process group (`PGID == child PID`),
/// enforces `timeout`, and reaps the entire process group on completion or timeout.
pub fn run_command_bounded(
    cmd: &str,
    cwd: &Path,
    envs: &BTreeMap<String, String>,
    log_dir: &Path,
    label: &str,
    timeout: Duration,
) -> Result<CommandOutcome, String> {
    let command = build_shell_command(cmd, cwd, envs);
    run_prepared_command_bounded(command, cmd, log_dir, label, timeout)
}

/// Runs `program` with explicit `args` (no shell interpretation) inside a
/// dedicated process group (`PGID == child PID`), enforces `timeout`, and reaps
/// the entire process group on completion or timeout.
pub fn run_argv_bounded(
    program: &str,
    args: &[String],
    cwd: &Path,
    envs: &BTreeMap<String, String>,
    log_dir: &Path,
    label: &str,
    timeout: Duration,
) -> Result<CommandOutcome, String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd).envs(envs);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    run_prepared_command_bounded(command, program, log_dir, label, timeout)
}

fn run_prepared_command_bounded(
    mut command: Command,
    display_cmd: &str,
    log_dir: &Path,
    label: &str,
    timeout: Duration,
) -> Result<CommandOutcome, String> {
    std::fs::create_dir_all(log_dir)
        .map_err(|e| format!("cannot create temp log dir {}: {e}", log_dir.display()))?;
    let safe_label = sanitize_filename_token(label);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let out_path = log_dir.join(format!("{safe_label}-{nonce}.stdout.log"));
    let err_path = log_dir.join(format!("{safe_label}-{nonce}.stderr.log"));

    let out_file = File::create(&out_path)
        .map_err(|e| format!("cannot open stdout capture {}: {e}", out_path.display()))?;
    let err_file = File::create(&err_path)
        .map_err(|e| format!("cannot open stderr capture {}: {e}", err_path.display()))?;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));

    let start = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to spawn `{display_cmd}`: {e}"))?;
    let pgid = child_pgid(&child);

    let mut exit_code = None;
    let mut timed_out = false;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                reap_process_group(pgid, Some(child));
                return Err(format!("failed waiting on `{display_cmd}`: {e}"));
            }
        }
    }

    // Reap any lingering background grandchildren in the same process group.
    reap_process_group(pgid, if timed_out { Some(child) } else { None });

    let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let stdout = read_capped(&out_path, 64 * 1024);
    let stderr = read_capped(&err_path, 64 * 1024);
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);

    Ok(CommandOutcome {
        exit_code,
        timed_out,
        duration_ms,
        stdout,
        stderr,
    })
}

pub struct ManagedService {
    pub spec: ServiceSpec,
    workspace_root: PathBuf,
    vars: BTreeMap<String, String>,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    child: Option<Child>,
    pgid: Option<i32>,
}

impl ManagedService {
    pub fn new(
        spec: ServiceSpec,
        workspace_root: PathBuf,
        vars: BTreeMap<String, String>,
        log_dir: &Path,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(log_dir)?;
        let safe_name: String = spec
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let stdout_path = log_dir.join(format!("svc-{safe_name}.stdout.log"));
        let stderr_path = log_dir.join(format!("svc-{safe_name}.stderr.log"));
        Ok(Self {
            spec,
            workspace_root,
            vars,
            stdout_path,
            stderr_path,
            child: None,
            pgid: None,
        })
    }

    pub fn start(&mut self) -> Result<(), String> {
        let mut ignored = Vec::new();
        self.start_with_secrets(&mut ignored)
    }

    pub fn start_with_secrets(&mut self, secrets: &mut Vec<String>) -> Result<(), String> {
        self.stop();

        let merged_env = resolve_env_map_with_secrets(&self.vars, &self.spec.env, secrets);
        let cmd_str = interpolate_with_secrets(&self.spec.command, &merged_env, secrets);
        let cwd = match &self.spec.cwd {
            Some(rel) => {
                let expanded_rel = interpolate_with_secrets(rel, &merged_env, secrets);
                ensure_confined_path(&self.workspace_root, Path::new(&expanded_rel))?
            }
            None => self.workspace_root.clone(),
        };

        let ready_url = match &self.spec.ready_url {
            Some(raw) => {
                let expanded = interpolate_with_secrets(raw, &merged_env, secrets);
                Some(validate_loopback_url(&expanded)?.to_string())
            }
            None => None,
        };
        let ready_tcp = match &self.spec.ready_tcp {
            Some(raw) => {
                let expanded = interpolate_with_secrets(raw, &merged_env, secrets);
                Some(validate_loopback_tcp_addr(&expanded)?)
            }
            None => None,
        };

        // Non-destructive port-occupancy guard: if this service targets a fixed
        // loopback port (`port`, or `ready_tcp`/`ready_url` without `auto_port_var`),
        // fail fast BEFORE spawning rather than colliding with or killing a
        // pre-existing interactive dev server.
        for addr in self.fixed_loopback_endpoints(ready_url.as_deref(), ready_tcp.as_deref()) {
            if tcp_connect_loopback(&addr, Duration::from_millis(150)).is_ok() {
                return Err(format!(
                    "service `{}` refused to start: loopback endpoint `{addr}` is already occupied by an existing process (riff verify never kills external servers). Configure `auto_port_var` for an isolated ephemeral port, set `skip_if_env_set = \"RIFF_TARGET_URL\"` with `--target-url`, or stop the existing server manually.",
                    self.spec.name
                ));
            }
        }

        let out_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.stdout_path)
            .map_err(|e| format!("cannot open {}: {e}", self.stdout_path.display()))?;
        let err_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.stderr_path)
            .map_err(|e| format!("cannot open {}: {e}", self.stderr_path.display()))?;

        let mut command = build_shell_command(&cmd_str, &cwd, &merged_env);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));

        let child = command
            .spawn()
            .map_err(|e| format!("failed to spawn service `{}`: {e}", self.spec.name))?;
        self.pgid = child_pgid(&child);
        self.child = Some(child);

        let ready_timeout = Duration::from_millis(self.spec.ready_timeout_ms.unwrap_or(15_000));
        self.wait_until_ready(ready_url.as_deref(), ready_tcp.as_deref(), ready_timeout)
    }

    pub fn restart(&mut self) -> Result<(), String> {
        let mut ignored = Vec::new();
        self.restart_with_secrets(&mut ignored)
    }

    pub fn restart_with_secrets(&mut self, secrets: &mut Vec<String>) -> Result<(), String> {
        self.stop();
        self.start_with_secrets(secrets)
    }

    pub fn stop(&mut self) {
        let pgid = self.pgid.take();
        let child = self.child.take();
        if pgid.is_some() || child.is_some() {
            reap_process_group(pgid, child);
        }
    }

    fn fixed_loopback_endpoints(
        &self,
        ready_url: Option<&str>,
        ready_tcp: Option<&str>,
    ) -> BTreeSet<String> {
        let mut endpoints = BTreeSet::new();
        if let Some(port) = self.spec.port {
            endpoints.insert(format!("127.0.0.1:{port}"));
        }
        if self.spec.auto_port_var.is_none() {
            if let Some(tcp) = ready_tcp {
                endpoints.insert(tcp.to_string());
            }
            if let Some(url_str) = ready_url
                && let Ok(parsed) = url::Url::parse(url_str)
                && let (Some(host), Some(port)) =
                    (parsed.host_str(), parsed.port_or_known_default())
            {
                let addr = if host.starts_with('[') || !host.contains(':') {
                    format!("{host}:{port}")
                } else {
                    format!("[{host}]:{port}")
                };
                endpoints.insert(addr);
            }
        }
        endpoints
    }

    pub fn log_tail(&self, max_bytes: usize) -> String {
        let err = read_tail(&self.stderr_path, max_bytes / 2);
        let out = read_tail(&self.stdout_path, max_bytes / 2);
        let mut combined = String::new();
        if !err.trim().is_empty() {
            combined.push_str("[stderr]\n");
            combined.push_str(err.trim());
        }
        if !out.trim().is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str("[stdout]\n");
            combined.push_str(out.trim());
        }
        combined
    }

    fn wait_until_ready(
        &mut self,
        ready_url: Option<&str>,
        ready_tcp: Option<&str>,
        timeout: Duration,
    ) -> Result<(), String> {
        if ready_url.is_none() && ready_tcp.is_none() {
            std::thread::sleep(Duration::from_millis(150));
            if let Some(ref mut child) = self.child
                && let Ok(Some(status)) = child.try_wait()
            {
                let tail = self.log_tail(4096);
                self.stop();
                return Err(format!(
                    "service `{}` exited immediately with {status}\n{tail}",
                    self.spec.name
                ));
            }
            return Ok(());
        }

        let client = build_loopback_http_client(Duration::from_millis(1_000))?;
        let deadline = Instant::now() + timeout;
        let mut last_err = String::from("not ready yet");

        while Instant::now() < deadline {
            if let Some(ref mut child) = self.child
                && let Ok(Some(status)) = child.try_wait()
            {
                let tail = self.log_tail(4096);
                self.stop();
                return Err(format!(
                    "service `{}` exited before becoming ready ({status})\n{tail}",
                    self.spec.name
                ));
            }

            let tcp_ok = match ready_tcp {
                Some(addr) => match tcp_connect_loopback(addr, Duration::from_millis(250)) {
                    Ok(_) => true,
                    Err(e) => {
                        last_err = e;
                        false
                    }
                },
                None => true,
            };

            let url_ok = if tcp_ok {
                match ready_url {
                    Some(url) => match poll_http_ready(&client, url) {
                        Ok(()) => true,
                        Err(e) => {
                            last_err = e;
                            false
                        }
                    },
                    None => true,
                }
            } else {
                false
            };

            if tcp_ok && url_ok {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let tail = self.log_tail(4096);
        self.stop();
        Err(format!(
            "service `{}` failed readiness check within {}ms ({last_err})\n{tail}",
            self.spec.name,
            timeout.as_millis()
        ))
    }
}

impl Drop for ManagedService {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn build_loopback_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        let Some(host) = attempt.url().host_str().map(str::to_string) else {
            return attempt.error("redirect URL missing host");
        };
        if !is_loopback_host(&host) {
            return attempt.error(format!("redirect to non-loopback host `{host}` blocked"));
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .no_proxy()
        .redirect(policy)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("failed to build loopback HTTP client: {e}"))
}

fn poll_http_ready(client: &reqwest::Client, url: &str) -> Result<(), String> {
    let url = url.to_string();
    let client = client.clone();
    riff_core::runtime::block_on(async move { client.get(&url).send().await })
        .map_err(|e| e.to_string())
        .and_then(|resp| {
            let code = resp.status().as_u16();
            if (200..400).contains(&code) {
                Ok(())
            } else {
                Err(format!("HTTP {code}"))
            }
        })
}

pub fn tcp_connect_loopback(addr: &str, timeout: Duration) -> Result<TcpStream, String> {
    use std::net::ToSocketAddrs;
    let valid = validate_loopback_tcp_addr(addr)?;
    let sock_addrs: Vec<_> = valid
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve `{valid}`: {e}"))?
        .filter(|sa| sa.ip().is_loopback())
        .collect();
    if sock_addrs.is_empty() {
        return Err(format!("`{valid}` did not resolve to a loopback IP"));
    }
    let mut last_err = None;
    for sa in sock_addrs {
        match TcpStream::connect_timeout(&sa, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "connect failed".into()))
}

fn build_shell_command(cmd: &str, cwd: &Path, envs: &BTreeMap<String, String>) -> Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd).current_dir(cwd).envs(envs);
        c.process_group(0);
        c
    }
    #[cfg(not(unix))]
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd).current_dir(cwd).envs(envs);
        c
    }
}

#[cfg(unix)]
fn child_pgid(child: &Child) -> Option<i32> {
    i32::try_from(child.id()).ok()
}

#[cfg(not(unix))]
fn child_pgid(_child: &Child) -> Option<i32> {
    None
}

pub fn reap_process_group(pgid: Option<i32>, mut child: Option<Child>) {
    #[cfg(unix)]
    {
        if let Some(pg) = pgid
            && pg > 1
        {
            // Phase 1: polite SIGTERM to entire process group.
            unsafe {
                libc::kill(-pg, libc::SIGTERM);
            }
            let term_deadline = Instant::now() + Duration::from_millis(1_500);
            while Instant::now() < term_deadline {
                if let Some(ref mut c) = child {
                    let _ = c.try_wait();
                }
                if pgid_is_gone(pg) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            // Phase 2: unconditional SIGKILL to entire process group and wait until ESRCH.
            unsafe {
                libc::kill(-pg, libc::SIGKILL);
            }
            if let Some(mut c) = child.take() {
                let _ = c.wait();
            }
            let kill_deadline = Instant::now() + Duration::from_millis(1_000);
            while Instant::now() < kill_deadline {
                if pgid_is_gone(pg) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;

    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[cfg(unix)]
pub fn pgid_is_gone(pgid: i32) -> bool {
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn read_capped(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    if bytes.len() <= max_bytes {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        let mut truncated = String::from_utf8_lossy(&bytes[..max_bytes]).into_owned();
        truncated.push_str("\n...[truncated]");
        truncated
    }
}

fn read_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    if bytes.len() <= max_bytes {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        let start = bytes.len() - max_bytes;
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::scratch_dir;

    #[cfg(unix)]
    #[test]
    fn managed_service_reaps_grandchild_daemons_to_esrch_on_stop() {
        let ws = scratch_dir("pgid-reap");
        let log_dir = ws.join("logs");
        let pid_file = ws.join("grandchild.pid");
        let port = allocate_ephemeral_port().unwrap();

        let cmd = format!(
            "python3 -c 'import os, time; open({:?}, \"w\").write(str(os.getpid())); time.sleep(60)' & python3 -m http.server {port} --bind 127.0.0.1",
            pid_file.to_string_lossy()
        );

        let spec = ServiceSpec {
            name: "tree".into(),
            command: cmd,
            cwd: None,
            env: BTreeMap::new(),
            auto_port_var: None,
            port: None,
            ready_url: Some(format!("http://127.0.0.1:{port}/")),
            ready_tcp: None,
            ready_timeout_ms: Some(10_000),
            when_changed: Vec::new(),
            skip_if_env_set: None,
        };

        let mut svc = ManagedService::new(spec, ws.clone(), BTreeMap::new(), &log_dir).unwrap();
        svc.start().unwrap();
        let pgid = svc.pgid.expect("pgid");

        // Wait briefly for background grandchild to write its PID
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pid_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let grandchild_pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            0,
            "grandchild alive"
        );

        svc.stop();
        assert!(pgid_is_gone(pgid), "entire process group must reach ESRCH");
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            -1,
            "grandchild daemon must be dead after stop()"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_command_kills_background_children_without_hanging_pipes() {
        let ws = scratch_dir("cmd-timeout");
        let log_dir = ws.join("logs");
        let pid_file = ws.join("bg.pid");
        let cmd = format!(
            "python3 -c 'import os, time; open({:?}, \"w\").write(str(os.getpid())); time.sleep(60)' & sleep 30",
            pid_file.to_string_lossy()
        );
        let outcome = run_command_bounded(
            &cmd,
            &ws,
            &BTreeMap::new(),
            &log_dir,
            "hang",
            Duration::from_millis(400),
        )
        .unwrap();
        assert!(outcome.timed_out);
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "bg child must be reaped");
        }
    }

    #[test]
    fn fixed_port_service_fails_fast_non_destructively_when_port_is_already_occupied() {
        let ws = scratch_dir("fixed-port-occupied");
        let log_dir = ws.join("logs");

        // Simulate a pre-existing interactive dev server listening on a loopback port.
        let existing_server = TcpListener::bind("127.0.0.1:0").unwrap();
        let occupied_port = existing_server.local_addr().unwrap().port();
        let marker = ws.join("should-not-spawn.txt");

        let spec = ServiceSpec {
            name: "dev".into(),
            command: format!("echo spawned > {:?}", marker.to_string_lossy()),
            cwd: None,
            env: BTreeMap::new(),
            auto_port_var: None,
            port: Some(occupied_port),
            ready_url: Some(format!("http://127.0.0.1:{occupied_port}/")),
            ready_tcp: None,
            ready_timeout_ms: Some(2_000),
            when_changed: Vec::new(),
            skip_if_env_set: None,
        };

        let mut svc = ManagedService::new(spec, ws.clone(), BTreeMap::new(), &log_dir).unwrap();
        let err = svc
            .start()
            .expect_err("occupied fixed port must fail fast before spawning");
        assert!(err.contains("already occupied"), "{err}");
        assert!(err.contains("never kills external servers"), "{err}");
        assert!(
            !marker.exists(),
            "service command must not have been spawned when fixed port was occupied"
        );

        // Pre-existing dev server listener must remain completely alive and reachable!
        assert!(
            tcp_connect_loopback(
                &format!("127.0.0.1:{occupied_port}"),
                Duration::from_millis(500)
            )
            .is_ok(),
            "existing dev server must stay alive"
        );
        drop(existing_server);
    }

    #[test]
    fn fixed_port_ipv6_ready_url_formats_single_brackets_and_detects_occupied_port() {
        let ws = scratch_dir("fixed-port-ipv6");
        let log_dir = ws.join("logs");

        let spec = ServiceSpec {
            name: "ipv6-dev".into(),
            command: "true".into(),
            cwd: None,
            env: BTreeMap::new(),
            auto_port_var: None,
            port: None,
            ready_url: Some("http://[::1]:8080/health".into()),
            ready_tcp: None,
            ready_timeout_ms: Some(2_000),
            when_changed: Vec::new(),
            skip_if_env_set: None,
        };
        let svc = ManagedService::new(spec, ws.clone(), BTreeMap::new(), &log_dir).unwrap();
        let endpoints = svc.fixed_loopback_endpoints(Some("http://[::1]:8080/health"), None);
        assert!(
            endpoints.contains("[::1]:8080"),
            "expected single-bracketed IPv6 endpoint `[::1]:8080`, got {endpoints:?}"
        );
        assert!(
            !endpoints.iter().any(|e| e.contains("[[")),
            "must never double-bracket IPv6 host: {endpoints:?}"
        );

        // When IPv6 loopback is enabled on this host, verify live pre-check fails fast.
        if let Ok(existing_v6) = TcpListener::bind("[::1]:0") {
            let occupied_port = existing_v6.local_addr().unwrap().port();
            let marker = ws.join("ipv6-should-not-spawn.txt");
            let live_spec = ServiceSpec {
                name: "ipv6-live".into(),
                command: format!("echo spawned > {:?}", marker.to_string_lossy()),
                cwd: None,
                env: BTreeMap::new(),
                auto_port_var: None,
                port: None,
                ready_url: Some(format!("http://[::1]:{occupied_port}/")),
                ready_tcp: None,
                ready_timeout_ms: Some(2_000),
                when_changed: Vec::new(),
                skip_if_env_set: None,
            };
            let mut live_svc =
                ManagedService::new(live_spec, ws.clone(), BTreeMap::new(), &log_dir).unwrap();
            let err = live_svc
                .start()
                .expect_err("occupied IPv6 fixed port must fail fast before spawning");
            assert!(err.contains("already occupied"), "{err}");
            assert!(err.contains(&format!("[::1]:{occupied_port}")), "{err}");
            assert!(!marker.exists());
            drop(existing_v6);
        }
    }
}
