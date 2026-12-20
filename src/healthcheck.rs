//! Pure-std service healthcheck configuration, probe runner, and status reporting.
//!
//! Every probe is bounded by a monotonic deadline: name resolution,
//! connect, request/response, command execution with process-group
//! teardown, and the sleeps between retries all spend from one budget.
//! Failure details carry a safe category (`timeout`, `connect_refused`,
//! `malformed_http`, `http_status_<code>`, `command_exit_<code>`,
//! `dns_failed`, `deadline_exceeded`, ...) — never raw probe output and
//! never a credential-bearing URL.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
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
/// Hard ceiling on bytes drained from one of a command probe's output
/// pipes. Past the cap the reader stops: a chatty (or hostile) probe can
/// grow the launcher's memory no further than this.
const MAX_COMMAND_OUTPUT_BYTES: usize = 8 * 1024;
const POLL_SLEEP_MS: u64 = 10;
/// Returned when the whole budget was spent before a probe could start.
const DEADLINE_EXCEEDED: &str = "deadline_exceeded: no budget left for probes";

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
    /// Safe diagnostic: a failure category (`timeout`, `connect_refused`,
    /// `malformed_http`, `http_status_<code>`, `command_exit_<code>`,
    /// `dns_failed`, `deadline_exceeded`, ...) with context that never
    /// carries raw probe output or credential-bearing URLs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Run a single healthcheck probe attempt without retrying.
pub fn check_health_once(config: &Healthcheck) -> HealthStatus {
    let mut dns = None;
    check_health_attempt(config, &mut dns)
}

