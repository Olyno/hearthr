use std::path::{Path, PathBuf};

use crate::io::{env_to_text, remove_quiet, write_file, write_secret_file};
use crate::lock::ServiceLock;
use crate::runner::{ManagerView, OsServiceRunner};
use crate::spec::{Command, ServiceSpec, ServiceState};
use crate::validate::{self, SpecFileError};

/// The injectable executor every lifecycle core runs through: a borrowed
/// closure (not `'static`) so a test recorder can log through a local
/// sink, and [`crate::exec`] in production.
type Run<'a> = dyn FnMut(&Command) -> Result<String, String> + 'a;

/// Run a command sequence, tolerating the steps marked lenient (a clean
/// slate that was already clean), and keep the last non-empty output as
/// display detail — control commands occasionally answer loudly about a
/// step that still worked (systemd prints the job queue to stdout).
fn run_all(cmds: &[Command], run: &mut Run<'_>) -> Result<Option<String>, String> {
    let mut detail = None;
    for cmd in cmds {
        match run(cmd) {
            Ok(out) => {
                if !out.trim().is_empty() {
                    detail = Some(out.trim().to_string());
                }
            }
            // A lenient step failing is the clean slate it asked for: the
            // job was not loaded, the task was not running.
            Err(_) if cmd.lenient => {}
            Err(e) => return Err(format!("{}: {e}", cmd.display())),
        }
    }
    Ok(detail)
}

// --- The public lifecycle -----------------------------------------------------

/// What the background service is, right now: kind, unit, installed,
/// running — with `None` when this machine has no adapter at all (the
/// caller then keeps supervising its child, the default posture).
pub fn probe(spec: &ServiceSpec) -> Option<ServiceState> {
    let runner = crate::runner::runner()?;
    Some(status_line(&*runner, spec, None, true))
}

/// Process-state-only answer for "is the unit up" polling
/// (`Service::wait_for_running`): the same facts as [`probe`] minus the
/// health probe, so a stalled readiness target can never slow — or
/// gate — a state poll. Readiness has its own verbs
/// ([`crate::healthcheck::wait_for_healthy`] and
/// [`crate::Service::wait_for_healthy`]).
pub(crate) fn probe_state(spec: &ServiceSpec) -> Option<ServiceState> {
    let runner = crate::runner::runner()?;
    Some(status_line(&*runner, spec, None, false))
}

/// Is the unit installed, right now? The cheap half of [`probe`]: on
/// every platform that is a file check, not an OS call.
pub fn installed(spec: &ServiceSpec) -> bool {
    crate::runner::runner().is_some_and(|r| r.installed(spec))
}

/// Install: refuse anything unfit **before** touching a byte, then
/// atomically replace the launch-environment file (0600, the source of
/// truth every adapter renders from), the spec file and the adapter's
/// artifacts, and register them with the OS. Idempotent — re-running
/// overwrites this service's own artifact. A registration the OS
/// refuses rolls the files back: the previous install stands intact
/// (or, for a fresh install, nothing is left), and the error names the
/// repair instead of a false success.
pub fn install(spec: &ServiceSpec, env: &[(String, String)]) -> Result<ServiceState, String> {
    let runner = crate::runner::runner().ok_or("no OS service runner on this machine")?;
    let _gate = lifecycle_gate();
    let _lock = ServiceLock::acquire(&spec.data_dir)?;
    let mut exec = crate::io::exec;
    install_with(&*runner, spec, env, &mut exec)?;
    Ok(status_line(&*runner, spec, None, true))
}

/// Uninstall: stop, unregister, and take every artifact with the
/// launch-environment and spec files. The file cleanup runs even when
/// the OS refuses to unregister — a secret never outlives its
/// uninstall — and the refusal is what the caller hears, together with
/// a non-secret retry record that keeps the retry drivable from the
/// data dir alone.
pub fn uninstall(spec: &ServiceSpec) -> Result<ServiceState, String> {
    let runner = crate::runner::runner().ok_or("no OS service runner on this machine")?;
    let _gate = lifecycle_gate();
    let _lock = ServiceLock::acquire(&spec.data_dir)?;
    let mut exec = crate::io::exec;
    uninstall_with(&*runner, spec, &mut exec)?;
    Ok(status_line(
        &*runner,
        spec,
        Some("uninstalled".into()),
        true,
    ))
}

/// Start or stop the installed service — the caller's manual control over
/// what the OS runner keeps. Routed through the adapter, never through a
/// shadow child, so what the caller says and what the OS runs are one
/// fact.
pub fn set_running(spec: &ServiceSpec, on: bool) -> Result<ServiceState, String> {
    let runner = crate::runner::runner().ok_or("no OS service runner on this machine")?;
    let _gate = lifecycle_gate();
    let _lock = ServiceLock::acquire(&spec.data_dir)?;
    let mut exec = crate::io::exec;
    let detail = set_running_with(&*runner, spec, on, &mut exec)?;
    Ok(status_line(&*runner, spec, detail, true))
}

/// The reconciled answer "what is this service, right now?" — one of a
/// closed vocabulary every consumer (human or automation) branches on
/// instead of parsing messages. `Running`/`Healthy` and `Unhealthy`/
/// `Stopped` split the up answer by the configured healthcheck;
/// `NotInstalled` means the target holds no registration; the two drift
/// classes say the record and the machine disagree —
/// `StaleRegistration` (artifacts erased or the manager forgot the
/// unit, and reconciliation can see it) and `RepairFailed` (a repair
/// was attempted and the manager refused it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceStatus {
    /// Registered, up, no healthcheck configured (so nothing contradicts it).
    Running,
    /// Registered, up, and the configured healthcheck passes.
    Healthy,
    /// Registered and up, but the configured healthcheck fails.
    Unhealthy,
    /// Registered with the manager, currently not running.
    Stopped,
    /// Nothing is registered for this target.
    NotInstalled,
    /// The persisted record and the manager/artifacts disagree: artifacts
    /// are gone, the manager forgot the registration, or a refused
    /// unregister left its retry record standing.
    StaleRegistration,
    /// A reconciliation repair (`register`) ran and the manager refused
    /// it — the drift is real and the repair did not land.
    RepairFailed,
}

impl ServiceStatus {
    /// The stable wire/human name (matches the serde spelling).
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceStatus::Running => "running",
            ServiceStatus::Healthy => "healthy",
            ServiceStatus::Unhealthy => "unhealthy",
            ServiceStatus::Stopped => "stopped",
            ServiceStatus::NotInstalled => "not_installed",
            ServiceStatus::StaleRegistration => "stale_registration",
            ServiceStatus::RepairFailed => "repair_failed",
        }
    }

    /// The `status` verb's deterministic exit-code half: the state class
    /// speaks through the process exit code so automation can branch
    /// without reading a body. Lifecycle verbs answer 0 on success and
    /// their failure class otherwise (see the CLI usage text for the
    /// whole table).
    pub fn exit_code(&self) -> u8 {
        match self {
            ServiceStatus::Running | ServiceStatus::Healthy => 0,
            ServiceStatus::Stopped => 6,
            ServiceStatus::NotInstalled => 5,
            ServiceStatus::Unhealthy => 7,
            ServiceStatus::StaleRegistration => 8,
            ServiceStatus::RepairFailed => 9,
        }
    }

    /// The verdict a fresh [`ServiceState`] line answers with — the
    /// lifecycle verbs run this over the state they probed after their
    /// pass, so every verb's result carries the same vocabulary.
    pub fn classify(state: &ServiceState) -> ServiceStatus {
        if !state.installed {
            return ServiceStatus::NotInstalled;
        }

        if !state.running {
            return ServiceStatus::Stopped;
        }
        match state.health.as_ref() {
            Some(h) if h.healthy => ServiceStatus::Healthy,
            Some(_) => ServiceStatus::Unhealthy,
            None => ServiceStatus::Running,
        }
    }
}

impl std::fmt::Display for ServiceStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The status verb's report: the reconciled verdict beside the raw facts
/// it was reconciled from.
pub struct StatusReport {
    /// The closed-vocabulary verdict.
    pub status: ServiceStatus,
    /// The same facts [`probe`] answers with, with the drift note (when
    /// there is drift) carried as `detail`.
    pub state: ServiceState,
}

/// The reconciled status of the install in `spec`'s data dir: the
/// manager's live answer asked through [`OsServiceRunner::running`] and
/// [`OsServiceRunner::view`], checked against the artifact
/// presence and the persisted record's unfinished business (the retry
/// record a refused unregister leaves). Read-only — it writes nothing.
/// A machine without a runner is the caller's error to report (see
/// [`crate::runner_available`]), never a `Stopped` answer.
pub fn reconcile_status(spec: &ServiceSpec) -> Result<StatusReport, LifecycleError> {
    let runner = crate::runner::runner().ok_or(LifecycleError::NoManager)?;
    reconcile_with(&*runner, spec)
}

