//! Ephemeral per-run SOCKS5 (`socks5://`) loopback & egress-gating proxy for
//! attached CDP `BrowserContext`s (`Target.createBrowserContext` `proxyServer`).
//!
//! Solves two problems simultaneously with zero HTTP header rewriting and zero
//! per-subresource CDP JSON-RPC round-trips:
//! 1. **Container-to-host loopback bridging**: when a persistent headed Chrome
//!    runs inside an isolated Docker bridge container (for example `headed-chrome`
//!    on `br-headed0`), `http://127.0.0.1:<port>` and `http://localhost:<port>`
//!    inside `BrowserContext` route transparently to the host's loopback services
//!    while preserving `window.location.origin`, `window.isSecureContext`, `Host`
//!    headers (Vite DNS-rebinding guards), `SameSite` cookies, WebSockets (`ws://`),
//!    and Server-Sent Events (`EventSource`).
//! 2. **Socket-level egress & self-CDP isolation**: enforces the exact same
//!    loopback + `verify.browser.allowedHosts` policy as `--host-resolver-rules`
//!    for external Chrome processes, blocks DNS-rebinding to private/loopback/link-local
//!    IPs unless explicitly allowlisted by IP, and forbids connecting back to
//!    Chrome's own `--remote-debugging-port` (`blocked_loopback_port`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;

use riff_core::settings::BrowserSettings;

const MAX_CONCURRENT_SOCKS_CONNS: usize = 128;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Well-known deterministic Docker bridge gateway IP used by the `headed-browser`
/// Docker stack (`br-headed0` = `172.24.40.1/24`).
pub const DEFAULT_HEADED_DOCKER_BRIDGE_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(172, 24, 40, 1));

pub struct SocksBridgeGuard {
    proxy_url: String,
    bind_addr: SocketAddr,
    shutdown_tx: Option<watch::Sender<bool>>,
    accept_task: Option<JoinHandle<()>>,
}

impl SocksBridgeGuard {
    /// Starts an ephemeral SOCKS5 proxy bound to `bind_ip:0` on the shared Tokio runtime.
    pub fn start(
        bind_ip: IpAddr,
        blocked_loopback_port: u16,
        settings: BrowserSettings,
        contacted_non_loopback: Option<Arc<AtomicBool>>,
    ) -> Result<Self, String> {
        let std_listener = std::net::TcpListener::bind(SocketAddr::new(bind_ip, 0))
            .map_err(|e| format!("cannot bind SOCKS5 browser bridge on `{bind_ip}:0`: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("cannot set SOCKS5 listener nonblocking: {e}"))?;
        let bind_addr = std_listener
            .local_addr()
            .map_err(|e| format!("cannot query SOCKS5 listener address: {e}"))?;

        let proxy_url = match bind_addr.ip() {
            IpAddr::V4(v4) => format!("socks5://{v4}:{}", bind_addr.port()),
            IpAddr::V6(v6) => format!("socks5://[{v6}]:{}", bind_addr.port()),
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let settings = Arc::new(settings);
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_SOCKS_CONNS));

        let accept_task = riff_core::runtime::handle().spawn(async move {
            let Ok(listener) = TcpListener::from_std(std_listener) else {
                return;
            };
            let mut rx = shutdown_rx.clone();
            loop {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let settings_cl = Arc::clone(&settings);
                        let non_lo = contacted_non_loopback.clone();
                        let mut conn_rx = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            tokio::select! {
                                _ = conn_rx.changed() => {}
                                _ = handle_socks5_client(
                                    stream,
                                    blocked_loopback_port,
                                    &settings_cl,
                                    non_lo.as_deref(),
                                ) => {}
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            proxy_url,
            bind_addr,
            shutdown_tx: Some(shutdown_tx),
            accept_task: Some(accept_task),
        })
    }

    pub fn proxy_url(&self) -> &str {
        &self.proxy_url
    }

    pub fn bind_addr(&self) -> SocketAddr {
        self.bind_addr
    }
}

impl Drop for SocksBridgeGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
        }
    }
}

/// Checks whether `DEFAULT_HEADED_DOCKER_BRIDGE_IP` (`172.24.40.1`) is assigned
/// to a local interface on this kernel (returns in < 0.05 ms with zero subprocesses).
pub fn has_default_headed_docker_bridge() -> bool {
    std::net::TcpListener::bind(SocketAddr::new(DEFAULT_HEADED_DOCKER_BRIDGE_IP, 0)).is_ok()
}

#[derive(Debug, Clone)]
enum SocksDest {
    Ip(IpAddr),
    Domain(String),
}