/// Run a healthcheck up to `config.retries` attempts, sleeping `config.interval_secs` between failures.
pub fn check_health(config: &Healthcheck) -> HealthStatus {
    let started = Instant::now();
    let max_attempts = config.retries.max(1);
    let interval = Duration::from_secs(config.interval_secs);
    let mut last_detail = None;
    // One name-resolution helper for the whole run: retries never pile a
    // second blocked lookup on top of the first.
    let mut dns = None;

    for attempt in 1..=max_attempts {
        let single = check_health_attempt(config, &mut dns);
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

/// Outcome of one attempt against the per-attempt timeout floor (used by
/// the standalone and retry loops, where no larger budget applies).
fn check_health_attempt(config: &Healthcheck, dns: &mut Option<DnsHelper>) -> HealthStatus {
    let started = Instant::now();
    let stop = started + Duration::from_secs(config.timeout_secs.max(1));
    match execute_probe(&config.probe, stop, dns) {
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

/// Poll a healthcheck until it succeeds or `timeout` elapses.
///
/// `timeout` is a monotonic total budget: it covers name resolution,
/// connect, request and response, command execution with teardown, and
/// the sleeps between attempts. A zero budget starts no probe at all —
/// nothing is connected to and nothing is spawned.
pub fn wait_for_healthy(config: &Healthcheck, timeout: Duration) -> HealthStatus {
    let started = Instant::now();
    let deadline = started + timeout;
    let interval = Duration::from_secs(config.interval_secs.max(1));
    let mut attempts: u32 = 0;
    let mut last_detail: Option<String> = None;
    let mut dns = None;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return HealthStatus {
                healthy: false,
                attempts,
                latency_ms: elapsed_ms(started),
                detail: Some(last_detail.unwrap_or_else(|| DEADLINE_EXCEEDED.to_string())),
            };
        }

        attempts = attempts.saturating_add(1);
        // The attempt is clamped to whatever budget is left: a configured
        // per-attempt timeout is a ceiling, never a promise of time.
        let stop = Instant::now() + Duration::from_secs(config.timeout_secs).min(remaining);
        match execute_probe(&config.probe, stop, &mut dns) {
            Ok(detail) => {
                return HealthStatus {
                    healthy: true,
                    attempts,
                    latency_ms: elapsed_ms(started),
                    detail: Some(detail),
                }
            }
            Err(err) => last_detail = Some(err),
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return HealthStatus {
                healthy: false,
                attempts,
                latency_ms: elapsed_ms(started),
                detail: last_detail,
            };
        }
        std::thread::sleep(interval.min(remaining));
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn execute_probe(
    probe: &HealthProbe,
    stop: Instant,
    dns: &mut Option<DnsHelper>,
) -> Result<String, String> {
    match probe {
        HealthProbe::Http { url } => probe_http(url, stop, dns),
        HealthProbe::Tcp { addr } => probe_tcp(addr, stop, dns),
        HealthProbe::Command { program, args } => probe_command(program, args, stop),
    }
}

fn probe_tcp(addr: &str, stop: Instant, dns: &mut Option<DnsHelper>) -> Result<String, String> {
    let resolved = resolve_bounded(addr, stop, dns)?;
    connect_any(&resolved, stop)?;
    // Dropping the stream closes the connection: the answer was the
    // handshake, nothing lingers on the probed service.
    Ok(format!("tcp connected {addr}"))
}

fn probe_http(url: &str, stop: Instant, dns: &mut Option<DnsHelper>) -> Result<String, String> {
    let (authority, path) = parse_http_url(url)?;
    let (host_header, connect_target) = normalize_http_authority(&authority)?;
    // Every message about this probe renders the redacted form: the
    // request line may carry a query token, the errors never may.
    let target = format!(
        "http://{host_header}{}",
        path.split(['?', '#']).next().unwrap_or("/")
    );

    let resolved = resolve_bounded(&connect_target, stop, dns)?;
    let mut stream = connect_any(&resolved, stop).map_err(|err| format!("{err} [{target}]"))?;

    let socket_timeout = until(stop).max(Duration::from_millis(1));
    stream
        .set_read_timeout(Some(socket_timeout))
        .map_err(|_| "read_failed: cannot set the read timeout".to_string())?;
    stream
        .set_write_timeout(Some(socket_timeout))
        .map_err(|_| "write_failed: cannot set the write timeout".to_string())?;

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nUser-Agent: hearthr\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).map_err(|err| {
        if is_timeout(&err) {
            "timeout".to_string()
        } else {
            format!("write_failed: {err}")
        }
    })?;

    let status_line = read_http_status_line(&mut stream)?;
    let code = parse_http_status_code(&status_line)?;
    if (200..400).contains(&code) {
        return Ok(format!("http {code}"));
    }

    Err(format!("http_status_{code} [{target}]"))
}

fn probe_command(program: &str, args: &[String], stop: Instant) -> Result<String, String> {
    if program.trim().is_empty() {
        return Err("command_failed: healthcheck command program is empty".into());
    }

    let mut builder = ProcessCommand::new(program);
    builder
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_probe_group(&mut builder);

    let mut child = builder
        .spawn()
        .map_err(|err| format!("spawn_failed: {program}: {err}"))?;
    let pid = child.id();

    // Output is drained on detached, byte-capped readers and discarded:
    // the verdict is the exit code alone, so a descendant that inherited
    // the pipes can never hold the wait hostage — the group reap closes
    // the pipes and the readers end on their own.
    drain_pipe_detached(child.stdout.take());
    drain_pipe_detached(child.stderr.take());

    let exit = loop {
        match child.try_wait() {
            Ok(Some(exit)) => break exit,
            Ok(None) => {
                if Instant::now() >= stop {
                    reap_process(&mut child, pid);
                    return Err("timeout".into());
                }
                std::thread::sleep(Duration::from_millis(POLL_SLEEP_MS));
            }
            Err(err) => {
                reap_process(&mut child, pid);
                return Err(format!("command_failed: waiting for {program}: {err}"));
            }
        }
    };

    // Whatever the probe left behind — a backgrounded descendant still
    // holding the output pipes — is torn down with the group; the direct
    // child has exited, so `wait` only collects its exit record.
    reap_group(pid);
    let _ = child.wait();

    if exit.success() {
        return Ok("command_ok".to_string());
    }
    Err(match exit.code() {
        Some(code) => format!("command_exit_{code}"),
        None => "command_exit_signal".into(),
    })
}

/// Drain one pipe on a detached thread, reading at most
/// [`MAX_COMMAND_OUTPUT_BYTES`] and keeping the read end open so the
/// writer's view of the pipe is normal until the probe ends. Nothing is
/// joined: the readers see EOF the moment the group teardown closes the
/// write ends, and a reader that lingers costs a parked thread, never a
/// blocked verdict.
fn drain_pipe_detached(pipe: Option<impl Read + Send + 'static>) {
    let Some(mut reader) = pipe else { return };
    // If the thread cannot start, its pipe handle drops with the closure
    // and the writer learns EPIPE at the next write — the drain is
    // diagnostic plumbing, never a dependency.
    drop(
        std::thread::Builder::new()
            .name("hearthr-healthcheck-pipe".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                let mut seen = 0usize;
                while seen < MAX_COMMAND_OUTPUT_BYTES {
                    match reader.read(&mut buf) {
                        Ok(0) => return,
                        Ok(read) => seen += read,
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    }
                }
            }),
    );
}

/// A live (or already-answered) name-resolution helper. One slot per
/// probe run: while a previous lookup is still blocked, no second worker
/// is ever started.
type DnsHelper = Receiver<Result<Vec<SocketAddr>, String>>;

/// Resolve `target` without ever blocking past `stop`. IP literals skip
/// the resolver entirely; a real lookup runs on at most one helper
/// thread whose result the next attempt can pick up without spawning
/// another.
fn resolve_bounded(
    target: &str,
    stop: Instant,
    helper: &mut Option<DnsHelper>,
) -> Result<Vec<SocketAddr>, String> {
    if let Ok(sock_addr) = target.parse::<SocketAddr>() {
        return Ok(vec![sock_addr]);
    }

    let rx = match helper.take() {
        Some(rx) => rx,
        None => {
            let (tx, rx) = channel();
            let target = target.to_string();
            if std::thread::Builder::new()
                .name("hearthr-healthcheck-dns".into())
                .spawn(move || {
                    let _ = tx.send(resolve_addrs(&target));
                })
                .is_err()
            {
                return Err("dns_failed: name resolution helper could not start".into());
            }
            rx
        }
    };

    match rx.recv_timeout(until(stop)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            // The single blocked helper stays in its slot: the next
            // attempt waits on the same lookup instead of stacking a new
            // worker on the stalled one.
            *helper = Some(rx);
            Err("dns_failed: name resolution did not answer inside the probe deadline".into())
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err("dns_failed: name resolution helper died before answering".into())
        }
    }
}

fn resolve_addrs(addr: &str) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|err| format!("dns_failed: resolving {addr}: {err}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("dns_failed: no addresses resolved for {addr}"));
    }
    Ok(addrs)
}

