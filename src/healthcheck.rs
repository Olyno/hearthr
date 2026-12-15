//! Pure-std service healthcheck configuration, probe runner, and status reporting.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Default interval in seconds between healthcheck retries.
pub const DEFAULT_INTERVAL_SECS: u64 = 10;

/// Default timeout in seconds for a single healthcheck probe attempt.
pub const DEFAULT_TIMEOUT_SECS: u64 = 5;

/// Default maximum probe attempts before reporting unhealthy.
pub const DEFAULT_RETRIES: u32 = 3;

const HTTP_PREFIX: &str = "http://";
const MAX_HTTP_RESPONSE_BYTES: usize = 4096;
const POLL_SLEEP_MS: u64 = 10;

fn default_interval_secs() -> u64 {
    DEFAULT_INTERVAL_SECS
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn default_retries() -> u32 {
    DEFAULT_RETRIES
}

/// Probe mechanism used to check service readiness or liveness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HealthProbe {
    /// HTTP/1.1 GET probe expecting a 2xx or 3xx status code.
    Http { url: String },
    /// TCP connect probe against a `host:port` target.
    Tcp { addr: String },
    /// Direct executable + argv probe (no shell); exit code 0 is healthy.
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

/// Configuration for service readiness and liveness probing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Healthcheck {
    /// Probe target and protocol.
    pub probe: HealthProbe,
    /// Seconds to wait between failed probe attempts.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// Seconds allowed per single probe attempt.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Maximum attempts performed by [`check_health`].
    #[serde(default = "default_retries")]
    pub retries: u32,
}

impl Healthcheck {
    /// Build an HTTP GET healthcheck with default timing and retries.
    pub fn http(url: impl Into<String>) -> Self {
        Self::from_probe(HealthProbe::Http { url: url.into() })
    }

    /// Build a TCP connect healthcheck with default timing and retries.
    pub fn tcp(addr: impl Into<String>) -> Self {
        Self::from_probe(HealthProbe::Tcp { addr: addr.into() })
    }

    /// Build a direct command healthcheck (no shell) with default timing and retries.
    pub fn command(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::from_probe(HealthProbe::Command {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        })
    }

    fn from_probe(probe: HealthProbe) -> Self {
        Self {
            probe,
            interval_secs: DEFAULT_INTERVAL_SECS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            retries: DEFAULT_RETRIES,
        }
    }

    /// Override the interval in seconds between probe attempts.
    pub fn interval_secs(mut self, secs: u64) -> Self {
        self.interval_secs = secs;
        self
    }

    /// Override the per-attempt timeout in seconds.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }

    /// Override the maximum retry count.
    pub fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }
}

/// Outcome reported after running a healthcheck probe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthStatus {
    /// Whether the service responded within policy as healthy.
    pub healthy: bool,
    /// Number of probe attempts executed.
    pub attempts: u32,
    /// Total elapsed milliseconds across the probe run.
    pub latency_ms: u64,
    /// Diagnostic message or status summary, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Run a single healthcheck probe attempt without retrying.
pub fn check_health_once(config: &Healthcheck) -> HealthStatus {
    let started = Instant::now();
    let timeout = Duration::from_secs(config.timeout_secs.max(1));

    match execute_probe(&config.probe, timeout) {
        Ok(detail) => HealthStatus {
            healthy: true,
            attempts: 1,
            latency_ms: elapsed_ms(started),
            detail: Some(detail),
        },
        Err(err) => HealthStatus {
            healthy: false,
            attempts: 1,
            latency_ms: elapsed_ms(started),
            detail: Some(err),
        },
    }
}

/// Run a healthcheck up to `config.retries` attempts, sleeping `config.interval_secs` between failures.
pub fn check_health(config: &Healthcheck) -> HealthStatus {
    let started = Instant::now();
    let max_attempts = config.retries.max(1);
    let interval = Duration::from_secs(config.interval_secs);
    let mut last_detail = None;

    for attempt in 1..=max_attempts {
        let single = check_health_once(config);
        if single.healthy {
            return HealthStatus {
                healthy: true,
                attempts: attempt,
                latency_ms: elapsed_ms(started),
                detail: single.detail,
            };
        }

        last_detail = single.detail;
        if attempt < max_attempts && !interval.is_zero() {
            std::thread::sleep(interval);
        }
    }

    HealthStatus {
        healthy: false,
        attempts: max_attempts,
        latency_ms: elapsed_ms(started),
        detail: last_detail,
    }
}

