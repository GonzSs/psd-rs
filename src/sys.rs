// sys.rs — Low-level POSIX primitives: single-instance flock and signal self-pipe.
//
// Replaces external signal threads and 1-second sleep polling with:
//   - InstanceLock: exclusive kernel flock() preventing concurrent psd-rs daemons.
//   - SignalMonitor: sigaction + non-blocking self-pipe + poll() for zero-wakeup
//     idle waiting, sub-millisecond shutdown reaction, and SIGUSR1 manual sync.

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// Build a per-user runtime file path in $XDG_RUNTIME_DIR, falling back to
/// /tmp/<stem>-<uid>.<ext> when XDG_RUNTIME_DIR is unset or unavailable.
pub fn runtime_file_path(filename: &str) -> PathBuf {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
            return PathBuf::from(trimmed).join(filename);
        }
    }

    let uid = unsafe { libc::getuid() };
    match filename.rsplit_once('.') {
        Some((stem, ext)) => PathBuf::from(format!("/tmp/{}-{}.{}", stem, uid, ext)),
        None => PathBuf::from(format!("/tmp/{}-{}", filename, uid)),
    }
}

// --- Single-instance daemon lock ---

/// Exclusive file lock held for the entire lifetime of the daemon.
///
/// Backed by kernel `flock(LOCK_EX | LOCK_NB)`. If the process crashes or is
/// killed with SIGKILL, the kernel automatically releases the lock when the
/// file descriptor closes, avoiding stale PID-file deadlocks.
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// Default lock file path for the current user.
    pub fn lock_path() -> PathBuf {
        runtime_file_path("psd-rs.lock")
    }

    /// Acquire the exclusive single-instance lock at the default path.
    pub fn acquire() -> Result<Self, String> {
        Self::acquire_at(&Self::lock_path())
    }

    /// Acquire an exclusive non-blocking lock at a specific path.
    pub fn acquire_at(path: &Path) -> Result<Self, String> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| format!("Failed to open lock file {}: {}", path.display(), e))?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                let mut contents = String::new();
                let _ = file.read_to_string(&mut contents);
                let pid_str = contents.trim();
                if !pid_str.is_empty() {
                    return Err(format!(
                        "Another psd-rs instance is already running (PID {}, lock {}).",
                        pid_str,
                        path.display()
                    ));
                }
                return Err(format!(
                    "Another psd-rs instance is already running (lock {}).",
                    path.display()
                ));
            }
            return Err(format!(
                "Failed to acquire lock on {}: {}",
                path.display(),
                err
            ));
        }

        // Write our PID for diagnostics (--status / conflict messages).
        // Do not unlink the lock file on drop: unlinking open flock files creates
        // an inode race allowing two processes to lock different inodes.
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(InstanceLock { _file: file })
    }

    /// Non-destructively probe whether a daemon holds the default instance lock.
    ///
    /// Returns `None` if no daemon holds the lock, or `Some(pid_opt)` if locked.
    pub fn probe_running() -> Option<Option<u32>> {
        Self::probe_running_at(&Self::lock_path())
    }

    /// Non-destructively probe whether an exclusive lock is held at `path`.
    pub fn probe_running_at(path: &Path) -> Option<Option<u32>> {
        let mut file = OpenOptions::new().read(true).open(path).ok()?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if rc == 0 {
            unsafe {
                let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            None
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                let mut contents = String::new();
                let _ = file.read_to_string(&mut contents);
                Some(contents.trim().parse::<u32>().ok())
            } else {
                None
            }
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicitly unlock the open file description immediately on drop so
        // concurrent fork()-before-exec() children (e.g. spawning rsync) cannot
        // briefly prolong the lock via an inherited descriptor before execve().
        unsafe {
            let _ = libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

// --- POSIX Signal Self-Pipe & Zero-Wakeup Poll ---

static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SYNC_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe POSIX handler for SIGINT, SIGTERM, SIGHUP, and SIGUSR1.
extern "C" fn handle_signal(sig: libc::c_int) {
    let byte: u8 = if sig == libc::SIGUSR1 {
        SYNC_REQUESTED.store(true, Ordering::SeqCst);
        b'U'
    } else {
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
        b'T'
    };

    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            let saved_errno = *libc::__errno_location();
            let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
            *libc::__errno_location() = saved_errno;
        }
    }
}

/// Event returned by [`SignalMonitor::wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitEvent {
    /// The timeout elapsed without a signal.
    Timeout,
    /// Termination requested (SIGTERM, SIGINT, or SIGHUP).
    Shutdown,
    /// Immediate sync requested (SIGUSR1).
    SyncNow,
}

/// Monitors POSIX process signals via a non-blocking self-pipe and `poll()`.
pub struct SignalMonitor {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
}

impl SignalMonitor {
    /// Create the self-pipe and install handlers for SIGINT, SIGTERM, SIGHUP, and SIGUSR1.
    pub fn install() -> Result<Self, String> {
        let mut fds = [-1 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(format!(
                "Failed to create signal pipe: {}",
                io::Error::last_os_error()
            ));
        }

        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        if SIGNAL_WRITE_FD
            .compare_exchange(-1, write_fd.as_raw_fd(), Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("SignalMonitor is already installed in this process.".to_string());
        }

        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        SYNC_REQUESTED.store(false, Ordering::SeqCst);

        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut sa.sa_mask);
        }
        sa.sa_sigaction = (handle_signal as extern "C" fn(libc::c_int)) as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;

        for &sig in &[libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1] {
            let sig_rc = unsafe { libc::sigaction(sig, &sa, std::ptr::null_mut()) };
            if sig_rc != 0 {
                SIGNAL_WRITE_FD.store(-1, Ordering::SeqCst);
                return Err(format!(
                    "Failed to register signal handler ({}): {}",
                    sig,
                    io::Error::last_os_error()
                ));
            }
        }

        Ok(SignalMonitor {
            read_fd,
            _write_fd: write_fd,
        })
    }

    /// Returns true if a termination signal has been received.
    pub fn is_shutdown_requested(&self) -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
    }

    /// Drain all pending bytes from the signal pipe.
    fn drain_pipe(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    /// Block with zero CPU wakeups until `timeout` elapses or a signal arrives.
    ///
    /// Pass `None` to wait indefinitely until a signal arrives (used when
    /// periodic sync is disabled via `SyncInterval 0`).
    pub fn wait(&self, timeout: Option<Duration>) -> WaitEvent {
        let deadline = timeout.map(|d| Instant::now() + d);

        loop {
            if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                self.drain_pipe();
                return WaitEvent::Shutdown;
            }
            if SYNC_REQUESTED.swap(false, Ordering::SeqCst) {
                self.drain_pipe();
                return WaitEvent::SyncNow;
            }

            let poll_timeout_ms: libc::c_int = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return WaitEvent::Timeout;
                    }
                    (dl - now).as_millis().min(libc::c_int::MAX as u128) as libc::c_int
                }
                None => -1,
            };

            let mut pfd = libc::pollfd {
                fd: self.read_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };

            let rc = unsafe { libc::poll(&mut pfd, 1, poll_timeout_ms) };
            if rc > 0 {
                self.drain_pipe();
            } else if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    self.drain_pipe();
                    continue;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

impl Drop for SignalMonitor {
    fn drop(&mut self) {
        // Invalidate the write fd BEFORE OwnedFd closes it so any late signal
        // cannot write into a closed or recycled descriptor.
        SIGNAL_WRITE_FD.store(-1, Ordering::SeqCst);
    }
}
