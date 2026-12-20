//! Live log proxy: carries a launched app's own stdout and stderr through
//! the service's [`RotatingWriter`], so the bounded [`LogRotation`] applies
//! to sustained output too — the rotation happens inside the launcher while
//! the app keeps running, with no restart and no operator round.
//!
//! Each stream is read a line at a time and handed to the writer as one
//! write, so a threshold rotation never splits an app line across two
//! files. The oversize policy is explicit: a stream is never buffered past
//! [`PUMP_LINE_CAP`] bytes — a longer run of output passes through in
//! cap-sized pieces and is never re-newlined, so it may span a rotation
//! boundary and, per [`crate::read_log_tail`]'s complete-line rule, will not
//! read back as a retained line. Memory per stream is bounded by the cap.
//!
//! A writer failure (an unwritable log directory, say) never kills or
//! blocks the app: the pumps keep draining the pipes and drop records while
//! the log refuses, announce the failure once on the launcher's stderr, and
//! resume when the writer accepts again.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::log_rotation::RotatingWriter;
use crate::spec::ServiceSpec;

/// Per-stream read cap: the pump buffers at most this many bytes of an
/// unterminated app line before passing them to the writer as-is.
const PUMP_LINE_CAP: usize = 1024 * 1024;

/// Spawn the command the spec names with its two output streams piped,
/// append every line they produce to the service's rotating log, and answer
/// with the child's exit code.
///
/// The stop signals an OS manager sends to the launcher (`SIGTERM`,
/// `SIGINT`, `SIGHUP`, `SIGQUIT`) are forwarded to the app for as long as
/// this proxy runs — any handlers found on entry are restored before it
/// returns — so `systemctl --user stop` / a launchd stop still lands on the
/// supervised process within the manager's grace window.
pub(crate) fn spawn_and_log(spec: &ServiceSpec, mut command: Command) -> Result<i32, String> {
    let rotation = spec
        .log_rotation
        .as_ref()
        .ok_or("the live log proxy needs a spec with log_rotation configured")?;
    let writer = RotatingWriter::open(spec.log_path(), rotation.clone())?;

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| format!("launching {}: {err}", spec.binary.display()))?;
    let pid = child.id();

    let shared = Arc::new(Mutex::new(writer));
    let mut pumps = Vec::new();
    let streams: [Option<Box<dyn Read + Send>>; 2] = [
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    ];
    for pipe in streams.into_iter().flatten() {
        let shared = Arc::clone(&shared);
        pumps.push(std::thread::spawn(move || pump_stream(pipe, &shared)));
    }

    let status = {
        let _forwarder = signals::SignalForwarder::attach(pid);
        child.wait()
    };
    // The child is gone; its pipe ends closed, so both pumps are finishing.
    for pump in pumps {
        let _ = pump.join();
    }
    let status =
        status.map_err(|err| format!("waiting for {}: {err}", spec.binary.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn pump_stream<R: Read>(pipe: R, shared: &Mutex<RotatingWriter>) {
    let mut reader = BufReader::new(pipe);
    let mut line: Vec<u8> = Vec::with_capacity(8 * 1024);
    let mut failing = false;
    loop {
        line.clear();
        let read = {
            let mut capped = (&mut reader).take(PUMP_LINE_CAP as u64);
            capped.read_until(b'\n', &mut line)
        };
        let bytes = match read {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if !line.ends_with(b"\n") {
            if bytes >= PUMP_LINE_CAP {
                // An oversize run of output: pass the cap-sized piece
                // through verbatim — no newline is ever invented inside it.
                write_line(&line, shared, &mut failing);
                continue;
            }
            // The stream ended mid-line: complete the app's final line.
            line.push(b'\n');
            write_line(&line, shared, &mut failing);
            break;
        }
        write_line(&line, shared, &mut failing);
    }
}

fn write_line(line: &[u8], shared: &Mutex<RotatingWriter>, failing: &mut bool) {
    // A poisoned lock means a pump died holding it; carrying on is the
    // app's only chance at surviving its own log.
    let mut writer = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match writer.write_all(line) {
        Ok(()) => {
            if *failing {
                eprintln!(
                    "hearthr: log writing to {} resumed",
                    writer.path().display()
                );
                *failing = false;
            }
        }
        Err(err) => {
            if !*failing {
                eprintln!(
                    "hearthr: log write to {} failed: {err}",
                    writer.path().display()
                );
                *failing = true;
            }
            // The app must never block on a refusing log; back the drop
            // loop off so a persistently broken directory cannot spin.
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(unix)]
mod signals {
    //! Forward the manager's stop signals to the proxied app: the handler
    //! hands the signal number to a relay thread through a self-pipe
    //! (`write(2)` is async-signal-safe), the relay re-raises it at the
    //! child. Handlers found on attach are saved and restored on drop.

    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    /// The self-pipe write end the signal handlers pour into.
    static SIGNAL_WRITE: AtomicI32 = AtomicI32::new(-1);

    /// The relay's shutdown wake-up: signal `0` only probes liveness.
    const WAKEUP: libc::c_int = 0;

    pub(crate) struct SignalForwarder {
        stop: Arc<AtomicBool>,
        read_fd: libc::c_int,
        write_fd: libc::c_int,
        relay: Option<JoinHandle<()>>,
        saved: Vec<(libc::c_int, libc::sigaction)>,
    }

    impl SignalForwarder {
        pub(crate) fn attach(pid: u32) -> Option<Self> {
            let mut fds = [0 as libc::c_int; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return None;
            }
            SIGNAL_WRITE.store(fds[1], Ordering::Release);

            let mut saved = Vec::new();
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
                action.sa_sigaction = forward as *const () as usize;
                action.sa_flags = libc::SA_RESTART;
                unsafe { libc::sigemptyset(&mut action.sa_mask) };
                let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
                if unsafe { libc::sigaction(sig, &action, &mut previous) } == 0 {
                    saved.push((sig, previous));
                }
            }

            let stop = Arc::new(AtomicBool::new(false));
            let relay_stop = Arc::clone(&stop);
            let read_fd = fds[0];
            let relay = std::thread::Builder::new()
                .name("hearthr-signal-forward".into())
                .spawn(move || relay_loop(read_fd, pid, &relay_stop))
                .ok();
            let forwarder = Self {
                stop,
                read_fd: fds[0],
                write_fd: fds[1],
                relay,
                saved,
            };
            // A relay thread that never started means nobody would drain
            // the pipe or restore the handlers: tear the whole attach down.
            if forwarder.relay.is_none() {
                drop(forwarder);
                return None;
            }
            Some(forwarder)
        }
    }

    extern "C" fn forward(sig: libc::c_int) {
        let fd = SIGNAL_WRITE.load(Ordering::Relaxed);
        if fd >= 0 {
            unsafe {
                let _ = libc::write(
                    fd,
                    &sig as *const libc::c_int as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>(),
                );
            }
        }
    }

    fn relay_loop(read_fd: libc::c_int, pid: u32, stop: &AtomicBool) {
        let mut buf = [0u8; std::mem::size_of::<libc::c_int>()];
        while !stop.load(Ordering::Relaxed) {
            let read =
                unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if read as usize == buf.len() {
                let sig = libc::c_int::from_ne_bytes(buf);
                if sig != 0 {
                    unsafe {
                        let _ = libc::kill(pid as libc::pid_t, sig);
                    }
                }
            } else if read < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
        }
    }

    impl Drop for SignalForwarder {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // Wake the relay out of its blocking read.
            let wake = WAKEUP;
            unsafe {
                let _ = libc::write(
                    self.write_fd,
                    &wake as *const libc::c_int as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>(),
                );
            }
            if let Some(relay) = self.relay.take() {
                let _ = relay.join();
            }
            for (sig, previous) in std::mem::take(&mut self.saved) {
                unsafe {
                    let _ = libc::sigaction(sig, &previous, std::ptr::null_mut());
                }
            }
            SIGNAL_WRITE.store(-1, Ordering::Relaxed);
            unsafe {
                let _ = libc::close(self.read_fd);
                let _ = libc::close(self.write_fd);
            }
        }
    }
}

#[cfg(not(unix))]
mod signals {
    pub(crate) struct SignalForwarder;

    impl SignalForwarder {
        pub(crate) fn attach(_pid: u32) -> Option<Self> {
            Some(Self)
        }
    }
}
