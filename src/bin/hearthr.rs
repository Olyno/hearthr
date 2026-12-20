//! Pure-std CLI binary for managing user-level background services via `hearthr`.

use std::path::PathBuf;
use std::process::ExitCode;

use hearthr::log_rotation::{DEFAULT_MAX_BYTES, DEFAULT_MAX_FILES};
use hearthr::{EnvProviderCmd, Healthcheck, LogRotation, Service, ServiceState};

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

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let action = match parse_cli(&raw_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("error: {err}");
            eprintln!("run `hearthr --help` for usage");
            return ExitCode::from(2);
        }
    };

    match run_action(action) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_action(action: CommandAction) -> Result<(), String> {
    match action {
        CommandAction::Help => {
            print_usage();
            Ok(())
        }
        CommandAction::Version => {
            println!("hearthr {VERSION}");
            Ok(())
        }
        CommandAction::Install(args) => execute_install(*args),
        CommandAction::Uninstall(target) => execute_lifecycle(target, |svc| svc.uninstall()),
        CommandAction::Start(target) => execute_lifecycle(target, |svc| svc.start()),
        CommandAction::Stop(target) => execute_lifecycle(target, |svc| svc.stop()),
        CommandAction::Run(target) => execute_run(target),
        CommandAction::Status(args) => execute_status(args),
        CommandAction::Logs(args) => execute_logs(args),
    }
}

fn execute_install(args: InstallArgs) -> Result<(), String> {
    let name = args
        .name
        .ok_or_else(|| "service name is required (--name or positional)".to_string())?;
    let program = args
        .program
        .ok_or_else(|| "--program <path> is required for install".to_string())?;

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

    let (_, state) = builder.install(args.env_pairs)?;
    print_state(&state, args.json)
}

fn build_healthcheck(
    http: Option<String>,
    tcp: Option<String>,
    cmd: Option<String>,
    cmd_args: Vec<String>,
    interval: Option<u64>,
    timeout: Option<u64>,
    retries: Option<u32>,
) -> Result<Option<Healthcheck>, String> {
    let kind_count =
        usize::from(http.is_some()) + usize::from(tcp.is_some()) + usize::from(cmd.is_some());
    if kind_count > 1 {
        return Err(
            "specify at most one of --healthcheck-http, --healthcheck-tcp, or --healthcheck-cmd"
                .into(),
        );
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

fn execute_lifecycle(
    target: TargetArgs,
    op: impl FnOnce(&Service) -> Result<ServiceState, String>,
) -> Result<(), String> {
    let data_dir = resolve_target_dir(target.name.as_deref(), target.data_dir)?;
    let service = Service::load(data_dir)?;
    let state = op(&service)?;
    print_state(&state, target.json)
}

/// The launcher verb the installed artifacts name: fetch the provider's
/// fresh lease (when configured) and hand this process over to the app.
/// On unix the exec replaces the process, so the OS manager tracks the
/// app itself; the values never touch argv, a file, or this output.
fn execute_run(target: TargetArgs) -> Result<(), String> {
    let data_dir = resolve_target_dir(target.name.as_deref(), target.data_dir)?;
    let service = Service::load(data_dir)?;
    let code = hearthr::launch_service(service.spec())?;
    if code != 0 {
        return Err(format!("the service process exited with code {code}"));
    }
    Ok(())
}

fn execute_status(args: StatusArgs) -> Result<(), String> {
    let data_dir = resolve_target_dir(args.target.name.as_deref(), args.target.data_dir)?;
    let service = Service::load(data_dir)?;
    let state = service
        .status()
        .ok_or_else(|| "no OS service runner on this machine".to_string())?;
    print_state(&state, args.target.json)
}

fn execute_logs(args: LogsArgs) -> Result<(), String> {
    let data_dir = resolve_target_dir(args.name.as_deref(), args.data_dir)?;
    let service = Service::load(data_dir)?;
    if args.rotate {
        // `--rotate` is the operator asking for rotation now, not a size
        // threshold to evaluate; a live writer re-attaches to the fresh
        // active file before its next write.
        let rotated = service.rotate_logs_now()?;
        if rotated {
            eprintln!("rotated {}", service.spec().log_path().display());
        }
    }
    let lines = service.read_logs(args.lines)?;
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn resolve_target_dir(name: Option<&str>, data_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(dir) = data_dir {
        return Ok(dir);
    }
    if let Some(service_name) = name {
        return Ok(Service::default_data_dir(service_name));
    }
    Err("either --data-dir <path> or --name <name> is required".into())
}

fn print_state(state: &ServiceState, as_json: bool) -> Result<(), String> {
    if as_json {
        let json = serde_json::to_string_pretty(state)
            .map_err(|err| format!("serializing state: {err}"))?;
        println!("{json}");
        return Ok(());
    }

    println!("kind: {}", state.kind);
    println!("unit: {}", state.unit);
    println!("installed: {}", state.installed);
    println!("running: {}", state.running);
    if let Some(ref health) = state.health {
        let detail = health.detail.as_deref().unwrap_or("");
        println!(
            "healthy: {} (attempts={}, latency_ms={}, detail={})",
            health.healthy, health.attempts, health.latency_ms, detail
        );
    }
    if let Some(ref detail) = state.detail {
        println!("detail: {detail}");
    }
    Ok(())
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

fn print_usage() {
    println!(
        "hearthr {VERSION} — cross-platform user service manager\n\
         \n\
         USAGE:\n\
         \thearthr <SUBCOMMAND> [OPTIONS]\n\
         \n\
         SUBCOMMANDS:\n\
         \tinstall     Register and start a service\n\
         \tuninstall   Stop, unregister, and remove artifacts\n\
         \tstart       Start an installed service\n\
         \tstop        Stop a running service\n\
         \trun         Launcher verb for installed artifacts: fetch the env\n\
         \t            provider's fresh values and exec the service app\n\
         \tstatus      Show service registration, running, and health status\n\
         \tlogs        Tail or rotate service log files\n\
         \n\
         \tTARGETING (for uninstall/start/stop/run/status/logs):\n\
         \t--name <NAME>        Resolve default platform data directory for service\n\
         \t--data-dir <PATH>    Explicit service data directory\n\
         \t--json               Emit JSON output (status/lifecycle commands)\n\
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
    );
}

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
            parse_cli(&to_args(&["uninstall", "mydoor"])).unwrap(),
            CommandAction::Uninstall(_)
        ));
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
