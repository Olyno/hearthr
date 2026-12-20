# hearthr

Keep the ember alive: register a named background process with the
operating system's own service manager — a **systemd user unit** on
Linux, a **launchd LaunchAgent** on macOS, a **Task Scheduler task** on
Windows — and drive it through the platform's native control tool.

## Quickstart — one name, one sentence

```rust
use hearthr::Service;
use std::time::Duration;

// The three OS identifiers are derived from the single name; the data
// dir lands in the platform's conventional home (XDG / Application
// Support / %APPDATA%). The launch environment arrives as pairs at the
// call site — the crate never stores a secret.
let (door, state) = Service::define("mydoor")
    .program("/home/me/.local/bin/mydoor")
    .args(["--port", "8765"])
    .install(vec![("MYDOOR_TOKEN".to_string(), "s3cr3t".to_string())])?;

assert!(state.installed);
door.wait_for_running(Duration::from_secs(10)); // green dot is real
door.sync_env(vec![("MYDOOR_TOKEN".to_string(), "rotated".to_string())], true)?;
door.stop()?;
door.uninstall()?; // every trace of the secret goes with it
# Ok::<(), String>(())
```

Need exact control over what the OS registers? Every derivation is
overridable — `.systemd_unit("my-endpoint")`, `.job_label("com.example.endpoint")`,
`.task_name("My Endpoint")`, `.reverse_domain("com.example")`,
`.data_dir(...)`, `.env_file(...)`, `.windows_env_drop(["TOKEN"])`. And
`Service::spec()` hands back the plain `ServiceSpec` for the low-level
functions below.

## The low road: explicit everything

The high-level `Service` is the ergonomic roof; the explicit contract
remains canonical. A `ServiceSpec` spells all three platform names, the
program, and the paths, and the free functions drive it:

```rust
use hearthr::{install, uninstall, ServiceSpec, UnitId};

let spec = ServiceSpec {
    id: UnitId {
        systemd: "mydoor.service".into(),
        launchd: "com.example.mydoor".into(),
        windows: "My Door".into(),
    },
    display_name: "My door endpoint".into(),
    binary: "/home/me/.local/bin/mydoor".into(),
    args: vec!["--port".into(), "8765".into()],
    unix_args: vec![],          // extra flags for the unix units
    windows_args: vec![],       // extra flags for the task wrapper
    windows_env_drop: vec![],   // env names cmd quoting cannot promise
    env_file: "/home/me/.local/share/mydoor/launch.env".into(),
    data_dir: "/home/me/.local/share/mydoor".into(),
};
let env = vec![("MYDOOR_TOKEN".to_string(), "s3cr3t".to_string())];
let state = install(&spec, &env)?; // probes back: kind, unit, installed, running
```

Lifecycle verbs: `install`, `uninstall`, `set_running`, `sync_launch_env`
(re-render the environment and bounce only if up and allowed), `restart`
(the safe bounce: the manager must attest the unit down before a start
runs — a refused stop is a refusal, never a silent double launch),
`register` (re-ask the manager from the record alone, the repair for a
manager that forgot a registration), `reconcile_status` (the closed
status vocabulary below, asked without writing anything), `probe`,
`installed`, `detect` (adapter for this machine, `None` on machines
without a runner — the caller keeps supervising its child, the default
posture; `runner_available` is the same law as a yes/no for callers that
must refuse rather than assume).

`Service::load(data_dir)` rehydrates a handle from the spec file a
previous install left behind — a second command of the same app drives
the service the first one installed without carrying the spec around.

### The spec, field by field

