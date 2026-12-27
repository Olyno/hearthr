//! Bounded log rotation and bounded log tail reading in pure `std`.
//!
//! Two halves share one policy ([`LogRotation`]):
//!
//! - The rotation half ([`rotate_log`], [`rotate_log_now`], [`RotatingWriter`])
//!   keeps the active log under `max_bytes` with at most `max_files` numbered
//!   archives rolling forward. A [`RotatingWriter`] re-stats the active path
//!   before every write, so a file rotated, removed, or truncated underneath
//!   it — by [`rotate_log_now`] from another process, for instance — sends the
//!   next record into whatever file the active path names now, never into an
//!   archive already renamed away.
//! - The read half ([`read_log_tail`]) returns retained complete lines
//!   oldest-to-newest and never allocates after anything larger than the
//!   request: it reads backwards from each file's end and stops once the
//!   requested count is fully delimited, and every retained line longer than
//!   [`MAX_LINE_BYTES`] comes back truncated with [`TRUNCATION_MARKER`]
//!   appended. A line the writer has not terminated with a newline yet is not
//!   a complete line: the trailing partial line is never returned.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default maximum active log file size in bytes before rotation (10 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Default number of rotated archive files retained.
pub const DEFAULT_MAX_FILES: u32 = 5;

/// Hard cap on one retained line in a tail read (64 KiB). A longer line is
/// cut at a UTF-8 boundary and [`TRUNCATION_MARKER`] is appended, so a tail
/// read can never allocate after the length of the longest line on disk.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Marker appended to a retained line that [`MAX_LINE_BYTES`] cut short.
pub const TRUNCATION_MARKER: &str = "...[truncated]";

/// Backward read granularity of a tail read.
const TAIL_CHUNK: usize = 32 * 1024;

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

