//! Pure-std CLI binary for managing user-level background services via `hearthr`.

use std::path::PathBuf;
use std::process::ExitCode;

use hearthr::log_rotation::{DEFAULT_MAX_BYTES, DEFAULT_MAX_FILES};
use hearthr::{
    load_spec, runner_available, EnvProviderCmd, Healthcheck, LogRotation, Service, ServiceState,
    ServiceStatus, SpecFileError,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_LOG_LINES: usize = 50;

#[derive(Debug, PartialEq, Eq)]
enum CommandAction {
    Help,
    Version,
    Install(Box<InstallArgs>),
    Uninstall(TargetArgs),
    Start(TargetArgs),
    Stop(TargetArgs),
    Restart(TargetArgs),
    Register(TargetArgs),
    Run(TargetArgs),
    Status(StatusArgs),
    Logs(LogsArgs),
}

#[derive(Debug, PartialEq, Eq)]
struct TargetArgs {
    name: Option<String>,
    data_dir: Option<PathBuf>,
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct StatusArgs {
    target: TargetArgs,
}

#[derive(Debug, PartialEq, Eq)]
struct LogsArgs {
    name: Option<String>,
    data_dir: Option<PathBuf>,
    lines: usize,
    rotate: bool,
    json: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct InstallArgs {
    name: Option<String>,
    program: Option<PathBuf>,
    args: Vec<String>,
    unix_args: Vec<String>,
    windows_args: Vec<String>,
    windows_env_drop: Vec<String>,
    display: Option<String>,
    systemd_unit: Option<String>,
    job_label: Option<String>,
    task_name: Option<String>,
    reverse_domain: Option<String>,
    data_dir: Option<PathBuf>,
    env_file: Option<PathBuf>,
    env_pairs: Vec<(String, String)>,
    healthcheck_http: Option<String>,
    healthcheck_tcp: Option<String>,
    healthcheck_cmd: Option<String>,
    healthcheck_args: Vec<String>,
    healthcheck_interval: Option<u64>,
    healthcheck_timeout: Option<u64>,
    healthcheck_retries: Option<u32>,
    log_dir: Option<PathBuf>,
    log_max_bytes: Option<u64>,
    log_max_files: Option<u32>,
    env_provider_program: Option<String>,
    env_provider_args: Vec<String>,
    env_provider_timeout: Option<u64>,
    launcher: Option<PathBuf>,
    json: bool,
}

/// The failure classes of the exit-code contract: every refusal names
/// one, so automation branches on the exit code and the `--json` status
/// word without parsing a sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureClass {
    /// The OS manager refused a start/stop/uninstall step (code 1).
    Operation,
    /// Invalid arguments; nothing ran (code 2).
    InvalidArgs,
    /// The persisted record is unreadable (code 3).
    CorruptState,
    /// No OS service manager on this machine — no state is ever
    /// assumed from this, least of all `stopped` (code 4).
    NoManager,
    /// Nothing is registered at the target (code 5).
    NotInstalled,
    /// The record and the machine disagree; the message names the
    /// repair (code 8).
    StaleRegistration,
    /// `register` ran and the manager refused the repair (code 9).
    RepairFailed,
    /// The restart's stop was refused — no second instance was
    /// launched (code 10).
    RestartFailed,
}

impl FailureClass {
    fn code(self) -> u8 {
        match self {
            FailureClass::Operation => 1,
            FailureClass::InvalidArgs => 2,
            FailureClass::CorruptState => 3,
            FailureClass::NoManager => 4,
            FailureClass::NotInstalled => 5,
            FailureClass::StaleRegistration => 8,
            FailureClass::RepairFailed => 9,
            FailureClass::RestartFailed => 10,
        }
    }

    fn name(self) -> &'static str {
        match self {
            FailureClass::Operation => "failed",
            FailureClass::InvalidArgs => "invalid_arguments",
            FailureClass::CorruptState => "corrupt_state",
            FailureClass::NoManager => "manager_unavailable",
            FailureClass::NotInstalled => "not_installed",
            FailureClass::StaleRegistration => "stale_registration",
            FailureClass::RepairFailed => "repair_failed",
            FailureClass::RestartFailed => "restart_failed",
        }
    }
}

/// A refusal: its class (exit code + JSON word) and the actionable
/// message — never a secret value.
#[derive(Debug)]
struct Failure {
    class: FailureClass,
    message: String,
}

impl Failure {
    fn new(class: FailureClass, message: impl Into<String>) -> Failure {
        Failure {
            class,
            message: message.into(),
        }
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    // The --json decision is made before parsing: with the flag present
    // even a parse failure answers with one JSON object on stdout. The
    // human-readable message still rides stderr on the failure path —
    // scripts that read the machine answer get it too, and success
    // stays silent on both streams.
    let json_mode = raw_args.iter().any(|arg| arg == "--json");
    let action = match parse_cli(&raw_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            if json_mode {
                emit_json(
                    false,
                    FailureClass::InvalidArgs.name(),
                    Some(&err),
                    None,
                    None,
                );
            }
            eprintln!("error: {err}");
            eprintln!("run `hearthr --help` for usage");
            return ExitCode::from(FailureClass::InvalidArgs.code());
        }
    };

    match run_action(action) {
        Ok(code) => ExitCode::from(code),
        Err(failure) => {
            if json_mode {
                emit_json(
                    false,
                    failure.class.name(),
                    Some(&failure.message),
                    None,
                    None,
                );
            }
            eprintln!("error: {}", failure.message);
            ExitCode::from(failure.class.code())
        }
    }
}

/// Every verb answers with its exit code on success (0 unless the verb
/// reports a state class — only `status` returns a nonzero success code,
/// the state's own class code).
fn run_action(action: CommandAction) -> Result<u8, Failure> {
    match action {
        CommandAction::Help => {
            print_usage();
            Ok(0)
        }
        CommandAction::Version => {
            println!("hearthr {VERSION}");
            Ok(0)
        }
        CommandAction::Install(args) => execute_install(*args),
        CommandAction::Uninstall(target) => execute_uninstall(target),
        CommandAction::Start(target) => execute_lifecycle(target, |svc| svc.start()),
        CommandAction::Stop(target) => execute_lifecycle(target, |svc| svc.stop()),
        CommandAction::Restart(target) => execute_restart(target),
        CommandAction::Register(target) => execute_register(target),
        CommandAction::Run(target) => execute_run(target),
        CommandAction::Status(args) => execute_status(args),
        CommandAction::Logs(args) => execute_logs(args),
    }
}

fn execute_install(args: InstallArgs) -> Result<u8, Failure> {
    require_manager()?;
    let name = args.name.ok_or_else(|| {
        Failure::new(
            FailureClass::InvalidArgs,
            "service name is required (--name or positional)",
        )
    })?;
    let program = args.program.ok_or_else(|| {
        Failure::new(
            FailureClass::InvalidArgs,
            "--program <path> is required for install",
        )
    })?;

    let mut builder = Service::define(name).program(program);
    if !args.args.is_empty() {
        builder = builder.args(args.args);
    }

    if !args.unix_args.is_empty() {
        builder = builder.unix_args(args.unix_args);
    }

    if !args.windows_args.is_empty() {
        builder = builder.windows_args(args.windows_args);
    }

    if !args.windows_env_drop.is_empty() {
        builder = builder.windows_env_drop(args.windows_env_drop);
    }

    if let Some(display) = args.display {
        builder = builder.display(display);
    }

    if let Some(unit) = args.systemd_unit {
        builder = builder.systemd_unit(unit);
    }

    if let Some(label) = args.job_label {
        builder = builder.job_label(label);
    }

    if let Some(task) = args.task_name {
        builder = builder.task_name(task);
    }

    if let Some(domain) = args.reverse_domain {
        builder = builder.reverse_domain(domain);
    }

    if let Some(dir) = args.data_dir {
        builder = builder.data_dir(dir);
    }

    if let Some(env_file) = args.env_file {
        builder = builder.env_file(env_file);
    }

    if let Some(healthcheck) = build_healthcheck(
        args.healthcheck_http,
        args.healthcheck_tcp,
        args.healthcheck_cmd,
        args.healthcheck_args,
        args.healthcheck_interval,
        args.healthcheck_timeout,
        args.healthcheck_retries,
    )? {
        builder = builder.healthcheck(healthcheck);
    }

    if args.log_dir.is_some() || args.log_max_bytes.is_some() || args.log_max_files.is_some() {
        let mut rotation = LogRotation::new(
            args.log_max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
            args.log_max_files.unwrap_or(DEFAULT_MAX_FILES),
        );
        if let Some(log_dir) = args.log_dir {
            rotation = rotation.with_log_dir(log_dir);
        }
        builder = builder.log_rotation(rotation);
    }

    if let Some(provider_program) = args.env_provider_program {
        let mut provider = EnvProviderCmd::new(provider_program, args.env_provider_args);
        if let Some(timeout) = args.env_provider_timeout {
            provider = provider.timeout_secs(timeout);
        }
        builder = builder.env_provider_cmd(provider);
    }

    if let Some(launcher) = args.launcher {
        builder = builder.launcher(launcher);
    }

    let (_, state) = builder
        .install(args.env_pairs)
        .map_err(|err| Failure::new(FailureClass::Operation, err))?;
    print_success(&state, args.json)
}

fn build_healthcheck(
    http: Option<String>,
    tcp: Option<String>,
    cmd: Option<String>,
    cmd_args: Vec<String>,
    interval: Option<u64>,
    timeout: Option<u64>,
    retries: Option<u32>,
) -> Result<Option<Healthcheck>, Failure> {
    let kind_count =
        usize::from(http.is_some()) + usize::from(tcp.is_some()) + usize::from(cmd.is_some());
    if kind_count > 1 {
        return Err(Failure::new(
            FailureClass::InvalidArgs,
            "specify at most one of --healthcheck-http, --healthcheck-tcp, or --healthcheck-cmd",
        ));
    }

    let mut healthcheck = if let Some(url) = http {
        Healthcheck::http(url)
    } else if let Some(addr) = tcp {
        Healthcheck::tcp(addr)
    } else if let Some(program) = cmd {
        Healthcheck::command(program, cmd_args)
    } else {
        return Ok(None);
    };

    if let Some(secs) = interval {
        healthcheck = healthcheck.interval_secs(secs);
    }

    if let Some(secs) = timeout {
        healthcheck = healthcheck.timeout_secs(secs);
    }

    if let Some(count) = retries {
        healthcheck = healthcheck.retries(count);
    }
    Ok(Some(healthcheck))
}

/// The lifecycle shape every target-addressed verb shares: resolve the
/// target, confirm the machine has a manager (absence is a refusal,
/// never a state answer), load the persisted spec (typed refusal), and
/// only then hand the handle to the verb.
fn load_live_service(target: &TargetArgs) -> Result<Service, Failure> {
    require_manager()?;
    let data_dir = resolve_target_dir(target.name.as_deref(), target.data_dir.clone())?;
    let spec = load_target_spec(&data_dir)?;
    if !hearthr::installed(&spec) {
        return Err(drift_failure(&spec));
    }
    Service::load(data_dir).map_err(|err| Failure::new(FailureClass::Operation, err))
}

/// The refusal for a target whose persisted record stands but whose
/// manager artifact is gone — the reconciliation drift, with its repair.
fn drift_failure(spec: &hearthr::ServiceSpec) -> Failure {
    Failure::new(
        FailureClass::StaleRegistration,
        format!(
            "the record in {} stands but the manager's artifact files are gone: the \
             registration is stale, not running. Re-render them with `hearthr install \
             --data-dir {} …` (the launch environment they carry is never stored here), \
             or erase the leftover with `hearthr uninstall --data-dir {}`.",
            spec.data_dir.display(),
            spec.data_dir.display(),
            spec.data_dir.display()
        ),
    )
}

fn execute_lifecycle(
    target: TargetArgs,
    op: impl FnOnce(&Service) -> Result<ServiceState, String>,
) -> Result<u8, Failure> {
    let service = load_live_service(&target)?;
    let state = op(&service).map_err(|err| Failure::new(FailureClass::Operation, err))?;
    print_success(&state, target.json)
}

/// Map a typed lifecycle refusal onto the exit-code contract. The
/// refused-step class depends on the verb asking: a refused restart stop
/// is `restart_failed` (the law it protects), a refused re-registration
/// is `repair_failed`, and an unanswered manager is always
/// `manager_unavailable` — never a state answer.
fn lifecycle_failure(err: hearthr::LifecycleError, refused_as: FailureClass) -> Failure {
    let message = err.message().to_string();
    let class = match err {
        hearthr::LifecycleError::NoManager | hearthr::LifecycleError::ManagerUnreachable(_) => {
            FailureClass::NoManager
        }
        hearthr::LifecycleError::NotInstalled(_) => FailureClass::NotInstalled,
        hearthr::LifecycleError::StaleRegistration(_) => FailureClass::StaleRegistration,
        hearthr::LifecycleError::Refused(_) => refused_as,
        hearthr::LifecycleError::Failed(_) => FailureClass::Operation,
    };
    Failure::new(class, message)
}

/// The safe bounce. A refused stop is the refusal to hear (exit 10): the
/// library guarantees nothing was started behind it, so the caller never
/// wonders whether a second instance exists.
fn execute_restart(target: TargetArgs) -> Result<u8, Failure> {
    let service = load_live_service(&target)?;
    let state = hearthr::restart(service.spec())
        .map_err(|err| lifecycle_failure(err, FailureClass::RestartFailed))?;
    print_success(&state, target.json)
}

/// The repair verb: re-ask the manager about the artifacts and record
/// already on disk. Missing artifacts are the drift itself (exit 8,
/// repair is `install`); a manager that refuses the re-registration is
/// `repair_failed` (exit 9).
fn execute_register(target: TargetArgs) -> Result<u8, Failure> {
    require_manager()?;
    let data_dir = resolve_target_dir(target.name.as_deref(), target.data_dir.clone())?;
    let spec = load_target_spec(&data_dir)?;
    if !hearthr::installed(&spec) {
        return Err(drift_failure(&spec));
    }
    let state = hearthr::register(&spec)
        .map_err(|err| lifecycle_failure(err, FailureClass::RepairFailed))?;
    print_success(&state, target.json)
}

/// The launcher verb the installed artifacts name: fetch the provider's
/// fresh lease (when configured) and hand this process over to the app.
/// On unix the exec replaces the process, so the OS manager tracks the
/// app itself; the values never touch argv, a file, or this output.
fn execute_run(target: TargetArgs) -> Result<u8, Failure> {
    let data_dir = resolve_target_dir(target.name.as_deref(), target.data_dir)?;
    let service =
        Service::load(data_dir).map_err(|err| Failure::new(FailureClass::Operation, err))?;
    let code = hearthr::launch_service(service.spec())
        .map_err(|err| Failure::new(FailureClass::Operation, err))?;
    if code != 0 {
        return Err(Failure::new(
            FailureClass::Operation,
            format!("the service process exited with code {code}"),
        ));
    }
    Ok(0)
}

fn execute_status(args: StatusArgs) -> Result<u8, Failure> {
    let data_dir = resolve_target_dir(args.target.name.as_deref(), args.target.data_dir.clone())?;
    require_manager()?;
    let service = match load_spec(&data_dir) {
        Ok(_) => {
            Service::load(&data_dir).map_err(|err| Failure::new(FailureClass::Operation, err))?
        }
        Err(SpecFileError::Missing { path }) => {
            let detail = format!(
                "nothing is registered at {}: run `hearthr install` to register it, or \
                 pass the right --name/--data-dir",
                path.display()
            );
            if args.target.json {
                emit_json(
                    true,
                    ServiceStatus::NotInstalled.as_str(),
                    Some(&detail),
                    None,
                    None,
                );
            } else {
                println!("status: {}", ServiceStatus::NotInstalled);
                println!("detail: {detail}");
            }
            return Ok(ServiceStatus::NotInstalled.exit_code());
        }
        Err(err) => return Err(corrupt_failure(err)),
    };
    let report = service
        .reconciled_status()
        .map_err(|err| lifecycle_failure(err, FailureClass::Operation))?;
    if args.target.json {
        emit_json(
            true,
            report.status.as_str(),
            report.state.detail.as_deref(),
            Some(&report.state),
            None,
        );
    } else {
        print_state_line(&report.state, report.status);
    }
    Ok(report.status.exit_code())
}

fn execute_uninstall(target: TargetArgs) -> Result<u8, Failure> {
    require_manager()?;
    let data_dir = resolve_target_dir(target.name.as_deref(), target.data_dir.clone())?;
    match load_spec(&data_dir) {
        Ok(_) => {}
        Err(SpecFileError::Missing { path }) => {
            // Idempotent law: an uninstall of a target that finished
            // uninstalled is the clean slate it asked for.
            let detail = format!("nothing is registered at {path:?}: already uninstalled");
            if target.json {
                emit_json(
                    true,
                    ServiceStatus::NotInstalled.as_str(),
                    Some(&detail),
                    None,
                    None,
                );
            } else {
                println!("status: {}", ServiceStatus::NotInstalled);
                println!("detail: {detail}");
            }
            return Ok(0);
        }
        Err(err) => return Err(corrupt_failure(err)),
    }
    let service =
        Service::load(&data_dir).map_err(|err| Failure::new(FailureClass::Operation, err))?;
    let state = service
        .uninstall()
        .map_err(|err| Failure::new(FailureClass::Operation, err))?;
    print_success(&state, target.json)
}

fn execute_logs(args: LogsArgs) -> Result<u8, Failure> {
    let data_dir = resolve_target_dir(args.name.as_deref(), args.data_dir.clone())?;
    let service = match load_spec(&data_dir) {
        Ok(spec) => Service::load(&spec.data_dir)
            .map_err(|err| Failure::new(FailureClass::Operation, err))?,
        Err(SpecFileError::Missing { path }) => {
            return Err(Failure::new(
                FailureClass::NotInstalled,
                format!(
                    "no service record at {path:?}: nothing to read logs for — run \
                     `hearthr install` first (or pass the right --name/--data-dir)"
                ),
            ))
        }
        Err(err) => return Err(corrupt_failure(err)),
    };
    let mut rotated = false;
    if args.rotate {
        // `--rotate` is the operator asking for rotation now, not a size
        // threshold to evaluate; a live writer re-attaches to the fresh
        // active file before its next write.
        rotated = service
            .rotate_logs_now()
            .map_err(|err| Failure::new(FailureClass::Operation, err))?;
        if rotated && !args.json {
            // Zero progress chatter beside a JSON object — the note
            // rides the object's detail field instead.
            eprintln!("rotated {}", service.spec().log_path().display());
        }
    }
    let lines = service
        .read_logs(args.lines)
        .map_err(|err| Failure::new(FailureClass::Operation, err))?;
    if args.json {
        let detail = rotated.then(|| format!("rotated {}", service.spec().log_path().display()));
        emit_json(true, "ok", detail.as_deref(), None, Some(&lines));
    } else {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(0)
}

fn resolve_target_dir(name: Option<&str>, data_dir: Option<PathBuf>) -> Result<PathBuf, Failure> {
    if let Some(dir) = data_dir {
        return Ok(dir);
    }

    if let Some(service_name) = name {
        return Ok(Service::default_data_dir(service_name));
    }
    Err(Failure::new(
        FailureClass::InvalidArgs,
        "either --data-dir <path> or --name <name> is required",
    ))
}

/// Load the persisted spec with the exit-code classes attached: a
/// missing record is `not_installed`, an unreadable/corrupt one is
/// `corrupt_state` (the message names the repair; zero secret values —
/// the record never holds any).
fn load_target_spec(data_dir: &std::path::Path) -> Result<hearthr::ServiceSpec, Failure> {
    load_spec(data_dir).map_err(|err| match err {
        SpecFileError::Missing { path } => Failure::new(
            FailureClass::NotInstalled,
            format!(
                "no service record at {}: nothing is registered here — run `hearthr \
                 install` first (or pass the right --name/--data-dir)",
                path.display()
            ),
        ),
        other => corrupt_failure(other),
    })
}

fn corrupt_failure(err: SpecFileError) -> Failure {
    Failure::new(FailureClass::CorruptState, err.to_string())
}

fn require_manager() -> Result<(), Failure> {
    if runner_available() {
        return Ok(());
    }
    Err(Failure::new(
        FailureClass::NoManager,
        "this machine has no OS service manager hearthr can drive (no systemd user \
         manager, launchd, or Task Scheduler): nothing about the service's state is \
         answered from here — least of all \"stopped\" — and where no manager exists \
         the app keeps its own child supervision",
    ))
}

/// The human shape of one state answer: the verdict first (stable word),
/// the facts under it.
fn print_state_line(state: &ServiceState, status: ServiceStatus) {
    println!("status: {status}");
    println!("kind: {}", state.kind);
    println!("unit: {}", state.unit);
    println!("installed: {}", state.installed);
    println!("running: {}", state.running);
    if let Some(health) = &state.health {
        let detail = health.detail.as_deref().unwrap_or("");
        println!(
            "healthy: {} (attempts={}, latency_ms={}, detail={})",
            health.healthy, health.attempts, health.latency_ms, detail
        );
    }

    if let Some(detail) = &state.detail {
        println!("detail: {detail}");
    }
}

/// Print a successful verb's state and answer 0 — the action completed;
/// the printed status names where the service landed.
fn print_success(state: &ServiceState, json: bool) -> Result<u8, Failure> {
    let status = ServiceStatus::classify(state);
    if json {
        emit_json(
            true,
            status.as_str(),
            state.detail.as_deref(),
            Some(state),
            None,
        );
    } else {
        print_state_line(state, status);
    }
    Ok(0)
}

/// The JSON contract: exactly one parseable object on stdout, on success
/// and on error alike, with the fixed keys `ok`, `status`, `detail`,
/// `state` (plus `lines` for logs). Zero progress chatter rides along —
/// this function is the verb's only output in JSON mode — and zero
/// secret values: every field is a class word, a path-bearing actionable
/// message, or the OS's own words about the unit.
fn emit_json(
    ok: bool,
    status: &str,
    detail: Option<&str>,
    state: Option<&ServiceState>,
    lines: Option<&[String]>,
) {
    let mut value = serde_json::json!({
        "ok": ok,
        "status": status,
        "detail": detail,
        "state": state,
    });
    if let Some(lines) = lines {
        value["lines"] = serde_json::Value::Array(
            lines
                .iter()
                .map(|line| serde_json::Value::String(line.clone()))
                .collect(),
        );
    }
    match serde_json::to_string_pretty(&value) {
        Ok(text) => println!("{text}"),
        Err(err) => println!(
            "{{\"ok\": false, \"status\": \"failed\", \"detail\": \"serializing output: {err}\", \"state\": null}}"
        ),
    }
}

fn parse_cli(args: &[String]) -> Result<CommandAction, String> {
    let Some(first) = args.first() else {
        return Ok(CommandAction::Help);
    };

    match first.as_str() {
        "-h" | "--help" | "help" => Ok(CommandAction::Help),
        "-V" | "--version" | "version" => Ok(CommandAction::Version),
        "install" => {
            parse_install(&args[1..]).map(|parsed| CommandAction::Install(Box::new(parsed)))
        }
        "uninstall" => parse_target(&args[1..]).map(CommandAction::Uninstall),
        "start" => parse_target(&args[1..]).map(CommandAction::Start),
        "stop" => parse_target(&args[1..]).map(CommandAction::Stop),
        "restart" => parse_target(&args[1..]).map(CommandAction::Restart),
        "register" => parse_target(&args[1..]).map(CommandAction::Register),
        "run" => parse_target(&args[1..]).map(CommandAction::Run),
        "status" => {
            parse_target(&args[1..]).map(|target| CommandAction::Status(StatusArgs { target }))
        }
        "logs" => parse_logs(&args[1..]).map(CommandAction::Logs),
        other => Err(format!("unknown subcommand {other:?}")),
    }
}

fn parse_install(args: &[String]) -> Result<InstallArgs, String> {
    let mut parsed = InstallArgs::default();
    let mut idx = 0;

    while idx < args.len() {
        let token = &args[idx];
        if token == "--" {
            parsed.args.extend(args[idx + 1..].iter().cloned());
            break;
        }
        match token.as_str() {
            "--name" => parsed.name = Some(take_value(args, &mut idx, "--name")?),
            "--program" => {
                parsed.program = Some(PathBuf::from(take_value(args, &mut idx, "--program")?))
            }
            "--arg" => parsed.args.push(take_value(args, &mut idx, "--arg")?),
            "--unix-arg" => parsed
                .unix_args
                .push(take_value(args, &mut idx, "--unix-arg")?),
            "--windows-arg" => {
                parsed
                    .windows_args
                    .push(take_value(args, &mut idx, "--windows-arg")?)
            }
            "--windows-env-drop" => {
                parsed
                    .windows_env_drop
                    .push(take_value(args, &mut idx, "--windows-env-drop")?)
            }
            "--display" => parsed.display = Some(take_value(args, &mut idx, "--display")?),
            "--systemd-unit" => {
                parsed.systemd_unit = Some(take_value(args, &mut idx, "--systemd-unit")?)
            }
            "--job-label" => parsed.job_label = Some(take_value(args, &mut idx, "--job-label")?),
            "--task-name" => parsed.task_name = Some(take_value(args, &mut idx, "--task-name")?),
            "--reverse-domain" => {
                parsed.reverse_domain = Some(take_value(args, &mut idx, "--reverse-domain")?)
            }
            "--data-dir" => {
                parsed.data_dir = Some(PathBuf::from(take_value(args, &mut idx, "--data-dir")?))
            }
            "--env-file" => {
                parsed.env_file = Some(PathBuf::from(take_value(args, &mut idx, "--env-file")?))
            }
            "--env" => {
                let raw = take_value(args, &mut idx, "--env")?;
                let (key, value) = raw
                    .split_once('=')
                    .ok_or_else(|| "invalid --env entry (expected KEY=VALUE)".to_string())?;
                if key.trim().is_empty() {
                    return Err("empty key in --env entry".into());
                }
                parsed.env_pairs.push((key.to_string(), value.to_string()));
            }
            "--healthcheck-http" => {
                parsed.healthcheck_http = Some(take_value(args, &mut idx, "--healthcheck-http")?)
            }
            "--healthcheck-tcp" => {
                parsed.healthcheck_tcp = Some(take_value(args, &mut idx, "--healthcheck-tcp")?)
            }
            "--healthcheck-cmd" => {
                parsed.healthcheck_cmd = Some(take_value(args, &mut idx, "--healthcheck-cmd")?)
            }
            "--healthcheck-arg" => {
                parsed
                    .healthcheck_args
                    .push(take_value(args, &mut idx, "--healthcheck-arg")?)
            }
            "--healthcheck-interval" => {
                parsed.healthcheck_interval = Some(parse_u64(
                    &take_value(args, &mut idx, "--healthcheck-interval")?,
                    "--healthcheck-interval",
                )?)
            }
            "--healthcheck-timeout" => {
                parsed.healthcheck_timeout = Some(parse_u64(
                    &take_value(args, &mut idx, "--healthcheck-timeout")?,
                    "--healthcheck-timeout",
                )?)
            }
            "--healthcheck-retries" => {
                parsed.healthcheck_retries = Some(parse_u32(
                    &take_value(args, &mut idx, "--healthcheck-retries")?,
                    "--healthcheck-retries",
                )?)
            }
            "--log-dir" => {
                parsed.log_dir = Some(PathBuf::from(take_value(args, &mut idx, "--log-dir")?))
            }
            "--log-max-bytes" => {
                parsed.log_max_bytes = Some(parse_u64(
                    &take_value(args, &mut idx, "--log-max-bytes")?,
                    "--log-max-bytes",
                )?)
            }
            "--log-max-files" => {
                parsed.log_max_files = Some(parse_u32(
                    &take_value(args, &mut idx, "--log-max-files")?,
                    "--log-max-files",
                )?)
            }
            "--env-provider" => {
                parsed.env_provider_program = Some(take_value(args, &mut idx, "--env-provider")?)
            }
            "--env-provider-arg" => {
                parsed
                    .env_provider_args
                    .push(take_value(args, &mut idx, "--env-provider-arg")?)
            }
            "--env-provider-timeout" => {
                parsed.env_provider_timeout = Some(parse_u64(
                    &take_value(args, &mut idx, "--env-provider-timeout")?,
                    "--env-provider-timeout",
                )?)
            }
            "--launcher" => {
                parsed.launcher = Some(PathBuf::from(take_value(args, &mut idx, "--launcher")?))
            }
            "--json" => parsed.json = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag:?} for install"))
            }
            positional => {
                if parsed.name.is_some() {
                    return Err(format!("unexpected positional argument {positional:?}"));
                }
                parsed.name = Some(positional.to_string());
            }
        }
        idx += 1;
    }

    Ok(parsed)
}

