//! Readiness-deadline integration tests. Every target is a `127.0.0.1`
//! listener or a locally spawned child — nothing here leaves the machine.
//!
//! The tests share one process, so a single mutex serializes them: the
//! timing ceilings and the worker-thread census need the process to
//! themselves.

mod common;
use common as tempfile;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use hearthr::{wait_for_healthy, HealthStatus, Healthcheck, Service};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A configured per-attempt timeout far above every budget used here:
/// the budget, never the per-attempt timeout, must decide when the
/// probe run stops.
const STALLED_TIMEOUT_SECS: u64 = 10;
const BUDGET: Duration = Duration::from_millis(250);
const WALL_LIMIT: Duration = Duration::from_millis(500);

/// A loopback listener that accepts connections, counts them, and
/// answers nothing. Accepted streams stay open inside the accept thread,
/// so a probe against this peer hangs on the response, never on a close.
fn stalled_listener() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    (addr, accepted)
}

/// A loopback HTTP responder: the first `fail_first` connections are
/// closed without a word, every later connection gets `response`.
fn http_responder(response: &'static str, fail_first: usize) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let served = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&served);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let mut conn = stream;
            let mut request = [0u8; 512];
            if count > fail_first {
                let _ = conn.read(&mut request);
                let _ = conn.write_all(response.as_bytes());
            }
            // Dropping `conn` here answers nothing on the fail-first
            // pass and closes the keep-alive-free exchange after it.
        }
    });
    (addr, served)
}

/// A port that answers SYN with RST: bound once, then dropped.
fn refused_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn assert_safe_bounded(status: &HealthStatus, started: Instant, category: &str) {
    assert!(!status.healthy, "expected unhealthy, got {status:?}");
    let took = started.elapsed();
    assert!(
        took < WALL_LIMIT,
        "probe run outlived its budget: {took:?} for {status:?}"
    );
    let detail = status.detail.clone().unwrap_or_default();
    assert!(
        detail.starts_with(category),
        "expected category {category:?}, got {detail:?}"
    );
}

#[test]
fn zero_budget_starts_no_probe() {
    let _serial = serial();

    let (addr, accepted) = stalled_listener();
    let started = Instant::now();
    let tcp_status = wait_for_healthy(
        &Healthcheck::tcp(addr.to_string()).timeout_secs(STALLED_TIMEOUT_SECS),
        Duration::ZERO,
    );
    assert!(!tcp_status.healthy, "{tcp_status:?}");
    assert_eq!(tcp_status.attempts, 0, "zero budget must start no probe");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "zero budget must return immediately"
    );

    let http_status = wait_for_healthy(
        &Healthcheck::http(format!("http://{addr}/health")).timeout_secs(STALLED_TIMEOUT_SECS),
        Duration::ZERO,
    );
    assert!(!http_status.healthy, "{http_status:?}");
    assert_eq!(http_status.attempts, 0);
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "zero budget must not even connect"
    );

    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("spawned.marker");
        let script = format!("touch '{}'", marker.display());
        let cmd_status = wait_for_healthy(
            &Healthcheck::command("/bin/sh", ["-c", script.as_str()])
                .timeout_secs(STALLED_TIMEOUT_SECS),
            Duration::ZERO,
        );
        assert!(!cmd_status.healthy, "{cmd_status:?}");
        assert_eq!(cmd_status.attempts, 0);
        assert!(
            !marker.exists(),
            "zero budget must not spawn the command probe"
        );
    }
}

#[test]
fn stalled_http_peer_returns_within_budget() {
    let _serial = serial();
    let (addr, _accepted) = stalled_listener();
    let config = Healthcheck::http(format!("http://{addr}/health"))
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    assert_safe_bounded(&status, started, "timeout");
}

#[test]
fn stalled_child_command_returns_within_budget() {
    let _serial = serial();
    let config = Healthcheck::command("/bin/sh", ["-c", "sleep 30"])
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    assert_safe_bounded(&status, started, "timeout");
}

