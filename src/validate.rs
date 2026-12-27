//! The shared validation every mutating lifecycle pass runs **before**
//! it touches a single byte: the reloaded spec, the three platform ids,
//! the environment pairs, path ownership, and what each backend's
//! quoting grammar can actually carry.
//!
//! The rule this module encodes is simple: an install or sync either
//! finds everything it will write already acceptable, or it fails while
//! the previous state is still complete. A refusal must be about the
//! spec's content, never about a half-written file, so the checks sit
//! ahead of every write in [`crate::orchestration`] — the adapter's own
//! quoting preflight rides the same gate ([`crate::OsServiceRunner::validate`]).
//!
//! What a refusal covers:
//!
//! - **Path ownership.** No `..` component anywhere the install writes;
//!   a path component can never escape the service's data dir; the
//!   platform ids must be single, relative names — they are interpolated
//!   into the manager's own directory, and an absolute or traversing id
//!   would land someone else's file.
//! - **Symlink escapes.** A write target that already exists as a
//!   symlink is refused: following it would plant a secret or an
//!   artifact wherever the link points, outside the service's root.
//!   Existing directory components are canonicalized and required to
//!   stay inside the data dir, so a symlinked directory under the root
//!   cannot smuggle the launch-environment file elsewhere.
//! - **Backend quoting.** CR and LF end a line in every one of the
//!   grammars this crate writes (a systemd unit, a launchd plist, a
//!   task XML, an env file), so no id, exec word, display name, path,
//!   env key or env value may carry a control character. Env keys are
//!   held to `[A-Za-z_][A-Za-z0-9_]*`, the one spelling all three
//!   backends agree on.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use crate::spec::ServiceSpec;

/// Why a service spec file on disk did not come back as a spec. The
/// three answers are deliberately distinct: a *missing* file is the
/// clean slate an install or a completed uninstall leaves, an
/// *unreadable* one is the filesystem refusing the owner (a mode or a
/// link problem), and a *corrupt* one is content that was written but
/// cannot be parsed. Callers branch on these; they never infer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpecFileError {
    /// No spec file where the install would have left one.
    Missing {
        /// Where the spec was looked for.
        path: PathBuf,
    },
    /// The spec file exists but could not be read.
    Unreadable {
        /// The file that refused to open.
        path: PathBuf,
        /// The OS's own words.
        reason: String,
    },
    /// The spec file was read but is not a spec.
    Corrupt {
        /// The file whose content was not understood.
        path: PathBuf,
        /// The parser's own words.
        reason: String,
    },
}

impl fmt::Display for SpecFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpecFileError::Missing { path } => {
                write!(f, "no service spec file at {}", path.display())
            }
            SpecFileError::Unreadable { path, reason } => {
                write!(f, "cannot read spec file {}: {reason}", path.display())
            }
            SpecFileError::Corrupt { path, reason } => {
                write!(
                    f,
                    "corrupt spec file {}: {reason}; repair: uninstall the service \
                     (the retry record keeps it drivable) and install again",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for SpecFileError {}

/// The whole spec, as every mutating verb receives it: ids, exec words,
/// display text, and the paths the install will write under.
pub(crate) fn validate_spec(spec: &ServiceSpec) -> Result<(), String> {
    validate_ids(spec)?;
    validate_exec_words(spec)?;
    validate_paths(spec)
}

/// The launch-environment pairs, as they will be written verbatim into
/// the 0600 file every adapter renders from. A secret's value is never
/// echoed: a refusal names the key, not the value.
pub(crate) fn validate_env(env: &[(String, String)]) -> Result<(), String> {
    for (key, value) in env {
        if key.is_empty()
            || !key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "env key is not a valid name for every backend: {key:?}"
            ));
        }

        if has_control_chars(value) {
            return Err(format!(
                "env value for {key} carries a CR/LF or control character \
                 (it would forge a line in the launch-environment file)"
            ));
        }
    }
    Ok(())
}