fn parse_target(args: &[String]) -> Result<TargetArgs, String> {
    let mut name = None;
    let mut data_dir = None;
    let mut json = false;
    let mut idx = 0;

    while idx < args.len() {
        match args[idx].as_str() {
            "--name" => name = Some(take_value(args, &mut idx, "--name")?),
            "--data-dir" => {
                data_dir = Some(PathBuf::from(take_value(args, &mut idx, "--data-dir")?))
            }
            "--json" => json = true,
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag:?}")),
            positional => {
                if name.is_some() {
                    return Err(format!("unexpected positional argument {positional:?}"));
                }
                name = Some(positional.to_string());
            }
        }
        idx += 1;
    }

    Ok(TargetArgs {
        name,
        data_dir,
        json,
    })
}

fn parse_logs(args: &[String]) -> Result<LogsArgs, String> {
    let mut name = None;
    let mut data_dir = None;
    let mut lines = DEFAULT_LOG_LINES;
    let mut rotate = false;
    let mut json = false;
    let mut idx = 0;

    while idx < args.len() {
        match args[idx].as_str() {
            "--name" => name = Some(take_value(args, &mut idx, "--name")?),
            "--data-dir" => {
                data_dir = Some(PathBuf::from(take_value(args, &mut idx, "--data-dir")?))
            }
            "--lines" | "-n" => {
                let raw = take_value(args, &mut idx, "--lines")?;
                lines = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid integer for --lines: {raw:?}"))?;
            }
            "--rotate" => rotate = true,
            "--json" => json = true,
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag:?} for logs")),
            positional => {
                if name.is_some() {
                    return Err(format!("unexpected positional argument {positional:?}"));
                }
                name = Some(positional.to_string());
            }
        }
        idx += 1;
    }

    Ok(LogsArgs {
        name,
        data_dir,
        lines,
        rotate,
        json,
    })
}