#[test]
fn accept_and_hold_tcp_peer_answers_within_budget() {
    let _serial = serial();
    let (addr, accepted) = stalled_listener();
    let config = Healthcheck::tcp(addr.to_string())
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    // The TCP probe measures the handshake: a peer that accepts and then
    // goes silent IS connectable, so the honest answer is healthy — and
    // it still lands on the first attempt, inside the budget.
    assert!(
        status.healthy,
        "connect succeeded, expected healthy: {status:?}"
    );
    assert_eq!(status.attempts, 1);
    assert!(started.elapsed() < WALL_LIMIT, "{:?}", started.elapsed());
    // The accept thread lags the client-side handshake by design; the
    // connection must show up there shortly after the probe returned.
    let mut accepted_count = accepted.load(Ordering::SeqCst);
    for _ in 0..20 {
        if accepted_count >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(25));
        accepted_count = accepted.load(Ordering::SeqCst);
    }
    assert!(accepted_count >= 1, "the probe never reached the listener");
}

#[test]
fn tcp_refused_reports_safe_category() {
    let _serial = serial();
    let config = Healthcheck::tcp(refused_addr().to_string())
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    assert_safe_bounded(&status, started, "connect_refused");
}

#[cfg(unix)]
#[test]
fn descendant_holding_output_pipes_is_reaped_not_awaited() {
    let _serial = serial();
    // `sleep 313` outlives the shell, inherits both output pipes, and
    // keeps them open — the exact shape that hangs any probe that joins
    // its pipe readers. A distinctive sleep makes the reap checkable.
    let config = Healthcheck::command("/bin/sh", ["-c", "sleep 313 & exit 0"])
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    let took = started.elapsed();
    assert!(
        took < WALL_LIMIT,
        "pipe-holding descendant hung the probe: {took:?} {status:?}"
    );
    assert!(status.healthy, "exit code 0 is healthy: {status:?}");
    assert_eq!(status.detail.as_deref(), Some("command_ok"));
    assert!(status.latency_ms < WALL_LIMIT.as_millis() as u64);

    // The process-group teardown must have taken the descendant with it.
    let mut gone = false;
    for _ in 0..10 {
        let probe = std::process::Command::new("pgrep")
            .args(["-f", "sleep 313"])
            .status()
            .expect("pgrep exists");
        if probe.code() == Some(1) {
            gone = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        gone,
        "the probe left its descendant holding the pipes alive"
    );
}

#[test]
fn recovery_after_failed_attempts_succeeds_within_budget() {
    let _serial = serial();
    let (addr, served) = http_responder(
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        2,
    );
    let config = Healthcheck::http(format!("http://{addr}/health"))
        .timeout_secs(1)
        .interval_secs(1);
    let started = Instant::now();
    let status = wait_for_healthy(&config, Duration::from_secs(5));
    assert!(status.healthy, "expected recovery, got {status:?}");
    assert_eq!(status.attempts, 3, "two failures then success");
    assert_eq!(served.load(Ordering::SeqCst), 3);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn malformed_http_response_reports_safe_category() {
    let _serial = serial();
    let (addr, _served) = http_responder("GARBAGE-LEAKED-BODY-LINE\r\nX-LEAKED: yes\r\n", 0);
    let config = Healthcheck::http(format!("http://{addr}/health"))
        .timeout_secs(1)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    assert_safe_bounded(&status, started, "malformed_http");
    let rendered = format!("{status:?}");
    assert!(
        !rendered.contains("LEAKED"),
        "the raw response body leaked into the status: {rendered}"
    );
}

#[test]
fn secrets_never_ride_the_status() {
    let _serial = serial();

    // A credential-bearing URL that genuinely works must stay clean…
    let (addr, _served) = http_responder(
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        0,
    );
    let url = format!("http://user:supersecret@{addr}/health?token=topsecret");
    let ok = wait_for_healthy(
        &Healthcheck::http(&url).timeout_secs(2),
        Duration::from_secs(3),
    );
    assert!(ok.healthy, "userinfo must not break the probe: {ok:?}");
    assert_eq!(ok.detail.as_deref(), Some("http 200"));

    // …and a failing probe on the same URL must not quote it back.
    let bad_url = format!(
        "http://user:supersecret@{}/health?token=topsecret",
        refused_addr()
    );
    let started = Instant::now();
    let bad = wait_for_healthy(
        &Healthcheck::http(&bad_url)
            .timeout_secs(STALLED_TIMEOUT_SECS)
            .interval_secs(STALLED_TIMEOUT_SECS),
        BUDGET,
    );
    assert_safe_bounded(&bad, started, "connect_refused");
    let rendered = format!("{bad:?}");
    for secret in ["supersecret", "topsecret", "user:"] {
        assert!(
            !rendered.contains(secret),
            "credential {secret:?} leaked into {rendered}"
        );
    }

    // Command stderr is drained, capped, and discarded — never quoted.
    #[cfg(unix)]
    {
        let noisy = wait_for_healthy(
            &Healthcheck::command("/bin/sh", ["-c", "echo top-secret-stderr >&2; exit 3"])
                .timeout_secs(1)
                .interval_secs(STALLED_TIMEOUT_SECS),
            Duration::from_millis(400),
        );
        assert!(!noisy.healthy, "{noisy:?}");
        assert_eq!(noisy.detail.as_deref(), Some("command_exit_3"));
        let rendered = format!("{noisy:?}");
        assert!(
            !rendered.contains("top-secret-stderr"),
            "raw child stderr leaked into {rendered}"
        );
    }
}

#[test]
fn wait_for_running_waits_on_state_not_on_the_health_probe() {
    let _serial = serial();
    let (addr, accepted) = stalled_listener();
    let dir = tempfile::tempdir().unwrap();
    let service = Service::define("hr readiness probe")
        .program("/bin/sh")
        .data_dir(dir.path())
        .healthcheck(
            Healthcheck::http(format!("http://{addr}/health")).timeout_secs(STALLED_TIMEOUT_SECS),
        )
        .build()
        .unwrap();

    let started = Instant::now();
    let running = service.wait_for_running(BUDGET);
    let took = started.elapsed();
    assert!(!running, "an uninstalled unit is not running");
    assert!(
        took < WALL_LIMIT,
        "wait_for_running outlived its budget: {took:?}"
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "wait_for_running must not run the configured healthcheck"
    );
}

#[test]
fn service_wait_for_healthy_runs_the_bounded_probe() {
    let _serial = serial();
    let (addr, _served) = http_responder(
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        0,
    );
    let dir = tempfile::tempdir().unwrap();
    let service = Service::define("hr readiness healthy")
        .program("/bin/sh")
        .data_dir(dir.path())
        .healthcheck(Healthcheck::http(format!("http://{addr}/health")).timeout_secs(2))
        .build()
        .unwrap();

    let status = service
        .wait_for_healthy(Duration::from_secs(3))
        .expect("healthcheck configured");
    assert!(status.healthy, "{status:?}");
    assert_eq!(status.detail.as_deref(), Some("http 200"));
}

/// Connects that neither complete nor refuse cannot be produced on the
/// loopback without privileges, so the stalled name resolution is
/// pinned instead: the resolver worker must answer (or die) inside the
/// deadline, and the wait must stay inside the budget without stacking
/// workers.
#[test]
fn stalled_name_resolution_is_bounded() {
    let _serial = serial();
    // `.invalid` (RFC 2606) can never resolve; on an offline machine the
    // resolver itself hangs — both must be cut off by the deadline.
    let config = Healthcheck::tcp("no-such-host.invalid:9")
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(STALLED_TIMEOUT_SECS);
    let started = Instant::now();
    let status = wait_for_healthy(&config, BUDGET);
    let took = started.elapsed();
    assert!(!status.healthy, "{status:?}");
    assert!(
        took < WALL_LIMIT,
        "name resolution outlived the budget: {took:?}"
    );
    let detail = status.detail.clone().unwrap_or_default();
    assert!(
        detail.starts_with("dns_failed"),
        "expected dns_failed, got {detail:?}"
    );
}

#[cfg(target_os = "linux")]
#[cfg(unix)]
#[test]
fn stalled_probe_runs_leave_no_worker_growth() {
    let _serial = serial();
    let census = || -> usize {
        std::fs::read_dir("/proc/self/task")
            .expect("procfs task census")
            .count()
    };
    // Let any pipe/DNS readers from earlier tests finish their EOF.
    thread::sleep(Duration::from_millis(150));

    let (addr, _accepted) = stalled_listener();
    let config = Healthcheck::http(format!("http://{addr}/health"))
        .timeout_secs(STALLED_TIMEOUT_SECS)
        .interval_secs(0);
    let before = census();
    for _ in 0..3 {
        let status = wait_for_healthy(&config, Duration::from_millis(120));
        assert!(!status.healthy);
    }
    let after = census();
    assert!(
        after <= before + 1,
        "stalled probes grew the process: {before} -> {after} live threads"
    );
}