pub(crate) fn reconcile_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
) -> Result<StatusReport, LifecycleError> {
    // The drift verdict is derivable from the files alone: an unfinished
    // unregister or erased artifacts is drift whatever the manager
    // answers. The manager's live answer is only owed when the files
    // claim a live install — and there, silence is a refusal to answer,
    // never a `Stopped`.
    if retry_file(spec).is_file() {
        return Ok(stale_report(
            runner,
            spec,
            format!(
                "the manager refused an earlier unregister and its retry record stands in \
                 {}; finish it with `hearthr uninstall --data-dir {}`",
                spec.data_dir.display(),
                spec.data_dir.display()
            ),
        ));
    }

    if !runner.installed(spec) {
        return Ok(stale_report(
            runner,
            spec,
            format!(
                "the persisted record stands but the manager's artifact files are gone — \
                 re-create them with `hearthr install --data-dir {} …` (the launch \
                 environment they were rendered from is never stored here)",
                spec.data_dir.display()
            ),
        ));
    }
    let view = runner.view(spec);
    if view == ManagerView::Unreachable {
        return Err(LifecycleError::ManagerUnreachable(format!(
            "the {} manager did not answer about {}: its state is unknown, and unknown is \
             never reported as \"stopped\" — repair the manager (the systemd user session, \
             the launchd domain, the Task Scheduler service) and ask again",
            runner.name(),
            unit_name(runner, spec)
        )));
    }

    if view == ManagerView::Unknown {
        return Ok(stale_report(
            runner,
            spec,
            format!(
                "the artifact files stand on disk but the manager does not acknowledge {} — \
                 the manager forgot the registration; re-register from the record with \
                 `hearthr register --data-dir {}`",
                unit_name(runner, spec),
                spec.data_dir.display()
            ),
        ));
    }
    let up = view == ManagerView::Up;
    let health = match (up, spec.healthcheck.as_ref()) {
        (true, Some(healthcheck)) => Some(crate::healthcheck::check_health_once(healthcheck)),
        _ => None,
    };
    let status = if up {
        match health.as_ref() {
            Some(h) if h.healthy => ServiceStatus::Healthy,
            Some(_) => ServiceStatus::Unhealthy,
            None => ServiceStatus::Running,
        }
    } else {
        ServiceStatus::Stopped
    };
    let mut state = status_line(
        runner, spec, None,
        // The health probe already ran above for the up case; the state
        // line carries that same answer, not a second probe.
        false,
    );
    // The `view` answer is finer than the exit-code `running` probe (an
    // `activating` unit is up for every lifecycle purpose); the state
    // line carries the verdict's own facts.
    state.running = up;
    state.health = health;
    Ok(StatusReport { status, state })
}

fn stale_report(runner: &dyn OsServiceRunner, spec: &ServiceSpec, detail: String) -> StatusReport {
    StatusReport {
        status: ServiceStatus::StaleRegistration,
        state: status_line(runner, spec, Some(detail), false),
    }
}

/// Why a reconciled lifecycle verb refused, typed so the process exit
/// code and the `--json` status word follow the documented table instead
/// of a string match. `ManagerUnreachable` is deliberately its own
/// class: an unanswered manager is an answer about the *machine*, and
/// the verbs refuse rather than invent a service state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    /// No OS service runner on this machine at all.
    NoManager,
    /// A runner is installed but did not answer about the unit; nothing
    /// is assumed about the service's state.
    ManagerUnreachable(String),
    /// Nothing is registered at this target.
    NotInstalled(String),
    /// The record and the machine disagree; the message names the repair.
    StaleRegistration(String),
    /// The manager refused the verb's step (stop/start/registration).
    Refused(String),
    /// Validation, filesystem, or lock failure — nothing was assumed.
    Failed(String),
}

impl LifecycleError {
    /// The actionable message — paths and the manager's own words, never
    /// a secret value.
    pub fn message(&self) -> &str {
        match self {
            LifecycleError::NoManager => {
                "this machine has no OS service manager hearthr can drive (systemd user, \
                 launchd, or Task Scheduler); nothing about the service's state is answered \
                 from here — least of all \"stopped\" — and where no manager exists the app \
                 keeps its own child supervision"
            }
            LifecycleError::ManagerUnreachable(msg)
            | LifecycleError::NotInstalled(msg)
            | LifecycleError::StaleRegistration(msg)
            | LifecycleError::Refused(msg)
            | LifecycleError::Failed(msg) => msg,
        }
    }
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LifecycleError {}

/// Restart the installed service without ever doubling it. The
/// stop-then-swallow-then-start shape is exactly what this forbids: a
/// manager that refuses the stop must not be answered with a start,
/// because whatever the refusal protected is still running and a start
/// would stack a second instance beside it. So the law is:
///
/// - the manager's full [`view`](OsServiceRunner::view) is asked first,
///   and one that **did not answer** refuses the verb (an unanswered
///   unit may still be running; starting beside it is the duplicate);
/// - a unit the manager says is **up** must be attested down before
///   anything starts: a refused stop — strict or swallowed by a lenient
///   step that still left the unit up — ends the verb before any start
///   command;
/// - a unit answered **down** or **unknown** starts once, plainly: a
///   manager that cannot host a live unit cannot be duplicated;
/// - the artifact must be on disk: restarting into a registration the
///   OS never sees would launch a process nothing supervises.
pub fn restart(spec: &ServiceSpec) -> Result<ServiceState, LifecycleError> {
    let runner = crate::runner::runner().ok_or(LifecycleError::NoManager)?;
    let _gate = lifecycle_gate();
    let _lock = ServiceLock::acquire(&spec.data_dir).map_err(LifecycleError::Failed)?;
    let mut exec = crate::io::exec;
    let detail = restart_with(&*runner, spec, &mut exec)?;
    Ok(status_line(&*runner, spec, detail, true))
}

pub(crate) fn restart_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    on: &mut Run<'_>,
) -> Result<Option<String>, LifecycleError> {
    validate::validate_spec(spec).map_err(LifecycleError::Failed)?;
    if !runner.installed(spec) {
        return Err(LifecycleError::StaleRegistration(format!(
            "the manager's artifact for this service is not on disk — a restart here \
             could start a process nothing supervises; repair the registration first \
             (see `hearthr status --data-dir {}` for the drift and its repair)",
            spec.data_dir.display()
        )));
    }
    let view = runner.view(spec);
    if view == ManagerView::Unreachable {
        return Err(LifecycleError::ManagerUnreachable(format!(
            "the {} manager did not answer about {}: restarting into an unanswered state \
             could stack a second instance beside a unit that may still be running — \
             nothing was started",
            runner.name(),
            unit_name(runner, spec)
        )));
    }
    rotate_logs(spec).map_err(LifecycleError::Failed)?;
    if view == ManagerView::Up {
        // Up: it must be attested down before anything starts. A strict
        // refusal ends here; a tolerated step that still left the unit
        // up ends right after it. Either way the start never ran.
        let detail = run_all(&runner.stop_cmds(spec), on).map_err(|err| {
            LifecycleError::Refused(format!(
                "{err}; the restart stopped at the stop request — no start was attempted \
                 and no second instance exists"
            ))
        })?;
        if runner.running(spec) {
            return Err(LifecycleError::Refused(format!(
                "the manager answered the stop sequence but still reports {} running: the \
                 restart ended before any start — no second instance was launched (the \
                 stop refusal above is the cause to resolve)",
                unit_name(runner, spec)
            )));
        }
        run_all(&runner.start_cmds(spec), on)
            .map(|start_detail| start_detail.or(detail))
            .map_err(|err| {
                LifecycleError::Refused(format!(
                    "{err}; the start was refused — the service was left as the stop \
                     left it, and nothing was duplicated"
                ))
            })
    } else {
        // Down or Unknown: the manager cannot be hosting a live unit,
        // so a single start duplicates nothing.
        run_all(&runner.start_cmds(spec), on).map_err(|err| {
            LifecycleError::Refused(format!(
                "{err}; the start was refused — the service is unchanged"
            ))
        })
    }
}

/// Re-register the persisted service with the manager from the record
/// and artifacts already on disk — the repair half of reconciliation for
/// a registration the manager forgot (a scheduler that lost the task, a
/// daemon that never got the reload). It cannot invent the launch
/// environment (secrets are never stored in the record), so when the
/// artifact files themselves are gone it refuses and points at
/// [`install`], the only verb that carries the env pairs.
pub fn register(spec: &ServiceSpec) -> Result<ServiceState, LifecycleError> {
    let runner = crate::runner::runner().ok_or(LifecycleError::NoManager)?;
    let _gate = lifecycle_gate();
    let _lock = ServiceLock::acquire(&spec.data_dir).map_err(LifecycleError::Failed)?;
    let mut exec = crate::io::exec;
    let detail = register_with(&*runner, spec, &mut exec)?;
    Ok(status_line(&*runner, spec, detail, true))
}

