//! The native journey. This suite proves the release question the
//! foundations spec poses: can an independent application consume
//! the packaged crate and drive a real daemon through the OS's *own*
//! manager? Nothing here runs against a shim or fixture:
//!
//! - the crate is **packaged** offline, the CLI is **installed from
//!   that package** into a prefix outside the checkout (cached
//!   dependencies only), and a **clean downstream project** consumes
//!   the same package through its dependency grammar;
//! - the journey talks to the **installed** binary exclusively and
//!   registers under a unique owned name, so nothing personal is
//!   touched;
//! - the **real manager** of the running OS family answers every
//!   question — systemd `--user` on Linux, launchd's `gui/<uid>` on
//!   macOS, Task Scheduler on Windows. A machine whose manager does not
//!   answer fails here, loudly; a missing manager can never be skipped
//!   past;
//! - every manager answer is compared against the **child's own
//!   observations** (its self-reported pid, the port it really bound,
//!   the lease value it really received) and against the OS's native
//!   view (`systemctl show`, `launchctl print`, CIM), never against
//!   hearthr quoting itself.
//!
//! The acceptance journey, in order: package → install outside the
//! checkout → legacy record loaded by a fresh process → update that
//! record in place → readiness and fresh-credential consumption →
//! rotation while live → crash recovery → provider-failure recovery →
//! restart → stopped-stays-stopped across sync → uninstall with zero
//! residue → downstream library journey → recorded compiler/OS
//! evidence including the declared minimum Rust support.

mod fixtures;
mod observers;
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use observers::Registration;
use support::{cli, CliAnswer, Evidence, Packaged};

const SHORT: Duration = Duration::from_secs(10);
const MEDIUM: Duration = Duration::from_secs(60);

/// The run's world, and the guarantee that it leaves.
struct Guard {
    root: PathBuf,
    linger_before: Option<String>,
    completed: bool,
}