async fn handle_socks5_client(
    mut cli: TcpStream,
    blocked_loopback_port: u16,
    settings: &BrowserSettings,
    contacted_non_loopback: Option<&AtomicBool>,
) -> Result<(), ()> {
    let (dest, port) = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_socks5_connect(&mut cli))
        .await
        .map_err(|_| ())??;

    if port == 0 {
        let _ = send_socks5_reply(&mut cli, 0x02).await;
        return Err(());
    }

    let upstream = match resolve_and_authorize_target(
        &dest,
        port,
        blocked_loopback_port,
        settings,
        contacted_non_loopback,
    )
    .await
    {
        Ok(addrs) => connect_first_reachable(&addrs).await,
        Err(rep_code) => {
            let _ = send_socks5_reply(&mut cli, rep_code).await;
            return Err(());
        }
    };

    let mut up = match upstream {
        Ok(s) => s,
        Err(_) => {
            let _ = send_socks5_reply(&mut cli, 0x05).await; // Connection refused
            return Err(());
        }
    };
    let _ = up.set_nodelay(true);
    send_socks5_reply(&mut cli, 0x00).await?;

    let _ = tokio::io::copy_bidirectional(&mut cli, &mut up).await;
    Ok(())
}

async fn read_socks5_connect(cli: &mut TcpStream) -> Result<(SocksDest, u16), ()> {
    let mut hdr = [0u8; 2];
    cli.read_exact(&mut hdr).await.map_err(|_| ())?;
    if hdr[0] != 0x05 || hdr[1] == 0 {
        return Err(());
    }
    let mut methods = vec![0u8; usize::from(hdr[1])];
    cli.read_exact(&mut methods).await.map_err(|_| ())?;
    if !methods.contains(&0x00) {
        let _ = cli.write_all(&[0x05, 0xFF]).await;
        return Err(());
    }
    cli.write_all(&[0x05, 0x00]).await.map_err(|_| ())?;

    let mut req = [0u8; 4];
    cli.read_exact(&mut req).await.map_err(|_| ())?;
    if req[0] != 0x05 {
        return Err(());
    }
    if req[1] != 0x01 {
        // Only CONNECT (0x01) is supported.
        let _ = send_socks5_reply(cli, 0x07).await;
        return Err(());
    }

    let dest = match req[3] {
        0x01 => {
            let mut b = [0u8; 4];
            cli.read_exact(&mut b).await.map_err(|_| ())?;
            SocksDest::Ip(IpAddr::V4(Ipv4Addr::from(b)))
        }
        0x04 => {
            let mut b = [0u8; 16];
            cli.read_exact(&mut b).await.map_err(|_| ())?;
            SocksDest::Ip(IpAddr::V6(Ipv6Addr::from(b)))
        }
        0x03 => {
            let mut len_b = [0u8; 1];
            cli.read_exact(&mut len_b).await.map_err(|_| ())?;
            let len = usize::from(len_b[0]);
            if len == 0 || len > 253 {
                let _ = send_socks5_reply(cli, 0x04).await;
                return Err(());
            }
            let mut domain_b = vec![0u8; len];
            cli.read_exact(&mut domain_b).await.map_err(|_| ())?;
            let raw = std::str::from_utf8(&domain_b)
                .map_err(|_| ())?
                .trim()
                .to_ascii_lowercase();
            let unbracketed = raw
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(&raw);
            if let Ok(ip) = unbracketed.parse::<IpAddr>() {
                SocksDest::Ip(ip)
            } else {
                SocksDest::Domain(raw)
            }
        }
        _ => {
            let _ = send_socks5_reply(cli, 0x08).await;
            return Err(());
        }
    };

    let mut port_b = [0u8; 2];
    cli.read_exact(&mut port_b).await.map_err(|_| ())?;
    let port = u16::from_be_bytes(port_b);
    Ok((dest, port))
}

async fn send_socks5_reply(cli: &mut TcpStream, rep: u8) -> Result<(), ()> {
    let pkt = [0x05, rep, 0x00, 0x01, 127, 0, 0, 1, 0, 0];
    cli.write_all(&pkt).await.map_err(|_| ())
}