pub(crate) fn register_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    run: &mut Run<'_>,
) -> Result<Option<String>, LifecycleError> {
    validate::validate_spec(spec).map_err(LifecycleError::Failed)?;
    crate::lock::prune_leftovers(&spec.data_dir);
    if !runner.installed(spec) {
        return Err(LifecycleError::StaleRegistration(format!(
            "the manager's artifact files are gone; re-registering re-asks the manager \
             about what is on disk, and nothing is — run `hearthr install --data-dir {} …` \
             with the env pairs to render them again",
            spec.data_dir.display()
        )));
    }
    run_all(&runner.install_cmds(spec), run).map_err(|err| {
        LifecycleError::Refused(format!(
            "{err}; the manager refused the repair registration"
        ))
    })
}

/// Rotate the active service log file if `spec.log_rotation` is configured
/// and the file has reached `max_bytes` — the size-gated hygiene pass the
/// install runs; see [`rotate_logs_now`] for the deliberate operator verb.
pub fn rotate_logs(spec: &ServiceSpec) -> Result<bool, String> {
    let Some(rotation) = &spec.log_rotation else {
        return Ok(false);
    };
    let log_file = active_log_file(spec)?;
    crate::log_rotation::rotate_log(&log_file, rotation)
}

/// Rotate the active service log file **now**, whatever its size, when
/// `spec.log_rotation` is configured and the active file holds something:
/// the rotation an operator asks for is rotation asked. Answers `Ok(false)`
/// only when there is nothing to rotate (no policy, a disabled policy, a
/// missing or empty active file).
///
/// A live writer coordinates at write time: the launcher's
/// [`RotatingWriter`](crate::RotatingWriter) re-stats the active path before
/// every write, so the app's next record lands in the fresh active file and
/// nothing keeps writing invisibly into the archive just renamed away.
pub fn rotate_logs_now(spec: &ServiceSpec) -> Result<bool, String> {
    let Some(rotation) = &spec.log_rotation else {
        return Ok(false);
    };
    let log_file = active_log_file(spec)?;
    crate::log_rotation::rotate_log_now(&log_file, rotation)
}

/// Resolve the active log path and make sure its directory exists.
fn active_log_file(spec: &ServiceSpec) -> Result<std::path::PathBuf, String> {
    let log_file = spec.log_path();
    if let Some(parent) = log_file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("creating {}: {err}", parent.display()))?;
        }
    }
    Ok(log_file)
}

/// Read up to the last `tail_lines` lines from the service's log files.
pub fn read_logs(spec: &ServiceSpec, tail_lines: usize) -> Result<Vec<String>, String> {
    let max_files = spec
        .log_rotation
        .as_ref()
        .map_or(0, |rotation| rotation.max_files);
    crate::log_rotation::read_log_tail(&spec.log_path(), max_files, tail_lines)
}

/// Invoke `spec.env_provider_cmd` (when set) and return resolved pairs
/// inside [`ResolvedEnv`], whose `Debug` representation redacts all values.
pub fn resolve_provider_env(
    spec: &ServiceSpec,
) -> Result<crate::env_provider::ResolvedEnv, String> {
    match spec.env_provider_cmd.as_ref() {
        Some(cmd) => crate::env_provider::fetch_env_pairs(cmd),
        None => Ok(crate::env_provider::ResolvedEnv::from_pairs(Vec::new())),
    }
}

/// Invoke `spec.env_provider_cmd` (when set) and return only redacted
/// `(key, "<redacted>")` pairs without exposing or logging secret values.
pub fn redacted_provider_env(
    spec: &ServiceSpec,
) -> Result<Vec<crate::env_provider::RedactedEnvPair>, String> {
    resolve_provider_env(spec).map(|resolved| resolved.redacted())
}

/// Spawn the service binary directly with `base_env` merged with any
/// `env_provider_cmd` leases strictly in memory, returning the child handle
/// and redacted summaries of the injected keys.
pub fn spawn_with_provider(
    spec: &ServiceSpec,
    base_env: &[(String, String)],
) -> Result<
    (
        std::process::Child,
        Vec<crate::env_provider::RedactedEnvPair>,
    ),
    String,
> {
    let exec_words = if cfg!(windows) {
        spec.windows_exec()
    } else {
        spec.unix_exec()
    };
    let args = exec_words.get(1..).unwrap_or(&[]);
    crate::env_provider::spawn_with_env_provider(
        &spec.binary,
        args,
        base_env,
        spec.env_provider_cmd.as_ref(),
    )
}

/// Launch the service's app with a fresh provider lease, in memory: run
/// `spec.env_provider_cmd`, then start the app's argv with the resolved
/// values layered over the inherited environment. This is what an
/// installed artifact drives on every start (`hearthr run --data-dir
/// <dir>` answers exactly this verb), and what a library caller whose
/// own binary is the launcher calls.
///
/// The static launch environment is inherited (each OS manager injects
/// it at the start of the launcher); the provider's pairs ride as
/// in-memory `env` entries on the app only — never into argv, a file, or
/// the launcher's own output. On Windows the spec's drop filter applies
/// to them exactly as it does to the static pairs.
///
/// When `log_rotation` is configured the app's output rides the writer
/// instead of the manager's blind redirect: the launcher spawns the app with
/// both output streams piped, pumps every line through the service's
/// [`RotatingWriter`](crate::RotatingWriter) — so a sustained stream rotates
/// at the threshold while the app keeps running — and forwards the
/// manager's stop signals to the app for the whole ride. Without a rotation
/// policy the posture is exactly what it always was.
///
/// On unix the launcher process becomes the app through `exec` (no rotation
/// configured): the OS
/// manager's pid, its signals, and its tracking all see the app itself,
/// byte for byte as with a direct launch. There is no exec on Windows,
/// so the app is waited on as a child and its exit code answered (the
/// unix answer is always the `Err` of a launch that never happened —
/// a successful exec does not return).
pub fn launch_service(spec: &ServiceSpec) -> Result<i32, String> {
    validate::validate_spec(spec)?;
    let leased = match spec.env_provider_cmd.as_ref() {
        Some(cmd) => crate::env_provider::fetch_env_pairs(cmd)?,
        None => crate::env_provider::ResolvedEnv::from_pairs(Vec::new()),
    };

    let mut exec_words = if cfg!(windows) {
        spec.windows_exec()
    } else {
        spec.unix_exec()
    };
    let args = exec_words.split_off(1);
    let mut command = std::process::Command::new(&spec.binary);
    command.args(&args);
    for (key, value) in leased.pairs() {
        if cfg!(windows) && spec.windows_env_drop.iter().any(|drop| drop == key) {
            continue;
        }
        command.env(key, value);
    }

    if spec.log_rotation.is_some() {
        return crate::log_pump::spawn_and_log(spec, command);
    }
    launch_process(command, &spec.binary)
}

#[cfg(unix)]
fn launch_process(mut command: std::process::Command, binary: &Path) -> Result<i32, String> {
    use std::os::unix::process::CommandExt as _;
    // `exec` returns only on failure: on success the app IS this
    // process — the pid the manager tracks and the signal it sends.
    let err = command.exec();
    Err(format!("launching {}: {err}", binary.display()))
}

#[cfg(not(unix))]
fn launch_process(mut command: std::process::Command, binary: &Path) -> Result<i32, String> {
    // No exec verb on this platform: stand as the app's parent and
    // reflect its exit code, so the scheduler's own failure policy sees
    // what the service actually did.
    let status = command
        .spawn()
        .map_err(|err| format!("launching {}: {err}", binary.display()))?
        .wait()
        .map_err(|err| format!("waiting for {}: {err}", binary.display()))?;
    Ok(status.code().unwrap_or(1))
}

/// The launch environment changed (a rotated bearer, an added secret):
/// re-render the files and — only when the service is actually up and the
/// caller allows the bounce — restart it, so a change lands within one
/// restart exactly as replacing a supervised child would. A service the
/// user left stopped must not start itself because a value changed; its
/// files are refreshed either way, so its next start takes the new state.
///
/// One pass at a time: the gate and the cross-process lock cover the
/// installed check and the write together, so a deferred sync can never
/// recreate files an uninstall just took away (see [`lifecycle_gate`]),
/// and a refused bounce rolls the files back so the running service
/// keeps the environment it is actually running on.
pub fn sync_launch_env(
    spec: &ServiceSpec,
    env: &[(String, String)],
    restart: bool,
) -> Result<(), String> {
    let Some(runner) = crate::runner::runner() else {
        return Ok(());
    };
    let _gate = lifecycle_gate();
    let _lock = ServiceLock::acquire(&spec.data_dir)?;
    if !runner.installed(spec) {
        return Ok(()); // silent no-op: nothing is installed to sync
    }
    let mut exec = crate::io::exec;
    let up = restart && runner.running(spec);
    sync_with(&*runner, spec, env, up, &mut exec)
}