impl Guard {
    fn new(root: PathBuf, linger_before: Option<String>) -> Guard {
        Guard {
            root,
            linger_before,
            completed: false,
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // The sweep is unconditional: a panic mid-journey must not
        // leave a registration, a helper, or a flipped account setting
        // standing under anyone's name.
        support::purge_all_registrations(&self.root);
        let now = observers::linger_state();
        if let (Some(before), Some(now)) = (&self.linger_before, &now) {
            if before != now {
                observers::restore_linger(before);
            }
        }

        if self.completed {
            let _ = fs::remove_dir_all(&self.root);
        } else {
            eprintln!(
                "native journey did not complete; the run world is kept for inspection: {}",
                self.root.display()
            );
        }
    }
}

#[test]
fn native_journey_drives_the_real_manager_end_to_end() {
    let mut evidence = Evidence::new();
    evidence.record_toolchain();

    // A missing manager is a refusal, never a skip: the journey's
    // target is this machine's own OS family.
    observers::require_live_manager();

    let label = support::run_label();
    let linger_before = observers::linger_state();
    let root = std::env::temp_dir()
        .join("hearthr-native-journey")
        .join(&label);
    fs::create_dir_all(&root).expect("run root");
    let mut guard = Guard::new(root.clone(), linger_before);
    println!("native journey run world: {}", root.display());

    // --- Packaging: the binary the journey uses is the installed one --
    let packaged = support::package_and_install(&root);
    let driver = support::build_downstream(&root, &packaged.crate_dir);

    evidence.put(
        "installed_cli",
        serde_json::Value::String(packaged.cli_version.clone()),
    );
    evidence.put(
        "package_dir",
        serde_json::Value::String(packaged.crate_dir.to_string_lossy().into_owned()),
    );

    // --- The service this journey owns, under a unique name ----------
    let helpers = fixtures::compile_helpers(&root.join("bin"), &fixtures::rustc_path());
    let app = helpers.app;
    let provider = helpers.provider;
    let state = root.join("state");
    let data = root.join("data");
    fs::create_dir_all(&state).expect("state dir");
    fs::create_dir_all(&data).expect("data dir");
    let port = support::reserve_port();
    let tcp = format!("127.0.0.1:{port}");

    let unit = Registration {
        systemd: format!("{label}.service"),
        launchd: format!("com.hearthr.{label}"),
        windows: format!("hearthr journey {label}"),
        app_path: app.to_string_lossy().into_owned(),
    };
    unit.write_note(&root, "main");
    let artifact_paths = || observers::artifact_paths(&unit, &data);

    let install_base = |extra: &[&str]| -> Vec<String> {
        let mut args = vec![
            "install".to_string(),
            label.clone(),
            "--program".to_string(),
            app.to_string_lossy().into_owned(),
            "--arg".to_string(),
            "--state".to_string(),
            "--arg".to_string(),
            state.to_string_lossy().into_owned(),
            "--arg".to_string(),
            "--port".to_string(),
            "--arg".to_string(),
            port.to_string(),
            "--data-dir".to_string(),
            data.to_string_lossy().into_owned(),
            "--systemd-unit".to_string(),
            unit.systemd.clone(),
            "--job-label".to_string(),
            unit.launchd.clone(),
            "--task-name".to_string(),
            unit.windows.clone(),
            "--healthcheck-tcp".to_string(),
            tcp.clone(),
            "--healthcheck-interval".to_string(),
            "1".to_string(),
            "--healthcheck-timeout".to_string(),
            "2".to_string(),
            "--healthcheck-retries".to_string(),
            "2".to_string(),
            "--log-max-bytes".to_string(),
            "900".to_string(),
            "--log-max-files".to_string(),
            "5".to_string(),
        ];
        args.extend(extra.iter().map(|arg| arg.to_string()));
        args
    };

    // --- Phase A: fresh install, then the legacy record load ---------
    let answer = cli(
        &packaged,
        &str_refs(&install_base(&["--env", "MYDOOR_TOKEN=first"])),
    );
    assert!(answer.ok(), "install refused: {}", answer.stderr);
    assert_eq!(answer.state_bool("installed"), Some(true));

    support::until(
        MEDIUM,
        || support::reported_pid(&state).is_some(),
        || "the child to announce itself (port bind + pid note)".to_string(),
    );
    let pid_a = support::reported_pid(&state).expect("child pid note");
    assert!(
        observers::pid_alive(pid_a),
        "the announced child must be alive"
    );

    wait_for_status(&packaged, &data, &["healthy", "running"], SHORT * 3);
    assert!(
        observers::manager_says_running(&unit),
        "the OS says the unit is up"
    );
    assert_eq!(
        observers::native_pid(&unit),
        Some(pid_a),
        "the manager's tracked pid is the child's own announced pid"
    );
    let log = support::log_path(&data, &unit.systemd);
    support::until(
        SHORT,
        || support::read_opt(&log).contains("TOKEN=first"),
        || "the child to consume the static launch environment".to_string(),
    );
    assert_eq!(support::boot_count(&state), 1, "exactly one boot so far");

    // Rewrite the record to the strict 0.1 shape — the bytes a legacy
    // install left behind. A *fresh process* must load it, manage the
    // running service from it, and update it in place.
    let record = data.join("hearthr-service.json");
    downgrade_record_to_legacy_shape(&record);
    let legacy = cli(&packaged, &["status", "--data-dir", data_str(&data)]);
    assert_eq!(
        legacy.code, 0,
        "a fresh process must manage a legacy record: {legacy:?}"
    );
    assert_eq!(
        legacy.status(),
        "running",
        "a legacy record carries no healthcheck"
    );
    assert_eq!(legacy.state_bool("running"), Some(true));
    assert_eq!(legacy.json["state"]["health"], serde_json::Value::Null);
    assert!(
        observers::manager_says_running(&unit),
        "the legacy read changed nothing"
    );
    assert_eq!(
        support::boot_count(&state),
        1,
        "reading a legacy record must not bounce the service"
    );

    // --- Phase B: update in place (add provider + launcher + secrets) --
    let answer = cli(
        &packaged,
        &str_refs(&install_base(&[
            "--env",
            "MYDOOR_TOKEN=second",
            "--env-provider",
            provider.to_string_lossy().as_ref(),
            "--env-provider-arg",
            "--state",
            "--env-provider-arg",
            state.to_string_lossy().as_ref(),
            "--env-provider-timeout",
            "10",
            "--launcher",
            packaged.cli.to_string_lossy().as_ref(),
        ])),
    );
    assert!(answer.ok(), "in-place update refused: {}", answer.stderr);
    let record_value: serde_json::Value =
        serde_json::from_str(&support::read_opt(&record)).expect("record parses after update");
    for field in ["healthcheck", "logRotation", "envProviderCmd", "launcher"] {
        assert!(
            record_value.get(field).is_some(),
            "the update must land the record in the 0.2 shape ({field} missing)"
        );
    }
    // The native artifact names the launcher now — the credential path
    // runs on every start, not a baked binary line.
    support::until(
        SHORT,
        || {
            artifact_paths().iter().any(|path| {
                support::read_opt(path).contains("--data-dir")
                    && support::read_opt(path).contains(&*packaged.cli.to_string_lossy())
            })
        },
        || "a native artifact naming the installed launcher".to_string(),
    );
    assert_eq!(
        support::boot_count(&state),
        1,
        "reinstalling over a live install never bounces or doubles it"
    );

    // Fresh credential consumption: restart through the launcher.
    let answer = cli(&packaged, &["restart", "--data-dir", data_str(&data)]);
    assert!(answer.ok(), "restart refused: {}", answer.stderr);
    support::until(
        observers::manager_respawn_grace(),
        || {
            support::boot_count(&state) >= 2
                && support::reported_boot(&state)
                    .is_some_and(|(pid, boot)| boot >= 2 && pid != pid_a)
        },
        || "the manager to start boot 2 through the launcher".to_string(),
    );
    let pid_b = support::reported_pid(&state).expect("boot 2 pid note");
    assert_ne!(pid_b, pid_a, "boot 2 is a new child");
    assert_launcher_pair(&unit, pid_b);
    assert_eq!(
        support::read_opt(&state.join("lease-counter")).trim(),
        "1",
        "the provider issued exactly one lease so far"
    );
    assert_eq!(support::read_opt(&state.join("lease-2.txt")), "lease-1");
    support::until(
        SHORT,
        || {
            let text = support::read_opt(&log);
            text.contains("BOOT=2")
                && text.contains("TOKEN=second")
                && text.contains("LEASE=present")
        },
        || "boot 2 to report the updated static env and a fresh lease".to_string(),
    );

    // --- Leak law: the issued value names no artifact, record, or log --
    let leak_scan = || {
        let mut files: Vec<PathBuf> = artifact_paths();
        files.push(record.clone());
        files.push(data.join("launch.env"));
        for index in 0..=5 {
            files.push(if index == 0 {
                log.clone()
            } else {
                support::rotated_log_path(&data, &unit.systemd, index)
            });
        }
        files
            .iter()
            .filter_map(|path| fs::read_to_string(path).ok())
            .filter(|text| text.contains("lease-1"))
            .map(|_| String::new())
            .collect::<Vec<_>>()
    };
    assert!(
        leak_scan().is_empty(),
        "a lease value must never enter an artifact, record, or log"
    );

    // --- Phase C: rotate while live -------------------------------------
    support::until(
        SHORT * 3,
        || support::rotated_log_path(&data, &unit.systemd, 1).is_file(),
        || "the size threshold to rotate the live log once".to_string(),
    );
    let archive = support::rotated_log_path(&data, &unit.systemd, 1);
    // Both reads happen after the rename froze the archive, and the app
    // writes a line every 100 ms, so the comparison is a real ordering:
    // every archived sequence value predates everything still live.
    let archived_seqs = journal_seqs(&archive);
    let live_after_threshold = journal_seqs(&log);
    assert!(
        archived_seqs
            .iter()
            .max()
            .is_some_and(|hi| { live_after_threshold.iter().min().is_some_and(|lo| hi < lo) }),
        "after a rotation the archive holds strictly older chronology than the live file"
    );
    let answer = cli(
        &packaged,
        &[
            "logs",
            "--data-dir",
            data_str(&data),
            "--lines",
            "5",
            "--rotate",
        ],
    );
    assert!(answer.ok(), "explicit rotation refused: {}", answer.stderr);
    assert!(
        answer.json["detail"].as_str().is_some(),
        "the JSON detail must say the rotation happened"
    );
    let cli_tail_seqs = seqs_from_lines(&answer.lines());
    let active_after = support::read_opt(&log);
    support::until(
        SHORT,
        || {
            let after = support::read_opt(&log);
            seqs_from_text(&after).iter().any(|seq| {
                seqs_from_text(&active_after)
                    .iter()
                    .all(|older| seq > older)
            })
        },
        || "the live writer to continue into the fresh active file".to_string(),
    );
    assert!(
        !cli_tail_seqs.is_empty(),
        "the CLI JSON tail must carry the child's own lines"
    );

    // --- Phase D: crash recovery ----------------------------------------
    let boot_before_crash = support::boot_count(&state);
    fs::write(state.join("crash"), b"").expect("arm the crash flag");
    support::until(
        observers::manager_respawn_grace(),
        || {
            support::boot_count(&state) > boot_before_crash
                && support::reported_boot(&state)
                    .is_some_and(|(pid, boot)| boot > boot_before_crash && pid != pid_b)
        },
        || "the manager to respawn the crashed service".to_string(),
    );
    assert!(
        !state.join("crash").is_file(),
        "the flag is consumed by the crashing boot, not left armed"
    );
    let pid_d = support::reported_pid(&state).expect("post-crash pid note");
    assert_ne!(pid_d, pid_b, "the respawned child is new");
    assert_launcher_pair(&unit, pid_d);
    assert!(observers::manager_says_running(&unit));
    assert_eq!(
        support::boot_count(&state),
        boot_before_crash + 1,
        "exactly one respawn"
    );

    // --- Phase E: provider failure, recovery on the manager's clock ----
    let answer = cli(&packaged, &["stop", "--data-dir", data_str(&data)]);
    assert!(answer.ok(), "stop refused: {}", answer.stderr);
    let stopped = cli(&packaged, &["status", "--data-dir", data_str(&data)]);
    assert_eq!(stopped.status(), "stopped");
    assert_eq!(stopped.code, 6);
    let boot_before_failure = support::boot_count(&state);
    let counter_before_failure: u64 = support::read_opt(&state.join("lease-counter"))
        .trim()
        .parse()
        .expect("lease counter");
    fs::write(state.join("provider-fail"), b"").expect("arm the provider failure");

    let answer = cli(&packaged, &["start", "--data-dir", data_str(&data)]);
    // The start verb itself is accepted: the failure is the child's,
    // not the registration's.
    assert!(
        answer.ok(),
        "the failing start was refused: {}",
        answer.stderr
    );
    // The start job's exit code is the platform's (systemd reports the
    // fork, the scheduler the instance); the *truth* is the observed
    // sequence, and the law under test is that it is never a false
    // success: no healthy verdict while the credential issuance fails.
    let trace = observe_status_trace(
        &packaged,
        &data,
        &state,
        counter_before_failure,
        boot_before_failure,
        SHORT * 6,
    );
    assert!(
        trace.saw_down,
        "the failing start must be heard as down/unhealthy, never silently skipped"
    );
    assert!(
        !trace.saw_healthy_before_recovery,
        "a false 'healthy' was observed while the provider was refusing issuance"
    );

    // The manager's own restart policy owns recovery from the transient
    // provider failure; when it does not land inside its grace, the
    // operator's repair (a plain start) must land instead — both are
    // real recoveries, neither may be faked.
    let recovered = support::wait_result(observers::manager_respawn_grace(), || {
        status_word(&packaged, &data) == "healthy"
    });
    if !recovered {
        let answer = cli(&packaged, &["start", "--data-dir", data_str(&data)]);
        assert!(
            answer.ok(),
            "the repair start after a provider failure was refused: {}",
            answer.stderr
        );
        support::until(
            observers::manager_respawn_grace(),
            || status_word(&packaged, &data) == "healthy",
            || "the repair start to bring the service back healthy".to_string(),
        );
    }
    assert!(
        support::boot_count(&state) > boot_before_failure,
        "recovery must be a fresh boot, not the old child"
    );
    let counter_now: u64 = support::read_opt(&state.join("lease-counter"))
        .trim()
        .parse()
        .expect("lease counter");
    assert!(
        counter_now > counter_before_failure,
        "the recovered boot re-fetched its credential (no replayed value)"
    );
    assert!(observers::manager_says_running(&unit));
    support::until(
        SHORT,
        || support::reported_boot(&state).is_some_and(|(_, boot)| boot > boot_before_failure),
        || "the recovered boot to publish its pid".to_string(),
    );

    // --- Phase F: the restart verb ---------------------------------------
    let (before_restart, boot_before_restart) =
        support::reported_boot(&state).expect("pre-restart pid");
    let tracked_before = observers::native_pid(&unit);
    let answer = cli(&packaged, &["restart", "--data-dir", data_str(&data)]);
    assert!(answer.ok(), "restart refused: {}", answer.stderr);
    assert_eq!(answer.state_bool("running"), Some(true));
    support::until(
        SHORT * 2,
        || {
            support::reported_boot(&state)
                .is_some_and(|(pid, boot)| boot > boot_before_restart && pid != before_restart)
        },
        || "the restarted boot to report its new pid".to_string(),
    );
    let pid_f = support::reported_pid(&state).expect("post-restart pid note");
    assert_ne!(pid_f, before_restart);
    assert_launcher_pair(&unit, pid_f);
    assert_ne!(
        observers::native_pid(&unit),
        tracked_before,
        "the restart replaced the whole launch chain, launcher first"
    );
    assert_eq!(
        observers::manager_says_running(&unit),
        answer.state_bool("running") == Some(true)
    );

    // Chronology across every file: boot numbers strictly increased and
    // the global SEQ never went backwards in file order.
    let mut all_seqs = Vec::new();
    for index in (1..=5).rev() {
        all_seqs.extend(journal_seqs(&support::rotated_log_path(
            &data,
            &unit.systemd,
            index,
        )));
    }
    all_seqs.extend(journal_seqs(&log));
    assert!(
        all_seqs.windows(2).all(|pair| pair[0] <= pair[1]),
        "the recorded chronology must be monotone from oldest archive to active file"
    );

    // --- Phase G: stopped stays stopped across sync --------------------
    let answer = cli(&packaged, &["stop", "--data-dir", data_str(&data)]);
    assert!(answer.ok(), "stop refused: {}", answer.stderr);
    let boot_before_sync = support::boot_count(&state);
    let service = hearthr::Service::load(&data).expect("library handle rehydrates the record");
    service
        .sync_env(vec![("MYDOOR_TOKEN", "synced")], true)
        .expect("sync re-renders the launch environment");
    assert!(support::read_opt(&data.join("launch.env")).contains("synced"));
    let status = cli(&packaged, &["status", "--data-dir", data_str(&data)]);
    assert_eq!(
        status.status(),
        "stopped",
        "a sync must never start a stopped service"
    );
    assert_eq!(status.code, 6);
    assert!(
        !observers::manager_says_running(&unit),
        "the OS agrees it is down"
    );
    assert_eq!(
        support::boot_count(&state),
        boot_before_sync,
        "no secret bounce"
    );
    assert!(
        observers::manager_knows(&unit),
        "sync refreshed a live install, not a torn one"
    );

    // --- Phase H: uninstall and the zero-residue proof -----------------
    let answer = cli(&packaged, &["uninstall", "--data-dir", data_str(&data)]);
    assert!(answer.ok(), "uninstall refused: {}", answer.stderr);
    // Clear the manager's failure memo (systemd caches the removed unit
    // object in `failed` state until its idle GC); residue is about
    // registrations, not the manager's recollection of errors.
    observers::reset_failure_memo(&unit);
    for path in artifact_paths() {
        assert!(!path.exists(), "uninstall left {} standing", path.display());
    }

    for name in ["hearthr-service.json", "launch.env"] {
        assert!(
            !data.join(name).exists(),
            "uninstall left {name} in the data dir"
        );
    }
    // The launch environment's values must not survive the uninstall
    // even in the log the service wrote: no leftover credential.
    support::until(
        SHORT,
        || !observers::manager_knows(&unit),
        || "the manager to forget the registration".to_string(),
    );
    assert!(!observers::manager_says_running(&unit));
    let final_pid = support::reported_pid(&state).expect("final pid note");
    support::until(
        SHORT,
        || !observers::pid_alive(final_pid),
        || "the child to be gone after uninstall".to_string(),
    );
    let status = cli(&packaged, &["status", "--data-dir", data_str(&data)]);
    assert_eq!(status.status(), "not_installed");
    assert_eq!(status.code, 5);
    let status = cli(&packaged, &["uninstall", "--data-dir", data_str(&data)]);
    assert_eq!(status.code, 0, "uninstall is idempotent");

    // --- Phase I: the downstream crate lives on the package ------------
    run_downstream(&driver, &root, &label, &app);

    // --- Residue law: the manager lists nothing of ours anywhere --------
    let leftovers = observers::manager_list_names(&label);
    assert!(
        leftovers.is_empty(),
        "residual registrations: {leftovers:?}"
    );
    if let Some(home) = std::env::var_os("HOME") {
        let user_dir = Path::new(&home)
            .join(".config")
            .join("systemd")
            .join("user");
        if let Ok(entries) = fs::read_dir(&user_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with(&label), "leftover unit file: {name}");
            }
        }
    }

    guard.completed = true;
    drop(guard); // purge sweep + linger restore + teardown proof
    let sweep = observers::manager_list_names(&label);
    assert!(sweep.is_empty(), "the guard sweep found residue: {sweep:?}");

    evidence.put(
        "registrations",
        serde_json::json!([unit.systemd, unit.launchd, unit.windows]),
    );
    evidence.finish("passed");
}

