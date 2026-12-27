//! The helper binaries the journey compiles at runtime with the very
//! `rustc` that built the crate: the service's **app**, the leased
//! **credential provider**, and the **downstream driver** that consumes
//! the packaged crate as a registry dependency. All three are std-only
//! (the app/provider) or dependency-light (the driver), portable across
//! the three OS families, and deliberately *real*: the app binds the
//! healthcheck port, dies when told, aborts when told, consumes the
//! lease only through its own process environment, and announces every
//! observable the journey compares against — nothing here is a fixture
//! answering for a child.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The service app. Boots append a line to `boots.txt` (boot count +
/// its own pid), the bound healthcheck port lands in `port.txt`, the
/// live pid + boot in `pid.txt`, and every lease consumption writes
/// `lease-<boot>.txt` and flips its log line to `LEASE=present` — the
/// value itself never enters a log line, only the app's private sink
/// file in the journey state dir. `SEQ` is boot*1_000_000 + n, so the
/// chronology across rotations and reboots is one monotone sequence.
/// The `crash` flag file is **consumed then honored** (removed, then
/// `abort()` — one crash per flag, so the manager's keep-alive respawn
/// boots healthy). `--port` is fixed: a second live instance cannot
/// bind it and exits 5, which is the journey's duplicate-detection.
pub const APP_SOURCE: &str = r#"
use std::fs;
use std::io::Write as _;
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn arg(args: &[String], flag: &str) -> String {
    let idx = args.iter().position(|a| a == flag).unwrap_or_else(|| panic!("missing {flag}")) + 1;
    args.get(idx).cloned().unwrap_or_else(|| panic!("missing value for {flag}"))
}

fn bind_port(port: u16) -> TcpListener {
    let mut last: Option<std::io::Error> = None;
    for _ in 0..160 {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return listener,
            Err(err) => {
                last = Some(err);
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    eprintln!("app cannot bind 127.0.0.1:{port}: {last:?}");
    std::process::exit(5);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let state = PathBuf::from(arg(&args, "--state"));
    let port: u16 = arg(&args, "--port").parse().expect("--port");

    let boots = state.join("boots.txt");
    let boot = fs::read_to_string(&boots)
        .map(|text| text.lines().count())
        .unwrap_or(0)
        + 1;
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&boots) {
        let _ = writeln!(file, "boot={boot} pid={}", std::process::id());
    }

    let token = std::env::var("MYDOOR_TOKEN").unwrap_or_else(|_| "none".into());
    let lease = std::env::var("HEARTHR_JOURNEY_LEASE").ok();
    if let Some(value) = &lease {
        let _ = fs::write(state.join(format!("lease-{boot}.txt")), value.clone());
    }

    // Singleton by construction: the fixed port admits one live app.
    let listener = bind_port(port);
    let _ = fs::write(state.join("port.txt"), port.to_string());
    let pid_path = state.join("pid.txt");
    let pid_tmp = state.join("pid.txt.tmp");
    let pid_note = format!("{} {boot}\n", std::process::id());
    if fs::write(&pid_tmp, &pid_note).is_err() || fs::rename(&pid_tmp, &pid_path).is_err() {
        let _ = fs::write(&pid_path, &pid_note);
    }

    let crash = state.join("crash");
    let started = Instant::now();
    let mut seq = 0u64;
    loop {
        if crash.is_file() {
            // Consume first: the respawned boot sees no flag and lives.
            let _ = fs::remove_file(&crash);
            std::process::abort();
        }
        seq += 1;
        println!(
            "JOURNEY-BOOT={boot} SEQ={} PID={} TOKEN={token} LEASE={}",
            boot as u64 * 1_000_000 + seq,
            std::process::id(),
            if lease.is_some() { "present" } else { "absent" },
        );
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(100));
        // Journey bounds are minutes; the ceiling is only a fuse.
        if started.elapsed() > Duration::from_secs(3600) {
            break;
        }
        let _ = &listener;
    }
}
"#;

/// The leased-credential provider: one counter, one `KEY=VALUE` line.
/// The `provider-fail` flag is **consumed then honored** (removed, then
/// exit 1), so exactly one start fails and the manager's own recovery
/// pass succeeds — the transient provider failure the journey recovers
/// from, with the counter proving every fresh lease is a *new* issuance.
pub const PROVIDER_SOURCE: &str = r#"
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let idx = args.iter().position(|a| a == "--state").expect("--state") + 1;
    let state = PathBuf::from(args.get(idx).expect("--state value"));

    let fail = state.join("provider-fail");
    if fail.is_file() {
        let _ = fs::remove_file(&fail);
        eprintln!("journey provider refused this issuance (flag consumed)");
        std::process::exit(1);
    }

    let counter = state.join("lease-counter");
    let n = fs::read_to_string(&counter)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0)
        + 1;
    let _ = fs::write(&counter, n.to_string());
    println!("HEARTHR_JOURNEY_LEASE=lease-{n}");
    let _ = std::io::stdout().flush();
}
"#;

