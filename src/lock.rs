//! Cross-process serialization of the lifecycle verbs, one lock per
//! service.
//!
//! The in-process gate cannot help two `hearthr` runs (or one run beside
//! a library caller) that touch the same service home at the same time:
//! only the filesystem is shared, so the lock is a file. Creation with
//! `create_new` is the atomic test-and-set the standard library offers
//! on every platform — no external crate, no OS-specific syscall.
//!
//! A lock written by a killed process cannot release itself, so every
//! waiter re-probes the holder: on Linux a lock whose recorded pid (and
//! process start time, guarding against pid reuse) is gone is stale the
//! moment it is seen; elsewhere a lock older than [`STALE_AFTER`] is
//! taken as abandoned. A stale lock is renamed to a quarantine name
//! before removal so two racing takers cannot delete each other's fresh
//! lock, and the quarantined files are cleaned up by the next operation.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The lock file's name inside the service's data dir.
const LOCK_NAME: &str = ".hearthr.lock";
/// How long a waiter blocks before it tells the caller another process
/// is still working, instead of waiting indefinitely. Unit tests shorten
/// it so the block-until-release contract is proven in milliseconds.
#[cfg(not(test))]
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(test)]
const ACQUIRE_TIMEOUT: Duration = Duration::from_millis(300);
/// Pause between two acquisition attempts.
const POLL: Duration = Duration::from_millis(50);
/// Where the holder's liveness cannot be probed, a lock this old is
/// taken as abandoned. Comfortably longer than any real lifecycle pass
/// (file writes plus a handful of manager commands).
const STALE_AFTER: Duration = Duration::from_secs(300);

/// A held service lock. Dropping releases it — the file goes only when
/// it still carries this holder's token, so a guard whose lock was
/// already taken over as stale never deletes someone else's lock.
#[derive(Debug)]
pub(crate) struct ServiceLock {
    path: PathBuf,
    token: String,
}

impl ServiceLock {
    /// Take the lock on `data_dir`'s service, waiting up to
    /// [`ACQUIRE_TIMEOUT`] for a competing process to finish.
    pub(crate) fn acquire(data_dir: &Path) -> Result<ServiceLock, String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|err| format!("creating {}: {err}", data_dir.display()))?;
        let path = data_dir.join(LOCK_NAME);
        let token = holder_token();
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        loop {
            match Self::claim(&path, &token) {
                Claimed::Taken(guard) => return Ok(guard),
                Claimed::Busy => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "another process is changing this service (lock held on {}); \
                             wait for it to finish and retry",
                            path.display()
                        ));
                    }
                    std::thread::sleep(POLL);
                }
            }
        }
    }

    fn claim(path: &Path, token: &str) -> Claimed {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                use std::io::Write;
                // The token survives a failed write only as an empty
                // lock, which every later probe reads as unreadable —
                // stale, never as a live holder.
                let _ = file.write_all(token.as_bytes());
                Claimed::Taken(ServiceLock {
                    path: path.to_path_buf(),
                    token: token.to_string(),
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_stale(path) {
                    quarantine(path);
                }
                Claimed::Busy
            }
            Err(err) => {
                // An unreadable directory answers "busy", not "mine":
                // the waiter times out with the honest message.
                let _ = err;
                Claimed::Busy
            }
        }
    }
}

enum Claimed {
    Taken(ServiceLock),
    Busy,
}

impl Drop for ServiceLock {
    fn drop(&mut self) {
        let still_mine = std::fs::read_to_string(&self.path)
            .map(|held| held == self.token)
            .unwrap_or(false);
        if still_mine {
            std::fs::remove_file(&self.path).ok();
        }
    }
}

/// The lock's contents: the holder's pid, its process start time where
/// known, and a per-acquisition nonce.
fn holder_token() -> String {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "{} {} {}\n",
        std::process::id(),
        proc_start_time(std::process::id()).unwrap_or(0),
        nanos ^ (seed as u128) << 32
    )
}