/// Poll a healthcheck until it succeeds or `timeout` elapses.
pub fn wait_for_healthy(config: &Healthcheck, timeout: Duration) -> HealthStatus {
    let started = Instant::now();
    let deadline = started + timeout;
    let interval = Duration::from_secs(config.interval_secs.max(1));
    let mut attempts: u32 = 0;

    loop {
        attempts = attempts.saturating_add(1);
        let single = check_health_once(config);
        if single.healthy {
            return HealthStatus {
                healthy: true,
                attempts,
                latency_ms: elapsed_ms(started),
                detail: single.detail,
            };
        }

        let now = Instant::now();
        if now >= deadline {
            return HealthStatus {
                healthy: false,
                attempts,
                latency_ms: elapsed_ms(started),
                detail: single.detail,
            };
        }

        let remaining = deadline.saturating_duration_since(now);
        std::thread::sleep(interval.min(remaining));
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn execute_probe(probe: &HealthProbe, timeout: Duration) -> Result<String, String> {
    match probe {
        HealthProbe::Http { url } => probe_http(url, timeout),
        HealthProbe::Tcp { addr } => probe_tcp(addr, timeout),
        HealthProbe::Command { program, args } => probe_command(program, args, timeout),
    }
}

fn probe_tcp(addr: &str, timeout: Duration) -> Result<String, String> {
    let resolved = resolve_addrs(addr)?;
    connect_any(&resolved, timeout)?;
    Ok(format!("tcp connected {addr}"))
}

fn probe_http(url: &str, timeout: Duration) -> Result<String, String> {
    let (authority, path) = parse_http_url(url)?;
    let (host_header, connect_target) = normalize_http_authority(&authority)?;
    let resolved = resolve_addrs(&connect_target)?;
    let mut stream = connect_any(&resolved, timeout)?;

    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| format!("setting read timeout for {url}: {err}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| format!("setting write timeout for {url}: {err}"))?;

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nUser-Agent: hearthr\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|err| format!("writing HTTP probe to {url}: {err}"))?;

    let status_line = read_http_status_line(&mut stream, url)?;
    let code = parse_http_status_code(&status_line)?;
    if (200..400).contains(&code) {
        return Ok(format!("http {code}"));
    }

    Err(format!("http {code}: {status_line}"))
}

fn probe_command(program: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    if program.trim().is_empty() {
        return Err("healthcheck command program is empty".into());
    }

    let mut child = ProcessCommand::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("spawning healthcheck {program}: {err}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let deadline = Instant::now() + timeout;

    std::thread::scope(|scope| {
        let out_handle = scope.spawn(move || read_pipe_lossy(stdout));
        let err_handle = scope.spawn(move || read_pipe_lossy(stderr));

        let status = loop {
            match child.try_wait() {
                Ok(Some(exit)) => break Ok(exit),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!("healthcheck command {program} timed out"));
                    }
                    std::thread::sleep(Duration::from_millis(POLL_SLEEP_MS));
                }
                Err(err) => break Err(format!("waiting for healthcheck {program}: {err}")),
            }
        };

        let out_text = out_handle.join().unwrap_or_default();
        let err_text = err_handle.join().unwrap_or_default();

        match status {
            Ok(exit) if exit.success() => Ok(format!("command exited {}", exit)),
            Ok(exit) => {
                let detail = if err_text.trim().is_empty() {
                    out_text.trim().to_string()
                } else {
                    err_text.trim().to_string()
                };
                if detail.is_empty() {
                    Err(format!("command exited {exit}"))
                } else {
                    Err(format!("command exited {exit}: {detail}"))
                }
            }
            Err(err) => Err(err),
        }
    })
}

fn read_pipe_lossy(pipe: Option<impl Read>) -> String {
    let Some(mut reader) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn resolve_addrs(addr: &str) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|err| format!("resolving {addr}: {err}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("no addresses resolved for {addr}"));
    }
    Ok(addrs)
}

