//! Bounded log rotation and log tail reading in pure `std`.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default maximum active log file size in bytes before rotation (10 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Default number of rotated archive files retained.
pub const DEFAULT_MAX_FILES: u32 = 5;

fn default_max_bytes() -> u64 {
    DEFAULT_MAX_BYTES
}

fn default_max_files() -> u32 {
    DEFAULT_MAX_FILES
}

/// Bounded log-file rotation policy for a managed service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogRotation {
    /// Directory where log files are stored; defaults to the service `data_dir` when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<PathBuf>,
    /// Byte threshold at which the active log file is rotated.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    /// Maximum number of rotated `.N` archive files to keep on disk.
    #[serde(default = "default_max_files")]
    pub max_files: u32,
}

impl Default for LogRotation {
    fn default() -> Self {
        Self {
            log_dir: None,
            max_bytes: DEFAULT_MAX_BYTES,
            max_files: DEFAULT_MAX_FILES,
        }
    }
}

impl LogRotation {
    /// Create a rotation policy with explicit size and archive count bounds.
    pub fn new(max_bytes: u64, max_files: u32) -> Self {
        Self {
            log_dir: None,
            max_bytes,
            max_files,
        }
    }

    /// Override the directory holding the active and rotated log files.
    pub fn with_log_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.log_dir = Some(dir.into());
        self
    }
}

/// Return the path for rotated archive generation `index` (`1`-based).
pub fn rotated_log_path(base: &Path, index: u32) -> PathBuf {
    let mut os_name = base.as_os_str().to_os_string();
    os_name.push(format!(".{index}"));
    PathBuf::from(os_name)
}

/// Rotate `path` when its byte length reaches or exceeds `config.max_bytes`.
///
/// Returns `Ok(true)` when a rotation occurred, `Ok(false)` when no rotation was needed.
pub fn rotate_log(path: &Path, config: &LogRotation) -> Result<bool, String> {
    if config.max_bytes == 0 {
        return Ok(false);
    }

    let metadata = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };

    if metadata.len() < config.max_bytes {
        return Ok(false);
    }

    perform_rotation(path, config.max_files)?;
    Ok(true)
}

fn perform_rotation(path: &Path, max_files: u32) -> Result<(), String> {
    if max_files == 0 {
        File::create(path).map_err(|err| format!("truncating {}: {err}", path.display()))?;
        return Ok(());
    }

    let oldest = rotated_log_path(path, max_files);
    remove_if_present(&oldest)?;

    for index in (1..max_files).rev() {
        let src = rotated_log_path(path, index);
        if !src.exists() {
            continue;
        }
        let dst = rotated_log_path(path, index + 1);
        std::fs::rename(&src, &dst)
            .map_err(|err| format!("renaming {} to {}: {err}", src.display(), dst.display()))?;
    }

    let first_archive = rotated_log_path(path, 1);
    std::fs::rename(path, &first_archive).map_err(|err| {
        format!(
            "renaming {} to {}: {err}",
            path.display(),
            first_archive.display()
        )
    })?;

    File::create(path).map_err(|err| format!("recreating {}: {err}", path.display()))?;
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("removing {}: {err}", path.display())),
    }
}

/// List existing log files from newest (active) to oldest rotated archive.
pub fn list_log_files(path: &Path, max_files: u32) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if path.is_file() {
        files.push(path.to_path_buf());
    }
    for index in 1..=max_files {
        let archive = rotated_log_path(path, index);
        if archive.is_file() {
            files.push(archive);
        }
    }
    files
}

/// Read up to the last `tail_lines` lines across the active log and its rotated archives.
pub fn read_log_tail(
    path: &Path,
    max_files: u32,
    tail_lines: usize,
) -> Result<Vec<String>, String> {
    if tail_lines == 0 {
        return Ok(Vec::new());
    }

    let files = list_log_files(path, max_files);
    if files.is_empty() {
        return Ok(Vec::new());
    }

    // Collect newest-to-oldest file tails until we satisfy `tail_lines`.
    let mut collected_chunks: Vec<Vec<String>> = Vec::new();
    let mut remaining = tail_lines;

    for log_file in files {
        let chunk = read_file_tail_lines(&log_file, remaining)?;
        let count = chunk.len();
        collected_chunks.push(chunk);
        remaining = remaining.saturating_sub(count);
        if remaining == 0 {
            break;
        }
    }

    let mut result = Vec::with_capacity(tail_lines);
    for chunk in collected_chunks.into_iter().rev() {
        result.extend(chunk);
    }
    Ok(result)
}