async fn resolve_and_authorize_target(
    dest: &SocksDest,
    port: u16,
    blocked_loopback_port: u16,
    settings: &BrowserSettings,
    contacted_non_loopback: Option<&AtomicBool>,
) -> Result<Vec<SocketAddr>, u8> {
    match dest {
        SocksDest::Ip(ip) if ip.is_loopback() => {
            if port == blocked_loopback_port {
                return Err(0x02); // Never allow connecting back to Chrome's own CDP port!
            }
            Ok(vec![SocketAddr::new(*ip, port)])
        }
        SocksDest::Domain(d) if d == "localhost" => {
            if port == blocked_loopback_port {
                return Err(0x02);
            }
            // Try IPv4 127.0.0.1 first, then IPv6 ::1 without consulting /etc/hosts or external DNS.
            Ok(vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            ])
        }
        SocksDest::Ip(ip) => {
            let ip_str = ip.to_string();
            if !settings.is_host_allowed(&ip_str, Some(port)) {
                return Err(0x02); // Connection not allowed by ruleset
            }
            if let Some(flag) = contacted_non_loopback {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(vec![SocketAddr::new(*ip, port)])
        }
        SocksDest::Domain(domain) => {
            if !settings.is_host_allowed(domain, Some(port)) {
                return Err(0x02);
            }
            let resolved = tokio::time::timeout(
                UPSTREAM_CONNECT_TIMEOUT,
                tokio::net::lookup_host((domain.as_str(), port)),
            )
            .await
            .map_err(|_| 0x04u8)?
            .map_err(|_| 0x04u8)?;

            // Defend against DNS rebinding: a domain in `allowedHosts` must never resolve
            // to loopback, unspecified, multicast, link-local, or private RFC1918/ULA IPs
            // unless that exact IP literal is also explicitly trusted in `allowedHosts`.
            let mut safe_addrs = Vec::new();
            for addr in resolved {
                let ip = addr.ip();
                if is_internal_or_special_ip(ip)
                    && !settings.is_host_allowed(&ip.to_string(), Some(port))
                {
                    continue;
                }
                if ip.is_loopback() && port == blocked_loopback_port {
                    continue;
                }
                safe_addrs.push(addr);
            }
            if safe_addrs.is_empty() {
                return Err(0x02);
            }
            if let Some(flag) = contacted_non_loopback {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(safe_addrs)
        }
    }
}

fn is_internal_or_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64) // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_internal_or_special_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

async fn connect_first_reachable(addrs: &[SocketAddr]) -> Result<TcpStream, ()> {
    for addr in addrs {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(addr)).await
        {
            return Ok(stream);
        }
    }
    Err(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn socks5_bridge_forwards_allowed_loopback_blocks_cdp_port_and_blocks_external_hosts() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let app_port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nPONG");
            }
        });

        let cdp_port = 9222u16;
        let guard = SocksBridgeGuard::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            cdp_port,
            BrowserSettings::default(),
            None,
        )
        .unwrap();
        let prx_addr = guard.bind_addr();

        // 1. Allowed loopback target ("localhost:<app_port>") succeeds:
        let mut s1 = std::net::TcpStream::connect(prx_addr).unwrap();
        s1.write_all(&[0x05, 0x01, 0x00]).unwrap();
        let mut g1 = [0u8; 2];
        s1.read_exact(&mut g1).unwrap();
        assert_eq!(g1, [0x05, 0x00]);
        let host = b"localhost";
        let mut req1 = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        req1.extend_from_slice(host);
        req1.extend_from_slice(&app_port.to_be_bytes());
        s1.write_all(&req1).unwrap();
        let mut rep1 = [0u8; 10];
        s1.read_exact(&mut rep1).unwrap();
        assert_eq!(rep1[1], 0x00, "expected SOCKS5 success for localhost");
        s1.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s1.read_to_string(&mut resp).unwrap();
        assert!(resp.ends_with("PONG"), "{resp}");

        // 2. Blocked self-CDP port (127.0.0.1:9222) is rejected with 0x02:
        let mut s2 = std::net::TcpStream::connect(prx_addr).unwrap();
        s2.write_all(&[0x05, 0x01, 0x00]).unwrap();
        s2.read_exact(&mut g1).unwrap();
        let mut req2 = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        req2.extend_from_slice(&cdp_port.to_be_bytes());
        s2.write_all(&req2).unwrap();
        let mut rep2 = [0u8; 10];
        s2.read_exact(&mut rep2).unwrap();
        assert_eq!(rep2[1], 0x02, "expected SOCKS5 ruleset block for CDP port");

        // 3. Unauthorized external domain ("example.com:443") is rejected with 0x02:
        let mut s3 = std::net::TcpStream::connect(prx_addr).unwrap();
        s3.write_all(&[0x05, 0x01, 0x00]).unwrap();
        s3.read_exact(&mut g1).unwrap();
        let ext = b"example.com";
        let mut req3 = vec![0x05, 0x01, 0x00, 0x03, ext.len() as u8];
        req3.extend_from_slice(ext);
        req3.extend_from_slice(&443u16.to_be_bytes());
        s3.write_all(&req3).unwrap();
        let mut rep3 = [0u8; 10];
        s3.read_exact(&mut rep3).unwrap();
        assert_eq!(
            rep3[1], 0x02,
            "expected SOCKS5 ruleset block for unallowed external host"
        );
    }
}