fn connect_any(addrs: &[SocketAddr], timeout: Duration) -> Result<TcpStream, String> {
    let mut last_err = None;
    for sock_addr in addrs {
        match TcpStream::connect_timeout(sock_addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(match last_err {
        Some(err) => format!("connect failed: {err}"),
        None => "no addresses to connect".into(),
    })
}

fn parse_http_url(url: &str) -> Result<(String, String), String> {
    let Some(rest) = url.strip_prefix(HTTP_PREFIX) else {
        return Err(format!(
            "unsupported healthcheck URL (expected {HTTP_PREFIX}...): {url}"
        ));
    };

    let (authority_raw, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let authority = authority_raw
        .split('?')
        .next()
        .unwrap_or(authority_raw)
        .trim();
    if authority.is_empty() {
        return Err(format!("missing host in healthcheck URL: {url}"));
    }

    let path = if path_raw.is_empty() { "/" } else { path_raw };
    Ok((authority.to_string(), path.to_string()))
}

fn normalize_http_authority(authority: &str) -> Result<(String, String), String> {
    if authority.starts_with('[') {
        if let Some(end_bracket) = authority.find(']') {
            let after = &authority[end_bracket + 1..];
            if after.is_empty() {
                return Ok((authority.to_string(), format!("{authority}:80")));
            }
            if after.starts_with(':') {
                return Ok((authority.to_string(), authority.to_string()));
            }
        }
        return Err(format!("invalid IPv6 host authority: {authority}"));
    }

    if authority.contains(':') {
        Ok((authority.to_string(), authority.to_string()))
    } else {
        Ok((authority.to_string(), format!("{authority}:80")))
    }
}

fn read_http_status_line(stream: &mut TcpStream, url: &str) -> Result<String, String> {
    let mut buf = [0u8; MAX_HTTP_RESPONSE_BYTES];
    let bytes_read = stream
        .read(&mut buf)
        .map_err(|err| format!("reading HTTP probe from {url}: {err}"))?;
    if bytes_read == 0 {
        return Err(format!("empty HTTP response from {url}"));
    }

    let text = String::from_utf8_lossy(&buf[..bytes_read]);
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return Err(format!("missing HTTP status line from {url}"));
    }
    Ok(first_line.to_string())
}

fn parse_http_status_code(status_line: &str) -> Result<u16, String> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!("invalid HTTP status line: {status_line}"));
    }

    let code_str = parts
        .next()
        .ok_or_else(|| format!("missing HTTP status code: {status_line}"))?;
    code_str
        .parse::<u16>()
        .map_err(|err| format!("invalid HTTP status code {code_str:?}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn spawn_http_server(status_line: &str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!("{status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut conn = stream;
                let mut req = [0u8; 512];
                let _ = conn.read(&mut req);
                let _ = conn.write_all(response.as_bytes());
            }
        });

        addr
    }

    #[test]
    fn tcp_probe_succeeds_on_open_listener_and_fails_on_closed_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _accept = std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let ok_cfg = Healthcheck::tcp(addr.to_string()).timeout_secs(2);
        let ok_status = check_health_once(&ok_cfg);
        assert!(ok_status.healthy, "{ok_status:?}");
        assert_eq!(ok_status.attempts, 1);

        let bad_cfg = Healthcheck::tcp("127.0.0.1:0")
            .timeout_secs(1)
            .interval_secs(0)
            .retries(2);
        let bad_status = check_health(&bad_cfg);
        assert!(!bad_status.healthy);
        assert_eq!(bad_status.attempts, 2);
    }

    #[test]
    fn http_probe_accepts_2xx_and_rejects_5xx() {
        let ok_addr = spawn_http_server("HTTP/1.1 200 OK");
        let ok_cfg = Healthcheck::http(format!("http://{ok_addr}/health")).timeout_secs(2);
        let ok_status = check_health_once(&ok_cfg);
        assert!(ok_status.healthy, "{ok_status:?}");
        assert_eq!(ok_status.detail.as_deref(), Some("http 200"));

        let err_addr = spawn_http_server("HTTP/1.1 503 Service Unavailable");
        let err_cfg = Healthcheck::http(format!("http://{err_addr}/ready")).timeout_secs(2);
        let err_status = check_health_once(&err_cfg);
        assert!(!err_status.healthy, "{err_status:?}");
        assert!(err_status.detail.unwrap().contains("503"));
    }

    #[test]
    fn http_probe_rejects_unsupported_scheme() {
        let cfg = Healthcheck::http("https://127.0.0.1:8443/health");
        let status = check_health_once(&cfg);
        assert!(!status.healthy);
        assert!(status.detail.unwrap().contains("unsupported"));
    }

    #[cfg(unix)]
    #[test]
    fn command_probe_checks_exit_status_and_enforces_timeout() {
        let ok_cfg = Healthcheck::command("true", Vec::<String>::new()).timeout_secs(2);
        assert!(check_health_once(&ok_cfg).healthy);

        let fail_cfg = Healthcheck::command("false", Vec::<String>::new()).timeout_secs(2);
        assert!(!check_health_once(&fail_cfg).healthy);

        let slow_cfg = Healthcheck::command("sleep", ["5"]).timeout_secs(1);
        let slow_status = check_health_once(&slow_cfg);
        assert!(!slow_status.healthy);
        assert!(slow_status.detail.unwrap().contains("timed out"));
    }

    #[test]
    fn wait_for_healthy_returns_status_for_open_and_unreachable_targets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let open_addr = listener.local_addr().unwrap();
        let _accept = std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let ok_cfg = Healthcheck::tcp(open_addr.to_string())
            .interval_secs(1)
            .timeout_secs(1);
        let ok_status = wait_for_healthy(&ok_cfg, Duration::from_secs(1));
        assert!(ok_status.healthy);
        assert_eq!(ok_status.attempts, 1);

        let bad_cfg = Healthcheck::tcp("127.0.0.1:0")
            .interval_secs(1)
            .timeout_secs(1);
        let bad_status = wait_for_healthy(&bad_cfg, Duration::from_millis(100));
        assert!(!bad_status.healthy);
        assert!(bad_status.attempts >= 1);
    }
}
