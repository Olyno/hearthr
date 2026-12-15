//! External secret/environment provider hook in pure `std`.
//!
//! Invokes a configured provider executable directly (never via a shell),
//! parses `KEY=VALUE` or JSON environment output over stdout pipe, and
//! returns pairs wrapped in [`ResolvedEnv`] whose `Debug` output and
//! [`RedactedEnvPair`] summaries never expose secret values.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Default timeout in seconds for an external env provider command.
pub const DEFAULT_PROVIDER_TIMEOUT_SECS: u64 = 10;

/// Constant placeholder used wherever a secret value is redacted.
pub const REDACTED_VALUE: &str = "<redacted>";

const POLL_SLEEP_MS: u64 = 10;

fn default_provider_timeout_secs() -> u64 {
    DEFAULT_PROVIDER_TIMEOUT_SECS
}

/// Configuration for an external command that yields environment pairs at runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvProviderCmd {
    /// Executable path or program name (invoked directly without a shell).
    pub program: String,
    /// Arguments passed directly to the provider executable.
    #[serde(default)]
    pub args: Vec<String>,
    /// Maximum seconds to wait before terminating the provider process.
    #[serde(default = "default_provider_timeout_secs")]
    pub timeout_secs: u64,
}

impl EnvProviderCmd {
    /// Construct a provider command with default timeout.
    pub fn new(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            timeout_secs: DEFAULT_PROVIDER_TIMEOUT_SECS,
        }
    }

    /// Override the maximum execution timeout in seconds.
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
}

/// A redacted `(key, "<redacted>")` pair safe to print, serialize, or log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactedEnvPair {
    /// Environment variable name.
    pub key: String,
    /// Constant redaction marker (`<redacted>`).
    pub value: String,
}

/// Environment pairs resolved from an external provider.
///
/// `Debug` formatting always redacts values so secret material cannot leak
/// into logs or panic messages.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedEnv {
    pairs: Vec<(String, String)>,
}

impl fmt::Debug for ResolvedEnv {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted: Vec<(&str, &str)> = self
            .pairs
            .iter()
            .map(|(key, _)| (key.as_str(), REDACTED_VALUE))
            .collect();
        formatter
            .debug_struct("ResolvedEnv")
            .field("pairs", &redacted)
            .finish()
    }
}

impl ResolvedEnv {
    /// Wrap raw pairs in a redacted-debug container.
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self { pairs }
    }

    /// Number of resolved environment entries.
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether zero environment entries were returned.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Names of all resolved keys, in order.
    pub fn keys(&self) -> Vec<&str> {
        self.pairs.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Return redacted summaries safe for logging or CLI display.
    pub fn redacted(&self) -> Vec<RedactedEnvPair> {
        redact_pairs(&self.pairs)
    }

    /// Borrow the raw `(key, value)` pairs for in-memory process injection.
    pub fn pairs(&self) -> &[(String, String)] {
        &self.pairs
    }

    /// Consume and return the raw `(key, value)` pairs for in-memory use.
    pub fn into_pairs(self) -> Vec<(String, String)> {
        self.pairs
    }
}

/// Convert raw environment pairs into redacted summaries without keeping any values.
pub fn redact_pairs(pairs: &[(String, String)]) -> Vec<RedactedEnvPair> {
    pairs
        .iter()
        .map(|(key, _)| RedactedEnvPair {
            key: key.clone(),
            value: REDACTED_VALUE.to_string(),
        })
        .collect()
}

/// Merge `base` and `leased` pairs, allowing `leased` entries to override matching keys.
pub fn merge_env_pairs(
    base: &[(String, String)],
    leased: &[(String, String)],
) -> Vec<(String, String)> {
    let mut merged = Vec::with_capacity(base.len() + leased.len());
    for (key, value) in base {
        if let Some((_, override_val)) = leased.iter().rev().find(|(lkey, _)| lkey == key) {
            merged.push((key.clone(), override_val.clone()));
        } else {
            merged.push((key.clone(), value.clone()));
        }
    }
    for (key, value) in leased {
        if !merged.iter().any(|(existing, _)| existing == key) {
            merged.push((key.clone(), value.clone()));
        }
    }
    merged
}