fn validate_ids(spec: &ServiceSpec) -> Result<(), String> {
    // A unit name is one file name in the manager's own directory: an
    // absolute path replaces the joined path whole, a separator or a
    // `..` walks out of `~/.config/systemd/user`.
    let systemd = &spec.id.systemd;
    if systemd.is_empty() {
        return Err("systemd unit name is empty".into());
    }

    if !systemd.ends_with(".service") {
        return Err(format!("systemd unit name must end in .service: {systemd}"));
    }

    if systemd.contains('/') || systemd.contains('\\') || systemd == ".." || systemd == "." {
        return Err(format!(
            "systemd unit name must be one plain file name inside the unit directory: {systemd}"
        ));
    }
    reject_control("systemd unit name", systemd)?;

    // A job label becomes both a plist file name and a `gui/uid/label`
    // target: keep it to the reverse-DNS alphabet.
    let launchd = &spec.id.launchd;
    if launchd.is_empty()
        || !launchd
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || launchd.starts_with('.')
        || launchd.contains("..")
    {
        return Err(format!(
            "launchd job label must be a reverse-DNS name of [A-Za-z0-9._-]: {launchd}"
        ));
    }

    // A task name rides schtasks argv and the task XML.
    let windows = &spec.id.windows;
    if windows.is_empty()
        || windows.contains('/')
        || windows.contains('\\')
        || windows.contains(':')
        || windows.trim().is_empty()
    {
        return Err(format!(
            "task name must be a plain name without separators: {windows}"
        ));
    }
    reject_control("task name", windows)
}

fn validate_exec_words(spec: &ServiceSpec) -> Result<(), String> {
    reject_control("display name", &spec.display_name)?;
    reject_control_path("binary path", &spec.binary)?;
    if let Some(launcher) = &spec.launcher {
        reject_control_path("launcher path", launcher)?;
    }

    for word in spec
        .args
        .iter()
        .chain(&spec.unix_args)
        .chain(&spec.windows_args)
    {
        reject_control("exec word", word)?;
    }

    for key in &spec.windows_env_drop {
        reject_control("dropped env key", key)?;
    }
    Ok(())
}

fn validate_paths(spec: &ServiceSpec) -> Result<(), String> {
    reject_control_path("data dir", &spec.data_dir)?;
    reject_control_path("env file", &spec.env_file)?;
    reject_traversal("data dir", &spec.data_dir)?;
    reject_traversal("env file", &spec.env_file)?;

    // The launch environment is the file the whole install exists to
    // protect: it must live under the service's own root, through real
    // directories, not through a symlink pointing elsewhere.
    let parent = spec
        .env_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "env file must be a file inside the service data dir, not a bare name: {}",
                spec.env_file.display()
            )
        })?;
    if !starts_with_components(parent, &spec.data_dir) {
        return Err(format!(
            "env file {} must live inside the service data dir {}",
            spec.env_file.display(),
            spec.data_dir.display()
        ));
    }
    let root = deepest_existing(&spec.data_dir)
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| spec.data_dir.clone());
    let env_home = deepest_existing(parent)
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| parent.to_path_buf());
    if !env_home.starts_with(&root) {
        return Err(format!(
            "env file location {} escapes the service data dir {} (a symlinked \
             directory does not transfer ownership)",
            parent.display(),
            spec.data_dir.display()
        ));
    }
    // The file itself must not be a symlink either: writing through it
    // would plant the launch environment wherever the link points.
    if std::fs::symlink_metadata(&spec.env_file).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "env file is a symlink, refusing to write through it: {}",
            spec.env_file.display()
        ));
    }

    if let Some(rotation) = &spec.log_rotation {
        if let Some(dir) = &rotation.log_dir {
            reject_control_path("log dir", dir)?;
            reject_traversal("log dir", dir)?;
        }
        reject_control_path("log file", &spec.log_path())?;
        reject_traversal("log file", &spec.log_path())?;
    }
    Ok(())
}

/// CR, LF, NUL and any other control character end or forge a line in
/// every artifact grammar this crate writes; none may appear in a value
/// the renderers interpolate.
fn has_control_chars(value: &str) -> bool {
    value
        .chars()
        .any(|c| c == '\r' || c == '\n' || c == '\0' || c < ' ')
}

fn reject_control(label: &str, value: &str) -> Result<(), String> {
    if has_control_chars(value) {
        return Err(format!(
            "{label} carries a CR/LF or control character: {value:?}"
        ));
    }
    Ok(())
}