/// The same pass with the runner and executor injected: the gate, the
/// installed check, and the bounce sit behind this seam so the
/// uninstall/sync ordering is testable without an OS.
#[cfg(test)]
pub(crate) fn sync_checked_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    env: &[(String, String)],
    restart: bool,
    run: &mut Run<'_>,
) -> Result<(), String> {
    let _gate = lifecycle_gate();
    if !runner.installed(spec) {
        return Ok(());
    }
    let up = restart && runner.running(spec);
    sync_with(runner, spec, env, up, run)
}

// --- The injectable cores (test law without an OS to mutate) -------------------

/// The environment variable naming the per-user launcher binary when a
/// caller wants to pin one (a library install pointing at a stable copy
/// of a launcher-capable executable). Absent it, the installing
/// executable stands in — see [`resolve_launcher`].
pub const LAUNCHER_ENV_VAR: &str = "HEARTHR_LAUNCHER";

/// Resolve the per-user launcher for a fresh install: the pinned
/// [`LAUNCHER_ENV_VAR`] when set, else the current executable — unless
/// this process runs from a cargo context, where the exe is a build
/// directory a rebuild empties, which is exactly the moving target no
/// service artifact may name. `None` answers "caller must name one".
pub fn resolve_launcher() -> Option<PathBuf> {
    if let Some(pinned) = std::env::var_os(LAUNCHER_ENV_VAR) {
        if !pinned.is_empty() {
            return Some(PathBuf::from(pinned));
        }
    }

    if std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
        return None;
    }
    std::env::current_exe().ok()
}

/// The law every mutating pass obeys **before** a single write: the
/// shared validation (ids, paths, ownership, env grammar, control
/// characters), the launcher availability a configured provider depends
/// on, and the adapter's own quoting preflight. A refusal here means the
/// previous state — whatever it was — is still complete, because nothing
/// of the new one has landed.
fn preflight(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    env: &[(String, String)],
) -> Result<(), String> {
    validate::validate_spec(spec)?;
    validate::validate_env(env)?;
    if spec.env_provider_cmd.is_some() {
        require_launcher(spec)?;
    }
    // Why the hook sits here and not around the writes: rendering is
    // pure, so the adapter can hand its verdict before the first
    // artifact exists — the refusal lands before anything is registered.
    runner.validate(spec, env).map(Err).unwrap_or(Ok(()))
}

/// A configured provider fetches its credential on every service start
/// through the launcher binary; an install that cannot name one would
/// register a unit whose credential never arrives. The refusal says
/// exactly what to hand it.
fn require_launcher(spec: &ServiceSpec) -> Result<(), String> {
    let launcher = spec.launcher.as_ref().ok_or_else(|| {
        format!(
            "an env provider fetches the launch credential on every start, so the \
             service needs a stable per-user launcher binary: set the {LAUNCHER_ENV_VAR} \
             environment variable (or the spec's launcher field) to an executable that \
             answers `run --data-dir <dir>` — the hearthr CLI does — and install again"
        )
    })?;
    if !launcher.is_absolute() {
        return Err(format!(
            "the service launcher must be an absolute path the OS manager can resolve: {launcher:?}"
        ));
    }

    if !launcher.is_file() {
        return Err(format!(
            "the service launcher does not exist yet: {} — put the launcher there \
             (a stable per-user copy of the hearthr CLI or an app binary embedding \
             hearthr::launch_service) and install again",
            launcher.display()
        ));
    }
    Ok(())
}

pub(crate) fn install_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    env: &[(String, String)],
    run: &mut Run<'_>,
) -> Result<(), String> {
    preflight(runner, spec, env)?;
    crate::lock::prune_leftovers(&spec.data_dir);
    let files = runner.install_files(spec, env);
    let prior = Prior::capture(spec, &files);
    if let Err(err) = write_install_files(spec, env, &files) {
        return Err(prior.rollback(
            &format!("{err}; the install could not write its files"),
            spec,
        ));
    }

    if let Err(err) = rotate_logs(spec) {
        return Err(prior.rollback(&format!("{err}; the install stopped at log rotation"), spec));
    }

    if let Err(err) = run_all(&runner.install_cmds(spec), run) {
        return Err(prior.rollback(
            &format!("{err}; the manager refused the registration"),
            spec,
        ));
    }
    Ok(())
}

/// The writes an install or sync owes, in order: the 0600 launch
/// environment, the spec record, the adapter's artifacts. Each one
/// lands atomically.
fn write_install_files(
    spec: &ServiceSpec,
    env: &[(String, String)],
    files: &[crate::spec::ServiceFile],
) -> Result<(), String> {
    write_secret_file(&spec.env_file, &env_to_text(env))?;
    write_spec(spec)?;
    for file in files {
        write_file(file)?;
    }
    Ok(())
}

/// What the install is replacing, remembered so a refusal can undo
/// itself: for every file the pass overwrites, its previous bytes (or
/// that it did not exist), with the secrecy the writer owes it.
struct Prior {
    entries: Vec<(PathBuf, Option<String>, bool)>,
}

impl Prior {
    fn capture(spec: &ServiceSpec, files: &[crate::spec::ServiceFile]) -> Prior {
        let mut entries = vec![
            read_prior(&spec.env_file, true),
            read_prior(&spec_file(spec), true),
        ];
        entries.extend(files.iter().map(|f| read_prior(&f.path, f.secret)));
        Prior { entries }
    }

    /// Put every captured file back the way it was (atomically, again).
    /// On success the answer is the caller's repair sentence: the
    /// previous install restored, or the fresh install left clean.
    fn rollback(&self, cause: &str, spec: &ServiceSpec) -> String {
        let had_previous = self.entries.iter().any(|(_, prev, _)| prev.is_some());
        let restore_err = self
            .entries
            .iter()
            .try_fold((), |(), (path, prev, secret)| match prev {
                Some(text) if *secret => write_secret_file(path, text),
                Some(text) => write_file(&crate::spec::ServiceFile {
                    path: path.clone(),
                    contents: text.clone(),
                    secret: false,
                }),
                None => remove_quiet(path),
            });
        match restore_err {
            Ok(()) if had_previous => format!(
                "{cause}; the previous install was restored intact — it keeps running \
                 as it was, retry the install when the cause is gone"
            ),
            Ok(()) => format!(
                "{cause}; nothing of this refused install was kept — fix the cause \
                 (see above) and install again"
            ),
            Err(err) => format!(
                "{cause}; and the previous files could not be restored ({err}) — repair: \
                 run `hearthr uninstall --data-dir {}` (it erases credentials even when \
                 the manager refuses), then install again",
                spec.data_dir.display()
            ),
        }
    }
}

fn read_prior(path: &Path, secret: bool) -> (PathBuf, Option<String>, bool) {
    let prev = std::fs::read_to_string(path).ok();
    (path.to_path_buf(), prev, secret)
}

pub(crate) fn uninstall_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    run: &mut Run<'_>,
) -> Result<(), String> {
    // The cleanup paths and the unregister commands both derive from the
    // spec, so the shared validation guards them before anything runs.
    validate::validate_spec(spec)?;
    crate::lock::prune_leftovers(&spec.data_dir);
    // The cleanup law: the launch environment is erased even when the OS
    // refuses to unregister (a dead manager, a task locked by the
    // scheduler) — a secret never outlives its uninstall. A service the
    // OS never registered answers its own "not found" to the lenient
    // first unregister step — the clean slate it asked for; a genuine
    // refusal is kept and reported after the cleanup.
    let cmd_err = run_all(&runner.uninstall_cmds(spec), run).err();
    let mut file_err: Option<String> = None;
    for path in runner.uninstall_files(spec) {
        if let Err(e) = remove_quiet(&path) {
            file_err.get_or_insert(e);
        }
    }

    for path in [spec.env_file.clone(), spec_file(spec)] {
        if let Err(e) = remove_quiet(&path) {
            file_err.get_or_insert(e);
        }
    }
    let record = retry_file(spec);
    if cmd_err.is_none() {
        if let Err(e) = remove_quiet(&record) {
            file_err.get_or_insert(e);
        }
    }
    // Prefer the file error: a leftover secret is the worse half of a
    // half-finished uninstall. A refusal keeps the retry alive on disk:
    // the record carries the spec (which holds no secret — the launch
    // environment is erased above), so any later process holding only
    // the data dir can rehydrate and finish the uninstall cleanly.
    match (file_err, cmd_err) {
        (Some(err), None) => Err(err),
        (Some(file_err), Some(cmd_err)) => {
            let note = keep_retry_record(spec, &record);
            Err(format!(
                "{file_err}; the manager also refused: {cmd_err}{note}"
            ))
        }
        (None, Some(cmd_err)) => {
            let note = keep_retry_record(spec, &record);
            Err(format!(
                "{cmd_err}; every trace of the launch environment is erased and a \
                 non-secret retry record is kept{note} — retry the uninstall"
            ))
        }
        (None, None) => Ok(()),
    }
}