/// Execute `cmd` directly (without a shell) and parse its stdout into [`ResolvedEnv`].
///
/// Secret values are never logged or included in error messages.
pub fn fetch_env_pairs(cmd: &EnvProviderCmd) -> Result<ResolvedEnv, String> {
    if cmd.program.trim().is_empty() {
        return Err("env provider program is empty".into());
    }

    let mut child = ProcessCommand::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("spawning env provider {}: {err}", cmd.program))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let timeout = Duration::from_secs(cmd.timeout_secs.max(1));
    let deadline = Instant::now() + timeout;

    std::thread::scope(|scope| {
        let out_handle = scope.spawn(move || read_pipe_bytes(stdout));
        let err_handle = scope.spawn(move || read_pipe_bytes(stderr));

        let status = loop {
            match child.try_wait() {
                Ok(Some(exit)) => break Ok(exit),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!("env provider {} timed out", cmd.program));
                    }
                    std::thread::sleep(Duration::from_millis(POLL_SLEEP_MS));
                }
                Err(err) => break Err(format!("waiting for env provider {}: {err}", cmd.program)),
            }
        };

        let out_bytes = out_handle.join().unwrap_or_default();
        let err_bytes = err_handle.join().unwrap_or_default();

        let exit = status?;
        if !exit.success() {
            let err_text = String::from_utf8_lossy(&err_bytes);
            let detail = err_text.trim();
            if detail.is_empty() {
                return Err(format!("env provider {} exited {exit}", cmd.program));
            }
            return Err(format!(
                "env provider {} exited {exit}: {detail}",
                cmd.program
            ));
        }

        let out_text = String::from_utf8(out_bytes)
            .map_err(|_| format!("env provider {} produced non-UTF-8 output", cmd.program))?;
        let pairs = parse_env_output(&out_text)?;
        Ok(ResolvedEnv { pairs })
    })
}

/// Spawn `binary` directly with `base_env` merged with optional `provider` leases in memory.
///
/// Returns the child handle and redacted summaries of every injected environment key.
pub fn spawn_with_env_provider(
    binary: &Path,
    args: &[String],
    base_env: &[(String, String)],
    provider: Option<&EnvProviderCmd>,
) -> Result<(Child, Vec<RedactedEnvPair>), String> {
    let leased = match provider {
        Some(cmd) => fetch_env_pairs(cmd)?.into_pairs(),
        None => Vec::new(),
    };
    let merged = merge_env_pairs(base_env, &leased);
    let redacted = redact_pairs(&merged);

    let mut command = ProcessCommand::new(binary);
    command.args(args);
    for (key, value) in &merged {
        command.env(key, value);
    }

    let child = command
        .spawn()
        .map_err(|err| format!("spawning {}: {err}", binary.display()))?;
    Ok((child, redacted))
}

fn read_pipe_bytes(pipe: Option<impl Read>) -> Vec<u8> {
    let Some(mut reader) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    buf
}

fn parse_env_output(raw: &str) -> Result<Vec<(String, String)>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if trimmed.starts_with('{') {
        let map: BTreeMap<String, String> = serde_json::from_str(trimmed)
            .map_err(|_| "invalid JSON object from env provider".to_string())?;
        let mut pairs = Vec::with_capacity(map.len());
        for (key, value) in map {
            validate_env_key(&key)?;
            pairs.push((key, value));
        }
        return Ok(pairs);
    }

    if trimmed.starts_with('[') {
        let list: Vec<(String, String)> = serde_json::from_str(trimmed)
            .map_err(|_| "invalid JSON pair array from env provider".to_string())?;
        for (key, _) in &list {
            validate_env_key(key)?;
        }
        return Ok(list);
    }

    parse_dotenv_lines(trimmed)
}

fn parse_dotenv_lines(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let stripped = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            return Err(format!(
                "malformed line {} in env provider output (expected KEY=VALUE)",
                idx + 1
            ));
        };

        let key = raw_key.trim();
        validate_env_key(key)?;
        let value = unquote_env_value(raw_val.trim(), idx + 1)?;
        pairs.push((key.to_string(), value));
    }
    Ok(pairs)
}

fn validate_env_key(key: &str) -> Result<(), String> {
    if key.is_empty()
        || key.contains('=')
        || key.contains('\0')
        || key.chars().any(char::is_whitespace)
    {
        return Err(format!("invalid env key in provider output: {key:?}"));
    }
    Ok(())
}

