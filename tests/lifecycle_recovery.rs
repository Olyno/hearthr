//! Recoverable service lifecycle across independent CLI processes.
//!
//! Every test here drives the **real** `hearthr` binary as a separate OS
//! process against a temporary service home, with a fake manager shim
//! (`systemctl`/`loginctl` shell scripts) placed first on that
//! process's `PATH`. The crate's adapter detection takes the shim, so
//! the real system service manager is never addressed, while the files,
//! locks, modes and rollback logic under test are exactly the ones a
//! real install exercises. The sync/race test re-runs this very test
//! binary as its second process (see [`sync_env_worker_process`]).
//!
//! Linux only: the journey runs through the systemd-user adapter.

#![cfg(target_os = "linux")]

mod common;
use common as tempfile;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_hearthr");
const UNIT_NAME: &str = "mydoor.service";
const SPEC_FILE: &str = "hearthr-service.json";
const RETRY_FILE: &str = "hearthr-retry-uninstall.json";
const LOCK_FILE: &str = ".hearthr.lock";

const SHIM: &str = "\
#!/bin/sh
tool=\"$(basename \"$0\")\"
if [ -n \"$HEARTHR_MGR_LOG\" ]; then printf '%s %s\\n' \"$tool\" \"$*\" >> \"$HEARTHR_MGR_LOG\"; fi
if [ -n \"$HEARTHR_MGR_SLEEP\" ]; then sleep \"$HEARTHR_MGR_SLEEP\"; fi
if [ -n \"$HEARTHR_MGR_KILL_ON\" ]; then
  case \"$*\" in
    *\"$HEARTHR_MGR_KILL_ON\"*) kill -9 \"$PPID\" 2>/dev/null; exit 9;;
  esac
fi
if [ -n \"$HEARTHR_MGR_FAIL\" ]; then
  case \"$*\" in
    *\"$HEARTHR_MGR_FAIL\"*) exit 7;;
  esac
fi
exit 0
";

/// A disposable service world: its own home (where the systemd adapter
/// writes units), its own data dir, its own manager shim and call log.
struct Harness {
    root: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(root.path().join("home")).unwrap();
        let bindir = root.path().join("bin");
        fs::create_dir_all(&bindir).unwrap();
        for tool in ["systemctl", "loginctl"] {
            let path = bindir.join(tool);
            fs::write(&path, SHIM).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Harness { root }
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }

    fn unit_path(&self) -> PathBuf {
        self.home()
            .join(".config")
            .join("systemd")
            .join("user")
            .join(UNIT_NAME)
    }

    fn env_file(&self) -> PathBuf {
        self.data().join("launch.env")
    }

    fn mgr_log(&self) -> PathBuf {
        self.root.path().join("mgr.log")
    }

    fn mgr_calls(&self) -> Vec<String> {
        fs::read_to_string(self.mgr_log())
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A CLI command wired to this world: the shim PATH first, the
    /// temporary HOME, and the manager control channel. Extra `key` →
    /// value env (HEARTHR_MGR_FAIL &c.) ride on top.
    fn command(&self, extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(BIN);
        let path = format!(
            "{}:{}",
            self.root.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.env("HOME", self.home())
            .env("PATH", path)
            .env("HEARTHR_MGR_LOG", self.mgr_log());
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = self.command(extra_env);
        cmd.args(args);
        cmd.output().expect("the CLI binary runs")
    }

    fn spawn(&self, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Child {
        let mut cmd = self.command(extra_env);
        cmd.args(args);
        cmd.stdin(std::process::Stdio::null())
            .spawn()
            .expect("the CLI binary spawns")
    }

    fn install_args(&self, token: &str) -> Vec<String> {
        vec![
            "install".into(),
            "mydoor".into(),
            "--program".into(),
            "/usr/bin/env".into(),
            "--data-dir".into(),
            self.data().display().to_string(),
            "--env".into(),
            format!("TOKEN={token}"),
        ]
    }

    fn install_with(&self, token: &str, extra_env: &[(&str, &str)]) -> Output {
        let owned = self.install_args(token);
        let args: Vec<&str> = owned.iter().map(String::as_str).collect();
        self.run(&args, extra_env)
    }

    fn install_ok(&self, token: &str) {
        let out = self.install_with(token, &[]);
        assert!(
            out.status.success(),
            "install failed: {}",
            lossy(&out.stderr)
        );
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Walk the service data dir and report any file carrying `needle` —
/// the "zero secrets on disk" probe leaves nothing to trust.
fn files_carrying(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return hits;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            hits.extend(files_carrying(&path, needle));
        } else if fs::read_to_string(&path).is_ok_and(|text| text.contains(needle)) {
            hits.push(path);
        }
    }
    hits
}

fn stale_staged_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".staged-"))
        .map(|name| dir.join(name))
        .collect()
}

fn wait_within(child: &mut std::process::Child, seconds: u64) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(status) = child.try_wait().expect("wait works") {
            return status;
        }
        assert!(Instant::now() < deadline, "the CLI process hung");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A valid v0.1 spec file (only the fields the 0.1 format carries, in
/// its camelCase spelling) written by hand, as a pre-upgrade install
/// would have left it.
fn v0_1_spec_json(data_dir: &Path) -> String {
    format!(
        r#"{{
  "id": {{ "systemd": "{UNIT_NAME}", "launchd": "com.hearthr.mydoor", "windows": "Mydoor" }},
  "displayName": "mydoor",
  "binary": "/usr/bin/env",
  "args": [],
  "unixArgs": [],
  "windowsArgs": [],
  "windowsEnvDrop": [],
  "envFile": "{}",
  "dataDir": "{}"
}}"#,
        data_dir.join("launch.env").display(),
        data_dir.display()
    )
}

#[test]
fn valid_spec_installs_in_one_process_and_reloads_cleanly_in_another() {
    let h = Harness::new();
    h.install_ok("alpha-123");
    assert!(
        h.unit_path().is_file(),
        "the unit landed under the temp home"
    );
    assert!(read(&h.env_file()).contains("TOKEN=\"alpha-123\""));

    let status = h.run(
        &["status", "--data-dir", &h.data().display().to_string()],
        &[],
    );
    assert!(
        status.status.success(),
        "status failed: {}",
        lossy(&status.stderr)
    );
    let status_text = lossy(&status.stdout);
    assert!(status_text.contains("installed: true"), "{status_text}");
    assert!(status_text.contains(UNIT_NAME), "{status_text}");

    // The reloaded spec is the installed one, field for field.
    let reloaded = hearthr::Service::load(h.data()).expect("a fresh process reloads the spec");
    assert_eq!(reloaded.spec().id.systemd, UNIT_NAME);
    assert_eq!(reloaded.spec().env_file, h.env_file());
    assert_eq!(reloaded.spec().data_dir, h.data());

    // A spec file from the older on-disk format reloads cleanly too.
    let legacy_dir = h.root.path().join("legacy");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(legacy_dir.join(SPEC_FILE), v0_1_spec_json(&legacy_dir)).unwrap();
    let legacy =
        hearthr::Service::load(&legacy_dir).expect("the v0.1 spec file reloads without complaint");
    assert_eq!(legacy.spec().binary, PathBuf::from("/usr/bin/env"));
    assert_eq!(legacy.spec().id.launchd, "com.hearthr.mydoor");
}

#[test]
fn load_refusals_name_missing_unreadable_and_corrupt_apart() {
    let h = Harness::new();
    let err = hearthr::load_spec(&h.root.path().join("never")).unwrap_err();
    assert!(
        matches!(err, hearthr::SpecFileError::Missing { .. }),
        "{err}"
    );

    fs::create_dir_all(h.data()).unwrap();
    fs::write(h.data().join(SPEC_FILE), "{ certainly not a spec").unwrap();
    let err = hearthr::load_spec(&h.data()).unwrap_err();
    assert!(
        matches!(err, hearthr::SpecFileError::Corrupt { .. }),
        "{err}"
    );
    let text = err.to_string();
    assert!(text.contains("corrupt"), "{text}");
    assert!(
        text.contains("repair"),
        "the refusal names the repair: {text}"
    );

    // The CLI refuses the corrupt home loudly, and its words survive to
    // the caller's terminal.
    let out = h.run(
        &["status", "--data-dir", &h.data().display().to_string()],
        &[],
    );
    assert!(!out.status.success());
    assert!(
        lossy(&out.stderr).contains("corrupt"),
        "{}",
        lossy(&out.stderr)
    );
}

#[test]
fn refused_installs_leave_zero_secrets_on_disk() {
    let h = Harness::new();

    // A value carrying a newline (it would forge a line in the env file
    // and a unit) is refused before any write.
    let mut forged = h.install_args("alpha-secret");
    forged.push("--env".into());
    forged.push("EXTRA=x\nFORGED=1".into());
    let out = h.run(&forged.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    assert!(!out.status.success());
    assert!(
        lossy(&out.stderr).contains("control character"),
        "{}",
        lossy(&out.stderr)
    );

    // Same for a carriage return, and for a key that is no key.
    let out = h.install_with("beta\rsecret", &[]);
    assert!(!out.status.success());
    let args: Vec<String> = h
        .install_args("delta")
        .into_iter()
        .chain(["--env".into(), "bad key=x".into()])
        .collect();
    let out = h.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    assert!(!out.status.success(), "{out:?}");

    // And a manager that refuses the registration takes everything it
    // was handed back with it: no env file, no unit, no secret bytes.
    let out = h.install_with("s3cr3t-fresh", &[("HEARTHR_MGR_FAIL", "--user enable")]);
    assert!(!out.status.success());
    assert!(
        !h.env_file().exists(),
        "the refused install left the env file"
    );
    assert!(!h.data().join(SPEC_FILE).exists());
    assert!(!h.unit_path().exists(), "the refused install left a unit");
    assert!(files_carrying(h.root.path(), "s3cr3t-fresh").is_empty());
    assert!(files_carrying(h.root.path(), "alpha-secret").is_empty());
    assert!(stale_staged_files(&h.data()).is_empty());
}

#[test]
fn unsafe_paths_are_refused_and_the_sentinel_outside_stays_untouched() {
    let h = Harness::new();
    let sentinel = h.root.path().join("sentinel.txt");
    fs::write(&sentinel, "sentinel-original").unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).unwrap();

    // A traversing unit name.
    let mut args = h.install_args("alpha");
    args.extend(["--systemd-unit".into(), "../escape".into()]);
    let out = h.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    assert!(!out.status.success());
    assert!(
        lossy(&out.stderr).contains("plain file name"),
        "{}",
        lossy(&out.stderr)
    );
    assert!(!h.home().join(".config/systemd/escape.service").exists());

    // An absolute unit name: joining it would replace the unit
    // directory whole.
    let mut args = h.install_args("alpha");
    let absolute = h.root.path().join("abs-evil.service");
    args.extend(["--systemd-unit".into(), absolute.display().to_string()]);
    let out = h.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    assert!(!out.status.success());
    assert!(
        !absolute.exists(),
        "the absolute id planted a file outside the unit dir"
    );

    // A data dir that traverses upward.
    let mut args = h.install_args("alpha");
    let traversing = h.data().join("../other");
    args[5] = traversing.display().to_string(); // --data-dir value
    let out = h.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    assert!(!out.status.success());
    assert!(
        lossy(&out.stderr).contains(".. component"),
        "{}",
        lossy(&out.stderr)
    );

    // An argument with an embedded newline cannot forge a unit line.
    let mut args = h.install_args("alpha");
    args.extend(["--arg".into(), "--evil\nExecStart=/bin/sh".into()]);
    let out = h.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    assert!(!out.status.success());
    assert!(
        lossy(&out.stderr).contains("control character"),
        "{}",
        lossy(&out.stderr)
    );

    // The launch environment must not be smuggled out through a
    // symlink: the target file is refused outright.
    fs::create_dir_all(h.data()).unwrap();
    symlink(&sentinel, h.env_file()).unwrap();
    let out = h.install_with("through-the-link", &[]);
    assert!(!out.status.success());
    assert!(
        lossy(&out.stderr).contains("symlink"),
        "{}",
        lossy(&out.stderr)
    );

    // Nothing reached the sentinel outside the service root — not its
    // bytes, not its mode, not its name.
    assert_eq!(read(&sentinel), "sentinel-original");
    assert_eq!(mode(&sentinel), 0o644);
    assert!(h.env_file().is_symlink());
}

#[test]
fn refused_reinstall_restores_the_previous_install_and_the_service_stays_usable() {
    let h = Harness::new();
    h.install_ok("alpha");
    assert!(read(&h.env_file()).contains("TOKEN=\"alpha\""));

    // The reinstall: a manager that refuses the registration must not
    // leave the new environment standing beside an old registration.
    let out = h.install_with("beta", &[("HEARTHR_MGR_FAIL", "--user enable")]);
    assert!(!out.status.success());
    let err = lossy(&out.stderr);
    assert!(err.contains("restored"), "{err}");
    assert!(err.contains("retry"), "the refusal names the repair: {err}");

    let env_text = read(&h.env_file());
    assert!(
        env_text.contains("TOKEN=\"alpha\""),
        "previous env lost: {env_text}"
    );
    assert!(
        !env_text.contains("beta"),
        "refused env survived: {env_text}"
    );
    assert!(
        mode(&h.env_file()) == 0o600,
        "secrecy survives the rollback"
    );

    // A later process finds the service exactly as installed.
    let status = h.run(
        &["status", "--data-dir", &h.data().display().to_string()],
        &[],
    );
    assert!(status.status.success(), "the service went unusable");
    assert!(lossy(&status.stdout).contains("installed: true"));

    // And when the refusal's cause is gone, the reinstall lands.
    h.install_ok("gamma");
    assert!(read(&h.env_file()).contains("TOKEN=\"gamma\""));
}

#[test]
fn an_interrupted_replacement_leaves_the_service_drivable_and_the_next_process_finishes() {
    let h = Harness::new();
    h.install_ok("alpha");

    // A process killed mid-registration: the shim kills its own parent
    // (the CLI) the moment the enable command arrives, after the
    // replacement files have landed but before the install can answer.
    let out = h.install_with("beta", &[("HEARTHR_MGR_KILL_ON", "--user enable")]);
    assert!(!out.status.success());
    assert!(
        out.status.code().is_none(),
        "killed by a signal, not a clean refusal: {out:?}"
    );

    // No claim of success was made, and the next processes are not
    // poisoned: the leaked lock (its holder is dead) is taken over, the
    // service answers, and a fresh install finishes the job cleanly.
    let status = h.run(
        &["status", "--data-dir", &h.data().display().to_string()],
        &[],
    );
    assert!(
        status.status.success(),
        "the crash poisoned the service home"
    );
    assert!(lossy(&status.stdout).contains("installed: true"));

    h.install_ok("gamma");
    assert!(read(&h.env_file()).contains("TOKEN=\"gamma\""));
    assert!(h.unit_path().is_file());
    let enables = h
        .mgr_calls()
        .iter()
        .filter(|call| call.contains("enable --now"))
        .count();
    assert!(enables >= 2, "the recovery registration ran: {enables}");
    assert!(
        stale_staged_files(&h.data()).is_empty(),
        "leftover staged files"
    );
    assert!(
        !h.data().join(LOCK_FILE).exists(),
        "the lock was left behind"
    );
}

#[test]
fn concurrent_uninstall_and_sync_cannot_resurrect_removed_files() {
    let h = Harness::new();
    h.install_ok("alpha");

    // Uninstall, slow inside the manager (it holds the service lock);
    // a sync starting a moment later from a second process.
    let slow = [("HEARTHR_MGR_SLEEP", "0.4")];
    let mut uninstaller = h.spawn(
        &["uninstall", "--data-dir", &h.data().display().to_string()],
        &slow,
    );
    std::thread::sleep(Duration::from_millis(150));
    let mut syncer = Command::new(std::env::current_exe().expect("this test binary"));
    syncer
        .arg("sync_env_worker_process")
        .arg("--exact")
        .arg("--nocapture")
        .env("HEARTHR_SYNC_WORKER", h.data())
        .env("HOME", h.home())
        .env(
            "PATH",
            format!(
                "{}:{}",
                h.root.path().join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("HEARTHR_MGR_LOG", h.mgr_log());
    let mut syncer = syncer.spawn().expect("the sync worker spawns");

    let uninstall_status = wait_within(&mut uninstaller, 30);
    let sync_status = wait_within(&mut syncer, 30);
    assert!(
        uninstall_status.success(),
        "the uninstaller failed: {uninstall_status}"
    );
    assert!(
        sync_status.success(),
        "the sync failed instead of no-opping: {sync_status}"
    );

    // The whole point: whatever order the two passes took, the sync
    // that arrived after the uninstall recreated nothing.
    assert!(!h.env_file().exists(), "a secret came back from the dead");
    assert!(!h.unit_path().exists(), "the unit came back from the dead");
    assert!(!h.data().join(SPEC_FILE).exists());
    assert!(!h.data().join(RETRY_FILE).exists());
    assert!(
        !h.mgr_calls().iter().any(|call| call.contains("restart")),
        "the sync bounced a service the uninstall had already taken: {:?}",
        h.mgr_calls()
    );
}

/// A sync pass run from an independent process for
/// [`concurrent_uninstall_and_sync_cannot_resurrect_removed_files`].
/// When the cargo harness runs it normally (no
/// `HEARTHR_SYNC_WORKER`), it has nothing to do.
#[test]
fn sync_env_worker_process() {
    let Ok(data) = std::env::var("HEARTHR_SYNC_WORKER") else {
        return;
    };
    let service = hearthr::Service::load(&data).expect("the worker reloaded the spec");
    let result = hearthr::sync_launch_env(
        service.spec(),
        &[("TOKEN".to_string(), "synced-mid-race".to_string())],
        true,
    );
    std::process::exit(i32::from(result.is_err()));
}

#[test]
fn parallel_installs_serialize_into_one_whole_install() {
    let h = Harness::new();
    let alpha_args = h.install_args("alpha");
    let beta_args = h.install_args("beta");
    let alpha_refs: Vec<&str> = alpha_args.iter().map(String::as_str).collect();
    let beta_refs: Vec<&str> = beta_args.iter().map(String::as_str).collect();

    // Two installs of one service from two processes: the slow holder
    // keeps the lock through its manager pass, the second must wait,
    // and the files land whole — never interleaved.
    let mut first = h.spawn(&alpha_refs, &[("HEARTHR_MGR_SLEEP", "0.4")]);
    std::thread::sleep(Duration::from_millis(100));
    let mut second = h.spawn(&beta_refs, &[]);

    let first_status = wait_within(&mut first, 30);
    let second_status = wait_within(&mut second, 30);
    assert!(first_status.success(), "the first install failed");
    assert!(second_status.success(), "the second install failed");

    let env_text = read(&h.env_file());
    let alpha = env_text.contains("TOKEN=\"alpha\"");
    let beta = env_text.contains("TOKEN=\"beta\"");
    assert!(alpha ^ beta, "the env file mixes both installs: {env_text}");
    assert!(h.unit_path().is_file());
    assert_eq!(
        files_carrying(&h.data(), "alpha\""),
        if alpha { vec![h.env_file()] } else { vec![] }
    );
    assert_eq!(
        h.mgr_calls()
            .iter()
            .filter(|c| c.contains("enable --now"))
            .count(),
        2
    );
    assert!(stale_staged_files(&h.data()).is_empty());
    assert!(!h.data().join(LOCK_FILE).exists());
}

#[test]
fn the_service_home_is_owner_private_after_a_real_install() {
    let h = Harness::new();
    h.install_ok("alpha");
    assert_eq!(mode(&h.data()), 0o700, "the service root is owner-only");
    assert_eq!(
        mode(&h.env_file()),
        0o600,
        "the launch environment is owner-only"
    );
    assert_eq!(mode(&h.data().join(SPEC_FILE)), 0o600);
}

#[test]
fn a_refused_unregister_erases_credentials_and_keeps_a_drivable_retry() {
    let h = Harness::new();
    h.install_ok("s3cr3t-value");

    // The manager refuses the unregistration.
    let out = h.run(
        &["uninstall", "--data-dir", &h.data().display().to_string()],
        &[("HEARTHR_MGR_FAIL", "--user disable")],
    );
    assert!(!out.status.success());
    let err = lossy(&out.stderr);
    assert!(
        err.contains("disable"),
        "the manager's refusal is heard: {err}"
    );
    assert!(
        err.contains("retry the uninstall"),
        "the refusal names the repair: {err}"
    );

    // Credentials are gone; the non-secret record is what remains.
    assert!(!h.env_file().exists(), "the secret outlived the uninstall");
    assert!(files_carrying(h.root.path(), "s3cr3t-value").is_empty());
    let record = h.data().join(RETRY_FILE);
    let record_text = read(&record);
    assert!(
        record_text.contains(UNIT_NAME),
        "no retry record: {record_text:?}"
    );
    assert!(
        !record_text.contains("s3cr3t-value"),
        "the record carries a secret"
    );
    assert_eq!(mode(&record), 0o600);
    // The launch environment file is gone all the same.
    assert!(!h.env_file().exists());

    // The retry needs only the data dir — a fresh process rehydrates
    // from the record, and finishing the uninstall takes the record
    // with it.
    let out = h.run(
        &["uninstall", "--data-dir", &h.data().display().to_string()],
        &[],
    );
    assert!(
        out.status.success(),
        "the retry failed: {}",
        lossy(&out.stderr)
    );
    assert!(!record.exists(), "a clean uninstall kept the retry record");
    assert!(!h.data().join(LOCK_FILE).exists());
}