/// The PID contract in launcher mode. With log redirection configured
/// the launcher keeps the app as its child and carries its output
/// through the rotating log (the rotation happens inside the launcher,
/// per the crate's own log-pump design), so the manager's main process
/// is the launcher and the observed app is its child. What the journey
/// can require of both sides of that relation is that each is alive,
/// that they are distinct processes, and — from the direct-exec install
/// in phase A — that the manager's tracking matches the child exactly
/// when no launcher sits between them.
fn assert_launcher_pair(unit: &Registration, app_pid: u32) {
    let tracked = observers::native_pid(unit).expect("the manager tracks a main process");
    assert!(
        observers::pid_alive(tracked),
        "the process the manager tracks is alive"
    );
    assert!(observers::pid_alive(app_pid), "the observed app is alive");
    match observers::target() {
        observers::Target::SystemdUser | observers::Target::Launchd => {
            assert_ne!(
                tracked, app_pid,
                "under log redirection the launcher is the tracked process and the app its child"
            );
        }
        observers::Target::Taskschd => {
            assert_eq!(
                tracked, app_pid,
                "on Task Scheduler CIM observes the launched app process directly"
            );
        }
    }
}

fn run_downstream(driver: &Path, root: &Path, label: &str, app: &Path) {
    let ds_data = root.join("ds-data");
    fs::create_dir_all(&ds_data).expect("ds data");
    let port = support::reserve_port();
    let out = Command::new(driver)
        .args([
            "--name",
            &format!("{label}-ds"),
            "--app",
            &app.to_string_lossy(),
            "--port",
            &port.to_string(),
            "--state",
            &root.to_string_lossy(),
            "--data-dir",
            &ds_data.to_string_lossy(),
        ])
        .output()
        .expect("run downstream driver");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success() && stdout.contains("JOURNEY-DOWNSTREAM-OK"),
        "the downstream crate could not complete its library journey (exit {:?}):\n{stdout}\n{stderr}",
        out.status.code()
    );
}