fn take_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    let next_idx = *idx + 1;
    let Some(val) = args.get(next_idx) else {
        return Err(format!("{flag} requires a value"));
    };
    *idx = next_idx;
    Ok(val.clone())
}

fn parse_u64(raw: &str, flag: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: {raw:?}"))
}

fn parse_u32(raw: &str, flag: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("invalid integer for {flag}: {raw:?}"))
}

fn usage_text() -> String {
    format!(
        "hearthr {VERSION} — cross-platform user service manager\n\
         \n\
         USAGE:\n\
         \thearthr <SUBCOMMAND> [OPTIONS]\n\
         \n\
         SUBCOMMANDS:\n\
         \tinstall     Render the artifacts, register with the OS, and start\n\
         \tregister    Re-register a persisted service from its record and artifacts\n\
         \t            (the repair for a registration the manager forgot); it never\n\
         \t            invents a launch environment — missing artifacts means install\n\
         \trestart     Safe bounce: the manager must attest the unit stopped before\n\
         \t            anything starts, so a refused stop can never launch a second\n\
         \t            instance (a refusal exits 10, and nothing was started)\n\
         \tstart       Start an installed service\n\
         \tstop        Stop a running service (a manager refusal is reported, never\n\
         \t            swallowed as a stop that happened)\n\
         \trun         Launcher verb for installed artifacts: fetch the env\n\
         \t            provider's fresh values and exec the service app\n\
         \tstatus      Reconciled status in the stable vocabulary below\n\
         \tlogs        Tail or rotate service log files\n\
         \tuninstall   Stop, unregister, and erase every artifact (idempotent)\n\
         \tversion     Print the version\n\
         \thelp        This text\n\
         \n\
         \tTARGETING (for register/restart/start/stop/run/status/logs/uninstall):\n\
         \t--name <NAME>        Resolve default platform data directory for service\n\
         \t--data-dir <PATH>    Explicit service data directory\n\
         \t--json               Emit exactly one JSON object (success AND errors)\n\
         \n\
         \tSTATUS VOCABULARY (the \"status\" line / the JSON \"status\" field):\n\
         \trunning | healthy | unhealthy | stopped | not_installed |\n\
         \tstale_registration | repair_failed\n\
         \n\
         \tEXIT CODES:\n\
         \t0   success — the verb completed; status running/healthy\n\
         \t1   failed — the manager refused a start/stop/uninstall step\n\
         \t2   invalid_arguments — nothing ran\n\
         \t3   corrupt_state — the persisted record is unreadable; the\n\
         \t    message names the repair\n\
         \t4   manager_unavailable — no OS service manager here; no\n\
         \t    service state is ever assumed from this\n\
         \t5   not_installed — no registration at this target\n\
         \t6   status: stopped (the status verb only)\n\
         \t7   status: unhealthy (the status verb only)\n\
         \t8   stale_registration — record and machine disagree; the\n\
         \t    message names the repair\n\
         \t9   repair_failed — the register repair was refused\n\
         \t10  restart_failed — the stop was refused; no second instance\n\
         \t    was launched\n\
         \n\
         \tJSON CONTRACT (--json): exactly one parseable object on stdout,\n\
         \tsuccess and error alike —\n\
         \t  {{\"ok\": bool, \"status\": \"<word>\", \"detail\": <string|null>,\n\
         \t   \"state\": <object|null>}}   (logs adds \"lines\": [string])\n\
         \tZero progress chatter, zero secret values.\n\
         \n\
         LOGS OPTIONS:\n\
         \t--lines, -n <N>      Number of trailing lines to print (default: 50)\n\
         \t--rotate             Rotate active log file if it exceeds max_bytes\n\
         \n\
         INSTALL OPTIONS:\n\
         \t--program <PATH>     Absolute path to executable (required)\n\
         \t--arg <ARG>          Service argument (repeatable, or after `--`)\n\
         \t--env <KEY=VALUE>    Launch environment variable (repeatable)\n\
         \t--healthcheck-http <URL> | --healthcheck-tcp <ADDR> | --healthcheck-cmd <PROG>\n\
         \t--log-dir <PATH>     Custom log directory\n\
         \t--log-max-bytes <N>  Log rotation byte threshold\n\
         \t--log-max-files <N>  Maximum rotated archives to keep\n\
         \t--env-provider <CMD> Runtime env provider command\n\
        \t--launcher <PATH>    Stable per-user launcher the service starts on\n\
        \t                     every run when an env provider is configured\n"
    )
}

