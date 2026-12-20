//! Sustained live output through the launcher's rotating writer.
//!
//! Every trial runs a real `/bin/sh` child that keeps printing numbered
//! lines (alternating stdout and stderr) while hearthr's launcher proxies
//! both streams through the service's `RotatingWriter` in a private temp
//! directory. Rotation must then happen on its own — across several
//! thresholds, without ever restarting the child — manual rotations must
//! coordinate with the live writer, and tail reads must return the retained
//! complete lines oldest-to-newest exactly once within `maxArchives`, with
//! allocation bounded by the request.
//!
//! Unix only: the trials drive `/bin/sh` and the launcher's spawn-and-proxy
//! path.

#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use hearthr::{
    launch_service, read_log_tail, read_logs, rotate_logs_now, rotated_log_path, LogRotation,
    RotatingWriter, ServiceSpec, UnitId, MAX_LINE_BYTES, TRUNCATION_MARKER,
};

const TOTAL_LINES: u64 = 600;

fn unit_id() -> UnitId {
    UnitId {
        systemd: "livelog.service".into(),
        launchd: "com.example.livelog".into(),
        windows: "Live Log".into(),
    }
}

/// A spec that runs `/bin/sh -c <script>` with `rotation` configured and
/// everything rooted at `root`.
fn spec_for(root: &Path, script: &str, rotation: Option<LogRotation>) -> ServiceSpec {
    ServiceSpec {
        id: unit_id(),
        display_name: "Live log trial".into(),
        binary: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), script.into()],
        unix_args: vec![],
        windows_args: vec![],
        windows_env_drop: vec![],
        env_file: root.join("launch.env"),
        data_dir: root.to_path_buf(),
        healthcheck: None,
        log_rotation: rotation,
        env_provider_cmd: None,
        launcher: None,
    }
}

/// A child that prints `total` numbered lines, alternating between stdout
/// (`out-…`) and stderr (`err-…`), sleeping `tick` seconds between lines,
/// then exits by itself — no one has to stop it.
fn alternating_script(total: u64, tick: &str) -> String {
    format!(
        "i=0; while [ $i -lt {total} ]; do i=$((i+1)); \
         if [ $((i % 2)) -eq 0 ]; then printf 'out-%05d\\n' \"$i\"; \
         else printf 'err-%05d\\n' \"$i\" >&2; fi; sleep {tick}; done"
    )
}

fn launch_child(spec: &ServiceSpec) -> Receiver<Result<i32, String>> {
    let spec = spec.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(launch_service(&spec));
    });
    rx
}

