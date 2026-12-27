//! Journey scaffolding: the local *packaging* phase (package the crate,
//! install the binary from that package outside the checkout with only
//! cached dependencies, and build the clean downstream project against
//! it), the CLI runner that enforces the `--json` contract on every
//! call, patience helpers, the cleanup guard, and the evidence record.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// Everything the packaging phase produced, and the disposable world it
/// was built in. The installed CLI is the only `hearthr` the journey
/// talks to: nothing below the checkout is ever executed.
pub struct Packaged {
    /// `<root>/prefix/bin/hearthr` — installed from the package, never
    /// from the checkout.
    pub cli: PathBuf,
    /// The unpacked package directory (the `.crate`'s contents).
    pub crate_dir: PathBuf,
    /// Version line the installed binary answers with.
    pub cli_version: String,
}

pub const EXPECTED_VERSION: &str = concat!("hearthr ", env!("CARGO_PKG_VERSION"));

fn cargo_command() -> PathBuf {
    match std::env::var_os("CARGO") {
        Some(cargo) => PathBuf::from(cargo),
        None => PathBuf::from("cargo"),
    }
}

fn run_cargo(label: &str, args: &[&str], cwd: Option<&Path>, target_dir: &Path) -> Output {
    let mut command = Command::new(cargo_command());
    command.args(args).env("CARGO_TARGET_DIR", target_dir);
    // Offline to the bone: the whole packaging story runs on cached
    // dependencies only, proving the package needs no checkout and no
    // network.
    command.env("CARGO_NET_OFFLINE", "true");
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let out = command
        .output()
        .unwrap_or_else(|err| panic!("{label}: spawning cargo {args:?}: {err}"));
    if !out.status.success() {
        panic!(
            "{label}: cargo {args:?} failed\n--- stdout ---\n{}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out
}

/// The packaging phase, in order:
///
/// 1. `cargo package` the checkout (offline, no verify build: the
///    tarball is assembled from the manifest's own packaging rules).
/// 2. `cargo install --path <unpacked package>` into `<root>/prefix`,
///    building outside the checkout with `--offline` (and `--locked`
///    when the package carries its lockfile).
pub fn package_and_install(root: &Path) -> Packaged {
    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let pkg_target = root.join("pkg-target");
    let install_target = root.join("install-target");
    fs::create_dir_all(&pkg_target).expect("pkg target");
    fs::create_dir_all(&install_target).expect("install target");

    // 1. Package, fully offline. `--allow-dirty` because the worktree
    // may carry uncommitted journey edits; the VCS info rides anyway.
    run_cargo(
        "cargo package",
        &["package", "--no-verify", "--allow-dirty", "--offline"],
        Some(&checkout),
        &pkg_target,
    );
    let package_dir = pkg_target.join("package");
    let version = env!("CARGO_PKG_VERSION");
    let crate_file = package_dir.join(format!("hearthr-{version}.crate"));
    assert!(
        crate_file.is_file(),
        "cargo package produced no {} (offline packaging failed)",
        crate_file.display()
    );
    // The `.crate` is a gzipped tarball; unpack it with the system tar
    // (present on all three supported platforms, CI included) so the
    // downstream project can be pointed at the package as any consumer
    // would receive it.
    let unpack = Command::new("tar")
        .arg("xzf")
        .arg(&crate_file)
        .arg("-C")
        .arg(&package_dir)
        .output()
        .expect("spawn tar");
    assert!(
        unpack.status.success(),
        "unpacking the package failed: {}",
        String::from_utf8_lossy(&unpack.stderr)
    );
    let crate_dir = package_dir.join(format!("hearthr-{version}"));
    assert!(
        crate_dir.is_dir(),
        "the unpacked package tree {} is missing",
        crate_dir.display()
    );

    // 2. Install the binary from that package into a prefix outside
    // the checkout, with cached dependencies only.
    let prefix = root.join("prefix");
    let mut install_args = vec![
        "install".to_string(),
        "--path".to_string(),
        crate_dir.to_string_lossy().into_owned(),
        "--root".to_string(),
        prefix.to_string_lossy().into_owned(),
        "--offline".to_string(),
        "--no-track".to_string(),
    ];
    if crate_dir.join("Cargo.lock").is_file() {
        // The packaged lockfile pins exact cached versions: honoring it
        // is part of proving reproducibility.
        install_args.push("--locked".to_string());
    }
    let install_args: Vec<&str> = install_args.iter().map(String::as_str).collect();
    run_cargo(
        "cargo install",
        &install_args,
        Some(&checkout),
        &install_target,
    );
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let cli = prefix.join("bin").join(format!("hearthr{exe}"));
    assert!(
        cli.is_file(),
        "the installed CLI is missing at {}",
        cli.display()
    );
    let out = Command::new(&cli)
        .arg("--version")
        .output()
        .expect("run installed CLI");
    assert!(out.status.success(), "installed CLI refused --version");
    let cli_version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(
        cli_version, EXPECTED_VERSION,
        "the installed binary is not the packaged one"
    );

    Packaged {
        cli,
        crate_dir,
        cli_version,
    }
}

/// Lay out the clean downstream project against the unpacked package
/// and build it fully offline; answer with the driver binary path.
pub fn build_downstream(root: &Path, crate_dir: &Path) -> PathBuf {
    let downstream = root.join("downstream");
    crate::fixtures::write_downstream_project(&downstream, crate_dir);
    let target = downstream.join("target");
    run_cargo(
        "downstream build",
        &["build", "--offline"],
        Some(&downstream),
        &target,
    );
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let driver = target
        .join("debug")
        .join(format!("hearthr-native-journey-downstream{exe}"));
    assert!(
        driver.is_file(),
        "downstream driver did not build at {}",
        driver.display()
    );
    driver
}

/// Poll `cond` to its deadline, answering whether it landed.
pub fn wait_result(max: Duration, cond: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + max;
    loop {
        if cond() {
            return true;
        }

        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One CLI answer: exit code plus the single JSON object the contract
/// owes — parsed from the **whole** stdout, so any progress chatter
/// beside it is itself a failure. `lines` rides for the `logs` verb.
#[derive(Debug)]
pub struct CliAnswer {
    pub code: i32,
    pub json: serde_json::Value,
    pub stdout: String,
    pub stderr: String,
}

impl CliAnswer {
    pub fn status(&self) -> &str {
        self.json["status"]
            .as_str()
            .unwrap_or_else(|| panic!("JSON answer has no string status: {}", self.stdout))
    }
    pub fn ok(&self) -> bool {
        self.json["ok"].as_bool().unwrap_or(false)
    }
    pub fn state_bool(&self, field: &str) -> Option<bool> {
        self.json["state"][field].as_bool()
    }
    pub fn lines(&self) -> Vec<String> {
        self.json["lines"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|v| v.as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Run the installed CLI with `--json` and parse its one-object answer.
/// Pass `--json` yourself only when a test needs the *refusal* shapes;
/// this helper always requests JSON and always gets one object.
pub fn cli(packaged: &Packaged, args: &[&str]) -> CliAnswer {
    let mut all: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    all.push("--json".to_string());
    let owned: Vec<&str> = all.iter().map(String::as_str).collect();
    let out = Command::new(&packaged.cli)
        .args(&owned)
        .output()
        .unwrap_or_else(|err| panic!("spawning {}: {err}", packaged.cli.display()));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!(
            "`hearthr {}` did not answer exactly one JSON object on stdout: {err}\nstdout: {stdout}\nstderr: {stderr}",
            args.join(" ")
        )
    });
    assert!(
        parsed.is_object(),
        "CLI answer was not a JSON object: {stdout}"
    );
    CliAnswer {
        code: out.status.code().unwrap_or(-1),
        json: parsed,
        stdout,
        stderr,
    }
}

/// The log file stem the adapters derive for a service: the systemd
/// unit's name without its suffix, identical on all three platforms.
pub fn log_stem(systemd_unit: &str) -> String {
    systemd_unit.trim_end_matches(".service").to_string()
}

pub fn log_path(data_dir: &Path, systemd_unit: &str) -> PathBuf {
    data_dir.join(format!("{}.log", log_stem(systemd_unit)))
}

pub fn rotated_log_path(data_dir: &Path, systemd_unit: &str, index: u32) -> PathBuf {
    let mut os_name = log_path(data_dir, systemd_unit).as_os_str().to_os_string();
    os_name.push(format!(".{index}"));
    PathBuf::from(os_name)
}

pub fn read_opt(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// Poll `done` until it answers true or the deadline passes; the failure
/// message comes from `describe` so every timeout names what it waited
/// for in the journey's own terms.
pub fn until(max: Duration, mut done: impl FnMut() -> bool, describe: impl Fn() -> String) {
    let deadline = Instant::now() + max;
    loop {
        if done() {
            return;
        }

        if Instant::now() >= deadline {
            panic!("timed out after {max:?} waiting for {}", describe());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The last observed boot count from the app's own `boots.txt`.
pub fn boot_count(state_dir: &Path) -> usize {
    read_opt(&state_dir.join("boots.txt")).lines().count()
}

/// The app's self-reported `(pid, boot)` from `pid.txt`.
pub fn reported_boot(state_dir: &Path) -> Option<(u32, usize)> {
    let text = read_opt(&state_dir.join("pid.txt"));
    let mut words = text.split_whitespace();
    let pid = words.next()?.parse().ok()?;
    let boot = words.next()?.parse().ok()?;
    Some((pid, boot))
}

/// The app's self-reported pid from `pid.txt`.
pub fn reported_pid(state_dir: &Path) -> Option<u32> {
    reported_boot(state_dir).map(|(pid, _)| pid)
}

/// A port reserved the honest way: bound it, read it, release it. The
/// app retries its bind for eighty seconds, so a squatter that grabbed
/// the ephemeral port in the handoff gap has to vacate long before the
/// journey notices.
pub fn reserve_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve a port");
    listener.local_addr().expect("reserved addr").port()
}

/// The unique, owned label everything on this machine is named after:
/// lowercase alphanumerics and dashes only — legal in a unit name, a
/// reverse-DNS label, and a task name all at once.
pub fn run_label() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("htj-{:x}-{:x}", std::process::id(), nanos & 0xffff)
}

/// Guarantee: sweep every `registration-*.txt` note in the run dir
/// through the OS's own purge verbs. Used by the Drop guard and by the
/// end of the happy path (where the notes are already gone, making the
/// sweep a no-op proof of clean teardown).
pub fn purge_all_registrations(root: &Path) {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("registration-") && name.ends_with(".txt") {
                let unit = crate::observers::Registration::read_note(&path);
                crate::observers::purge(&unit);
                // Purging a unit that ended failed leaves systemd's
                // failure memo (and its list-units entry) until the idle
                // GC; clear it so the residue scan is deterministic.
                crate::observers::reset_failure_memo(&unit);
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// The evidence record the acceptance law owes: compiler, OS, the
/// declared minimum Rust support, the target, and the registrations the
/// run owned. Printed as one `JOURNEY-EVIDENCE` line and, when
/// `HEARTHR_JOURNEY_EVIDENCE_DIR` names a directory, written there for
/// the CI artifact step.
pub struct Evidence {
    fields: Vec<(String, serde_json::Value)>,
}

impl Evidence {
    pub fn new() -> Self {
        Self { fields: Vec::new() }
    }

    pub fn put(&mut self, key: &str, value: serde_json::Value) {
        self.fields.push((key.to_string(), value));
    }

    fn record(&mut self, key: &str, program: &str, args: &[&str]) {
        let out = Command::new(program).args(args).output();
        let text = match out {
            Ok(out) => String::from_utf8_lossy(&out.stdout)
                .trim()
                .replace('\n', " | "),
            Err(err) => format!("unavailable: {err}"),
        };
        self.put(key, serde_json::Value::String(text));
    }

    /// Compiler and OS, exactly as the acceptance names them.
    pub fn record_toolchain(&mut self) {
        let rustc = crate::fixtures::rustc_path();
        self.record("rustc", &rustc.to_string_lossy(), &["-vV"]);
        self.record("cargo", &cargo_command().to_string_lossy(), &["-V"]);
        if cfg!(unix) {
            self.record("os", "uname", &["-srm"]);
        } else {
            self.record("os", "cmd", &["/C", "ver"]);
        }
        self.put(
            "declared_min_rust",
            serde_json::Value::String(declared_min_rust()),
        );
        self.put(
            "target",
            serde_json::Value::String(crate::observers::target_label().to_string()),
        );
    }

    pub fn finish(&mut self, outcome: &str) {
        self.put("outcome", serde_json::Value::String(outcome.into()));
        self.put(
            "os_family",
            serde_json::Value::String(std::env::consts::OS.into()),
        );
        let mut map = serde_json::Map::new();
        for (key, value) in std::mem::take(&mut self.fields) {
            map.insert(key, value);
        }
        let text = serde_json::to_string(&serde_json::Value::Object(map)).unwrap();
        println!("JOURNEY-EVIDENCE {text}");
        if let Some(dir) = std::env::var_os("HEARTHR_JOURNEY_EVIDENCE_DIR") {
            let dir = PathBuf::from(dir);
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(dir.join(format!("native-journey-{outcome}.json")), text);
        }
    }
}

/// The `rust-version` the manifest declares — the minimum support the
/// acceptance requires the run to record (and the CI `msrv` job to
/// compile against).
pub fn declared_min_rust() -> String {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let text = fs::read_to_string(&manifest).expect("Cargo.toml");
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("rust-version") {
            if let Some(version) = rest.split('=').nth(1) {
                return version.trim().trim_matches('"').to_string();
            }
        }
    }
    panic!("Cargo.toml declares no rust-version to record");
}