fn read_file_tail_lines(path: &Path, limit: usize) -> Result<Vec<String>, String> {
    let file = File::open(path).map_err(|err| format!("opening {}: {err}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(limit.min(1024));
    let mut raw_buf = Vec::new();

    loop {
        raw_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut raw_buf)
            .map_err(|err| format!("reading {}: {err}", path.display()))?;
        if bytes_read == 0 {
            break;
        }

        let line = String::from_utf8_lossy(&raw_buf)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        if ring.len() == limit {
            ring.pop_front();
        }
        ring.push_back(line);
    }

    Ok(ring.into_iter().collect())
}

/// Append-only writer that enforces bounded [`LogRotation`] on every write.
pub struct RotatingWriter {
    path: PathBuf,
    config: LogRotation,
    file: Option<File>,
    current_bytes: u64,
}

impl RotatingWriter {
    /// Open or create the active log file under `config` bounds.
    pub fn open(path: impl Into<PathBuf>, config: LogRotation) -> Result<Self, String> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("creating {}: {err}", parent.display()))?;
            }
        }

        let (file, current_bytes) = open_append(&path)?;
        Ok(Self {
            path,
            config,
            file: Some(file),
            current_bytes,
        })
    }

    /// Current active log file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Rotate the active file now if it has reached `max_bytes`.
    pub fn rotate_if_needed(&mut self) -> Result<bool, String> {
        if self.config.max_bytes == 0 || self.current_bytes < self.config.max_bytes {
            return Ok(false);
        }
        self.rotate_now()?;
        Ok(true)
    }

    fn rotate_now(&mut self) -> Result<(), String> {
        if let Some(mut handle) = self.file.take() {
            let _ = handle.flush();
        }
        perform_rotation(&self.path, self.config.max_files)?;
        let (file, current_bytes) = open_append(&self.path)?;
        self.file = Some(file);
        self.current_bytes = current_bytes;
        Ok(())
    }
}

impl Write for RotatingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let incoming = buf.len() as u64;
        if self.config.max_bytes > 0
            && self.current_bytes > 0
            && self.current_bytes.saturating_add(incoming) > self.config.max_bytes
        {
            self.rotate_now().map_err(std::io::Error::other)?;
        }

        let file = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("rotating log handle unavailable"))?;
        let written = file.write(buf)?;
        self.current_bytes = self.current_bytes.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

fn open_append(path: &Path) -> Result<(File, u64), String> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("opening {}: {err}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|err| format!("stat {}: {err}", path.display()))?
        .len();
    Ok((file, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_log_shifts_and_bounds_archives() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("svc.log");
        let policy = LogRotation::new(10, 2);

        std::fs::write(&active, "0123456789").unwrap();
        assert!(rotate_log(&active, &policy).unwrap());
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 1)).unwrap(),
            "0123456789"
        );

        std::fs::write(&active, "abcdefghij").unwrap();
        assert!(rotate_log(&active, &policy).unwrap());
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 1)).unwrap(),
            "abcdefghij"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 2)).unwrap(),
            "0123456789"
        );

        std::fs::write(&active, "klmnopqrst").unwrap();
        assert!(rotate_log(&active, &policy).unwrap());
        assert!(!rotated_log_path(&active, 3).exists());
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 1)).unwrap(),
            "klmnopqrst"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 2)).unwrap(),
            "abcdefghij"
        );
    }

    #[test]
    fn rotate_log_zero_archives_truncates_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("svc.log");
        let policy = LogRotation::new(5, 0);

        std::fs::write(&active, "123456").unwrap();
        assert!(rotate_log(&active, &policy).unwrap());
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "");
        assert!(!rotated_log_path(&active, 1).exists());
    }

    #[test]
    fn rotating_writer_rolls_and_tail_reads_across_archives() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("app.log");
        let policy = LogRotation::new(12, 2);

        let mut writer = RotatingWriter::open(&active, policy.clone()).unwrap();
        writeln!(writer, "line-01").unwrap();
        writeln!(writer, "line-02").unwrap();
        writeln!(writer, "line-03").unwrap();
        writer.flush().unwrap();

        let files = list_log_files(&active, policy.max_files);
        assert_eq!(files.len(), 3);

        let tail = read_log_tail(&active, policy.max_files, 3).unwrap();
        assert_eq!(tail, vec!["line-01", "line-02", "line-03"]);
    }
}