/// Rotate `path` now under the same archive shift and retention as
/// [`rotate_log`], whatever the active file's size: the deliberate rotation
/// an operator asks for.
///
/// Returns `Ok(false)` when there is nothing to rotate — a disabled policy
/// (`max_bytes == 0`), a missing active file, or an empty one. A live
/// [`RotatingWriter`] coordinates with this call at write time: it re-stats
/// the active path before each write, so its next record lands in the fresh
/// active file, not in the archive that was just renamed away.
pub fn rotate_log_now(path: &Path, config: &LogRotation) -> Result<bool, String> {
    if config.max_bytes == 0 {
        return Ok(false);
    }

    let metadata = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };

    if metadata.len() == 0 {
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

/// Read up to the last `tail_lines` complete lines across the active log and
/// its rotated archives, oldest-to-newest.
///
/// Allocation is bounded by the request, never by file size: each file is
/// scanned backwards from its end and read stops as soon as the requested
/// line count is fully delimited. A retained line longer than
/// [`MAX_LINE_BYTES`] comes back cut at a UTF-8 boundary with
/// [`TRUNCATION_MARKER`] appended. A trailing line the writer has not
/// terminated with a newline is not complete and is not returned. A missing
/// log file reads as an empty `Ok(Vec::new())`.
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

/// The last `limit` complete lines of one file, oldest-to-newest, read
/// backward from the end.
///
/// The read window grows from EOF until either `limit + 1` line terminators
/// sit inside it (every retained line is then fully delimited), the file
/// start is reached, or the request-proportional budget
/// `(limit + 1) * (MAX_LINE_BYTES + 1)` bytes is spent — whichever comes
/// first. A line the window cannot fully bound is oversize by construction
/// and is retained truncated with [`TRUNCATION_MARKER`]; a line whose head
/// would be left outside the window is not complete and is dropped.
fn read_file_tail_lines(path: &Path, limit: usize) -> Result<Vec<String>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut file = File::open(path).map_err(|err| format!("opening {}: {err}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|err| format!("stat {}: {err}", path.display()))?
        .len();
    if len == 0 {
        return Ok(Vec::new());
    }

    let budget = ((limit as u64 + 1) * (MAX_LINE_BYTES as u64 + 1)).min(len);
    let mut window: Vec<u8> = Vec::new();
    let mut pos = len;
    let mut reached_start = false;
    while (window.len() as u64) < budget && !reached_start {
        let want = TAIL_CHUNK
            .min((budget - window.len() as u64) as usize)
            .min(pos as usize);
        if want == 0 {
            break;
        }
        let mut chunk = vec![0u8; want];
        file.seek(SeekFrom::Start(pos - want as u64))
            .map_err(|err| format!("seeking {}: {err}", path.display()))?;
        file.read_exact(&mut chunk)
            .map_err(|err| format!("reading {}: {err}", path.display()))?;
        // Collected back-to-front from EOF; one reverse at the end restores order.
        window.extend(chunk.iter().rev());
        pos -= want as u64;
        if pos == 0 {
            reached_start = true;
        }
    }
    window.reverse();

    // Everything past the final terminator at EOF is a partial line: the
    // writer has not completed it, so it is not returned.
    let body_end = match window.last() {
        Some(&b'\n') => Some(window.len()),
        _ => window
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|at| at + 1),
    };
    let Some(body_end) = body_end else {
        return Ok(Vec::new());
    };

    let ends: Vec<usize> = window[..body_end]
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .map(|(at, _)| at)
        .collect();
    // Without the file start, the first newline inside the window cannot
    // bound a line whose head is known — that candidate stays dropped.
    let known = if reached_start {
        ends.len()
    } else {
        ends.len().saturating_sub(1)
    };
    let take = known.min(limit);
    if take == 0 {
        return Ok(Vec::new());
    }

    let mut lines = Vec::with_capacity(take);
    for slot in (ends.len() - take)..ends.len() {
        let term = ends[slot];
        let begin = if reached_start && slot == 0 {
            0
        } else {
            ends[slot - 1] + 1
        };
        let mut content = &window[begin..term];
        if content.last() == Some(&b'\r') {
            content = &content[..content.len() - 1];
        }
        lines.push(line_from_bytes(content));
    }
    Ok(lines)
}

/// One retained line: lossy-decoded, truncated at [`MAX_LINE_BYTES`] bytes
/// (a UTF-8 boundary) with [`TRUNCATION_MARKER`] when oversize.
fn line_from_bytes(content: &[u8]) -> String {
    if content.len() <= MAX_LINE_BYTES {
        return String::from_utf8_lossy(content).into_owned();
    }
    let mut cut = MAX_LINE_BYTES;
    // Walk back to a UTF-8 lead byte: a continuation byte is `10xxxxxx`.
    while cut > 0 && (content[cut] & 0xC0) == 0x80 {
        cut -= 1;
    }
    let mut line = String::from_utf8_lossy(&content[..cut]).into_owned();
    line.push_str(TRUNCATION_MARKER);
    line
}

/// Append-only writer that enforces bounded [`LogRotation`] on every write.
///
/// The writer re-stats the active path before each write and re-attaches to
/// whatever file that path names now: an external rotation (another process
/// calling [`rotate_log_now`] or [`rotate_log`]), a removal, or an in-place
/// truncation never leaves this writer appending invisibly into a
/// renamed-away archive.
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
        self.sync_handle().map_err(|err| err.to_string())?;
        if self.config.max_bytes == 0 || self.current_bytes < self.config.max_bytes {
            return Ok(false);
        }
        self.rotate_now()?;
        Ok(true)
    }

    /// Make the held handle point at the file the active path names right
    /// now: reopen when the path was renamed away, removed, or cannot be
    /// stat'd at all, and adopt the on-disk length when it is still the same
    /// file (which covers an external truncate-in-place). A stat the OS
    /// refuses for reasons other than absence (an unwritable directory, for
    /// instance) tries a reopen and fails the write when the reopen fails
    /// too, leaving the handle intact so the next write can recover once
    /// the directory is restored.
    fn sync_handle(&mut self) -> std::io::Result<()> {
        let Some(handle) = self.file.as_ref() else {
            return self.reopen_now();
        };

        match path_matches_handle(&self.path, handle) {
            Ok(Some(len)) => {
                self.current_bytes = len;
                Ok(())
            }
            Ok(None) => self.reopen_now(),
            Err(err) if err.kind() == ErrorKind::NotFound => self.reopen_now(),
            Err(err) => self.reopen_now().map_err(|reopen_err| {
                std::io::Error::other(format!(
                    "checking {}: {err}; reopening: {reopen_err}",
                    self.path.display()
                ))
            }),
        }
    }

    fn reopen_now(&mut self) -> std::io::Result<()> {
        let (file, len) = open_append(&self.path).map_err(std::io::Error::other)?;
        self.file = Some(file);
        self.current_bytes = len;
        Ok(())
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
        self.sync_handle()?;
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

/// Does the file at the active path and the handle the writer holds name
/// the same file? Returns the handle's current length on a match, `None`
/// when they diverge. Uses stable OS file identities where available and
/// falls back to size and mtime elsewhere.
#[cfg(unix)]
fn path_matches_handle(path: &Path, handle: &File) -> std::io::Result<Option<u64>> {
    use std::os::unix::fs::MetadataExt;

    let path_meta = std::fs::metadata(path)?;
    let handle_meta = handle
        .metadata()
        .map_err(|err| std::io::Error::other(format!("stat {}: {err}", path.display())))?;

    if path_meta.dev() == handle_meta.dev() && path_meta.ino() == handle_meta.ino() {
        return Ok(Some(handle_meta.len()));
    }

    Ok(None)
}

#[cfg(all(not(unix), windows))]
fn path_matches_handle(path: &Path, handle: &File) -> std::io::Result<Option<u64>> {
    let path_file = File::open(path)?;
    let handle_meta = handle
        .metadata()
        .map_err(|err| std::io::Error::other(format!("stat {}: {err}", path.display())))?;
    let path_id = windows_file_identity(&path_file);
    let handle_id = windows_file_identity(handle);

    if path_id.is_some() && path_id == handle_id {
        return Ok(Some(handle_meta.len()));
    }

    Ok(None)
}

#[cfg(all(not(unix), windows))]
fn windows_file_identity(file: &File) -> Option<(u32, u32, u32)> {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let mut info = MaybeUninit::<ByHandleFileInformation>::zeroed();
    // SAFETY: `file` owns a live OS handle and `info` points to properly
    // aligned, writable storage matching Win32 `BY_HANDLE_FILE_INFORMATION`.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }

    // SAFETY: `GetFileInformationByHandle` succeeded and initialized `info`.
    let info = unsafe { info.assume_init() };
    Some((
        info.dw_volume_serial_number,
        info.n_file_index_high,
        info.n_file_index_low,
    ))
}

#[cfg(not(any(unix, windows)))]
fn path_matches_handle(path: &Path, handle: &File) -> std::io::Result<Option<u64>> {
    let path_meta = std::fs::metadata(path)?;
    let handle_meta = handle
        .metadata()
        .map_err(|err| std::io::Error::other(format!("stat {}: {err}", path.display())))?;

    if path_meta.len() == handle_meta.len()
        && path_meta.modified().ok() == handle_meta.modified().ok()
    {
        return Ok(Some(handle_meta.len()));
    }

    Ok(None)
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
    use crate::tempfile;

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
    fn rotate_log_now_rotates_below_the_threshold_but_never_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("svc.log");
        let policy = LogRotation::new(1024, 2);

        // Nothing on disk yet: nothing to rotate.
        assert!(!rotate_log_now(&active, &policy).unwrap());

        std::fs::write(&active, "small").unwrap();
        assert!(rotate_log_now(&active, &policy).unwrap());
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 1)).unwrap(),
            "small"
        );
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "");

        // An empty active file is not an event worth archiving.
        assert!(!rotate_log_now(&active, &policy).unwrap());

        // A disabled policy rotates nothing at all.
        let off = LogRotation::new(0, 2);
        std::fs::write(&active, "kept").unwrap();
        assert!(!rotate_log_now(&active, &off).unwrap());
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "kept");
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

    #[test]
    fn tail_read_drops_the_unterminated_trailing_line() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("app.log");
        std::fs::write(&active, "one\ntwo\nhalf-finished").unwrap();

        let tail = read_log_tail(&active, 0, 10).unwrap();
        assert_eq!(tail, vec!["one", "two"]);
    }

    #[test]
    fn tail_read_truncates_an_oversize_line_with_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("app.log");
        let huge = "x".repeat(MAX_LINE_BYTES * 3);
        std::fs::write(&active, format!("before\n{huge}\nafter\n")).unwrap();

        let tail = read_log_tail(&active, 3, 10).unwrap();
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0], "before");
        assert_eq!(tail[2], "after");
        assert_eq!(tail[1].len(), MAX_LINE_BYTES + TRUNCATION_MARKER.len());
        assert!(tail[1].ends_with(TRUNCATION_MARKER));

        // A smaller request reads no more window than it needs to answer.
        let last = read_log_tail(&active, 3, 1).unwrap();
        assert_eq!(last, vec!["after"]);
    }

    #[test]
    fn writer_reopens_after_an_external_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("app.log");
        let policy = LogRotation::new(4096, 2);

        let mut writer = RotatingWriter::open(&active, policy.clone()).unwrap();
        writeln!(writer, "kept").unwrap();

        assert!(rotate_log_now(&active, &policy).unwrap());
        writeln!(writer, "after-rotation").unwrap();
        writer.flush().unwrap();

        // The new record followed the active path, not the renamed archive.
        assert_eq!(
            std::fs::read_to_string(&active).unwrap(),
            "after-rotation\n"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&active, 1)).unwrap(),
            "kept\n"
        );
    }

    #[test]
    fn writer_adopts_an_external_truncate_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("app.log");
        let policy = LogRotation::new(64, 0);

        let mut writer = RotatingWriter::open(&active, policy).unwrap();
        writeln!(writer, "old-generation").unwrap();

        // max_files == 0 rotations truncate the active file in place.
        assert!(rotate_log_now(&active, &LogRotation::new(64, 0)).unwrap());
        writeln!(writer, "new-generation").unwrap();
        writer.flush().unwrap();

        assert_eq!(
            std::fs::read_to_string(&active).unwrap(),
            "new-generation\n"
        );
        assert!(!rotated_log_path(&active, 1).exists());
    }

    #[test]
    fn writer_recreates_the_file_after_external_removal() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("app.log");
        let policy = LogRotation::new(4096, 1);

        let mut writer = RotatingWriter::open(&active, policy).unwrap();
        writeln!(writer, "gone").unwrap();
        std::fs::remove_file(&active).unwrap();

        writeln!(writer, "rebuilt").unwrap();
        writer.flush().unwrap();
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "rebuilt\n");
    }

    #[cfg(unix)]
    #[test]
    fn writer_recovers_after_the_log_dir_refuses_writes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        let active = logs.join("app.log");
        let policy = LogRotation::new(4096, 1);

        let mut writer = RotatingWriter::open(&active, policy.clone()).unwrap();
        writeln!(writer, "before").unwrap();

        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(writer.write_all(b"lost\n").is_err());

        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o755)).unwrap();
        writeln!(writer, "after").unwrap();
        writer.flush().unwrap();

        let tail = read_log_tail(&active, policy.max_files, 10).unwrap();
        assert_eq!(tail, vec!["before", "after"]);
    }
}