fn print_usage() {
    println!("{}", usage_text());
}

#[cfg(test)]
#[path = "../../tests/common/mod.rs"]
mod tempfile;

#[cfg(test)]
mod tests {
    use super::*;

    fn to_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn parse_install_collects_v02_options() {
        let parsed = parse_cli(&to_args(&[
            "install",
            "mydoor",
            "--program",
            "/usr/local/bin/mydoor",
            "--arg",
            "--port",
            "--arg",
            "8765",
            "--env",
            "TOKEN=secret",
            "--healthcheck-http",
            "http://127.0.0.1:8765/health",
            "--healthcheck-retries",
            "5",
            "--log-max-bytes",
            "2048",
            "--log-max-files",
            "3",
            "--env-provider",
            "/usr/local/bin/lease-cmd",
            "--env-provider-arg",
            "issue",
            "--json",
        ]))
        .unwrap();

        let CommandAction::Install(args) = parsed else {
            panic!("expected Install variant");
        };
        assert_eq!(args.name.as_deref(), Some("mydoor"));
        assert_eq!(args.program, Some(PathBuf::from("/usr/local/bin/mydoor")));
        assert_eq!(args.args, vec!["--port", "8765"]);
        assert_eq!(args.env_pairs, vec![("TOKEN".into(), "secret".into())]);
        assert_eq!(
            args.healthcheck_http.as_deref(),
            Some("http://127.0.0.1:8765/health")
        );
        assert_eq!(args.healthcheck_retries, Some(5));
        assert_eq!(args.log_max_bytes, Some(2048));
        assert_eq!(args.log_max_files, Some(3));
        assert_eq!(
            args.env_provider_program.as_deref(),
            Some("/usr/local/bin/lease-cmd")
        );
        assert_eq!(args.env_provider_args, vec!["issue"]);
        assert!(args.json);
    }