/// Write (or refresh) the retry record; the note both refusal messages
/// carry. A record that cannot be written is said out loud — a retry
/// the next process cannot see is no retry path.
fn keep_retry_record(spec: &ServiceSpec, record: &Path) -> String {
    match write_retry_record(spec) {
        Ok(()) => format!(" at {}", record.display()),
        Err(err) => format!(" (and the retry record itself failed to land: {err})"),
    }
}

fn write_retry_record(spec: &ServiceSpec) -> Result<(), String> {
    let json = serde_json::to_string_pretty(spec).map_err(|e| format!("serializing spec: {e}"))?;
    // 0600 like every file in the service root: the record is non-secret
    // by construction, but the root's privacy law has no exceptions.
    write_secret_file(&retry_file(spec), &(json + "\n"))
}

pub(crate) fn set_running_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    on: bool,
    run: &mut Run<'_>,
) -> Result<Option<String>, String> {
    validate::validate_spec(spec)?;
    if on {
        rotate_logs(spec)?;
    }
    let cmds = if on {
        runner.start_cmds(spec)
    } else {
        runner.stop_cmds(spec)
    };
    let detail = run_all(&cmds, run)?;
    if !on && runner.running(spec) {
        // A stop the manager's own sequence swallowed (its steps are
        // lenient where "was not running" is a clean slate) is only a
        // clean slate if the unit is actually down afterwards — a live
        // unit behind tolerated steps is a refusal, heard now and never
        // filed as a stop that happened.
        return Err(
            "the stop sequence completed but the manager still reports the unit \
             running: the stop was refused, not performed — resolve the refusal and \
             stop again"
                .to_string(),
        );
    }
    Ok(detail)
}

pub(crate) fn sync_with(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    env: &[(String, String)],
    restart: bool,
    run: &mut Run<'_>,
) -> Result<(), String> {
    preflight(runner, spec, env)?;
    crate::lock::prune_leftovers(&spec.data_dir);
    let files = runner.install_files(spec, env);
    let prior = Prior::capture(spec, &files);
    if let Err(err) = write_install_files(spec, env, &files) {
        return Err(prior.rollback(&format!("{err}; the sync could not write its files"), spec));
    }

    if restart {
        if let Err(err) = rotate_logs(spec).and_then(|_| {
            run_all(&runner.restart_cmds(spec), run)?;
            Ok(())
        }) {
            return Err(prior.rollback(
                &format!("{err}; the service could not be bounced onto the new environment"),
                spec,
            ));
        }
    }
    Ok(())
}

fn unit_name(runner: &dyn OsServiceRunner, spec: &ServiceSpec) -> String {
    match runner.name() {
        "systemd-user" => spec.id.systemd.clone(),
        "launchd" => spec.id.launchd.clone(),
        _ => spec.id.windows.clone(),
    }
}

fn status_line(
    runner: &dyn OsServiceRunner,
    spec: &ServiceSpec,
    detail: Option<String>,
    with_health: bool,
) -> ServiceState {
    let unit = unit_name(runner, spec);
    let is_installed = runner.installed(spec);
    let is_up = is_installed && runner.running(spec);
    let health = match (is_up && with_health, spec.healthcheck.as_ref()) {
        (true, Some(healthcheck)) => Some(crate::healthcheck::check_health_once(healthcheck)),
        _ => None,
    };
    ServiceState {
        kind: runner.name().to_string(),
        unit,
        installed: is_installed,
        running: is_up,
        detail,
        health,
    }
}

/// The one-pass-at-a-time law: without the gate a deferred sync could
/// recreate files an uninstall had just taken away, and a concurrent
/// install could race a bounce. Every mutating lifecycle verb takes it,
/// and each one takes the cross-process lock beside it — threads share
/// this gate, separate processes share the lock file (see
/// [`crate::lock`]).
fn lifecycle_gate() -> parking_lot::MutexGuard<'static, ()> {
    static GATE: parking_lot::Mutex<()> = parking_lot::const_mutex(());
    GATE.lock()
}

// --- The spec file on disk ------------------------------------------------------

/// The spec file's name beside the env file: a re-render needs the full
/// spec (binary, args, env drop list) without parsing the OS's own unit
/// syntax back out.
const SPEC_FILE_NAME: &str = "hearthr-service.json";

/// The retry record's name: left behind when the manager refused to
/// unregister, so a later process holding only the data dir can
/// rehydrate the spec and finish the uninstall. It carries the spec and
/// nothing else — the launch environment is erased in the same pass.
const RETRY_FILE_NAME: &str = "hearthr-retry-uninstall.json";

pub(crate) fn spec_file(spec: &ServiceSpec) -> std::path::PathBuf {
    spec.data_dir.join(SPEC_FILE_NAME)
}

pub(crate) fn retry_file(spec: &ServiceSpec) -> std::path::PathBuf {
    spec.data_dir.join(RETRY_FILE_NAME)
}

/// Record what the install ran with, so a later process (a daemon
/// instance, a repair pass) can re-render the artifacts without the
/// caller holding the original spec. The record is written atomically
/// and stays owner-private like everything else in the service root.
pub(crate) fn write_spec(spec: &ServiceSpec) -> Result<(), String> {
    let json = serde_json::to_string_pretty(spec).map_err(|e| format!("serializing spec: {e}"))?;
    write_secret_file(&spec_file(spec), &(json + "\n"))
}

/// The spec of the live install, typed for the three answers a reload
/// can give: *missing* (nothing was ever installed here, or the last
/// uninstall finished), *unreadable* (the file is there, the OS refuses
/// it), *corrupt* (bytes are there, a spec is not). When the primary
/// spec file is missing, the retry record a refused unregister left
/// behind answers instead — it carries the same spec, so the retry
/// needs only the data dir. Reads the JSON the install wrote — never
/// the unit file, which is the OS's format to parse.
pub fn load_spec(data_dir: &Path) -> Result<ServiceSpec, SpecFileError> {
    let path = data_dir.join(SPEC_FILE_NAME);
    let (text, read_from) = match std::fs::read_to_string(&path) {
        Ok(text) => (text, path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let record = data_dir.join(RETRY_FILE_NAME);
            return match std::fs::read_to_string(&record) {
                Ok(text) => parse_spec(text, record),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Err(SpecFileError::Missing { path })
                }
                Err(err) => Err(SpecFileError::Unreadable {
                    path: record,
                    reason: err.to_string(),
                }),
            };
        }
        Err(err) => {
            return Err(SpecFileError::Unreadable {
                path,
                reason: err.to_string(),
            })
        }
    };
    parse_spec(text, read_from)
}

fn parse_spec(text: String, path: PathBuf) -> Result<ServiceSpec, SpecFileError> {
    serde_json::from_str(&text).map_err(|err| SpecFileError::Corrupt {
        path,
        reason: err.to_string(),
    })
}

