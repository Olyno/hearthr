//! The CLI lifecycle contract: every verb, every state, every exit code,
//! driven as independent OS processes against a **stateful** fake
//! manager. Where [`lifecycle_recovery`] proves the library survives a
//! manager that merely answers, this suite proves the CLI answers the
//! caller: the closed status vocabulary, one parseable JSON object per
//! `--json` call on success and on error alike, the exit-code table, and
//! the duplicate-launch law (a refused stop is heard as a refusal and
//! the start never runs behind it).
//!
//! The fake `systemctl` keeps its world in `$HEARTHR_FAKE_STATE`: a
//! `registered` marker (the unit daemon-reloaded/enable'd into the
//! manager) and an `active` marker (the unit up now). Its `show` verb
//! answers the two properties the adapter reads (`LoadState`,
//! `ActiveState`), so the three-valued manager view — up, down, never
//! heard — is really exercised, and env switches make the manager
//! refuse a step, forget a unit, or stop answering entirely.
//!
//! Linux only: the journey runs through the systemd-user adapter.

#![cfg(target_os = "linux")]

mod common;
use common as tempfile;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_hearthr");
const UNIT_NAME: &str = "mydoor.service";
const SPEC_FILE: &str = "hearthr-service.json";
const RETRY_FILE: &str = "hearthr-retry-uninstall.json";
const SECRET: &str = "sup3rsekrit";