/// Can this lock's holder be trusted to still be working?
///
/// `None` means "this platform cannot probe a pid" — the caller falls
/// back to the lock's age.
fn is_stale(path: &Path) -> bool {
    let held = match std::fs::read_to_string(path) {
        Ok(text) => text,
        // An empty or unreadable lock names no live holder.
        Err(_) => return true,
    };
    let mut fields = held.split_whitespace();
    let holder_pid = match fields.next().and_then(|f| f.parse::<u32>().ok()) {
        Some(pid) => pid,
        None => return true,
    };
    let recorded_start = fields.next().and_then(|f| f.parse::<u64>().ok());
    match holder_alive(holder_pid, recorded_start) {
        Some(alive) => !alive,
        None => lock_age(path).is_some_and(|age| age > STALE_AFTER),
    }
}

/// Can this lock's holder be trusted to still be working?
///
/// Linux probes `/proc` directly (pid existence plus the process start
/// time, guarding against pid reuse). Elsewhere this crate stays pure
/// std without an OS binding, so the answer is `None` — "cannot probe" —
/// and the caller falls back to the lock's age.
#[cfg(target_os = "linux")]
fn holder_alive(pid: u32, recorded_start: Option<u64>) -> Option<bool> {
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return Some(false);
    }
    // A recycled pid answers alive-but-different: the recorded start
    // time says the original holder is gone.
    Some(match (recorded_start, proc_start_time(pid)) {
        (Some(recorded), Some(current)) => recorded == current,
        _ => true,
    })
}

#[cfg(not(target_os = "linux"))]
fn holder_alive(_pid: u32, _recorded_start: Option<u64>) -> Option<bool> {
    None
}

fn lock_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(now.saturating_sub(modified))
}

/// Field 22 of `/proc/<pid>/stat` — the process start time, stable for
/// the life of the process. `stat` splits on whitespace but the comm
/// field may itself contain spaces, so parsing starts after the last
/// `)`. Elsewhere no start time is recorded or compared.
#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = stat.rsplit_once(") ")?.1;
    tail.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn proc_start_time(_pid: u32) -> Option<u64> {
    None
}

/// Move a stale lock aside under a unique name before deleting it: a
/// plain remove lets two racing takers each delete the other's freshly
/// claimed lock. The rename itself is the atomic "one taker wins".
fn quarantine(path: &Path) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let quarantined = path.with_file_name(format!("{LOCK_NAME}.stale-{nonce:x}"));
    if std::fs::rename(path, &quarantined).is_ok() {
        std::fs::remove_file(&quarantined).ok();
    }
}

/// Drop the leftovers a killed holder can leave behind: quarantined
/// stale locks and staged files inside the service's data dir. Safe to
/// call only while holding the service lock — under the lock, no other
/// live process has anything staged.
pub(crate) fn prune_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".staged-") || name.starts_with(&format!("{LOCK_NAME}.stale-")) {
            std::fs::remove_file(entry.path()).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempfile;

    #[test]
    fn a_held_lock_blocks_a_second_holder_until_release() {
        let dir = tempfile::tempdir().unwrap();
        let guard = ServiceLock::acquire(dir.path()).unwrap();
        let err = ServiceLock::acquire(dir.path()).unwrap_err();
        assert!(err.contains("another process"), "{err}");
        drop(guard);
        ServiceLock::acquire(dir.path()).expect("re-acquire after release");
    }

    #[test]
    fn a_lock_from_a_dead_holder_is_taken_over_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK_NAME);
        // A pid no living process can answer for (reserved-test range,
        // far above this machine's pid_max in practice: 2^30-2).
        std::fs::write(&path, "1073741822 0 deadbeef\n").unwrap();
        let guard = ServiceLock::acquire(dir.path()).expect("the stale lock yields");
        let held = std::fs::read_to_string(&path).unwrap();
        assert!(held.starts_with(&format!("{} ", std::process::id())));
        drop(guard);
    }

    #[test]
    fn leftovers_are_pruned_and_a_live_staging_file_keeps_its_name_shape() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".staged-launch.env-1-2"), "x").unwrap();
        std::fs::write(dir.path().join(".hearthr.lock.stale-ff"), "x").unwrap();
        std::fs::write(dir.path().join("launch.env"), "keep").unwrap();
        prune_leftovers(dir.path());
        assert!(!dir.path().join(".staged-launch.env-1-2").exists());
        assert!(!dir.path().join(".hearthr.lock.stale-ff").exists());
        assert!(dir.path().join("launch.env").exists());
    }
}