    #[test]
    fn parse_subcommands_delegate_cleanly() {
        assert_eq!(
            parse_cli(&to_args(&["status", "--data-dir", "/tmp/svc", "--json"])).unwrap(),
            CommandAction::Status(StatusArgs {
                target: TargetArgs {
                    name: None,
                    data_dir: Some(PathBuf::from("/tmp/svc")),
                    json: true,
                }
            })
        );
        assert_eq!(
            parse_cli(&to_args(&[
                "logs", "--name", "mydoor", "--lines", "20", "--rotate"
            ]))
            .unwrap(),
            CommandAction::Logs(LogsArgs {
                name: Some("mydoor".into()),
                data_dir: None,
                lines: 20,
                rotate: true,
                json: false,
            })
        );
        assert!(matches!(
            parse_cli(&to_args(&["start", "mydoor"])).unwrap(),
            CommandAction::Start(_)
        ));
        assert!(matches!(
            parse_cli(&to_args(&["stop", "mydoor"])).unwrap(),
            CommandAction::Stop(_)
        ));
        assert!(matches!(
            parse_cli(&to_args(&["restart", "mydoor", "--json"])).unwrap(),
            CommandAction::Restart(_)
        ));
        assert!(matches!(
            parse_cli(&to_args(&["register", "--data-dir", "/srv/mydoor"])).unwrap(),
            CommandAction::Register(_)
        ));
        assert!(matches!(
            parse_cli(&to_args(&["uninstall", "mydoor"])).unwrap(),
            CommandAction::Uninstall(_)
        ));
    }

