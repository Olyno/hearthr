//! The credential arrives at every start, never in any artifact.
//!
//! These tests install a real service through the CLI (systemd manager
//! shimmed like [`lifecycle_recovery`] does, so the OS's own manager is
//! never addressed), then take the **generated launch target** — the
//! quoted `ExecStart=` words of the unit file on disk and the plist's
//! `ProgramArguments` array — and run it as its own process against a
//! local credential producer and a consuming app script. The lease must
//! be fresh on every launch, must reach only the app's memory, and a
//! broken producer must refuse the launch without starting the app,
//! without echoing the producer's diagnostics, and without leaving a
//! helper process behind.
//!
//! Linux only: the journey runs the systemd-user adapter and reads
//! `/proc` for the app's own argv.

#![cfg(target_os = "linux")]

mod common;
use common as tempfile;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hearthr::launchd::LaunchAgentRunner;
use hearthr::systemd::SystemdUserRunner;
use hearthr::windows::WindowsTaskRunner;
use hearthr::{EnvProviderCmd, OsServiceRunner, Service, UnitId};

const BIN: &str = env!("CARGO_BIN_EXE_hearthr");
const UNIT_NAME: &str = "mydoor.service";
const SPEC_FILE: &str = "hearthr-service.json";

const SHIM: &str = "\
#!/bin/sh
tool=\"$(basename \"$0\")\"
if [ -n \"$HEARTHR_MGR_LOG\" ]; then printf '%s %s\\n' \"$tool\" \"$*\" >> \"$HEARTHR_MGR_LOG\"; fi
exit 0
";

/// A healthy producer: one new lease value per invocation, written to
/// stdout only; its stderr carries a canary that must never resurface.
const PRODUCER: &str = "\
#!/bin/sh
n=0
if [ -f \"$LEASE_COUNTER\" ]; then n=$(cat \"$LEASE_COUNTER\"); fi
n=$((n+1))
echo \"$n\" > \"$LEASE_COUNTER\"
echo \"producer-stderr-canary-$n\" >&2
printf 'LEASE=lease-%s-%s\\n' \"$n\" \"$(date +%s%N)\"
";

/// The consuming app: reports the lease it holds in memory, its own
/// static pair, and its own argv, then marks its arrival by file.
const APP: &str = "\
#!/bin/sh
echo \"OBSERVED=${LEASE-}\"
echo \"STATIC=${STATIC-}\"
printf 'CMDLINE='
tr '\\0' ' ' < \"/proc/$$/cmdline\"
echo
printf arrived > \"$APP_MARKER\"
exit 0
";

struct World {
    root: tempfile::TempDir,
    launcher: PathBuf,
}

impl World {
    /// A disposable service world under a root whose every relevant
    /// component carries spaces — launcher copy, app, provider, and data
    /// dir all live in space-bearing paths on purpose.
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let base = root.path().join("service home");
        let bin = base.join("bin dir");
        let app_dir = base.join("app bin");
        let tools = base.join("tools");
        fs::create_dir_all(root.path().join("home")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&tools).unwrap();
        for tool in ["systemctl", "loginctl"] {
            let path = tools.join(tool);
            fs::write(&path, SHIM).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The stable per-user launcher: a copy of this crate's own CLI,
        // exactly what a user would place under ~/.local/bin.
        let launcher = bin.join("hearthr launch");
        fs::copy(BIN, &launcher).unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
        let app = base.join("app bin/my app");
        fs::write(&app, APP).unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        let provider = base.join("tools/lease producer");
        fs::write(&provider, PRODUCER).unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.path().join("lease counter.txt"), "").unwrap();
        World { root, launcher }
    }

    fn base(&self) -> PathBuf {
        self.root.path().join("service home")
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn data(&self) -> PathBuf {
        self.base().join("my data")
    }

    fn app_path(&self) -> PathBuf {
        self.base().join("app bin/my app")
    }

    fn provider_path(&self) -> PathBuf {
        self.base().join("tools/lease producer")
    }

    fn counter_path(&self) -> PathBuf {
        self.root.path().join("lease counter.txt")
    }

    fn app_marker(&self) -> PathBuf {
        self.root.path().join("app-ran.marker")
    }

    fn unit_path(&self) -> PathBuf {
        self.home()
            .join(".config")
            .join("systemd")
            .join("user")
            .join(UNIT_NAME)
    }

    /// A CLI wired to this world: shimmed manager, temporary home, the
    /// pinned per-user launcher, and the producer's counter channel.
    fn command(&self, extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(BIN);
        let path = format!(
            "{}:{}",
            self.base().join("tools").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.env("HOME", self.home())
            .env("PATH", path)
            .env("HEARTHR_MGR_LOG", self.root.path().join("mgr.log"))
            .env("LEASE_COUNTER", self.counter_path());
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd
    }

    /// The full install as a real user runs it: the pinned launcher
    /// arrives through the documented environment variable, the
    /// producer through the provider flags.
    fn install(&self) -> Output {
        let launcher = self.launcher_lossy();
        let output = self
            .command(&[("HEARTHR_LAUNCHER", &launcher)])
            .args(self.strings(&[
                "install",
                "mydoor",
                "--program",
                &self.app_path().display().to_string(),
                "--data-dir",
                &self.data().display().to_string(),
                "--arg",
                "--serve",
                "--env",
                "STATIC=static-base-value",
                "--env-provider",
                &self.provider_path().display().to_string(),
                "--env-provider-timeout",
                "1",
                "--json",
            ]))
            .output()
            .expect("the CLI binary runs");
        assert!(
            output.status.success(),
            "install failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn strings(&self, items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// `hearthr status --data-dir <data> --json` in this world.
    fn status_json(&self) -> String {
        let data = self.data().display().to_string();
        let output = self
            .command(&[])
            .args(self.strings(&["status", "--data-dir", &data, "--json"]))
            .output()
            .expect("the CLI binary runs");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn launcher_lossy(&self) -> String {
        self.launcher.display().to_string()
    }

    /// Rewrite the producer in place: the launcher re-runs the named
    /// program on every start, so what the file holds is what the next
    /// start fetches with.
    fn replace_producer(&self, script: &str) {
        fs::write(self.provider_path(), script).unwrap();
        fs::set_permissions(self.provider_path(), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The generated unit's `ExecStart=` words, unquoted through
    /// systemd's grammar: the literal launch target the OS would exec.
    fn generated_unit_target(&self) -> Vec<String> {
        let unit = fs::read_to_string(self.unit_path()).expect("the unit was installed");
        let line = unit
            .lines()
            .find_map(|l| l.strip_prefix("ExecStart="))
            .expect("one ExecStart line");
        unquote_exec(line)
    }

    /// Run the launch target as its own process, simulating only what
    /// the OS manager contributes around it: the static environment file
    /// as an injected pair (`STATIC`), which the provider lease must
    /// layer over in memory.
    fn run_target(&self, words: &[String]) -> Output {
        Command::new(&words[0])
            .args(&words[1..])
            .env("LEASE_COUNTER", self.counter_path())
            .env("APP_MARKER", self.app_marker())
            .env("STATIC", "static-base-value")
            .env_remove("LEASE")
            .output()
            .expect("the launch target runs")
    }
}

/// Split one `ExecStart=` value into its argv words, undoing systemd's
/// quoting layers (the double-quote token grammar and the `%%`/`$$`
/// expansion doubling).
fn unquote_exec(line: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' => {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            ' ' if !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            '$' | '%' if chars.peek() == Some(&ch) => {
                chars.next();
                current.push(ch);
            }
            other => current.push(other),
        }
    }

    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The plist's `ProgramArguments` array, XML-unescaped: the literal
/// launch target the LaunchAgent would exec.
fn plist_program_args(plist: &str) -> Vec<String> {
    let array = plist
        .split("<key>ProgramArguments</key>")
        .nth(1)
        .expect("a ProgramArguments key")
        .split("<array>")
        .nth(1)
        .expect("an opened array")
        .split("</array>")
        .next()
        .expect("a closed array");
    array
        .split("<string>")
        .skip(1)
        .map(|word| {
            word.split("</string>")
                .next()
                .expect("a closed string node")
                .replace("&amp;", "&")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
        })
        .collect()
}

/// Every regular file under `root`, as raw bytes — the sweep that
/// proves a value was never persisted anywhere.
fn collect_bytes(root: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("readable dir") {
            let entry = entry.expect("readable entry");
            let path = entry.path();
            let meta = entry.metadata().expect("readable metadata");
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes.extend_from_slice(&fs::read(&path).expect("readable file"));
            }
        }
    }
    bytes
}

fn assert_absent(haystack_bytes: &[u8], haystack_text: &str, value: &str, where_: &str) {
    assert!(
        !haystack_bytes
            .windows(value.len())
            .any(|window| window == value.as_bytes())
            && !haystack_text.contains(value),
        "the credential leaked into {where_}"
    );
}

/// Wait until no process matches `pattern` (a SIGKILL just delivered
/// takes a moment to leave the process table).
fn assert_no_process(pattern: &str) {
    for _ in 0..150 {
        let found = Command::new("pgrep")
            .args(["-f", pattern])
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !found {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("a helper matching {pattern:?} outlived the launch failure");
}

fn observed_value(output: &Output, marker: &str) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(marker))
        .unwrap_or_else(|| panic!("no {marker} line in launch output: {stdout}"))
        .to_string()
}

#[test]
fn every_generated_launch_target_fetches_a_fresh_lease_into_memory_only() {
    let world = World::new();
    world.install();
    let unit = fs::read_to_string(world.unit_path()).unwrap();
    assert!(
        unit.contains("hearthr launch") && unit.contains("run --data-dir"),
        "the unit names the launcher, so the provider runs on every start: {unit}"
    );
    assert!(
        !unit.contains("my app"),
        "the app is the launcher's to exec, never the unit's: {unit}"
    );

    // The launchd adapter over the same installed spec: its own
    // generated target, execed as its own process too.
    let service = Service::load(world.data()).expect("the spec round-trips");
    let plist_files = LaunchAgentRunner::at(world.home(), 501).install_files(service.spec(), &[]);
    let plist = &plist_files[0].contents;
    assert!(
        !plist.contains("lease producer") && !plist.contains("lease-"),
        "the plist names no producer and carries no value: {plist}"
    );
    let launchd_target = plist_program_args(plist);
    assert_eq!(
        launchd_target,
        vec![
            world.launcher.display().to_string(),
            "run".to_string(),
            "--data-dir".to_string(),
            world.data().display().to_string(),
        ],
        "the plist target is the launcher verb, spaces and all"
    );

    // The Windows adapter over the same spec: the wrapper's line names
    // the launcher with every word quoted (cmd grammar can be execed
    // here, so this half is render-only).
    let win_files = WindowsTaskRunner.install_files(service.spec(), &[]);
    let wrapper = &win_files[0].contents;
    assert!(
        wrapper.contains(&format!(
            "\"{}\" \"run\" \"--data-dir\" \"{}\"",
            world.launcher.display(),
            world.data().display()
        )),
        "every launcher word quoted, spaces and all: {wrapper}"
    );
    assert!(
        !wrapper.contains("lease producer") && !wrapper.contains("my app"),
        "the wrapper names neither the producer nor the app"
    );

    // Run the unit's literal target twice: two launches, two fresh values.
    let target = world.generated_unit_target();
    assert_eq!(
        target, launchd_target,
        "systemd and launchd generate the same launch verb"
    );

    let first = world.run_target(&target);
    assert!(first.status.success(), "first launch must start the app");
    let first_value = observed_value(&first, "OBSERVED=");
    assert!(first_value.starts_with("lease-"), "{first_value}");
    assert!(
        observed_value(&first, "STATIC=").as_str() == "static-base-value",
        "the static launch environment is inherited beside the lease"
    );
    let cmdline = observed_value(&first, "CMDLINE=");
    assert!(
        !cmdline.contains(&first_value),
        "the lease rode the app's argv: {cmdline}"
    );
    fs::remove_file(world.app_marker()).unwrap();

    let second = world.run_target(&target);
    assert!(second.status.success(), "second launch must start the app");
    let second_value = observed_value(&second, "OBSERVED=");
    fs::remove_file(world.app_marker()).unwrap();
    assert_ne!(
        first_value, second_value,
        "two launches must observe two different fresh values"
    );

    // Neither value may exist in any file, in any launch argv, in the
    // status output, in Debug, or in any captured stream.
    let swept = collect_bytes(world.root.path());
    let swept_text = String::from_utf8_lossy(&swept).into_owned();
    for (value, which) in [(&first_value, "first"), (&second_value, "second")] {
        assert_absent(
            &swept,
            &swept_text,
            value,
            &format!("{which} launch's files"),
        );
    }
    let joined_target = target.join(" ");
    assert!(!joined_target.contains(&first_value));
    assert!(!joined_target.contains(&second_value));
    let stdout_text = format!(
        "{}{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&second.stdout)
    );
    assert!(
        !stdout_text.contains("producer-stderr-canary"),
        "the producer's stderr rode the launch output"
    );

    // The status verb knows the service and never its credential.
    let status_text = world.status_json();
    assert!(status_text.contains("\"installed\": true"), "{status_text}");
    for (value, which) in [(&first_value, "first"), (&second_value, "second")] {
        assert!(
            !status_text.contains(value),
            "status leaked the {which} value"
        );
    }

    // Debug of a freshly resolved lease redacts, never reveals.
    let provider = service
        .spec()
        .env_provider_cmd
        .as_ref()
        .expect("provider set");
    let resolved = hearthr::fetch_env_pairs(provider).expect("the producer answers");
    let debug_text = format!("{resolved:?}");
    let fresh_value = resolved.pairs().first().expect("one pair").1.clone();
    assert!(debug_text.contains("LEASE"));
    assert!(
        !debug_text.contains(&fresh_value),
        "Debug exposed the fresh value"
    );
}

#[test]
fn a_broken_producer_refuses_the_launch_starts_no_app_and_leaves_no_helper() {
    let world = World::new();
    world.install();
    let target = world.generated_unit_target();

    // Timeout, with the producer's pipes inherited by a surviving child:
    // the launcher must time out, exec nothing, and reap the whole group.
    world.replace_producer("#!/bin/sh\nsleep 413131 & exec sleep 413131\n");
    let stalled = world.run_target(&target);
    assert!(
        !stalled.status.success(),
        "a stalled producer must refuse the launch"
    );
    let stalled_err = String::from_utf8_lossy(&stalled.stderr).into_owned();
    assert!(stalled_err.contains("timed out"), "{stalled_err}");
    assert!(
        !world.app_marker().exists(),
        "the app started despite the timed-out provider"
    );
    assert_no_process("sleep 413131");

    // Malformed output: refused without echoing the offending line.
    world.replace_producer("#!/bin/sh\nprintf 'CANARY-MALFORMED-LINE\\n'\n");
    let malformed = world.run_target(&target);
    assert!(
        !malformed.status.success(),
        "malformed output must refuse the launch"
    );
    let malformed_err = String::from_utf8_lossy(&malformed.stderr).into_owned();
    assert!(malformed_err.contains("malformed"), "{malformed_err}");
    assert!(
        !malformed_err.contains("CANARY-MALFORMED-LINE"),
        "the refusal echoed the producer's bytes"
    );
    assert!(!world.app_marker().exists());

    // Oversize output: bounded, refused, echoed not.
    world.replace_producer("#!/bin/sh\nhead -c 5000000 /dev/zero\n");
    let oversized = world.run_target(&target);
    assert!(
        !oversized.status.success(),
        "oversize output must refuse the launch"
    );
    let oversized_err = String::from_utf8_lossy(&oversized.stderr).into_owned();
    assert!(oversized_err.contains("exceeded"), "{oversized_err}");
    assert!(!world.app_marker().exists());

    // Nonzero exit: its own stderr canary never rides the error.
    world.replace_producer("#!/bin/sh\necho STDERR-CANARY-VALUE >&2\nexit 3\n");
    let failed = world.run_target(&target);
    assert!(
        !failed.status.success(),
        "a failing provider must refuse the launch"
    );
    let failed_err = String::from_utf8_lossy(&failed.stderr).into_owned();
    assert!(failed_err.contains("exited 3"), "{failed_err}");
    assert!(
        !failed_err.contains("STDERR-CANARY-VALUE"),
        "raw provider diagnostics rode the error"
    );
    assert!(!world.app_marker().exists());

    // The corrected producer starts cleanly on the next launch: the
    // artifact was never touched, only the producer's answer changed.
    world.replace_producer(PRODUCER);
    let healed = world.run_target(&target);
    assert!(
        healed.status.success(),
        "a corrected producer must start the app: {}",
        String::from_utf8_lossy(&healed.stderr)
    );
    let healed_value = observed_value(&healed, "OBSERVED=");
    assert!(healed_value.starts_with("lease-"), "{healed_value}");
    assert!(
        world.app_marker().exists(),
        "the corrected launch ran the app"
    );
}

#[test]
fn an_install_without_a_resolvable_launcher_refuses_actionably() {
    let world = World::new();
    let output = world
        .command(&[])
        .env_remove("HEARTHR_LAUNCHER")
        .args(world.strings(&[
            "install",
            "mydoor",
            "--program",
            &world.app_path().display().to_string(),
            "--data-dir",
            &world.data().display().to_string(),
            "--env-provider",
            &world.provider_path().display().to_string(),
            "--json",
        ]))
        .output()
        .expect("the CLI binary runs");
    assert!(
        !output.status.success(),
        "a provider with no resolvable launcher must not install"
    );
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(err.contains("HEARTHR_LAUNCHER"), "{err}");
    assert!(err.contains("run --data-dir"), "{err}");
    assert!(
        !world.unit_path().exists() && !world.data().join(SPEC_FILE).exists(),
        "the refusal must not leave a half-install behind"
    );
}

#[test]
fn the_provider_and_launcher_never_reach_the_artifacts_themselves() {
    // Direct adapter render (no OS): the provider command line and every
    // value it will ever print stay out of the unit, while the launcher
    // verb and the static environment file ride in.
    let data = PathBuf::from("/tmp/hearthr-space test");
    let spec = ServiceSpecFixture::build(&data);
    let unit_files = SystemdUserRunner::at("/fake-home").install_files(&spec.spec, &[]);
    let unit = &unit_files[0].contents;
    assert!(
        unit.contains("EnvironmentFile="),
        "the static file is the unit's"
    );
    assert!(
        !unit.contains("lease producer") && !unit.contains("super-lease"),
        "the provider and its demo value never enter the unit: {unit}"
    );
}

/// A hand-built spec for pure render checks (no temp dirs, no OS).
struct ServiceSpecFixture {
    spec: hearthr::ServiceSpec,
}

impl ServiceSpecFixture {
    fn build(data: &Path) -> Self {
        let provider = EnvProviderCmd::new("/opt/lease producer", ["--mint"]);
        Self {
            spec: hearthr::ServiceSpec {
                id: UnitId {
                    systemd: "mydoor.service".into(),
                    launchd: "com.example.mydoor".into(),
                    windows: "My Door".into(),
                },
                display_name: "My door".into(),
                binary: data.join("app bin/my app"),
                args: vec!["--serve".into()],
                unix_args: vec![],
                windows_args: vec![],
                windows_env_drop: vec![],
                env_file: data.join("launch.env"),
                data_dir: data.to_path_buf(),
                healthcheck: None,
                log_rotation: None,
                env_provider_cmd: Some(provider),
                launcher: Some(PathBuf::from("/home/me bin/hearthr launch")),
            },
        }
    }
}
