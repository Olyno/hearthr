//! Native observation, straight from the OS's own tooling: what the
//! manager says about the unit (`systemctl show` / `launchctl print` /
//! `schtasks /Query` + PowerShell), the child's real pid as the OS
//! tracks it, and whether a pid is still alive. The journey's whole
//! comparison half — manager state, PID, and liveness against what the
//! child itself reported — reads through this module, never through
//! hearthr's own answers.

use std::path::Path;
use std::process::{Command, Output};

/// Which native manager this machine's journey exercises. Chosen by the
/// compile target, not by mood: the runner's OS family *is* the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    SystemdUser,
    Launchd,
    Taskschd,
}

pub fn target() -> Target {
    if cfg!(target_os = "linux") {
        Target::SystemdUser
    } else if cfg!(target_os = "macos") {
        Target::Launchd
    } else if cfg!(target_os = "windows") {
        Target::Taskschd
    } else {
        // The journey is lawfully runnable on the three supported
        // families only; anywhere else the suite refuses to run rather
        // than pretend a target exists.
        panic!("native_journey supports Linux, macOS and Windows only");
    }
}

pub fn target_label() -> &'static str {
    match target() {
        Target::SystemdUser => "linux-systemd-user",
        Target::Launchd => "macos-launchd",
        Target::Taskschd => "windows-taskschd",
    }
}

pub fn run(program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("running {program} {args:?}: {err}"))
}

