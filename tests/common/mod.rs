//! Pure-`std` temporary directory helper for tests.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ATTEMPTS: u32 = 1_024;
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Owned temporary directory removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Return the path to the temporary directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Create a fresh unique directory inside `std::env::temp_dir()`.
pub fn tempdir() -> io::Result<TempDir> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);

    for _ in 0..MAX_ATTEMPTS {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("hearthr-test-{pid}-{nanos}-{seq}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(TempDir { path: candidate }),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "could not allocate a unique temporary directory",
    ))
}
