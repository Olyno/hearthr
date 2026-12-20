use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::env_provider::EnvProviderCmd;
use crate::healthcheck::{HealthStatus, Healthcheck};
use crate::log_rotation::LogRotation;

/// The names the three OS runners know this service by. Each platform
/// spells identifiers in its own grammar (a unit file stem, a reverse-DNS
/// label, a free-text task name), so the spec carries all three rather
/// than deriving them from a stem no platform agrees on. None of them
/// derives from a moving app identifier: a service registered under one
/// name must not answer under another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitId {
    /// systemd user unit file name, e.g. `mydoor.service`.
    pub systemd: String,
    /// launchd job label, e.g. `com.example.mydoor`.
    pub launchd: String,
    /// Task Scheduler task name, e.g. `MyApp Door`.
    pub windows: String,
}

/// What the service must run and with what arguments. Every path is
/// resolved by the caller at install time; the artifact templates
/// interpolate nothing but these.
///
/// The credential is deliberately absent: the launch environment arrives
/// as a pair list at install/sync time, and the secret's own storage (an
/// OS keyring, a vault, anywhere) is the caller's policy. `hearthr` only
/// carries it down to the files the OS manager reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSpec {
    /// The per-platform names.
    pub id: UnitId,
    /// Human-readable one-liner the unit carries as its description.
    pub display_name: String,
    /// The binary the service runs — a path the OS will still resolve
    /// after the installing app is gone (a stable, published location;
    /// never a build directory that a rebuild empties).
    pub binary: PathBuf,
    /// The service's command line, minus any credential.
    pub args: Vec<String>,
    /// Extra argv appended only on the unix units: flags whose meaning
    /// relies on the launch environment being a 0600 file the unit
    /// re-reads (e.g. `--key-watch <env_file>`, `--no-keystore`).
    #[serde(default)]
    pub unix_args: Vec<String>,
    /// Extra argv appended only on the Windows wrapper (e.g. a tray flag
    /// every platform's door carries but the unix ones receive through
    /// [`ServiceSpec::unix_args`]).
    #[serde(default)]
    pub windows_args: Vec<String>,
    /// Environment names that must not reach the Windows task
    /// environment: values whose characters cmd's quoting cannot promise
    /// to carry verbatim, and any secret the wrapper's on-disk form
    /// should not hold. The pair list arrives complete; this is the
    /// Windows filter, applied by the wrapper renderer.
    #[serde(default)]
    pub windows_env_drop: Vec<String>,
    /// The 0600 file holding the endpoint launch environment: systemd's
    /// `EnvironmentFile=`, and the pair list the other adapters render
    /// inline from. It exists even where the OS format carries the pairs
    /// itself — it is the caller's re-render source of truth.
    pub env_file: PathBuf,
    /// The caller-owned data dir: holds the spec file the install leaves
    /// behind, the Windows artifacts, and the service's stderr log.
    pub data_dir: PathBuf,
    /// Optional readiness/liveness healthcheck probe configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Healthcheck>,
    /// Optional bounded log-rotation policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_rotation: Option<LogRotation>,
    /// Optional external command invoked at runtime to resolve leased
    /// environment pairs without embedding secrets into unit/plist/XML files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_provider_cmd: Option<EnvProviderCmd>,
    /// The executable the OS starts on every service launch while an
    /// [`EnvProviderCmd`] is configured: it runs the provider afresh at
    /// each start and hands the app the values in memory, so the native
    /// artifact never carries one. For a CLI install this is the CLI
    /// itself (`hearthr run --data-dir <dir>`); a library install names
    /// a stable per-user binary that embeds this crate's launcher
    /// ([`crate::launch_service`]). Unused when no provider is
    /// configured — that service launches the app directly, as it always
    /// has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<PathBuf>,
}

impl ServiceSpec {
    /// The exec words for a unix unit: binary, args, unix extras.
    pub(crate) fn unix_exec(&self) -> Vec<String> {
        let mut words = vec![self.binary.to_string_lossy().into_owned()];
        words.extend(self.args.iter().cloned());
        words.extend(self.unix_args.iter().cloned());
        words
    }

    /// The exec words for the Windows wrapper: binary, args, windows
    /// extras.
    pub(crate) fn windows_exec(&self) -> Vec<String> {
        let mut words = vec![self.binary.to_string_lossy().into_owned()];
        words.extend(self.args.iter().cloned());
        words.extend(self.windows_args.iter().cloned());
        words
    }

    /// The argv the unix artifacts (`ExecStart=`, launchd
    /// `ProgramArguments`) name. With a provider configured the unit
    /// names the launcher instead of the app: the provider runs on every
    /// start and the credential is injected in memory, never rendered
    /// into the artifact. Without one the app itself is the target,
    /// exactly as before. (A provider without a launcher is refused by
    /// the install preflight; a hand-written artifact in that state
    /// falls back to the direct launch rather than inventing a path.)
    pub(crate) fn unix_launch(&self) -> Vec<String> {
        match self.launch_argv() {
            Some(words) => words,
            None => self.unix_exec(),
        }
    }

    /// The Windows sibling of [`unix_launch`](Self::unix_launch) for the
    /// wrapper's command line.
    pub(crate) fn windows_launch(&self) -> Vec<String> {
        match self.launch_argv() {
            Some(words) => words,
            None => self.windows_exec(),
        }
    }