pub fn run_ok(program: &str, args: &[&str]) -> String {
    let out = run(program, args);
    assert!(
        out.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Prove the native manager is *there and answering* before anything is
/// registered. A machine without a live manager fails the journey right
/// here — a missing manager can never be skipped past.
pub fn require_live_manager() {
    match target() {
        Target::SystemdUser => {
            // `daemon-reload` is the cheapest call that fails loudly
            // when the user manager's bus is not answering.
            let out = run("systemctl", ["--user", "daemon-reload"].as_slice());
            assert!(
                out.status.success(),
                "no answering systemd user manager on this machine: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Target::Launchd => {
            let uid = run_ok("id", ["-u"].as_slice()).trim().to_string();
            let out = run("launchctl", ["print", &format!("gui/{uid}")].as_slice());
            assert!(
                out.status.success(),
                "no answering launchd gui domain for uid {uid}"
            );
        }
        Target::Taskschd => {
            let out = run("schtasks", ["/Query", "/FO", "LIST", "/NH"].as_slice());
            assert!(out.status.success(), "Task Scheduler is not answering");
        }
    }
}

/// The pid the manager itself attributes to the service right now:
/// systemd's `MainPID`, launchd's printed `pid`, and (Windows, where the
/// scheduled task is a cmd wrapper) the pid of the real app process the
/// CIM store sees by executable path. `None` is the manager's honest
/// "nothing is running", never a guessed zero.
pub fn native_pid(unit: &Registration) -> Option<u32> {
    match target() {
        Target::SystemdUser => {
            let text = run_ok(
                "systemctl",
                ["--user", "show", &unit.systemd, "-p", "MainPID", "--value"].as_slice(),
            );
            text.trim().parse::<u32>().ok().filter(|pid| *pid != 0)
        }
        Target::Launchd => {
            let uid = run_ok("id", ["-u"].as_slice()).trim().to_string();
            let out = run(
                "launchctl",
                ["print", &format!("gui/{uid}/{}", unit.launchd)].as_slice(),
            );
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(rest) = line.trim().strip_prefix("pid = ") {
                    if let Ok(pid) = rest.trim().parse::<u32>() {
                        if pid != 0 {
                            return Some(pid);
                        }
                    }
                }
            }
            None
        }
        Target::Taskschd => {
            // The task's own pid is the cmd wrapper; the journey's
            // child is the app it launched. CIM sees it by path.
            let escaped_path = unit.app_path.replace('\\', "\\\\").replace('\'', "\\'");
            let filter = format!("ExecutablePath='{escaped_path}'");
            let script = format!("(Get-CimInstance Win32_Process -Filter \"{filter}\").ProcessId");
            let out = run("powershell", ["-NoProfile", "-Command", &script].as_slice());
            let text = String::from_utf8_lossy(&out.stdout);
            text.lines()
                .next()
                .and_then(|l| l.trim().parse::<u32>().ok())
        }
    }
}

/// Is this pid alive? `kill -0` on unix, `tasklist` filtered by pid on
/// Windows (its own "no tasks" answer is the death certificate).
pub fn pid_alive(pid: u32) -> bool {
    if cfg!(unix) {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    } else {
        let out = run(
            "tasklist",
            ["/FI", &format!("PID eq {pid}"), "/NH"].as_slice(),
        );
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains(&pid.to_string())
    }
}

/// Everything a registration is known by on this machine — the three
/// platform names plus, on Windows, the app path the CIM store filters
/// by. Written to a note file before install so the cleanup guard can
/// purge exactly these names after a panic.
#[derive(Clone, Debug)]
pub struct Registration {
    pub systemd: String,
    pub launchd: String,
    pub windows: String,
    /// Windows-only: absolute app path for the CIM pid query.
    pub app_path: String,
}

impl Registration {
    pub fn note_path(dir: &Path, label: &str) -> std::path::PathBuf {
        dir.join(format!("registration-{label}.txt"))
    }

    pub fn write_note(&self, dir: &Path, label: &str) {
        let text = format!(
            "{}\t{}\t{}\t{}\n",
            self.systemd, self.launchd, self.windows, self.app_path
        );
        std::fs::write(Self::note_path(dir, label), text).expect("write registration note");
    }

    pub fn read_note(path: &Path) -> Registration {
        let text = std::fs::read_to_string(path).expect("read registration note");
        let mut fields = text.trim().split('\t');
        Registration {
            systemd: fields.next().unwrap_or_default().to_string(),
            launchd: fields.next().unwrap_or_default().to_string(),
            windows: fields.next().unwrap_or_default().to_string(),
            app_path: fields.next().unwrap_or_default().to_string(),
        }
    }
}

/// Forget the manager's failure note about a removed registration.
/// On systemd a removed unit that ended `failed` stays listed in
/// `list-units` until the idle GC runs; clearing the note makes the
/// residue scan deterministic. A no-op on the other managers.
pub fn reset_failure_memo(unit: &Registration) {
    if target() == Target::SystemdUser {
        let _ = run(
            "systemctl",
            ["--user", "reset-failed", &unit.systemd].as_slice(),
        );
    }
}

/// Does the manager still know this unit **at all**? After a clean
/// uninstall the answer must be "no" everywhere: systemd lists no unit
/// file for it, launchd cannot print the job, and schtasks cannot
/// query the task name.
pub fn manager_knows(unit: &Registration) -> bool {
    match target() {
        Target::SystemdUser => {
            // "Knows" means there is a unit file the manager could
            // start from. The loaded unit object lingers past uninstall
            // when the unit is in `failed` state (systemd keeps failure
            // notes until its idle GC), so the unit *file* is the
            // honest answer to "could this start again".
            let out = run(
                "systemctl",
                ["--user", "list-unit-files", "--no-legend", &unit.systemd].as_slice(),
            );
            !String::from_utf8_lossy(&out.stdout).trim().is_empty()
        }
        Target::Launchd => {
            let uid = run_ok("id", ["-u"].as_slice()).trim().to_string();
            run(
                "launchctl",
                ["print", &format!("gui/{uid}/{}", unit.launchd)].as_slice(),
            )
            .status
            .success()
        }
        Target::Taskschd => run("schtasks", ["/Query", "/TN", &unit.windows].as_slice())
            .status
            .success(),
    }
}

/// The manager's own down/active answer, bypassing hearthr entirely:
/// `systemctl --user is-active --quiet`, launchd's printed
/// `state = running`, schtasks' PowerShell `State`.
pub fn manager_says_running(unit: &Registration) -> bool {
    match target() {
        Target::SystemdUser => run(
            "systemctl",
            ["--user", "is-active", "--quiet", &unit.systemd].as_slice(),
        )
        .status
        .success(),
        Target::Launchd => {
            let uid = run_ok("id", ["-u"].as_slice()).trim().to_string();
            let out = run(
                "launchctl",
                ["print", &format!("gui/{uid}/{}", unit.launchd)].as_slice(),
            );
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line.trim() == "state = running")
        }
        Target::Taskschd => {
            let script = format!(
                "(Get-ScheduledTask -TaskName '{}').State",
                unit.windows.replace('\'', "''")
            );
            let out = run("powershell", ["-NoProfile", "-Command", &script].as_slice());
            String::from_utf8_lossy(&out.stdout).trim() == "Running"
        }
    }
}

/// Linux only: the loginctl `Linger` property the install's `enable-linger`
/// can flip. The journey captures it before the first install and
/// restores it at the end — a changed account setting is a failure to
/// clean up, not a side effect to keep.
pub fn linger_state() -> Option<String> {
    if target() != Target::SystemdUser {
        return None;
    }
    let user = std::env::var("USER").ok()?;
    let out = run(
        "loginctl",
        ["show-user", &user, "-p", "Linger", "--value"].as_slice(),
    );
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// Linux only: put `Linger` back the way it was (used only when the
/// journey's install flipped it).
pub fn restore_linger(previous: &str) {
    if target() != Target::SystemdUser {
        return;
    }

    if let Ok(user) = std::env::var("USER") {
        let verb = if previous == "yes" {
            "enable-linger"
        } else {
            "disable-linger"
        };
        run("loginctl", [verb, &user].as_slice());
    }
}

/// Panic-time and end-of-run purge of one registration, straight
/// through the OS tools (no dependence on hearthr still working): stop
/// and unregister whatever may stand under these names. Every step is
/// best-effort — this is the net, not the verb.
pub fn purge(unit: &Registration) {
    match target() {
        Target::SystemdUser => {
            run(
                "systemctl",
                ["--user", "disable", "--now", &unit.systemd].as_slice(),
            );
            if let Some(home) = std::env::var_os("HOME") {
                let unit_file = Path::new(&home)
                    .join(".config")
                    .join("systemd")
                    .join("user")
                    .join(&unit.systemd);
                let _ = std::fs::remove_file(&unit_file);
            }
            run("systemctl", ["--user", "daemon-reload"].as_slice());
        }
        Target::Launchd => {
            let uid = run_ok("id", ["-u"].as_slice()).trim().to_string();
            let job = format!("gui/{uid}/{}", unit.launchd);
            run("launchctl", ["bootout", &job].as_slice());
            if let Some(home) = std::env::var_os("HOME") {
                let plist = Path::new(&home)
                    .join("Library")
                    .join("LaunchAgents")
                    .join(format!("{}.plist", unit.launchd));
                let _ = std::fs::remove_file(&plist);
            }
        }
        Target::Taskschd => {
            run("schtasks", ["/End", "/TN", &unit.windows].as_slice());
            run(
                "schtasks",
                ["/Delete", "/TN", &unit.windows, "/F"].as_slice(),
            );
        }
    }
}

/// Windows only: `schtasks /Query` on the journey's task names — used
/// by the residue scan. Unix targets answer an empty list.
pub fn manager_list_names(prefix: &str) -> Vec<String> {
    match target() {
        Target::SystemdUser => {
            let glob = format!("{prefix}*");
            // Lenient reads: `list-unit-files` exits 1 when nothing
            // matches the pattern, which is this scan's success case.
            let files = String::from_utf8_lossy(
                &run(
                    "systemctl",
                    ["--user", "list-unit-files", "--no-legend", &glob].as_slice(),
                )
                .stdout,
            )
            .into_owned();
            let units = String::from_utf8_lossy(
                &run(
                    "systemctl",
                    [
                        "--user",
                        "list-units",
                        "--all",
                        "--no-legend",
                        "--no-pager",
                        &glob,
                    ]
                    .as_slice(),
                )
                .stdout,
            )
            .into_owned();
            let mut names = Vec::new();
            for text in [files, units] {
                for line in text.lines() {
                    if let Some(name) = line.split_whitespace().next() {
                        names.push(name.to_string());
                    }
                }
            }
            names
        }
        Target::Launchd => {
            let out = run("launchctl", ["list"].as_slice());
            let text = String::from_utf8_lossy(&out.stdout);
            text.lines()
                .filter_map(|line| line.split_whitespace().last())
                .filter(|label| label.starts_with(prefix))
                .map(str::to_string)
                .collect()
        }
        Target::Taskschd => {
            let out = run("schtasks", ["/Query", "/FO", "LIST", "/NH"].as_slice());
            let text = String::from_utf8_lossy(&out.stdout);
            text.lines()
                .filter_map(|line| line.strip_prefix("TaskName:"))
                .map(|rest| rest.trim().trim_start_matches('\\').to_string())
                .filter(|name| name.starts_with(prefix))
                .collect()
        }
    }
}

/// Per-target patience for the manager's own restart policy to bring a
/// crashed service back: systemd's `RestartSec=5`, launchd's
/// `ThrottleInterval=10`, and the scheduler's `PT1M` restart interval.
pub fn manager_respawn_grace() -> std::time::Duration {
    use std::time::Duration;
    match target() {
        Target::SystemdUser => Duration::from_secs(40),
        Target::Launchd => Duration::from_secs(60),
        // The Windows restart ladder waits a full minute between tries.
        Target::Taskschd => Duration::from_secs(150),
    }
}

/// Which artifact paths this target's install owns, for the leak and
/// residue scans (unit/plist live under the real home; the task wrapper
/// and XML live in the data dir; the env file and record everywhere).
pub fn artifact_paths(unit: &Registration, data_dir: &Path) -> Vec<std::path::PathBuf> {
    let mut paths = vec![
        data_dir.join("hearthr-service.json"),
        data_dir.join("launch.env"),
    ];
    match target() {
        Target::SystemdUser => {
            if let Some(home) = std::env::var_os("HOME") {
                paths.push(
                    Path::new(&home)
                        .join(".config")
                        .join("systemd")
                        .join("user")
                        .join(&unit.systemd),
                );
            }
        }
        Target::Launchd => {
            if let Some(home) = std::env::var_os("HOME") {
                paths.push(
                    Path::new(&home)
                        .join("Library")
                        .join("LaunchAgents")
                        .join(format!("{}.plist", unit.launchd)),
                );
            }
        }
        Target::Taskschd => {
            // Same derivations the adapter owns: the XML is named after
            // the (space-stripped) task name, the wrapper after the last
            // label of the reverse-DNS id.
            paths.push(data_dir.join(format!(
                "{}.cmd",
                unit.launchd.rsplit('.').next().unwrap_or("service")
            )));
            paths.push(data_dir.join(format!("{}.xml", unit.windows.replace(' ', ""))));
        }
    }
    paths
}