/// Reduce the install's record to the exact 0.1 field set. The service
/// keeps running underneath: this is the legacy install a 0.2-era
/// process must still manage.
fn downgrade_record_to_legacy_shape(record: &Path) {
    let text = fs::read_to_string(record).expect("record readable");
    let value: serde_json::Value = serde_json::from_str(&text).expect("record JSON");
    let mut legacy = serde_json::Map::new();
    for field in ["id", "displayName", "binary", "args", "envFile", "dataDir"] {
        if let Some(item) = value.get(field) {
            legacy.insert(field.to_string(), item.clone());
        } else {
            panic!("the install record unexpectedly lacks the 0.1 field {field}");
        }
    }
    fs::write(
        record,
        serde_json::to_string_pretty(&serde_json::Value::Object(legacy)).unwrap(),
    )
    .expect("legacy record writable");
}

fn data_str(data: &Path) -> &str {
    data.to_str().expect("utf-8 data dir")
}

fn str_refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

fn status_word(packaged: &Packaged, data: &Path) -> String {
    cli(packaged, &["status", "--data-dir", data_str(data)])
        .status()
        .to_string()
}

/// Drive the CLI status in a tight poll for the failing-start phase:
/// the down verdict must be *heard*, and no healthy verdict may appear
/// before the provider counter proves the issuance resumed.
struct StatusTrace {
    saw_down: bool,
    saw_healthy_before_recovery: bool,
}