fn unquote_env_value(raw: &str, line_number: usize) -> Result<String, String> {
    if raw.starts_with('"') {
        if !raw.ends_with('"') || raw.len() < 2 {
            return Err(format!(
                "unterminated double-quoted value on line {line_number} of env provider output"
            ));
        }
        let inner = &raw[1..raw.len() - 1];
        return unescape_double_quoted(inner);
    }

    if raw.starts_with('\'') {
        if !raw.ends_with('\'') || raw.len() < 2 {
            return Err(format!(
                "unterminated single-quoted value on line {line_number} of env provider output"
            ));
        }
        return Ok(raw[1..raw.len() - 1].to_string());
    }

    Ok(raw.to_string())
}

fn unescape_double_quoted(inner: &str) -> Result<String, String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_env_debug_and_redacted_never_expose_secret_values() {
        let resolved = ResolvedEnv::from_pairs(vec![
            ("API_TOKEN".into(), "super-secret-lease-123".into()),
            ("DB_PASS".into(), "hunter2".into()),
        ]);

        let debug_text = format!("{resolved:?}");
        assert!(!debug_text.contains("super-secret-lease-123"));
        assert!(!debug_text.contains("hunter2"));
        assert!(debug_text.contains("API_TOKEN"));
        assert!(debug_text.contains(REDACTED_VALUE));

        let redacted = resolved.redacted();
        assert_eq!(redacted.len(), 2);
        assert_eq!(redacted[0].key, "API_TOKEN");
        assert_eq!(redacted[0].value, REDACTED_VALUE);
        assert_eq!(redacted[1].key, "DB_PASS");
        assert_eq!(redacted[1].value, REDACTED_VALUE);
    }

    #[test]
    fn parse_env_output_supports_json_and_dotenv_lines() {
        let json_obj = parse_env_output(r#"{"LEASE_KEY":"secretA","REGION":"us-east"}"#).unwrap();
        assert_eq!(
            json_obj,
            vec![
                ("LEASE_KEY".into(), "secretA".into()),
                ("REGION".into(), "us-east".into())
            ]
        );

        let dotenv = parse_env_output(
            "# comment\nexport TOKEN=\"abc\\\"def\\\\g\"\nPLAIN=hello\nSINGLE='x y'\n",
        )
        .unwrap();
        assert_eq!(
            dotenv,
            vec![
                ("TOKEN".into(), "abc\"def\\g".into()),
                ("PLAIN".into(), "hello".into()),
                ("SINGLE".into(), "x y".into())
            ]
        );
    }

    #[test]
    fn parse_errors_never_echo_secret_lines() {
        let err = parse_env_output("SECRET_VALUE_WITHOUT_EQUALS").unwrap_err();
        assert!(!err.contains("SECRET_VALUE_WITHOUT_EQUALS"));
        assert!(err.contains("malformed line 1"));
    }

    #[cfg(unix)]
    #[test]
    fn fetch_env_pairs_runs_provider_and_enforces_timeout() {
        let cmd = EnvProviderCmd::new("printf", ["LEASE_TOKEN=ephemeral-999\n"]);
        let resolved = fetch_env_pairs(&cmd).unwrap();
        assert_eq!(resolved.keys(), vec!["LEASE_TOKEN"]);
        assert_eq!(
            resolved.pairs(),
            &[("LEASE_TOKEN".into(), "ephemeral-999".into())]
        );
        assert_eq!(resolved.redacted()[0].value, REDACTED_VALUE);

        let slow = EnvProviderCmd::new("sleep", ["5"]).timeout_secs(1);
        let err = fetch_env_pairs(&slow).unwrap_err();
        assert!(err.contains("timed out"));
    }

    #[test]
    fn merge_env_pairs_overrides_base_keys_with_leased_values() {
        let base = vec![("A".into(), "old".into()), ("B".into(), "keep".into())];
        let leased = vec![("A".into(), "fresh".into()), ("C".into(), "added".into())];
        assert_eq!(
            merge_env_pairs(&base, &leased),
            vec![
                ("A".into(), "fresh".into()),
                ("B".into(), "keep".into()),
                ("C".into(), "added".into()),
            ]
        );
    }
}