/// The spec of the live install, when the artifacts are on disk — the
/// yes/no projection of [`load_spec`] for callers that do not branch on
/// why a reload failed.
pub fn read_spec(data_dir: &Path) -> Option<ServiceSpec> {
    load_spec(data_dir).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::UnitId;
    use crate::tempfile;
    use parking_lot::Mutex;
    use std::path::PathBuf;

    pub(crate) fn spec(home: &Path) -> ServiceSpec {
        ServiceSpec {
            id: UnitId {
                systemd: "mydoor.service".into(),
                launchd: "com.example.mydoor".into(),
                windows: "My Door".into(),
            },
            display_name: "My door".into(),
            binary: home.join("bin/mydoor"),
            args: vec!["--http".into(), "9".into()],
            unix_args: vec![],
            windows_args: vec![],
            windows_env_drop: vec![],
            env_file: home.join("data/launch.env"),
            data_dir: home.join("data"),
            healthcheck: None,
            log_rotation: None,
            env_provider_cmd: None,
            launcher: None,
        }
    }

    struct Recorder {
        cmds: Mutex<Vec<String>>,
        fail_for: Option<String>,
    }

    impl Recorder {
        fn new() -> Self {
            Self {
                cmds: Mutex::new(Vec::new()),
                fail_for: None,
            }
        }

        fn failing(verb: &str) -> Self {
            Self {
                cmds: Mutex::new(Vec::new()),
                fail_for: Some(verb.into()),
            }
        }

        fn run<'a>(&'a self) -> impl FnMut(&Command) -> Result<String, String> + 'a {
            move |cmd| {
                self.cmds.lock().push(cmd.display());
                match &self.fail_for {
                    Some(verb) if cmd.args.iter().any(|a| a == verb) => {
                        Err(format!("{verb} refused"))
                    }
                    _ => Ok("fine".into()),
                }
            }
        }

        fn seen(&self) -> Vec<String> {
            self.cmds.lock().clone()
        }
    }

    struct FakeRunner;
    impl OsServiceRunner for FakeRunner {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn installed(&self, spec: &ServiceSpec) -> bool {
            spec.data_dir.join("fake.unit").is_file()
        }

        fn install_files(
            &self,
            spec: &ServiceSpec,
            _env: &[(String, String)],
        ) -> Vec<crate::spec::ServiceFile> {
            vec![crate::spec::ServiceFile {
                path: spec.data_dir.join("fake.unit"),
                contents: "[unit]".into(),
                secret: false,
            }]
        }

        fn install_cmds(&self, _spec: &ServiceSpec) -> Vec<Command> {
            vec![Command::new("fakectl", vec!["enable".into()])]
        }

        fn uninstall_cmds(&self, _spec: &ServiceSpec) -> Vec<Command> {
            vec![Command::lenient("fakectl", vec!["disable".into()])]
        }

        fn uninstall_files(&self, spec: &ServiceSpec) -> Vec<PathBuf> {
            vec![spec.data_dir.join("fake.unit")]
        }

        fn start_cmds(&self, _spec: &ServiceSpec) -> Vec<Command> {
            vec![Command::new("fakectl", vec!["start".into()])]
        }

        fn stop_cmds(&self, _spec: &ServiceSpec) -> Vec<Command> {
            vec![Command::new("fakectl", vec!["stop".into()])]
        }

        fn restart_cmds(&self, _spec: &ServiceSpec) -> Vec<Command> {
            vec![Command::new("fakectl", vec!["restart".into()])]
        }

        fn running(&self, _spec: &ServiceSpec) -> bool {
            false
        }
    }

    /// The same fake, unregistering strictly: the shape systemd's
    /// `disable --now` and schtasks' `/Delete /F` have, where a refusal
    /// is a real error and not the clean slate a lenient step answers.
    struct StrictUninstallRunner;
    impl OsServiceRunner for StrictUninstallRunner {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn installed(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.installed(spec)
        }

        fn install_files(
            &self,
            spec: &ServiceSpec,
            env: &[(String, String)],
        ) -> Vec<crate::spec::ServiceFile> {
            FakeRunner.install_files(spec, env)
        }

        fn install_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.install_cmds(spec)
        }

        fn uninstall_cmds(&self, _spec: &ServiceSpec) -> Vec<Command> {
            vec![Command::new("fakectl", vec!["disable".into()])]
        }

        fn uninstall_files(&self, spec: &ServiceSpec) -> Vec<PathBuf> {
            FakeRunner.uninstall_files(spec)
        }

        fn start_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.start_cmds(spec)
        }

        fn stop_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.stop_cmds(spec)
        }

        fn restart_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.restart_cmds(spec)
        }

        fn running(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.running(spec)
        }
    }

    /// The same fake with a refusing preflight — the shape Windows'
    /// wrapper grammar has, where an exec word the interpreter cannot
    /// carry is refused instead of registered.
    struct RefusingRunner;
    impl OsServiceRunner for RefusingRunner {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn installed(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.installed(spec)
        }

        fn install_files(
            &self,
            spec: &ServiceSpec,
            env: &[(String, String)],
        ) -> Vec<crate::spec::ServiceFile> {
            FakeRunner.install_files(spec, env)
        }

        fn validate(&self, _spec: &ServiceSpec, _env: &[(String, String)]) -> Option<String> {
            Some("the word carries a percent".into())
        }

        fn install_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.install_cmds(spec)
        }

        fn uninstall_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.uninstall_cmds(spec)
        }

        fn uninstall_files(&self, spec: &ServiceSpec) -> Vec<PathBuf> {
            FakeRunner.uninstall_files(spec)
        }

        fn start_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.start_cmds(spec)
        }

        fn stop_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.stop_cmds(spec)
        }

        fn restart_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.restart_cmds(spec)
        }

        fn running(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.running(spec)
        }
    }

    #[test]
    fn install_writes_three_files_and_asks_the_os_once() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "s3cr3t".into())],
            &mut rec.run(),
        )
        .unwrap();
        // env file: 0600 grammar with the pair, quoted.
        let env_text = std::fs::read_to_string(&spec.env_file).unwrap();
        assert!(env_text.contains("TOKEN=\"s3cr3t\""), "{env_text}");
        // spec file: the round-trip record.
        let back = read_spec(&spec.data_dir).unwrap();
        assert_eq!(back, spec);
        // unit artifact.
        assert!(spec.data_dir.join("fake.unit").is_file());
        assert_eq!(rec.seen(), vec!["fakectl enable"]);
    }

    #[test]
    fn a_refused_preflight_fails_the_install_before_anything_lands() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        let err = install_with(&RefusingRunner, &spec, &[], &mut rec.run()).unwrap_err();
        assert!(err.contains("percent"), "{err}");
        assert!(rec.seen().is_empty(), "the OS is never asked");
        assert!(
            !spec.data_dir.join("fake.unit").is_file(),
            "the adapter's artifact is never written"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_launch_env_file_is_owner_only_after_install() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "x".into())],
            &mut rec.run(),
        )
        .unwrap();
        let mode = std::fs::metadata(&spec.env_file)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "secrecy is enforced, not documented");
    }

    #[test]
    fn a_refused_enable_fails_the_install_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::failing("enable");
        let err = install_with(&FakeRunner, &spec, &[], &mut rec.run()).unwrap_err();
        assert!(err.contains("fakectl enable"), "{err}");
    }

    #[test]
    fn a_refused_reinstall_restores_the_previous_launch_env() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "alpha".into())],
            &mut rec.run(),
        )
        .unwrap();
        let angry = Recorder::failing("enable");
        let err = install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "beta".into())],
            &mut angry.run(),
        )
        .unwrap_err();
        assert!(err.contains("restored intact"), "{err}");
        let env_text = std::fs::read_to_string(&spec.env_file).unwrap();
        assert!(env_text.contains("TOKEN=\"alpha\""), "{env_text}");
        assert!(!env_text.contains("beta"), "{env_text}");
        assert!(spec.data_dir.join("fake.unit").is_file());
        assert_eq!(read_spec(&spec.data_dir).unwrap(), spec);
    }

    #[test]
    fn a_refused_fresh_install_keeps_no_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let angry = Recorder::failing("enable");
        let err = install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "s3cr3t".into())],
            &mut angry.run(),
        )
        .unwrap_err();
        assert!(err.contains("nothing of this refused install"), "{err}");
        assert!(!spec.env_file.exists(), "a refused install left the secret");
        assert!(!spec_file(&spec).exists());
        assert!(!spec.data_dir.join("fake.unit").exists());
    }

    #[test]
    fn validation_refuses_a_forged_env_line_before_any_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        let err = install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "x\nFORGED=installed-by-injection".into())],
            &mut rec.run(),
        )
        .unwrap_err();
        assert!(err.contains("control character"), "{err}");
        assert!(!spec.env_file.exists(), "the refusal wrote the env file");
        assert!(rec.seen().is_empty(), "the OS was asked anyway");
    }

    #[test]
    fn a_refused_bounce_restores_the_environment_the_service_runs_on() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "alpha".into())],
            &mut rec.run(),
        )
        .unwrap();
        let angry = Recorder::failing("restart");
        let err = sync_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "beta".into())],
            true,
            &mut angry.run(),
        )
        .unwrap_err();
        assert!(err.contains("restored intact"), "{err}");
        let env_text = std::fs::read_to_string(&spec.env_file).unwrap();
        assert!(env_text.contains("TOKEN=\"alpha\""), "{env_text}");
        assert!(!env_text.contains("beta"), "{env_text}");
    }

    #[test]
    fn a_refused_unregister_leaves_a_non_secret_retry_record() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "s3cr3t".into())],
            &mut rec.run(),
        )
        .unwrap();
        let angry = Recorder::failing("disable");
        let err = uninstall_with(&StrictUninstallRunner, &spec, &mut angry.run()).unwrap_err();
        assert!(err.contains("retry the uninstall"), "{err}");
        assert!(!spec.env_file.exists());
        assert!(!spec_file(&spec).exists());
        let record = retry_file(&spec);
        let record_text = std::fs::read_to_string(&record).unwrap();
        assert!(record_text.contains("mydoor.service"), "{record_text}");
        assert!(
            !record_text.contains("s3cr3t"),
            "the record must be non-secret"
        );
        // The record keeps the data dir drivable, and the retry finishes
        // the job and takes the record with it.
        assert_eq!(read_spec(&spec.data_dir).unwrap(), spec);
        uninstall_with(&StrictUninstallRunner, &spec, &mut Recorder::new().run()).unwrap();
        assert!(!record.exists(), "a clean uninstall kept the retry record");
    }

    #[test]
    fn load_spec_answers_missing_and_corrupt_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let err = crate::orchestration::load_spec(dir.path()).unwrap_err();
        assert!(matches!(err, SpecFileError::Missing { .. }), "{err}");
        std::fs::write(dir.path().join("hearthr-service.json"), "{not json").unwrap();
        let err = crate::orchestration::load_spec(dir.path()).unwrap_err();
        assert!(matches!(err, SpecFileError::Corrupt { .. }), "{err}");
        assert!(
            err.to_string().contains("repair"),
            "the refusal names the repair"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn load_spec_calls_a_refused_read_unreadable_not_missing() {
        use std::os::unix::fs::PermissionsExt;
        let uid = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<u32>().ok())
            })
            .unwrap_or(0);
        if uid == 0 {
            return; // root reads anything; the mode trick proves nothing there.
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hearthr-service.json");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = crate::orchestration::load_spec(dir.path()).unwrap_err();
        assert!(matches!(err, SpecFileError::Unreadable { .. }), "{err}");
    }

    #[test]
    fn uninstall_takes_every_trace_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "x".into())],
            &mut rec.run(),
        )
        .unwrap();
        uninstall_with(&FakeRunner, &spec, &mut rec.run()).unwrap();
        assert!(!spec.data_dir.join("fake.unit").exists());
        assert!(!spec.env_file.exists());
        assert!(!spec_file(&spec).exists());
        let seen = rec.seen();
        assert!(seen.contains(&"fakectl disable".to_string()), "{seen:?}");
    }

    #[test]
    fn uninstall_of_nothing_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        // Never installed: the lenient disable runs, every remove is
        // NotFound-tolerant, and the answer is Ok.
        uninstall_with(&FakeRunner, &spec, &mut rec.run()).unwrap();
        assert_eq!(rec.seen(), vec!["fakectl disable"]);
    }

    #[test]
    fn a_refused_unregister_still_takes_the_secret_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "s3cr3t".into())],
            &mut rec.run(),
        )
        .unwrap();
        let angry = Recorder::failing("disable");
        let err = uninstall_with(&StrictUninstallRunner, &spec, &mut angry.run()).unwrap_err();
        // The refusal is heard…
        assert!(err.contains("fakectl disable"), "{err}");
        // …but the launch environment is gone all the same: a secret
        // never outlives its uninstall.
        assert!(
            !spec.env_file.exists(),
            "secret survived a refused uninstall"
        );
        assert!(!spec_file(&spec).exists());
        assert!(!spec.data_dir.join("fake.unit").exists());
    }

    #[test]
    fn a_sync_after_uninstall_recreates_nothing() {
        // The vulnerable sequence: a sync that checked installed-ness
        // before an uninstall finished used to recreate both files after
        // the gate had been released. The check now sits inside the gate
        // (sync_checked_with), so the post-uninstall pass is a no-op.
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "x".into())],
            &mut rec.run(),
        )
        .unwrap();
        uninstall_with(&FakeRunner, &spec, &mut rec.run()).unwrap();
        sync_checked_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "back".into())],
            true,
            &mut rec.run(),
        )
        .unwrap();
        assert!(!spec.env_file.exists(), "sync resurrected the secret");
        assert!(
            !spec.data_dir.join("fake.unit").exists(),
            "sync resurrected the unit"
        );
        assert!(
            !rec.seen().iter().any(|c| c.contains("restart")),
            "sync bounced a gone service"
        );
    }

    #[test]
    fn sync_renders_files_and_only_bounces_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        install_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "old".into())],
            &mut rec.run(),
        )
        .unwrap();

        // restart=false: files land, the service stays exactly as it is.
        sync_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "new".into())],
            false,
            &mut rec.run(),
        )
        .unwrap();
        assert!(std::fs::read_to_string(&spec.env_file)
            .unwrap()
            .contains("TOKEN=\"new\""));
        assert!(!rec.seen().iter().any(|c| c.contains("restart")));

        // restart=true: one bounce carries the new environment.
        sync_with(
            &FakeRunner,
            &spec,
            &[("TOKEN".into(), "newer".into())],
            true,
            &mut rec.run(),
        )
        .unwrap();
        assert!(rec.seen().iter().any(|c| c.contains("restart")));
    }

    #[test]
    fn set_running_routes_through_the_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let rec = Recorder::new();
        set_running_with(&FakeRunner, &spec, true, &mut rec.run()).unwrap();
        set_running_with(&FakeRunner, &spec, false, &mut rec.run()).unwrap();
        assert_eq!(
            &rec.seen()[..],
            &["fakectl start".to_string(), "fakectl stop".to_string()][..]
        );
    }

    #[test]
    fn start_rotates_oversized_log_when_log_rotation_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc_spec = spec(dir.path());
        svc_spec.log_rotation = Some(crate::log_rotation::LogRotation::new(8, 2));
        std::fs::create_dir_all(&svc_spec.data_dir).unwrap();
        std::fs::write(svc_spec.log_path(), "0123456789").unwrap();

        let rec = Recorder::new();
        set_running_with(&FakeRunner, &svc_spec, true, &mut rec.run()).unwrap();

        assert_eq!(std::fs::read_to_string(svc_spec.log_path()).unwrap(), "");
        let rotated = crate::log_rotation::rotated_log_path(&svc_spec.log_path(), 1);
        assert_eq!(std::fs::read_to_string(rotated).unwrap(), "0123456789");
    }

    struct RunningFakeRunner;
    impl OsServiceRunner for RunningFakeRunner {
        fn name(&self) -> &'static str {
            FakeRunner.name()
        }

        fn installed(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.installed(spec)
        }

        fn install_files(
            &self,
            spec: &ServiceSpec,
            env: &[(String, String)],
        ) -> Vec<crate::spec::ServiceFile> {
            FakeRunner.install_files(spec, env)
        }

        fn install_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.install_cmds(spec)
        }

        fn uninstall_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.uninstall_cmds(spec)
        }

        fn uninstall_files(&self, spec: &ServiceSpec) -> Vec<PathBuf> {
            FakeRunner.uninstall_files(spec)
        }

        fn start_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.start_cmds(spec)
        }

        fn stop_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.stop_cmds(spec)
        }

        fn restart_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.restart_cmds(spec)
        }

        fn running(&self, _spec: &ServiceSpec) -> bool {
            true
        }
    }

    #[test]
    fn status_line_populates_health_when_running_and_configured() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _accept = std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let dir = tempfile::tempdir().unwrap();
        let mut svc_spec = spec(dir.path());
        svc_spec.healthcheck = Some(crate::healthcheck::Healthcheck::tcp(addr.to_string()));
        let rec = Recorder::new();
        install_with(&RunningFakeRunner, &svc_spec, &[], &mut rec.run()).unwrap();

        let state = status_line(&RunningFakeRunner, &svc_spec, None, true);
        assert!(state.installed);
        assert!(state.running);
        let health = state.health.expect("healthcheck should run when up");
        assert!(health.healthy);
    }

    #[cfg(unix)]
    #[test]
    fn redacted_provider_env_returns_keys_without_exposing_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc_spec = spec(dir.path());
        svc_spec.env_provider_cmd = Some(crate::env_provider::EnvProviderCmd::new(
            "printf",
            ["LEASED_SECRET=very-sensitive-token\n"],
        ));

        let redacted = redacted_provider_env(&svc_spec).unwrap();
        assert_eq!(redacted.len(), 1);
        assert_eq!(redacted[0].key, "LEASED_SECRET");
        assert_eq!(redacted[0].value, crate::env_provider::REDACTED_VALUE);
        assert!(!format!("{redacted:?}").contains("very-sensitive-token"));
    }

    // --- reconciliation, safe restart, and the repair verb ---------------

    /// The install stands, the unit is up, and the manager **refuses**
    /// the stop: the restart ends at the refusal and no start command
    /// is ever handed to the executor — the duplicate-process law the
    /// verb exists to keep.
    #[test]
    fn restart_refused_stop_never_starts_a_second_instance() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        install_with(
            &RunningFakeRunner,
            &svc_spec,
            &[],
            &mut Recorder::new().run(),
        )
        .unwrap();

        let angry = Recorder::failing("stop");
        let err = restart_with(&RunningFakeRunner, &svc_spec, &mut angry.run())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("refused") || err.contains("stopped at the stop request"),
            "{err}"
        );
        assert!(
            err.contains("no start") || err.contains("no second instance"),
            "{err}"
        );
        let seen = angry.seen();
        assert!(seen.iter().any(|c| c.contains("stop")), "{seen:?}");
        assert!(
            !seen.iter().any(|c| c.contains("start")),
            "a refused stop was answered with a start — duplicate risk: {seen:?}"
        );
    }

    /// The lenient-stop shape (launchd's kill+bootout, the scheduler's
    /// tolerated end): every step is answered "fine" and yet the unit
    /// is still up. The state verification hears that as the refusal it
    /// is, and the restart stops before any start.
    #[test]
    fn a_stop_that_changed_nothing_is_heard_as_a_refusal_not_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        install_with(
            &RunningFakeRunner,
            &svc_spec,
            &[],
            &mut Recorder::new().run(),
        )
        .unwrap();

        let rec = Recorder::new();
        let err = restart_with(&RunningFakeRunner, &svc_spec, &mut rec.run())
            .unwrap_err()
            .to_string();
        assert!(err.contains("still reports"), "{err}");
        assert!(err.contains("no second instance"), "{err}");
        let seen = rec.seen();
        assert!(
            !seen.iter().any(|c| c.contains("start")),
            "start ran behind a unit that never went down: {seen:?}"
        );

        // The same law guards a plain stop.
        let rec = Recorder::new();
        let err =
            set_running_with(&RunningFakeRunner, &svc_spec, false, &mut rec.run()).unwrap_err();
        assert!(err.contains("refused, not performed"), "{err}");
    }

    #[test]
    fn restart_of_a_confirmed_down_service_starts_once() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        let boot = Recorder::new();
        install_with(&FakeRunner, &svc_spec, &[], &mut boot.run()).unwrap();

        let rec = Recorder::new();
        restart_with(&FakeRunner, &svc_spec, &mut rec.run()).unwrap();
        // The unit answers down (FakeRunner::running is false): no stop
        // is needed — a start behind a down unit cannot duplicate.
        assert_eq!(rec.seen(), vec!["fakectl start".to_string()]);
    }

    #[test]
    fn restart_into_a_missing_artifact_is_refused_before_anything_runs() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        let rec = Recorder::new();
        let err = restart_with(&FakeRunner, &svc_spec, &mut rec.run())
            .unwrap_err()
            .to_string();
        assert!(err.contains("artifact"), "{err}");
        assert!(rec.seen().is_empty(), "nothing may run: {:?}", rec.seen());
    }

    #[test]
    fn register_re_asks_the_manager_from_the_record_alone() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        install_with(&FakeRunner, &svc_spec, &[], &mut Recorder::new().run()).unwrap();

        let rec = Recorder::new();
        register_with(&FakeRunner, &svc_spec, &mut rec.run()).unwrap();
        assert_eq!(rec.seen(), vec!["fakectl enable".to_string()]);
    }

    #[test]
    fn register_refuses_when_the_artifacts_are_gone_and_names_install() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        install_with(&FakeRunner, &svc_spec, &[], &mut Recorder::new().run()).unwrap();
        std::fs::remove_file(dir.path().join("data/fake.unit")).unwrap();

        let rec = Recorder::new();
        let err = register_with(&FakeRunner, &svc_spec, &mut rec.run())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("install"),
            "the refusal names the repair: {err}"
        );
        assert!(rec.seen().is_empty());
    }

    #[test]
    fn a_refused_repair_registration_is_heard_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        install_with(&FakeRunner, &svc_spec, &[], &mut Recorder::new().run()).unwrap();

        let angry = Recorder::failing("enable");
        let err = register_with(&FakeRunner, &svc_spec, &mut angry.run())
            .unwrap_err()
            .to_string();
        assert!(err.contains("refused the repair registration"), "{err}");
    }

    #[test]
    fn reconcile_reads_stopped_running_and_the_drift_classes_apart() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());

        // Nothing installed: the unit file is absent, so the record's
        // own install law says the drift class — this data dir was
        // never installed.
        let report = reconcile_with(&FakeRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::StaleRegistration);
        assert!(!report.state.installed);

        install_with(&FakeRunner, &svc_spec, &[], &mut Recorder::new().run()).unwrap();

        // Installed, answered down.
        let report = reconcile_with(&FakeRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::Stopped);
        assert!(report.state.installed);
        assert!(!report.state.running);

        // Installed, answered up, no healthcheck configured.
        let report = reconcile_with(&RunningFakeRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::Running);
        assert!(report.state.running);

        // The artifact file vanishes behind the record: stale, and the
        // detail names the repair.
        std::fs::remove_file(dir.path().join("data/fake.unit")).unwrap();
        let report = reconcile_with(&FakeRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::StaleRegistration);
        let detail = report.state.detail.expect("the drift names its repair");
        assert!(detail.contains("install"), "{detail}");

        // The retry record a refused unregister left: stale, pointing at
        // the unfinished uninstall.
        std::fs::write(retry_file(&svc_spec), "{}").unwrap();
        let report = reconcile_with(&FakeRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::StaleRegistration);
        let detail = report.state.detail.expect("the drift names its repair");
        assert!(detail.contains("uninstall"), "{detail}");
    }

    /// A runner whose artifact stands but whose manager forgot the unit:
    /// reconciliation reads the disagreement as a stale registration,
    /// never as a service merely stopped.
    struct ForgottenRunner;
    impl OsServiceRunner for ForgottenRunner {
        fn name(&self) -> &'static str {
            FakeRunner.name()
        }

        fn installed(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.installed(spec)
        }

        fn install_files(
            &self,
            spec: &ServiceSpec,
            env: &[(String, String)],
        ) -> Vec<crate::spec::ServiceFile> {
            FakeRunner.install_files(spec, env)
        }

        fn install_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.install_cmds(spec)
        }

        fn uninstall_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.uninstall_cmds(spec)
        }

        fn uninstall_files(&self, spec: &ServiceSpec) -> Vec<PathBuf> {
            FakeRunner.uninstall_files(spec)
        }

        fn start_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.start_cmds(spec)
        }

        fn stop_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.stop_cmds(spec)
        }

        fn restart_cmds(&self, spec: &ServiceSpec) -> Vec<Command> {
            FakeRunner.restart_cmds(spec)
        }

        fn running(&self, spec: &ServiceSpec) -> bool {
            FakeRunner.running(spec)
        }

        fn view(&self, _spec: &ServiceSpec) -> ManagerView {
            // The manager answers — and says it never heard of the unit,
            // while the artifact files stand right there.
            ManagerView::Unknown
        }
    }

    #[test]
    fn a_forgotten_registration_is_stale_not_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let svc_spec = spec(dir.path());
        install_with(&FakeRunner, &svc_spec, &[], &mut Recorder::new().run()).unwrap();

        let report = reconcile_with(&ForgottenRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::StaleRegistration);
        assert!(report.state.installed, "the artifact really is on disk");
        let detail = report.state.detail.expect("the drift names its repair");
        assert!(detail.contains("does not acknowledge"), "{detail}");
    }

    #[test]
    fn reconcile_splits_healthy_from_unhealthy_on_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc_spec = spec(dir.path());

        // A listener that accepts: healthy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _accept = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        svc_spec.healthcheck = Some(crate::healthcheck::Healthcheck::tcp(addr.to_string()));
        install_with(
            &RunningFakeRunner,
            &svc_spec,
            &[],
            &mut Recorder::new().run(),
        )
        .unwrap();
        let report = reconcile_with(&RunningFakeRunner, &svc_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::Healthy);

        // Nothing behind the address now: unhealthy — up is the
        // manager's answer, the probe's failure is the verdict.
        let mut sick_spec = svc_spec.clone();
        sick_spec.healthcheck = Some(crate::healthcheck::Healthcheck::tcp("127.0.0.1:1"));
        let report = reconcile_with(&RunningFakeRunner, &sick_spec).unwrap();
        assert_eq!(report.status, ServiceStatus::Unhealthy);
    }

    #[test]
    fn classify_names_the_state_a_verb_landed_in() {
        let state = |installed: bool, running: bool| ServiceState {
            kind: "fake".into(),
            unit: "x".into(),
            installed,
            running,
            detail: None,
            health: None,
        };
        assert_eq!(
            ServiceStatus::classify(&state(false, false)),
            ServiceStatus::NotInstalled
        );
        assert_eq!(
            ServiceStatus::classify(&state(true, false)),
            ServiceStatus::Stopped
        );
        assert_eq!(
            ServiceStatus::classify(&state(true, true)),
            ServiceStatus::Running
        );
        // The exit codes the CLI's contract table promises.
        assert_eq!(ServiceStatus::Running.exit_code(), 0);
        assert_eq!(ServiceStatus::Healthy.exit_code(), 0);
        assert_eq!(ServiceStatus::Stopped.exit_code(), 6);
        assert_eq!(ServiceStatus::NotInstalled.exit_code(), 5);
        assert_eq!(ServiceStatus::Unhealthy.exit_code(), 7);
        assert_eq!(ServiceStatus::StaleRegistration.exit_code(), 8);
        assert_eq!(ServiceStatus::RepairFailed.exit_code(), 9);
        assert_eq!(
            ServiceStatus::StaleRegistration.as_str(),
            "stale_registration"
        );
    }
}