/// The downstream driver: a *separate crate* whose only bridge to this
/// one is the packaged dependency. It runs the documented library road
/// (`Service::define`) against the real manager, records the derived
/// unit ids for the harness's cleanup guard, and answers with a verdict
/// line the harness asserts on. No fake manager, no fixtures.
pub const DOWNSTREAM_MANIFEST: &str = r#"[package]
name = "hearthr-native-journey-downstream"
version = "0.0.0"
edition = "2021"
publish = false

[dependencies]
hearthr = "0.2"

[workspace]
"#;

pub const DOWNSTREAM_SOURCE: &str = r#"
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

fn arg(flag: &str) -> String {
    let args: Vec<String> = std::env::args().collect();
    let idx = args.iter().position(|a| a == flag).unwrap_or_else(|| panic!("missing {flag}")) + 1;
    args.get(idx).cloned().unwrap_or_else(|| panic!("missing value for {flag}"))
}

fn main() {
    let name = arg("--name");
    let app = arg("--app");
    let port = arg("--port");
    let state = PathBuf::from(arg("--state"));
    let data = PathBuf::from(arg("--data-dir"));
    fs::create_dir_all(&data).expect("data dir");

    let (door, installed_state) = hearthr::Service::define(&name)
        .program(&app)
        .args(vec![
            String::from("--state"),
            state.to_string_lossy().into_owned(),
            String::from("--port"),
            port,
        ])
        .data_dir(&data)
        // A generous rotation bound: the policy is what steers the
        // adapter's output into a readable log file, not the size.
        .log_rotation(hearthr::LogRotation::new(1_048_576, 2))
        .install(vec![("MYDOOR_TOKEN".to_string(), "packaged-road".to_string())])
        .expect("packaged crate installs against the real manager");

    // Persist the ids the crate derived, so the harness guard can purge
    // exactly what this driver registered even on a driver-side panic.
    let ids = format!(
        "{}\t{}\t{}\t\n",
        door.spec().id.systemd, door.spec().id.launchd, door.spec().id.windows
    );
    fs::write(state.join("registration-downstream.txt"), ids).expect("registration note");

    assert!(installed_state.installed, "packaged install answers installed");
    assert!(
        door.wait_for_running(Duration::from_secs(60)),
        "the packaged crate's service comes up under the real manager"
    );
    let status = door.status().expect("this machine has a manager");
    assert!(status.installed && status.running, "library status sees the live unit");

    // Read the child back through the same crate's log verb: the app
    // announces the static token it was launched with.
    let mut seen_child = false;
    for _ in 0..60 {
        let log = fs::read_to_string(door.spec().log_path()).unwrap_or_default();
        if log.contains("TOKEN=packaged-road") {
            seen_child = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(seen_child, "the child really consumed its launch environment");

    door.uninstall().expect("library uninstall lands");
    assert!(!door.is_installed(), "the artifact is gone after uninstall");

    println!("JOURNEY-DOWNSTREAM-OK name={name} unit={}", door.spec().id.systemd);
}
"#;

/// Every artifact crate a journey run compiles, in one place.
pub struct Binaries {
    pub app: PathBuf,
    pub provider: PathBuf,
}

/// Compile the std-only helpers with the toolchain that built the test.
pub fn compile_helpers(bin_dir: &Path, rustc: &Path) -> Binaries {
    fs::create_dir_all(bin_dir).expect("bin dir");
    let exe = if cfg!(windows) { ".exe" } else { "" };
    for (name, source) in [
        ("journey-app", APP_SOURCE),
        ("journey-provider", PROVIDER_SOURCE),
    ] {
        let source_path = bin_dir.join(format!("{name}.rs"));
        let output = bin_dir.join(format!("{name}{exe}"));
        fs::write(&source_path, source).expect("write helper source");
        let status = Command::new(rustc)
            .args(["--edition", "2021", "-o"])
            .arg(&output)
            .arg(&source_path)
            .status()
            .unwrap_or_else(|err| panic!("rustc for {name}: {err}"));
        assert!(status.success(), "compiling helper {name} failed");
    }
    Binaries {
        app: bin_dir.join(format!("journey-app{exe}")),
        provider: bin_dir.join(format!("journey-provider{exe}")),
    }
}

/// Lay out the clean downstream project that consumes the **packaged**
/// crate (path-patched through `.cargo/config.toml`, resolved against
/// the crates.io grammar exactly as any independent app would).
pub fn write_downstream_project(dir: &Path, packaged_crate_dir: &Path) {
    fs::create_dir_all(dir.join("src")).expect("downstream src");
    fs::create_dir_all(dir.join(".cargo")).expect("downstream .cargo");
    fs::write(dir.join("Cargo.toml"), DOWNSTREAM_MANIFEST).expect("downstream manifest");
    fs::write(dir.join("src").join("main.rs"), DOWNSTREAM_SOURCE).expect("downstream src");
    let escaped_dir = packaged_crate_dir
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let patch = format!("[patch.crates-io]\nhearthr = {{ path = \"{escaped_dir}\" }}\n");
    fs::write(dir.join(".cargo").join("config.toml"), patch).expect("downstream patch");
}

/// Where the harness looks for `rustc` — the same compiler cargo used.
pub fn rustc_path() -> PathBuf {
    match std::env::var_os("RUSTC") {
        Some(rustc) => PathBuf::from(rustc),
        None => PathBuf::from("rustc"),
    }
}