fn connect_any(addrs: &[SocketAddr], stop: Instant) -> Result<TcpStream, String> {
    let mut last_err = None;
    for sock_addr in addrs {
        let remaining = until(stop);
        if remaining.is_zero() {
            return Err("deadline_exceeded: connect budget spent".into());
        }
        match TcpStream::connect_timeout(sock_addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                last_err = Some(if is_timeout(&err) {
                    "timeout".to_string()
                } else if err.kind() == ErrorKind::ConnectionRefused {
                    "connect_refused".to_string()
                } else {
                    format!("connect_failed: {sock_addr}: {}", err.kind())
                });
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "connect_failed: no addresses to connect".into()))
}

fn parse_http_url(url: &str) -> Result<(String, String), String> {
    let Some(rest) = url.strip_prefix(HTTP_PREFIX) else {
        // The raw URL is never echoed: it may carry credentials.
        return Err("unsupported_url: only http:// healthcheck URLs are supported".into());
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
        return Err("unsupported_url: healthcheck URL has no host".into());
    }

    let path = if path_raw.is_empty() { "/" } else { path_raw };
    Ok((authority.to_string(), path.to_string()))
}

fn normalize_http_authority(authority: &str) -> Result<(String, String), String> {
    // Userinfo never belongs on the wire and never reaches a message:
    // `user:pass@host` connects as `host`, the credential stays out of
    // every line this probe can produce.
    let authority = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };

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
        return Err(format!(
            "unsupported_url: invalid IPv6 host authority: {authority}"
        ));
    }

    if authority.contains(':') {
        Ok((authority.to_string(), authority.to_string()))
    } else {
        Ok((authority.to_string(), format!("{authority}:80")))
    }
}

/// Read the status line, capped at [`MAX_HTTP_RESPONSE_BYTES`]; the body
/// is never read at all. The raw line stays out of every error: it is
/// server-supplied bytes.
fn read_http_status_line(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = [0u8; MAX_HTTP_RESPONSE_BYTES];
    let bytes_read = stream.read(&mut buf).map_err(|err| {
        if is_timeout(&err) {
            "timeout".to_string()
        } else {
            "malformed_http: the response could not be read".to_string()
        }
    })?;
    if bytes_read == 0 {
        return Err("malformed_http: empty response".into());
    }

    let text = String::from_utf8_lossy(&buf[..bytes_read]);
    match text.lines().next() {
        Some(line) if !line.trim().is_empty() => Ok(line.to_string()),
        _ => Err("malformed_http: missing status line".into()),
    }
}

fn parse_http_status_code(status_line: &str) -> Result<u16, String> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err("malformed_http: status line does not start with HTTP/".into());
    }

    let code_str = parts
        .next()
        .ok_or("malformed_http: missing HTTP status code")?;
    code_str
        .parse::<u16>()
        .map_err(|_| "malformed_http: HTTP status code is not a number".to_string())
}

/// Put the probe command in its own process group so [`reap_group`] can
/// take the whole tree — the probe and everything it backgrounded — down
/// with one signal (mirrors the provider teardown in [`crate::env_provider`]).
#[cfg(unix)]
fn configure_probe_group(builder: &mut ProcessCommand) {
    use std::os::unix::process::CommandExt as _;
    // The `setpgid` runs in the forked child before it execs; the probe
    // leads its own group from its first instruction.
    builder.process_group(0);
}

#[cfg(not(unix))]
fn configure_probe_group(_builder: &mut ProcessCommand) {}

/// Kill every process still in the probe's group. The probe led its own
/// group, so the group id is its pid.
#[cfg(unix)]
fn reap_group(pid: u32) {
    // SAFETY: `killpg` with a recorded probe pid; a group that is already
    // gone answers ESRCH, which is exactly the desired state.
    unsafe { libc::killpg(pid as libc::c_int, libc::SIGKILL) };
}

/// Without process-group semantics on this platform, the closest the
/// standard library reaches is the scheduler's own tree kill.
#[cfg(not(unix))]
fn reap_group(pid: u32) {
    let pid = pid.to_string();
    let _ = ProcessCommand::new("taskkill")
        .args(["/PID", &pid, "/T", "/F"])
        .output();
}

fn reap_process(child: &mut Child, pid: u32) {
    reap_group(pid);
    let _ = child.kill();
    let _ = child.wait();
}

fn is_timeout(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

fn until(stop: Instant) -> Duration {
    stop.saturating_duration_since(Instant::now())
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
        assert!(slow_status.detail.unwrap().starts_with("timeout"));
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