| field | what it is |
| --- | --- |
| `id` | the names the three OS runners know this service by: `id.systemd` (unit file name, `mydoor.service`), `id.launchd` (reverse-DNS job label, `com.example.mydoor`), `id.windows` (free-text Task Scheduler name, `My Door`). Each platform spells identifiers in its own grammar; none of them may drift — a service registered under one name must not answer under another. |
| `display_name` | the human one-liner the unit carries as its description (`Description=` in the systemd unit). |
| `binary` | the program to run, **absolute path required**: the OS manager's cwd is nobody's app directory, and the path must resolve after the installing app is gone (a published location, never a build dir). |
| `args` | the common command line: `binary + args` on every platform. |
| `unix_args` | extra argv appended **only** on systemd/launchd — flags whose meaning relies on the launch env being a file/dict the unit re-reads. Never reach the Windows wrapper. |
| `windows_args` | extra argv appended **only** in the task wrapper — Windows-only flags (a tray flag). Never reach the unix units. |
| `windows_env_drop` | env **names** excluded from the Windows wrapper only (they still land in the env file and the other adapters). cmd's `set "K=V"` grammar cannot promise some values verbatim; since 0.1 an unsafe value fails the install at preflight instead, so this list is the opt-out for names you know are unsafe or unneeded on Windows. |
| `env_file` | the 0600 `launch.env` holding the launch environment as `KEY="value"` lines. On systemd the unit references it via `EnvironmentFile=` and re-reads it at every start (that's why the unit itself stays secret-free and world-readable); on every platform it is written, because it is the caller's re-render source of truth for `sync_launch_env` and repair. Uninstall removes it. |
| `data_dir` | the per-service home the install owns: the spec file (`hearthr-service.json`, what `Service::load` rehydrates), the Windows artifacts (wrapper `.cmd`, task `.xml` — the scheduler keeps no readable copy), and the stderr log the launchd/Windows artifacts point into. Uninstall removes the record, the artifacts, and the launch environment it wrote; the log files themselves — the app's own output, bounded by the rotation policy — outlive the uninstall unless you remove them. |
| `healthcheck` | optional readiness/liveness probe (HTTP URL, TCP address, or command + argv, with interval/timeout/retries). It does not decide whether the service runs — it splits the manager's *up* answer into `healthy` and `unhealthy` for whoever asks `status`. |
| `log_rotation` | optional bounded rotation for the service log: max bytes per file, max retained files, optional dedicated log dir. Every adapter steers the service's stderr into that log, and `logs` reads it from there. |
| `env_provider_cmd` | optional leased-environment provider: a command + argv run at launch time whose stdout is the `KEY=VALUE` lease for this start. Its values never enter a unit file, plist, task XML, or the persisted record. |
| `launcher` | the executable the OS starts on every launch while a provider is configured: it fetches the lease afresh and hands the app the values in memory (for a CLI install, `hearthr run --data-dir <dir>` itself). Unused without a provider — that service launches the app directly, as it always has. |

The final command line is `binary + args + unix_args` on unix and
`binary + args + windows_args` on Windows. Secrets never ride argv —
they ride `env_file`. Not spelled out in the spec: the launch
environment itself (never stored by the crate, arriving as pairs at
every install/sync), and the restart policy (fixed law per adapter:
`Restart=on-failure` + rate ceiling, `KeepAlive` +
`ThrottleInterval`, `RestartOnFailure` — not a knob).

## The CLI: `hearthr` as a command

The same laws, addressable from a shell. A target is named by
`--data-dir <dir>` or by bare name (`mydoor`), which resolves the
platform's default data home — the same rule `Service::default_data_dir`
applies, so install by name and follow-up by name find the same record.

| verb | what it does |
| --- | --- |
| `install <name> --program <path> [--arg …] [--env K=V …] [--env-provider <prog> [--env-provider-arg …]] [--launcher <path>] [--healthcheck-http/-tcp/-cmd …] [--log-dir/-max-bytes/-max-files …] [--data-dir <dir> …]` | render the artifacts, register them, and start the unit. With a provider configured, the unit names the launcher, not the app, and no lease value is rendered anywhere. |
| `start` / `stop` | ask the manager to bring the unit up / down. |
| `restart` | the safe bounce. Up: the stop must complete (a refused stop ends the restart right there — no start was attempted, no second instance exists); down or unknown: exactly one start. Never a duplicate launch. |
| `register` | re-ask the manager from the record and artifacts already on disk — the repair for a manager that forgot the unit. It cannot invent secrets, so when the artifacts themselves are gone it refuses and points at `install`. |
| `run` | the launcher verb the provider units name: fetch a fresh lease and hand this process over to the app (values never touch argv or a file). |
| `status` | the reconciled verdict — see the vocabulary below — with the live facts under it. Read-only. |
| `logs [--lines N] [--rotate]` | read the service log's tail — every adapter steers the service's stderr into that file; `--rotate` rotates now on request. |
| `uninstall` | unregister and erase every trace of the launch environment. Idempotent: a target already uninstalled is the clean slate it asked for. |
| `help` / `version` | usage / version. |

### The status vocabulary

`status` answers one word from a closed set, and says it the same way in
prose, in JSON, and in the exit code:

| word | meaning |
| --- | --- |
| `running` | registered, up, no healthcheck contradicts it. |
| `healthy` / `unhealthy` | up, and the configured healthcheck passes / fails. |
| `stopped` | registered with the manager, currently down. |
| `not_installed` | nothing is registered at this target. |
| `stale_registration` | the record and the machine disagree — artifacts erased, the manager forgot the unit, or a refused unregister left its retry record. The answer names the repair (`install`, `register`, or finishing the `uninstall`). |
| `repair_failed` | a `register` repair ran and the manager refused it. |

A machine with **no service manager** answers none of these. Absence of
a manager is a refusal (`manager_unavailable`), never a state — least of
all "stopped" — and where no manager exists the app keeps its own child
supervision.

### The `--json` contract and the exit codes

With `--json`, every verb — success and failure alike, even an argument
refusal — prints **exactly one** parseable JSON object on stdout:

```json
{ "ok": true, "status": "running", "detail": null, "state": { "kind": "systemd-user", "unit": "mydoor.service", "installed": true, "running": true, "health": null, "detail": null } }
```

`logs --json` adds a `lines` array; verbs that act answer with the state
they landed in. On success nothing else rides stdout and stderr is
silent; on failure the same object lands on stdout and one `error:` line
(the actionable message) rides stderr. Messages name paths, verbs, and
the OS's own words — never a secret value.

The exit code is a stable class table:

| code | class | meaning |
| --- | --- | --- |
| 0 | success | the verb did its thing (`status`: `running`/`healthy`). |
| 1 | `failed` | the manager or an I/O step refused. |
| 2 | `invalid_arguments` | nothing ran. |
| 3 | `corrupt_state` | the persisted record is unreadable. |
| 4 | `manager_unavailable` | no service manager here, or it did not answer — never reported as any state. |
| 5 | `not_installed` | nothing registered at the target. |
| 6 | `stopped` | `status` only: registered, down. |
| 7 | `unhealthy` | `status` only: up but the healthcheck fails. |
| 8 | `stale_registration` | record and machine disagree; the message names the repair. |
| 9 | `repair_failed` | `register` ran and the manager refused. |
| 10 | `restart_failed` | the restart's stop was refused — guaranteed no second instance was launched. |

### Static environment vs leased environment

Two ways the launch environment arrives, and they differ exactly where
secrets live. **Static** (`--env K=V`): the pairs are rendered at
install time into the 0600 env file (systemd references it by path;
launchd/Windows render it inline into their own 0600 artifacts), and
`sync_env` re-renders and bounces. **Leased** (`--env-provider`): a
command runs at *launch* time through the launcher (`hearthr run`), and
its output lives only in the launched process's memory — no unit, plist,
task XML, spec file, or log ever holds a lease value, and every restart
picks up the current lease without a re-render. A configured healthcheck
and the log-rotation policy are per-service options either way.

### Migration notes

A record written by 0.1 loads unchanged under 0.2: every 0.2 spec
addition (`healthcheck`, `log_rotation`, `env_provider_cmd`, `launcher`)
is an optional field that defaults to absent at load time, and a record
without them installs, runs, and uninstalls exactly as it always did —
no re-install required to stay manageable. The 0.2 additions are
per-service options chosen at `install` time (CLI flags or builder
methods); nothing an older install left behind changes behavior, and no
0.1 verb, flag, or file layout was removed. What 0.2 adds on top: the
`register` and `restart` verbs, name-addressed targets, reconciliation
as the `status` answer, and the `--json` / exit-code contract above —
all of them new surface, none of them a change to what a spec file
means.

## What this crate deliberately is not

- **Not a secret store.** The launch environment arrives as a pair list.
  hearthr writes the files the OS manager reads (0600 for any artifact
  holding a value; unit files stay world-readable and name the env file
  only by path, on systemd). Which secret lives where (OS keyring,
  vault, nowhere) is the caller's law.
- **No shell, ever.** Every OS call is program + argv (`Command`). The
  injection floor: a path with a space, an `&` inside a value, a `$` in
  a systemd unit — quoted per the platform's grammar or filtered by
  `windows_env_drop`, tested in both directions.
- **Not a supervisor.** The OS restarts what crashes
  (`Restart=on-failure` + rate ceiling, `ThrottleInterval`,
  `RestartOnFailure`). The retry ladder that answers to humans belongs to
  the caller.

## Design law, in three lines

1. Artifact **generation is pure** — every adapter testable on any
   machine; nothing touches the OS until a lifecycle call asks it.
2. The **artifact file is installed-ness** — a `stat`, not an OS query.
3. **Reinstall is idempotent**; uninstall removes every trace of the
   launch environment; a lenient first step (`bootout`, `/End`) makes a
   clean slate even where the OS never saw the job.

## Tests and CI

`cargo test` runs 105 unit tests plus 2 doc examples (builder name
derivation and overrides, unit/plist/wrapper content grammar, quoting
survival, preflight rejection of what a platform grammar cannot carry,
lifecycle ordering through an injected recorder, detection branches per
named OS, file modes on unix) and the Linux subprocess integration
suites: the recoverable lifecycle against a manager shim, the full CLI
contract against a **stateful** fake manager (every verb, every status
word, every exit code, one JSON object per answer, and the duplicate-
launch law proven from the manager's own call log), provider-launch
leases, readiness, and live logs.

The one suite that spares no pretense is `native_journey`: it packages
the crate, `cargo install`s the binary from the unpacked package, and
drives that installed CLI and a clean downstream crate against the
machine's **real** service manager — legacy record upgraded by a live
update, readiness and leased credentials through a provider, rotation
while live, crash respawn, provider-failure recovery, a stopped service
that stays stopped across a sync, uninstall, and a residue scan that
must find nothing left under the run's own names. A machine without a
live manager fails the suite; it never skips it. Run it with
`cargo test --test native_journey -- --test-threads=1`.

CI gates `fmt --check` and `clippy -D warnings`; `test` on ubuntu +
macOS + windows (the journey included — ubuntu runners wake the user's
systemd instance for it); a per-OS `native-journey` job whose evidence
line (compiler, OS, declared minimum Rust, the registrations the run
owned) uploads as an artifact; an `msrv` job compiling every target on
the declared floor (1.78); and a `package` job building the shipped
tarball's own tree.

## Provenance

Extracted and generalized from the service installer of a production
desktop application. The product couplings that lived beside these
rules — the caller's secret storage, binary publishing, and
product-specific launch flags — are policy, and stayed with that
application.

## License

Apache-2.0.