fn reject_control_path(label: &str, path: &Path) -> Result<(), String> {
    reject_control(label, &path.to_string_lossy())
}

fn reject_traversal(label: &str, path: &Path) -> Result<(), String> {
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "{label} must not traverse upward (a .. component): {}",
            path.display()
        ));
    }
    Ok(())
}

/// `child`'s components start exactly with `base`'s (equal counts as
/// contained): the raw-path half of the ownership rule, after `..` has
/// already been refused, so components mean what they spell.
fn starts_with_components(child: &Path, base: &Path) -> bool {
    let child: Vec<_> = child.components().collect();
    let base: Vec<_> = base.components().collect();
    child.len() >= base.len() && child[..base.len()] == base[..]
}

fn deepest_existing(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() || parent == path {
        return None;
    }
    deepest_existing(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::UnitId;
    use crate::tempfile;
    use std::path::PathBuf;

    fn base_spec(dir: &Path) -> ServiceSpec {
        ServiceSpec {
            id: UnitId {
                systemd: "mydoor.service".into(),
                launchd: "com.example.mydoor".into(),
                windows: "My Door".into(),
            },
            display_name: "My door".into(),
            binary: PathBuf::from("/usr/bin/env"),
            args: vec!["--port".into(), "9".into()],
            unix_args: vec![],
            windows_args: vec![],
            windows_env_drop: vec![],
            env_file: dir.join("launch.env"),
            data_dir: dir.to_path_buf(),
            healthcheck: None,
            log_rotation: None,
            env_provider_cmd: None,
            launcher: None,
        }
    }

    #[test]
    fn a_plain_spec_passes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        let spec = base_spec(&dir.path().join("data"));
        validate_spec(&spec).unwrap();
        validate_env(&[("MY_KEY".into(), "a value \"with\\ oddities".into())]).unwrap();
    }

    #[test]
    fn traversing_and_absolute_ids_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = base_spec(dir.path());
        spec.id.systemd = "../../escape.service".into();
        assert!(validate_spec(&spec)
            .unwrap_err()
            .contains("plain file name"));
        spec.id.systemd = "/tmp/evil.service".into();
        assert!(validate_spec(&spec)
            .unwrap_err()
            .contains("plain file name"));
        spec.id.systemd = "no-extension".into();
        assert!(validate_spec(&spec).unwrap_err().contains(".service"));
        spec.id.systemd = "mydoor.service".into();
        spec.id.launchd = "../evil".into();
        assert!(validate_spec(&spec).unwrap_err().contains("reverse-DNS"));
        spec.id.launchd = "com.example.mydoor".into();
        spec.id.windows = "evil:task".into();
        assert!(validate_spec(&spec).unwrap_err().contains("separators"));
    }

    #[test]
    fn control_characters_are_refused_everywhere_they_could_forge_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = base_spec(dir.path());
        spec.display_name = "Door\nDescription=pwned".into();
        assert!(validate_spec(&spec).unwrap_err().contains("display name"));
        spec.display_name = "Door".into();
        spec.args = vec!["a\rnew exec line".into()];
        assert!(validate_spec(&spec).unwrap_err().contains("exec word"));
        spec.args = vec![];
        spec.id.systemd = "a\nb.service".into();
        assert!(validate_spec(&spec)
            .unwrap_err()
            .contains("control character"));

        validate_env(&[("K".into(), "line1\nFORGED=1".into())])
            .expect_err("an env value cannot forge a line");
        validate_env(&[("BAD KEY".into(), "v".into())]).expect_err("a key with a space is no key");
    }

    #[test]
    fn an_env_file_outside_the_root_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut spec = base_spec(&data);
        spec.env_file = dir.path().join("outside.env");
        assert!(validate_spec(&spec)
            .unwrap_err()
            .contains("inside the service data dir"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_under_the_root_cannot_escape_it() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, data.join("link")).unwrap();
        let mut spec = base_spec(&data);
        spec.env_file = data.join("link/launch.env");
        let err = validate_spec(&spec).unwrap_err();
        assert!(err.contains("escapes the service data dir"), "{err}");
    }
}