fn join_child(answer: Receiver<Result<i32, String>>) -> i32 {
    match answer.recv_timeout(Duration::from_secs(180)) {
        Ok(Ok(code)) => code,
        Ok(Err(reason)) => panic!("the launcher gave up: {reason}"),
        Err(err) => panic!("the launcher never answered: {err}"),
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn read_or_empty(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// The stream numbers inside a printed file, in file order.
fn stream_numbers(lines: &[String], prefix: &str) -> Vec<u64> {
    lines
        .iter()
        .filter_map(|line| {
            line.strip_prefix(prefix).map(|digits| {
                digits
                    .parse::<u64>()
                    .unwrap_or_else(|_| panic!("malformed stream line: {line}"))
            })
        })
        .collect()
}

fn tail_of(path: &Path, max_files: u32, lines: usize) -> Vec<String> {
    read_log_tail(path, max_files, lines).expect("tail read")
}

/// Retained lines must arrive oldest-to-newest, each exactly once: strictly
/// increasing with no gaps inside a retained window. Each stream carries
/// every `step`-th record of the shared numbering.
fn assert_contiguous(what: &str, numbers: &[u64], step: u64) {
    for pair in numbers.windows(2) {
        assert_eq!(
            pair[1],
            pair[0] + step,
            "{what}: retained lines must be contiguous and deduplicated, saw {numbers:?}"
        );
    }
}

#[test]
fn sustained_stream_rotates_past_three_thresholds_without_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("service logs");
    let policy = LogRotation::new(160, 3).with_log_dir(&logs);
    let spec = spec_for(
        root.path(),
        &alternating_script(TOTAL_LINES, "0.002"),
        Some(policy.clone()),
    );
    let active = spec.log_path();

    let answer = launch_child(&spec);
    let code = join_child(answer);
    assert_eq!(code, 0, "the child ran its script to completion");

    // The custom log dir holds the whole cycle; the data dir stayed clean.
    assert!(active.starts_with(&logs));
    assert!(!root.path().join("livelog.log").exists());

    // Past three thresholds: the archive set filled the retention exactly.
    for index in 1..=3 {
        assert!(
            rotated_log_path(&active, index).is_file(),
            "archive {index} should exist after >=3 rotations"
        );
    }
    assert!(!rotated_log_path(&active, 4).is_file());

    // What survives reads back oldest-to-newest, each line exactly once,
    // and only the fresh end of the stream (no child restart restarted the
    // numbering inside the retained window).
    let retained = tail_of(&active, policy.max_files, 10_000);
    let outs = stream_numbers(&retained, "out-");
    let errs = stream_numbers(&retained, "err-");
    assert!(!outs.is_empty() && !errs.is_empty());
    assert_contiguous("stdout stream", &outs, 2);
    assert_contiguous("stderr stream", &errs, 2);
    assert_eq!(outs.last().copied(), Some(TOTAL_LINES));
    assert_eq!(errs.last().copied(), Some(TOTAL_LINES - 1));
    // Retention is hard-bounded: 4 files of < 160 bytes hold < 70 lines.
    assert!(
        retained.len() < 70,
        "retained window blew its bound: {} lines",
        retained.len()
    );
}

#[test]
fn manual_rotation_midstream_lands_new_records_in_the_active_file() {
    let root = tempfile::tempdir().unwrap();
    // A threshold the child never reaches on its own: the only rotation in
    // this trial is the deliberate manual one.
    let policy = LogRotation::new(10 * 1024 * 1024, 4).with_log_dir(root.path().join("logs"));
    let spec = spec_for(
        root.path(),
        &alternating_script(140, "0.012"),
        Some(policy.clone()),
    );
    let active = spec.log_path();

    let answer = launch_child(&spec);

    // Let the stream build up a first generation, then rotate mid-stream.
    wait_until("the first generation of records", || {
        read_or_empty(&active).lines().count() >= 40
    });
    assert!(rotate_logs_now(&spec).expect("manual rotation"));

    let archive = fs::read_to_string(rotated_log_path(&active, 1)).expect("first archive");
    let highest_archived = stream_numbers(
        &archive.lines().map(str::to_owned).collect::<Vec<_>>(),
        "out-",
    )
    .into_iter()
    .chain(stream_numbers(
        &archive.lines().map(str::to_owned).collect::<Vec<_>>(),
        "err-",
    ))
    .max()
    .expect("the archive held records");

    // The live writer must re-attach to the fresh active file, never keep
    // writing into the renamed archive.
    wait_until("new records in the active file", || {
        let fresh = read_or_empty(&active);
        stream_numbers(
            &fresh.lines().map(str::to_owned).collect::<Vec<_>>(),
            "out-",
        )
        .into_iter()
        .chain(stream_numbers(
            &fresh.lines().map(str::to_owned).collect::<Vec<_>>(),
            "err-",
        ))
        .any(|number| number > highest_archived)
    });

    assert_eq!(join_child(answer), 0);

    // Nothing was lost or duplicated across the manual rotation: the whole
    // numbered stream reads back exactly once, oldest-to-newest.
    let retained = tail_of(&active, policy.max_files, 10_000);
    let expected_outs: Vec<u64> = (1..=140).filter(|i| i % 2 == 0).collect();
    let expected_errs: Vec<u64> = (1..=140).filter(|i| i % 2 == 1).collect();
    assert_eq!(stream_numbers(&retained, "out-"), expected_outs);
    assert_eq!(stream_numbers(&retained, "err-"), expected_errs);
}

#[test]
fn retention_respects_max_archives() {
    let root = tempfile::tempdir().unwrap();
    let policy = LogRotation::new(160, 1).with_log_dir(root.path().join("logs"));
    let spec = spec_for(
        root.path(),
        &alternating_script(TOTAL_LINES, "0.002"),
        Some(policy.clone()),
    );
    let active = spec.log_path();

    let answer = launch_child(&spec);
    let code = join_child(answer);
    assert_eq!(code, 0);

    // Exactly one archive is allowed to exist, ever.
    assert!(rotated_log_path(&active, 1).is_file());
    assert!(!rotated_log_path(&active, 2).is_file());
    assert_eq!(hearthr::list_log_files(&active, policy.max_files).len(), 2);

    let retained = tail_of(&active, policy.max_files, 10_000);
    let outs = stream_numbers(&retained, "out-");
    assert_contiguous("stdout stream", &outs, 2);
    // The retained window is the fresh end only — the very first records
    // were dropped by the retention the writer honored.
    assert_eq!(outs.last().copied(), Some(TOTAL_LINES));
    assert!(
        !retained.iter().any(|line| line == "out-00002"),
        "a single archive cannot retain the first generation"
    );
}

#[test]
fn zero_archives_roll_in_place_leaving_no_archive_behind() {
    let root = tempfile::tempdir().unwrap();
    let policy = LogRotation::new(160, 0).with_log_dir(root.path().join("logs"));
    let spec = spec_for(
        root.path(),
        &alternating_script(TOTAL_LINES, "0.002"),
        Some(policy.clone()),
    );
    let active = spec.log_path();

    let answer = launch_child(&spec);
    let code = join_child(answer);
    assert_eq!(code, 0);

    // maxArchives = 0: the roll truncated the active file in place many
    // times and never produced a `.1` leftover.
    for index in 1..=5 {
        assert!(
            !rotated_log_path(&active, index).exists(),
            "index {index} must not exist with zero retained archives"
        );
    }
    assert_eq!(hearthr::list_log_files(&active, 0), vec![active.clone()]);

    let retained = tail_of(&active, 0, 10_000);
    let errs = stream_numbers(&retained, "err-");
    assert_contiguous("stderr stream", &errs, 2);
    assert_eq!(errs.last().copied(), Some(TOTAL_LINES - 1));
    // Only the tail survives in a truncating roll.
    assert!(read_log_tail(&active, 0, 10_000).unwrap().len() < 40);
}

#[test]
fn oversize_line_stays_bounded_by_the_documented_cap() {
    let root = tempfile::tempdir().unwrap();
    let active = root.path().join("logs/app.log");
    let policy = LogRotation::new(4096, 3);

    let mut writer = RotatingWriter::open(&active, policy.clone()).unwrap();
    let huge_line = "x".repeat(MAX_LINE_BYTES * 3);
    for line in ["before-1", "before-2"] {
        writeln!(writer, "{line}").unwrap();
    }
    writer
        .write_all(format!("{huge_line}\n").as_bytes())
        .expect("an oversize line is accepted, whole");
    for line in ["after-1", "after-2"] {
        writeln!(writer, "{line}").unwrap();
    }
    writer.flush().unwrap();

    let tail = tail_of(&active, policy.max_files, 8);
    assert_eq!(tail.len(), 5);
    assert_eq!(tail[0], "before-1");
    assert_eq!(tail[1], "before-2");
    assert_eq!(tail[3], "after-1");
    assert_eq!(tail[4], "after-2");

    // The oversize line came back capped: MAX_LINE_BYTES of content plus
    // the documented marker, never the full multi-megabyte line.
    let cut = &tail[2];
    assert!(cut.ends_with(TRUNCATION_MARKER));
    assert_eq!(cut.len(), MAX_LINE_BYTES + TRUNCATION_MARKER.len());
    for line in &tail {
        assert!(line.len() <= MAX_LINE_BYTES + TRUNCATION_MARKER.len());
    }

    // A small request against the same set reads only what it needs to
    // answer, despite the multi-megabyte archive on disk.
    assert_eq!(tail_of(&active, policy.max_files, 1), vec!["after-2"]);
}

#[test]
fn missing_file_reads_empty_and_a_refusing_log_recovers() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");

    // A log file that was never written reads as an empty tail.
    let never = logs.join("absent.log");
    assert_eq!(tail_of(&never, 3, 10), Vec::<String>::new());
    // And through the service verb with no rotation configured at all.
    let plain = spec_for(root.path(), "true", None);
    assert_eq!(read_logs(&plain, 10).unwrap(), Vec::<String>::new());

    // A write failure is survivable: while the directory refuses the log,
    // writes fail cleanly; when it recovers, so does the writer.
    fs::create_dir(&logs).unwrap();
    let active = logs.join("app.log");
    let policy = LogRotation::new(4096, 1);
    let mut writer = RotatingWriter::open(&active, policy.clone()).unwrap();
    writeln!(writer, "before").unwrap();

    fs::set_permissions(&logs, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(
        writer.write_all(b"lost\n").is_err(),
        "a write while the log dir refuses must surface as an error"
    );

    fs::set_permissions(&logs, fs::Permissions::from_mode(0o755)).unwrap();
    writeln!(writer, "after").expect("the writer recovers");
    writer.flush().unwrap();
    assert_eq!(tail_of(&active, policy.max_files, 10), vec!["before", "after"]);

    // Losing the file outright also recovers: the next write re-creates it.
    fs::remove_file(&active).unwrap();
    writeln!(writer, "rebuilt").expect("the writer re-creates a removed file");
    writer.flush().unwrap();
    assert_eq!(tail_of(&active, policy.max_files, 10), vec!["rebuilt"]);
}

#[test]
fn unrelated_files_in_the_log_dir_are_never_touched() {
    let root = tempfile::tempdir().unwrap();
    let logs = root.path().join("logs");
    fs::create_dir(&logs).unwrap();

    // An unrelated sibling plus a decoy that merely *looks* like an archive
    // out of this policy's retention range (which stops at .3).
    let sibling = logs.join("notes.backup");
    let decoy = root.path().join("logs/livelog.log.9");
    fs::write(&sibling, "untouched sibling\n").unwrap();
    fs::write(&decoy, "untouched decoy\n").unwrap();
    let before_sibling = fs::metadata(&sibling).unwrap();
    let before_decoy = fs::metadata(&decoy).unwrap();

    let policy = LogRotation::new(160, 3).with_log_dir(&logs);
    let spec = spec_for(
        root.path(),
        &alternating_script(300, "0.002"),
        Some(policy.clone()),
    );
    let active = spec.log_path();

    let answer = launch_child(&spec);
    // Throw a manual rotation at the live stream mid-run too: the rotation
    // machinery still only names `livelog.log` files.
    wait_until("the writer's first automatic rotation", || {
        rotated_log_path(&active, 1).is_file()
    });
    assert!(rotate_logs_now(&spec).expect("manual rotation"));
    assert_eq!(join_child(answer), 0);

    for (label, path, before) in [
        ("sibling", &sibling, &before_sibling),
        ("out-of-range decoy", &decoy, &before_decoy),
    ] {
        let after = fs::metadata(path).unwrap_or_else(|err| {
            panic!("{label} {} vanished: {err}", path.display())
        });
        assert_eq!(after.ino(), before.ino(), "{label} was replaced");
        assert_eq!(after.len(), before.len(), "{label} was truncated");
        assert_eq!(
            after.mtime(),
            before.mtime(),
            "{label} was rewritten"
        );
    }
    assert_eq!(
        fs::read_to_string(&sibling).unwrap(),
        "untouched sibling\n"
    );
    assert_eq!(
        fs::read_to_string(&decoy).unwrap(),
        "untouched decoy\n"
    );

    // Nothing ever grew a `.N` tail: only the log's own generations exist,
    // within the retention cap.
    for index in 1..=9 {
        assert!(
            !logs.join(format!("notes.backup.{index}")).exists(),
            "the rotation machinery renamed an unrelated file"
        );
    }
    assert!(!logs.join("livelog.log.4").exists());
    assert!(!logs.join("livelog.log.5").exists());
}
