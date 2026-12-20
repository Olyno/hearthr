use std::path::{Path, PathBuf};

use crate::spec::{Command, ServiceFile};

/// The production executor: run the command, capture its output, and turn
/// a non-zero exit into the OS's own words. No shell is involved: argv is
/// handed to the binary directly, which is the injection floor this whole
/// crate keeps.
pub fn exec(cmd: &Command) -> Result<String, String> {
    let out = std::process::Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", cmd.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Err(format!(
        "exited {}: {}",
        out.status,
        if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        }
    ))
}

/// The raw answer of a state probe: the exit status and both streams,
/// so the caller can tell "the manager answered and said no" from "the
/// manager did not answer at all" — a distinction `exec`'s binary
/// Ok/Err collapses, and one the lifecycle's reconciliation law needs:
/// an unanswered manager is never a stopped service. `None` means the
/// tool could not even run, which is also an unanswered manager.
pub(crate) struct Probe {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Probe {
    /// The probe's words: the stream that carries them (stdout when it
    /// said something, the complaint otherwise).
    pub fn out(&self) -> &str {
        if self.stdout.trim().is_empty() {
            &self.stderr
        } else {
            &self.stdout
        }
    }
}

pub(crate) fn exec_probe(cmd: &Command) -> Option<Probe> {
    let out = std::process::Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(Probe {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

// --- The files on disk -------------------------------------------------------

/// Write one install file. Every replacement lands through an atomic
/// rename, so an interrupted write leaves the previous file standing
/// under its old bytes, never a truncated mix. `secret` files get
/// owner-only mode on unix; the other platforms take the plain write,
/// whose access control is the directory the file sits in.
pub(crate) fn write_file(file: &ServiceFile) -> Result<(), String> {
    if file.secret {
        return write_secret_file(&file.path, &file.contents);
    }
    ensure_replaceable(&file.path)?;
    let dir = file.path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    stage_and_rename(&file.path, file.contents.as_bytes(), false)
}

/// Write a file that must only be readable by its owner, replacing any
/// previous one atomically. Unix stages it at mode 0600 (the staged file
/// is born private, so no window opens where a fresh secret is world
/// readable) and re-asserts the mode on the rename target's directory so
/// a reinstall must not inherit a looser one.
#[cfg(unix)]
pub(crate) fn write_secret_file(path: &Path, contents: &str) -> Result<(), String> {
    ensure_private_dir(path.parent().unwrap_or(Path::new(".")))?;
    ensure_replaceable(path)?;
    stage_and_rename(path, contents.as_bytes(), true)
}

/// The non-unix write: secrecy is the data directory's own ACL (per-user
/// by construction on Windows). The staged rename is kept — an
/// interrupted write must not truncate the working file either.
#[cfg(not(unix))]
pub(crate) fn write_secret_file(path: &Path, contents: &str) -> Result<(), String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    ensure_replaceable(path)?;
    stage_and_rename(path, contents.as_bytes(), false)
}

/// Refuse to write through a symlink that is already sitting at the
/// target: following it would plant a secret (or an artifact) wherever
/// the link points, outside the service's owned files.
pub(crate) fn ensure_replaceable(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to replace a symlink: {} (remove it if it is truly yours)",
            path.display()
        )),
        _ => Ok(()),
    }
}

/// Create `dir` (and parents) and put it at owner-only mode: a directory
/// holding the launch environment, the spec file and the retry record is
/// 0700, enforced not documented.
#[cfg(unix)]
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", dir.display()))
}

#[cfg(not(unix))]
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))
}

/// The one replacement primitive: write a hidden staged file beside the
/// target and rename it over the target. A crash between the two leaves
/// the old target whole and a `.staged-` leftover (collected under the
/// service lock); no crash leaves a half-written secret.
fn stage_and_rename(path: &Path, bytes: &[u8], secret: bool) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(not(unix))]
    let _ = secret;
    let staged = staged_sibling(path);
    let result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|e| format!("creating {}: {e}", staged.display()))?;
        use std::io::Write;
        #[cfg(unix)]
        if secret {
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod {}: {e}", staged.display()))?;
        }
        file.write_all(bytes)
            .map_err(|e| format!("writing {}: {e}", staged.display()))?;
        // An existing rename target keeps its old mode; the secret law
        // is about the file, not about how it was born.
        #[cfg(unix)]
        if secret {
            drop(file);
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod {}: {e}", staged.display()))?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        std::fs::remove_file(&staged).ok();
        return Err(err);
    }
    match std::fs::rename(&staged, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            std::fs::remove_file(&staged).ok();
            Err(format!("renaming onto {}: {e}", path.display()))
        }
    }
}

/// A hidden staged file name that cannot collide between passes.
fn staged_sibling(path: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hearthr".into());
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let unique = format!(".staged-{name}-{:x}-{:x}", std::process::id(), seq);
    path.parent().unwrap_or(Path::new(".")).join(unique)
}

/// Remove a file, shrugging at "it was never there": an uninstall of a
/// half-install must still finish.
pub(crate) fn remove_quiet(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("removing {}: {e}", path.display())),
    }
}

/// The env-file spelling of a launch environment: one `KEY=value` per
/// line, values double-quoted with C-style escapes (the systemd
/// `EnvironmentFile` grammar, which every adapter's own syntax is derived
/// from); `#` comments first, so a human opening the file sees what it is
/// and who owns it.
pub(crate) fn env_to_text(env: &[(String, String)]) -> String {
    let mut out = String::from(
        "# hearthr service — launch environment.\n\
         # Written by the installing application; owner-only (0600).\n\
         # Uninstalling the service removes this file with it.\n",
    );
    for (key, value) in env {
        out.push_str(key);
        out.push('=');
        out.push_str(&env_quote(value));
        out.push('\n');
    }
    out
}

/// Quote a value for the env-file grammar: wrap in double quotes and
/// escape backslashes and quotes (systemd re-reads `\\` and `\"`).
pub(crate) fn env_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file_grammar_quotes_the_carriers() {
        let text = env_to_text(&[
            ("A".into(), "plain".into()),
            ("B".into(), "with\"and\\ ".into()),
        ]);
        assert!(text.contains("A=\"plain\"\n"));
        assert!(text.contains("B=\"with\\\"and\\\\ \"\n"));
    }

    #[test]
    fn a_broken_command_reports_the_os_words_not_a_panic() {
        let err = exec(&Command::new("this-tool-does-not-exist-hearthr", vec![])).unwrap_err();
        assert!(err.contains("this-tool-does-not-exist-hearthr"), "{err}");
    }
}