    #[test]
    fn usage_names_every_callable_command() {
        let usage = usage_text();
        for command in [
            "install",
            "register",
            "restart",
            "start",
            "stop",
            "run",
            "status",
            "logs",
            "uninstall",
            "version",
            "help",
        ] {
            assert!(
                usage
                    .lines()
                    .any(|line| line.trim_start().starts_with(command)),
                "usage must list {command:?} as a callable command:\n{usage}"
            );
        }
        // The vocabulary and the exit table are part of the contract the
        // help must carry.
        for word in [
            "not_installed",
            "stale_registration",
            "repair_failed",
            "manager_unavailable",
            "restart_failed",
            "corrupt_state",
            "invalid_arguments",
        ] {
            assert!(usage.contains(word), "usage must name {word:?}: {usage}");
        }
    }

    #[test]
    fn logs_action_rotates_and_reads_from_service_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let service = Service::define("mydoor")
            .program(if cfg!(windows) {
                "C:\\bin\\mydoor.exe"
            } else {
                "/usr/bin/mydoor"
            })
            .data_dir(dir.path())
            .log_rotation(LogRotation::new(10, 2))
            .build()
            .unwrap();
        std::fs::write(
            dir.path().join("hearthr-service.json"),
            serde_json::to_vec(service.spec()).unwrap(),
        )
        .unwrap();
        std::fs::write(service.spec().log_path(), "0123456789\n").unwrap();

        execute_logs(LogsArgs {
            name: None,
            data_dir: Some(dir.path().to_path_buf()),
            lines: 10,
            rotate: true,
            json: false,
        })
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(service.spec().log_path()).unwrap(),
            ""
        );
        let archived = hearthr::rotated_log_path(&service.spec().log_path(), 1);
        assert_eq!(std::fs::read_to_string(archived).unwrap(), "0123456789\n");
    }

    #[test]
    fn malformed_env_flag_does_not_echo_secret_value() {
        let err = parse_cli(&to_args(&[
            "install",
            "mydoor",
            "--env",
            "NO_EQUALS_SECRET",
        ]))
        .unwrap_err();
        assert!(!err.contains("NO_EQUALS_SECRET"));
    }
}