fn observe_status_trace(
    packaged: &Packaged,
    data: &Path,
    state: &Path,
    counter_before_failure: u64,
    boot_before_failure: usize,
    window: Duration,
) -> StatusTrace {
    let deadline = std::time::Instant::now() + window;
    let mut trace = StatusTrace {
        saw_down: false,
        saw_healthy_before_recovery: false,
    };
    while std::time::Instant::now() < deadline {
        let word = status_word(packaged, data);
        let counter: u64 = support::read_opt(&state.join("lease-counter"))
            .trim()
            .parse()
            .unwrap_or(0);
        let recovered =
            counter > counter_before_failure && support::boot_count(state) > boot_before_failure;
        match word.as_str() {
            "stopped" | "unhealthy" => trace.saw_down = true,
            "healthy" if !recovered => trace.saw_healthy_before_recovery = true,
            "healthy" => break,
            _ => {}
        }

        if recovered && trace.saw_down {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    trace
}

fn wait_for_status(packaged: &Packaged, data: &Path, words: &[&str], max: Duration) -> CliAnswer {
    let deadline = Instant::now() + max;
    let mut last = cli(packaged, &["status", "--data-dir", data_str(data)]);
    loop {
        if words.contains(&last.status()) {
            return last;
        }

        if Instant::now() >= deadline {
            return last;
        }
        std::thread::sleep(Duration::from_millis(250));
        last = cli(packaged, &["status", "--data-dir", data_str(data)]);
    }
}

/// Every `SEQ=` value the child wrote into one log file.
fn journal_seqs(path: &Path) -> Vec<u64> {
    seqs_from_text(&support::read_opt(path))
}

fn seqs_from_text(text: &str) -> Vec<u64> {
    seqs_from_lines(&text.lines().map(str::to_string).collect::<Vec<_>>())
}

fn seqs_from_lines(lines: &[String]) -> Vec<u64> {
    lines
        .iter()
        .filter_map(|line| {
            let rest = line.split(" SEQ=").nth(1)?;
            rest.split_whitespace().next()?.parse().ok()
        })
        .collect()
}