    /// The launcher verb: `run --data-dir <dir>`, so the started
    /// launcher re-reads this very spec and takes the app's argv from
    /// it — nothing credential-shaped is interpolated here.
    fn launch_argv(&self) -> Option<Vec<String>> {
        self.env_provider_cmd.as_ref()?;
        let launcher = self.launcher.as_ref()?;
        Some(vec![
            launcher.to_string_lossy().into_owned(),
            "run".into(),
            "--data-dir".into(),
            self.data_dir.to_string_lossy().into_owned(),
        ])
    }

    /// The Windows-filtered launch environment: every pair except the
    /// names this spec declares cmd-unsafe. The rule is exact keys, never
    /// a prefix — a prefix would one day drop the bearer list itself.
    pub(crate) fn windows_env(&self, env: &[(String, String)]) -> Vec<(String, String)> {
        env.iter()
            .filter(|(key, _)| !self.windows_env_drop.iter().any(|drop| drop == key))
            .cloned()
            .collect()
    }

    /// The active log file path targeted by OS adapters and log rotation.
    /// Uses `log_rotation.log_dir` when set, otherwise `data_dir`.
    pub fn log_path(&self) -> PathBuf {
        let stem = self.id.systemd.trim_end_matches(".service");
        let dir = self
            .log_rotation
            .as_ref()
            .and_then(|rotation| rotation.log_dir.as_deref())
            .unwrap_or(self.data_dir.as_path());
        dir.join(format!("{stem}.log"))
    }
}

/// What a lifecycle call answers with. The UI branches on these fields
/// and never parses a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceState {
    /// Which OS runner owns the service: `systemd-user`, `launchd`,
    /// `schtasks`, or `none` when this machine has no adapter.
    pub kind: String,
    /// The unit/task identifier the OS knows it by (empty when `none`).
    pub unit: String,
    /// The artifact is registered.
    pub installed: bool,
    /// The OS reports the unit running right now (probed only when
    /// installed).
    pub running: bool,
    /// The OS's own words on a refusal or the last command's output.
    /// Shown as detail, never parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Healthcheck probe result when the service is running and configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthStatus>,
}

/// One OS command an adapter wants run: the program and its argv, never
/// a shell string — nothing in this crate goes through a command
/// interpreter, which is the injection floor the whole design keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    /// A command whose failure the sequence tolerates: `bootout` of a job
    /// that is not loaded and `/End` of a task that never ran are how an
    /// idempotent install starts from a clean slate, and the OS says no
    /// in its own words to a step nothing depends on.
    pub lenient: bool,
}

impl Command {
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Command {
        Command {
            program: program.into(),
            args,
            lenient: false,
        }
    }

    pub fn lenient(program: impl Into<String>, args: Vec<String>) -> Command {
        Command {
            program: program.into(),
            args,
            lenient: true,
        }
    }

    /// The command as one line, for logs and error messages only —
    /// never executed as a string.
    pub fn display(&self) -> String {
        format!("{} {}", self.program, self.args.join(" "))
    }
}

/// One file an adapter's install writes. `secret` files are created 0600
/// (owner-only); a unit file is never one, so its content can be
/// inspected by anything that can read `~/.config`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceFile {
    pub path: PathBuf,
    pub contents: String,
    pub secret: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v01_json_deserializes_with_default_v02_fields() {
        let legacy_json = r#"{
            "id": {
                "systemd": "mydoor.service",
                "launchd": "com.example.mydoor",
                "windows": "My Door"
            },
            "displayName": "My Door",
            "binary": "/usr/bin/mydoor",
            "args": ["--port", "8765"],
            "envFile": "/tmp/mydoor/launch.env",
            "dataDir": "/tmp/mydoor"
        }"#;
        let parsed: ServiceSpec = serde_json::from_str(legacy_json).unwrap();
        assert!(parsed.healthcheck.is_none());
        assert!(parsed.log_rotation.is_none());
        assert!(parsed.env_provider_cmd.is_none());
        assert!(parsed.launcher.is_none());
        assert_eq!(parsed.log_path(), PathBuf::from("/tmp/mydoor/mydoor.log"));
    }

    #[test]
    fn log_path_honors_custom_log_dir_when_configured() {
        let spec = ServiceSpec {
            id: UnitId {
                systemd: "mydoor.service".into(),
                launchd: "com.example.mydoor".into(),
                windows: "My Door".into(),
            },
            display_name: "My Door".into(),
            binary: PathBuf::from("/usr/bin/mydoor"),
            args: Vec::new(),
            unix_args: Vec::new(),
            windows_args: Vec::new(),
            windows_env_drop: Vec::new(),
            env_file: PathBuf::from("/tmp/mydoor/launch.env"),
            data_dir: PathBuf::from("/tmp/mydoor"),
            healthcheck: None,
            log_rotation: Some(LogRotation::new(1024, 3).with_log_dir("/var/log/mydoor")),
            env_provider_cmd: None,
            launcher: None,
        };
        assert_eq!(spec.log_path(), PathBuf::from("/var/log/mydoor/mydoor.log"));
    }
}