/// The stateful manager. Case order matters: `restart` before `start`
/// (the word contains it), `disable` before `enable` (same reason).
/// `start` lazy-loads the unit like a modern systemd does from an
/// on-disk unit file, which is the same posture the Unknown-view
/// restart relies on.
const SYSTEMCTL_SHIM: &str = "\
#!/bin/sh
if [ -n \"$HEARTHR_MGR_LOG\" ]; then printf 'systemctl %s\\n' \"$*\" >> \"$HEARTHR_MGR_LOG\"; fi
state=\"$HEARTHR_FAKE_STATE\"
active=\"$state/active\"
unit=\"$state/registered\"
case \"$*\" in
  *daemon-reload*) exit 0 ;;
  *is-active*)
    if [ -n \"$HEARTHR_MANAGER_DOWN\" ]; then exit 1; fi
    if [ -f \"$unit\" ] && [ -f \"$active\" ]; then exit 0; fi
    exit 3 ;;
  *show*)
    if [ -n \"$HEARTHR_MANAGER_DOWN\" ]; then exit 1; fi
    if [ -f \"$unit\" ]; then
      printf 'LoadState=loaded\\n'
      if [ -f \"$active\" ]; then printf 'ActiveState=active\\n'; else printf 'ActiveState=inactive\\n'; fi
    else
      printf 'LoadState=not-found\\nActiveState=inactive\\n'
    fi
    exit 0 ;;
  *restart*)
    if [ -n \"$HEARTHR_RESTART_FAIL\" ]; then exit 1; fi
    :> \"$unit\"; :> \"$active\"; exit 0 ;;
  *start*)
    if [ -n \"$HEARTHR_START_FAIL\" ]; then exit 1; fi
    :> \"$unit\"; :> \"$active\"; exit 0 ;;
  *stop*)
    if [ -n \"$HEARTHR_STOP_REFUSE\" ]; then
      printf 'stop refused by manager\\n' >&2
      exit 1
    fi
    rm -f \"$active\"; exit 0 ;;
  *disable*)
    if [ -n \"$HEARTHR_DISABLE_FAIL\" ]; then printf 'disable refused\\n' >&2; exit 1; fi
    rm -f \"$unit\" \"$active\"; exit 0 ;;
  *enable*)
    if [ -n \"$HEARTHR_ENABLE_FAIL\" ]; then printf 'enable refused\\n' >&2; exit 1; fi
    :> \"$unit\"; :> \"$active\"; exit 0 ;;
esac
exit 0
";

const LOGINCTL_SHIM: &str = "\
#!/bin/sh
if [ -n \"$HEARTHR_MGR_LOG\" ]; then printf 'loginctl %s\\n' \"$*\" >> \"$HEARTHR_MGR_LOG\"; fi
exit 0
";

/// A disposable service world: private home (where unit files land),
/// private data dir, stateful manager shim, call log, and a PATH variant
/// with no manager tool at all.
struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        for dir in ["home", "bin", "state", "nomgr", "xdg", "runtime"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        let shims = [("systemctl", SYSTEMCTL_SHIM), ("loginctl", LOGINCTL_SHIM)];
        for (tool, body) in shims {
            let path = root.path().join("bin").join(tool);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        World { root }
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

    fn state_file(&self, name: &str) -> PathBuf {
        self.root.path().join("state").join(name)
    }

    fn mgr_log(&self) -> PathBuf {
        self.root.path().join("mgr.log")
    }

    fn mgr_bytes(&self) -> u64 {
        fs::metadata(self.mgr_log()).map(|m| m.len()).unwrap_or(0)
    }

    /// The manager calls appended since the given byte offset — so an
    /// assertion can speak about exactly one command's traffic.
    fn mgr_calls_since(&self, offset: u64) -> Vec<String> {
        let text = fs::read_to_string(self.mgr_log()).unwrap_or_default();
        let tail = text.as_bytes().get(offset as usize..).unwrap_or(&[]);
        String::from_utf8_lossy(tail)
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn mgr_log_text(&self) -> String {
        fs::read_to_string(self.mgr_log()).unwrap_or_default()
    }

    /// A CLI command wired to this world; extra env (the manager's
    /// refusal switches) rides on top.
    fn command(&self, extra_env: &[(&str, &str)]) -> Command {
        self.wired(
            &format!(
                "{}:{}",
                self.root.path().join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
            extra_env,
        )
    }

    /// The same command on a machine with no service manager: a PATH
    /// that names no `systemctl` anywhere.
    fn command_without_manager(&self) -> Command {
        self.wired(&self.root.path().join("nomgr").display().to_string(), &[])
    }

    fn wired(&self, path: &str, extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env("HOME", self.home())
            .env("PATH", path)
            .env("XDG_DATA_HOME", self.root.path().join("xdg"))
            .env("XDG_RUNTIME_DIR", self.root.path().join("runtime"))
            .env("HEARTHR_MGR_LOG", self.mgr_log())
            .env("HEARTHR_FAKE_STATE", self.root.path().join("state"));
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = self.command(extra_env);
        cmd.args(args);
        cmd.output().expect("the CLI binary runs")
    }

    fn run_without_manager(&self, args: &[&str]) -> Output {
        let mut cmd = self.command_without_manager();
        cmd.args(args);
        cmd.output().expect("the CLI binary runs")
    }

    /// The base install, then the returned Output for the caller's
    /// first verb is left to the caller. This one asserts its own
    /// success so a broken precondition fails where it happened.
    fn install(&self, extra_args: &[&str]) -> Output {
        let data = self.data();
        let data_dir = data.to_str().unwrap();
        let token = format!("TOKEN={SECRET}");
        let mut args: Vec<&str> = vec![
            "install",
            "mydoor",
            "--program",
            "/bin/true",
            "--data-dir",
            data_dir,
            "--env",
            &token,
            "--json",
        ];
        args.extend_from_slice(extra_args);
        let output = self.run(&args);
        assert!(
            output.status.success(),
            "the base install must succeed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

fn code(output: &Output) -> Option<i32> {
    output.status.code()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The `--json` law: stdout is EXACTLY one parseable JSON object (no
/// chatter beside it) and carries the fixed keys.
fn json(output: &Output) -> serde_json::Value {
    let text = stdout(output);
    let value: serde_json::Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|err| panic!("stdout is not one JSON object: {err}\n---\n{text}---"));
    assert!(value.is_object(), "the JSON answer is an object: {value}");
    for key in ["ok", "status", "detail"] {
        assert!(
            value.get(key).is_some(),
            "the fixed key {key:?} is present: {value}"
        );
    }
    value
}

/// One secret-free round trip check for outputs that must never carry
/// the install-time env value.
fn assert_no_secret(output: &Output, context: &str) {
    let all = format!("{}{}", stdout(output), stderr(output));
    assert!(
        !all.contains(SECRET),
        "{context} leaked the secret value: {all}"
    );
}

#[test]
fn help_names_every_verb_and_version_answers() {
    let world = World::new();
    let output = world.run(&["--help"]);
    assert_eq!(code(&output), Some(0));
    let text = stdout(&output);
    for verb in [
        "install",
        "register",
        "restart",
        "start",
        "stop",
        "run",
        "status",
        "logs",
        "uninstall",
        "help",
        "version",
    ] {
        assert!(
            text.contains(verb),
            "usage names the {verb:?} verb:\n{text}"
        );
    }
    assert!(
        text.contains("--json"),
        "usage explains the machine contract"
    );
    let version = world.run(&["version"]);
    assert_eq!(code(&version), Some(0));
    assert!(stdout(&version).contains("hearthr"));
}

#[test]
fn install_lands_running_and_status_agrees_in_both_dialects() {
    let world = World::new();
    let output = world.install(&[]);
    assert_no_secret(&output, "the install answer");
    let value = json(&output);
    assert_eq!(value["ok"], serde_json::json!(true));
    assert_eq!(value["status"], serde_json::json!("running"));
    assert_eq!(stderr(&output), "", "success is silent on stderr");

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(0), "running answers 0");
    assert_no_secret(&status, "the status answer");
    let value = json(&status);
    assert_eq!(value["status"], serde_json::json!("running"));
    assert_eq!(value["state"]["installed"], serde_json::json!(true));
    assert_eq!(value["state"]["running"], serde_json::json!(true));
    assert_eq!(value["state"]["unit"], serde_json::json!(UNIT_NAME));

    // The human dialect says the same, verdict first.
    let human = world.run(&["status", "--data-dir", world.data().to_str().unwrap()]);
    assert_eq!(code(&human), Some(0));
    let text = stdout(&human);
    assert!(text.starts_with("status: running"), "verdict first: {text}");
    assert!(text.contains(&format!("unit: {UNIT_NAME}")));
    assert!(!text.contains(SECRET));
}

#[test]
fn stop_then_status_is_stopped_with_its_own_exit_code() {
    let world = World::new();
    world.install(&[]);
    let stop = world.run(&[
        "stop",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&stop), Some(0));
    assert_eq!(json(&stop)["status"], serde_json::json!("stopped"));

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(6), "stopped answers 6");
    assert_eq!(json(&status)["ok"], serde_json::json!(true));
    assert_eq!(json(&status)["status"], serde_json::json!("stopped"));
}

#[test]
fn the_configured_healthcheck_splits_healthy_from_unhealthy() {
    // Up with a passing probe: healthy, exit 0.
    let world = World::new();
    world.install(&[
        "--healthcheck-cmd",
        "/bin/true",
        "--healthcheck-retries",
        "1",
    ]);
    let healthy = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&healthy), Some(0));
    assert_eq!(json(&healthy)["status"], serde_json::json!("healthy"));

    // Up with a failing probe: unhealthy — up is the manager's answer,
    // the probe's failure is the verdict. Exit 7.
    let world = World::new();
    world.install(&[
        "--healthcheck-cmd",
        "/usr/bin/false",
        "--healthcheck-retries",
        "1",
    ]);
    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(7), "unhealthy answers 7");
    let value = json(&status);
    assert_eq!(
        value["ok"],
        serde_json::json!(true),
        "unhealthy is a state, not a failure"
    );
    assert_eq!(value["status"], serde_json::json!("unhealthy"));
    assert_eq!(
        value["state"]["health"]["healthy"],
        serde_json::json!(false)
    );
}

#[test]
fn an_empty_target_is_not_installed_and_says_so_per_verb() {
    let world = World::new();
    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(5), "nothing registered answers 5");
    let value = json(&status);
    assert_eq!(
        value["ok"],
        serde_json::json!(true),
        "a state answer, not a failure"
    );
    assert_eq!(value["status"], serde_json::json!("not_installed"));

    // Action verbs cannot act on nothing: same class, ok=false.
    let restart = world.run(&[
        "restart",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&restart), Some(5));
    assert_eq!(json(&restart)["ok"], serde_json::json!(false));
    assert_eq!(json(&restart)["status"], serde_json::json!("not_installed"));

    let logs = world.run(&[
        "logs",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&logs), Some(5));
    assert!(!stdout(&logs).is_empty());
}

#[test]
fn erased_artifacts_are_stale_not_running_verb_after_verb() {
    let world = World::new();
    world.install(&[]);
    // The unit file is erased behind the record (someone cleaned the
    // manager directory by hand): the record and the machine disagree.
    fs::remove_file(world.unit_path()).unwrap();

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        code(&status),
        Some(8),
        "drift answers 8, never a running/stopped lie"
    );
    let value = json(&status);
    assert_eq!(value["status"], serde_json::json!("stale_registration"));
    let detail = value["detail"]
        .as_str()
        .expect("the drift names its repair");
    assert!(detail.contains("install"), "the repair is named: {detail}");

    for verb in ["restart", "register"] {
        let output = world.run(&[verb, "--data-dir", world.data().to_str().unwrap(), "--json"]);
        assert_eq!(
            code(&output),
            Some(8),
            "{verb} into erased artifacts answers 8"
        );
        let value = json(&output);
        assert_eq!(value["ok"], serde_json::json!(false));
        assert_eq!(value["status"], serde_json::json!("stale_registration"));
        assert!(
            value["detail"].as_str().unwrap().contains("install"),
            "the refusal names the repair"
        );
    }
    assert!(
        !world.mgr_log_text().contains("--user start"),
        "no verb started anything behind the drift: {:?}",
        world.mgr_calls_since(0)
    );
}

#[test]
fn a_manager_that_forgot_the_unit_is_stale_and_register_repairs_it() {
    let world = World::new();
    world.install(&[]);
    // The manager lost the registration (scheduler reset, daemon state
    // gone) while the artifact files stand on disk: `show` answers
    // not-found beside an existing unit file.
    fs::remove_file(world.state_file("registered")).unwrap();
    fs::remove_file(world.state_file("active")).unwrap();

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        code(&status),
        Some(8),
        "forgotten is drift, not a stopped service"
    );
    let value = json(&status);
    assert_eq!(value["status"], serde_json::json!("stale_registration"));
    let detail = value["detail"].as_str().unwrap();
    assert!(detail.contains("does not acknowledge"), "{detail}");
    assert!(detail.contains("register"), "the repair is named: {detail}");

    // The safe bounce still works from Unknown: the manager cannot host
    // a live unit it has never heard of, so exactly one start runs.
    let offset = world.mgr_bytes();
    let restart = world.run(&[
        "restart",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&restart), Some(0));
    assert_eq!(json(&restart)["status"], serde_json::json!("running"));
    let calls = world.mgr_calls_since(offset);
    let starts = calls.iter().filter(|c| c.contains("--user start")).count();
    assert_eq!(starts, 1, "exactly one start: {calls:?}");

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(0), "the restart healed the drift");
    assert_eq!(json(&status)["status"], serde_json::json!("running"));
}

#[test]
fn register_from_the_record_reruns_the_registration() {
    let world = World::new();
    world.install(&[]);
    fs::remove_file(world.state_file("registered")).unwrap();
    fs::remove_file(world.state_file("active")).unwrap();

    let register = world.run(&[
        "register",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        code(&register),
        Some(0),
        "the forgotten unit is re-asked from the record"
    );
    assert!(world.state_file("registered").exists());
    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(0));
}

#[test]
fn a_refused_stop_bounces_as_restart_failed_and_no_second_instance_starts() {
    let world = World::new();
    world.install(&[]);
    assert!(
        world.state_file("active").exists(),
        "the install left it up"
    );

    let offset = world.mgr_bytes();
    let restart = world.run_env(
        &[
            "restart",
            "--data-dir",
            world.data().to_str().unwrap(),
            "--json",
        ],
        &[("HEARTHR_STOP_REFUSE", "1")],
    );
    assert_eq!(
        code(&restart),
        Some(10),
        "a refused stop is heard as its own class"
    );
    let value = json(&restart);
    assert_eq!(value["ok"], serde_json::json!(false));
    assert_eq!(value["status"], serde_json::json!("restart_failed"));
    let message = stderr(&restart);
    assert!(
        message.contains("no second instance")
            || value["detail"]
                .as_str()
                .unwrap()
                .contains("no second instance"),
        "the answer states the law it protected: {message}{}",
        value["detail"].as_str().unwrap_or("")
    );

    let calls = world.mgr_calls_since(offset);
    assert!(
        !calls.iter().any(|c| c.contains("--user start")),
        "the start never ran behind the refusal: {calls:?}"
    );
    assert!(
        world.state_file("active").exists(),
        "the unit stands exactly where the refusal left it"
    );
    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(0), "and it is still running afterwards");
}

#[test]
fn restart_from_stopped_starts_exactly_once() {
    let world = World::new();
    world.install(&[]);
    world.run(&["stop", "--data-dir", world.data().to_str().unwrap()]);

    let offset = world.mgr_bytes();
    let restart = world.run(&[
        "restart",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&restart), Some(0));
    assert_eq!(json(&restart)["status"], serde_json::json!("running"));
    let calls = world.mgr_calls_since(offset);
    let starts = calls.iter().filter(|c| c.contains("--user start")).count();
    assert_eq!(starts, 1, "a confirmed-down unit starts once: {calls:?}");
    // Down is down: no stop ceremony was owed to a unit the manager
    // already answered down.
    assert!(
        !calls.iter().any(|c| c.contains("--user stop")),
        "a down unit owes no stop: {calls:?}"
    );
}

#[test]
fn an_unanswering_manager_refuses_to_be_called_stopped() {
    let world = World::new();
    world.install(&[]);

    // status: the manager exists and does not answer — the state is
    // unknown, and unknown is never reported as stopped.
    let status = world.run_env(
        &[
            "status",
            "--data-dir",
            world.data().to_str().unwrap(),
            "--json",
        ],
        &[("HEARTHR_MANAGER_DOWN", "1")],
    );
    assert_eq!(code(&status), Some(4));
    let value = json(&status);
    assert_eq!(value["ok"], serde_json::json!(false));
    assert_eq!(value["status"], serde_json::json!("manager_unavailable"));
    assert_ne!(
        value["status"],
        serde_json::json!("stopped"),
        "an unanswered manager is never called stopped"
    );
    // The human dialect too: no state word is answered at all.
    let human = world.run_env(
        &["status", "--data-dir", world.data().to_str().unwrap()],
        &[("HEARTHR_MANAGER_DOWN", "1")],
    );
    assert_eq!(code(&human), Some(4));
    assert!(
        !stdout(&human).contains("status: stopped"),
        "no state is claimed: {}",
        stdout(&human)
    );

    // restart: nothing starts into an unanswered state.
    let offset = world.mgr_bytes();
    let restart = world.run_env(
        &[
            "restart",
            "--data-dir",
            world.data().to_str().unwrap(),
            "--json",
        ],
        &[("HEARTHR_MANAGER_DOWN", "1")],
    );
    assert_eq!(code(&restart), Some(4));
    assert_eq!(
        json(&restart)["status"],
        serde_json::json!("manager_unavailable")
    );
    let calls = world.mgr_calls_since(offset);
    assert!(
        !calls.iter().any(|c| c.contains("--user start")),
        "no start into an unanswered state: {calls:?}"
    );
}

#[test]
fn a_manager_without_tools_on_this_machine_is_refused_not_assumed() {
    let world = World::new();
    // No systemctl anywhere on this PATH: the machine hosts no service
    // manager. Every managed verb refuses — including install — and the
    // refusal never answers a state word.
    let status = world.run_without_manager(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(4));
    let value = json(&status);
    assert_eq!(value["ok"], serde_json::json!(false));
    assert_eq!(value["status"], serde_json::json!("manager_unavailable"));
    assert_ne!(value["status"], serde_json::json!("stopped"));

    let install = world.run_without_manager(&[
        "install",
        "mydoor",
        "--program",
        "/bin/true",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&install), Some(4));
    assert_eq!(
        json(&install)["status"],
        serde_json::json!("manager_unavailable")
    );
    assert!(
        !world.unit_path().exists(),
        "refused before any artifact was written"
    );
}

#[test]
fn a_refused_repair_registration_is_repair_failed() {
    let world = World::new();
    world.install(&[]);
    let register = world.run_env(
        &[
            "register",
            "--data-dir",
            world.data().to_str().unwrap(),
            "--json",
        ],
        &[("HEARTHR_ENABLE_FAIL", "1")],
    );
    assert_eq!(code(&register), Some(9));
    let value = json(&register);
    assert_eq!(value["ok"], serde_json::json!(false));
    assert_eq!(value["status"], serde_json::json!("repair_failed"));
    assert_no_secret(&register, "the repair refusal");
}

#[test]
fn an_unfinished_unregister_is_stale_then_finishes_clean() {
    let world = World::new();
    world.install(&[]);
    // The manager refuses the unregister: the retry record stands, and
    // status reads that as the drift class pointing at its repair.
    let failed = world.run_env(
        &[
            "uninstall",
            "--data-dir",
            world.data().to_str().unwrap(),
            "--json",
        ],
        &[("HEARTHR_DISABLE_FAIL", "1")],
    );
    assert!(
        !failed.status.success(),
        "a refused unregister is not a success"
    );
    assert!(
        world.data().join(RETRY_FILE).is_file(),
        "the retry record stands"
    );

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(8));
    let value = json(&status);
    assert_eq!(value["status"], serde_json::json!("stale_registration"));
    let detail = value["detail"].as_str().unwrap();
    assert!(
        detail.contains("uninstall"),
        "the drift names its repair: {detail}"
    );

    // Finish it: the uninstall completes and takes the record with it.
    let done = world.run(&["uninstall", "--data-dir", world.data().to_str().unwrap()]);
    assert_eq!(code(&done), Some(0));
    assert!(!world.data().join(SPEC_FILE).exists());
    assert!(!world.data().join(RETRY_FILE).exists());
    assert!(!world.unit_path().exists());
}

#[test]
fn uninstall_is_idempotent_as_the_clean_slate_it_asks_for() {
    let world = World::new();
    world.install(&[]);
    let first = world.run(&[
        "uninstall",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&first), Some(0));
    let second = world.run(&[
        "uninstall",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        code(&second),
        Some(0),
        "already uninstalled is the requested outcome"
    );
    let value = json(&second);
    assert_eq!(value["ok"], serde_json::json!(true));
    assert_eq!(value["status"], serde_json::json!("not_installed"));
}

#[test]
fn a_corrupt_record_is_its_own_class_with_one_json_object() {
    let world = World::new();
    world.install(&[]);
    fs::write(world.data().join(SPEC_FILE), "{ this is not json").unwrap();

    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&status), Some(3));
    let value = json(&status);
    assert_eq!(value["ok"], serde_json::json!(false));
    assert_eq!(value["status"], serde_json::json!("corrupt_state"));

    let logs = world.run(&[
        "logs",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code(&logs), Some(3));
    assert_eq!(json(&logs)["status"], serde_json::json!("corrupt_state"));
}

#[test]
fn invalid_arguments_answer_two_in_both_dialects() {
    let world = World::new();
    let data = world.data();
    let data_dir = data.to_str().unwrap();
    let cases: Vec<Vec<&str>> = vec![
        vec!["status", "--data-dir", data_dir, "--bogus"],
        vec!["frobnicate", "mydoor"],
        vec!["status"],
        vec!["install", "mydoor", "--data-dir", data_dir],
    ];
    for args in cases {
        let human = world.run(&args);
        assert_eq!(code(&human), Some(2), "{args:?} is an argument refusal");
        let mut json_args = args.clone();
        json_args.push("--json");
        let machine = world.run(&json_args);
        assert_eq!(code(&machine), Some(2), "{json_args:?} keeps the class");
        assert_eq!(
            json(&machine)["status"],
            serde_json::json!("invalid_arguments")
        );
    }
}

#[test]
fn the_secret_never_rides_a_follow_up_verb() {
    let world = World::new();
    world.install(&[]);
    let data = world.data();
    let data_dir = data.to_str().unwrap();
    for (verb, dialects) in [
        ("status", vec!["status", "--data-dir", data_dir]),
        ("stop", vec!["stop", "--data-dir", data_dir]),
        ("restart", vec!["restart", "--data-dir", data_dir]),
        ("logs", vec!["logs", "--data-dir", data_dir]),
        ("register", vec!["register", "--data-dir", data_dir]),
    ] {
        for json in [false, true] {
            let mut args: Vec<&str> = dialects.clone();
            if json {
                args.push("--json");
            }
            let output = world.run(&args);
            assert_no_secret(&output, &format!("the {verb} verb (json={json})"));
        }
    }
    // The manager's own call log: only names and verbs, never values.
    assert!(
        !world.mgr_log_text().contains(SECRET),
        "the manager only ever heard names"
    );
    // The persisted record and the unit file never held it either.
    let spec_text = fs::read_to_string(world.data().join(SPEC_FILE)).unwrap();
    assert!(!spec_text.contains(SECRET));
    let unit_text = fs::read_to_string(world.unit_path()).unwrap();
    assert!(!unit_text.contains(SECRET));
}

#[test]
fn logs_read_the_log_file_in_both_dialects_and_rotate_speaks_json() {
    let world = World::new();
    world.install(&[]);
    let spec = hearthr::load_spec(&world.data()).expect("the record stands");
    let log_path = spec.log_path();
    fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    fs::write(&log_path, "line one\nline two\n").unwrap();

    let human = world.run(&["logs", "--data-dir", world.data().to_str().unwrap()]);
    assert_eq!(code(&human), Some(0));
    let text = stdout(&human);
    assert!(
        text.contains("line one") && text.contains("line two"),
        "{text}"
    );

    let machine = world.run(&[
        "logs",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--lines",
        "1",
        "--json",
    ]);
    assert_eq!(code(&machine), Some(0));
    let value = json(&machine);
    let lines = value["lines"].as_array().expect("logs carry their lines");
    assert_eq!(lines.len(), 1, "the tail length is honored: {value}");

    // --rotate under --json keeps stderr silent and reports through the
    // object instead.
    fs::write(&log_path, "filled up\n").unwrap();
    let rotated = world.run(&[
        "logs",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--rotate",
        "--json",
    ]);
    assert_eq!(code(&rotated), Some(0));
    assert_eq!(
        stderr(&rotated),
        "",
        "the JSON dialect takes the note in the object"
    );
    assert!(!stdout(&rotated).is_empty());
}

#[test]
fn a_positional_name_resolves_the_default_data_home() {
    let world = World::new();
    // No --data-dir anywhere: the name alone must find its own home,
    // identically for install and every follow-up verb.
    let install = world.run(&["install", "mydoor", "--program", "/bin/true"]);
    assert!(
        install.status.success(),
        "install by name: {}",
        stderr(&install)
    );
    let status = world.run(&["status", "mydoor", "--json"]);
    assert_eq!(code(&status), Some(0));
    assert_eq!(json(&status)["status"], serde_json::json!("running"));
    let stop = world.run(&["stop", "mydoor"]);
    assert_eq!(code(&stop), Some(0));
    let status = world.run(&["status", "mydoor", "--json"]);
    assert_eq!(code(&status), Some(6));
}

#[test]
fn every_success_path_keeps_stderr_empty_in_json_mode() {
    let world = World::new();
    for (label, output) in [
        ("install", world.install(&[])),
        (
            "status",
            world.run(&[
                "status",
                "--data-dir",
                world.data().to_str().unwrap(),
                "--json",
            ]),
        ),
        (
            "stop",
            world.run(&[
                "stop",
                "--data-dir",
                world.data().to_str().unwrap(),
                "--json",
            ]),
        ),
        (
            "restart",
            world.run(&[
                "restart",
                "--data-dir",
                world.data().to_str().unwrap(),
                "--json",
            ]),
        ),
        (
            "register",
            world.run(&[
                "register",
                "--data-dir",
                world.data().to_str().unwrap(),
                "--json",
            ]),
        ),
        (
            "logs",
            world.run(&[
                "logs",
                "--data-dir",
                world.data().to_str().unwrap(),
                "--json",
            ]),
        ),
    ] {
        assert_eq!(
            stderr(&output),
            "",
            "{label} on success is silent on stderr"
        );
        let _ = json(&output); // exactly one object on stdout
    }
}

#[test]
fn the_json_answer_shape_is_stable_across_verbs() {
    let world = World::new();
    world.install(&[]);
    let status = world.run(&[
        "status",
        "--data-dir",
        world.data().to_str().unwrap(),
        "--json",
    ]);
    let value = json(&status);
    // state is a full object with the documented keys for a state verb.
    let state = &value["state"];
    for key in ["kind", "unit", "installed", "running"] {
        assert!(state.get(key).is_some(), "state.{key} is present: {value}");
    }
    assert_eq!(state["kind"], serde_json::json!("systemd-user"));
    // An error answer keeps the same keys with state null.
    let down = world.run_env(
        &[
            "status",
            "--data-dir",
            world.data().to_str().unwrap(),
            "--json",
        ],
        &[("HEARTHR_MANAGER_DOWN", "1")],
    );
    let value = json(&down);
    assert_eq!(
        value["state"],
        serde_json::Value::Null,
        "no state is claimed without an answer"
    );
    assert!(
        value["detail"].is_string(),
        "the refusal is actionable prose"
    );
}

/// The install-time proof that a `run`-style target is addressable by
/// the same loader the unit names: skipped environments aside, the
/// record written by install is what every later verb reads back.
#[test]
fn the_record_round_trips_through_the_library_loader() {
    let world = World::new();
    world.install(&[]);
    let spec = hearthr::load_spec(&world.data()).expect("the record loads");
    assert_eq!(spec.id.systemd, UNIT_NAME);
    assert!(Path::new(&world.unit_path()).is_file());
}
