// logging.rs — Pipe-safe logging with error state file and BEL alerting.
//
// Uses locked stderr writes that ignore BrokenPipe (EPIPE) errors instead of
// panicking via eprintln!, ensuring a closed logger pipe during system shutdown
// can never trigger panic="abort" mid-restore.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Logging verbosity level for psd-rs output.
///
/// Variants are ordered by verbosity: Error < Info < Debug.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error,
    Info,
    Debug,
}

impl LogLevel {
    /// Parse a log level string from the config file.
    /// Accepts "error", "info", or "debug" (case-insensitive).
    pub fn parse(s: &str) -> Option<LogLevel> {
        match s.to_lowercase().as_str() {
            "error" => Some(LogLevel::Error),
            "info" => Some(LogLevel::Info),
            "debug" => Some(LogLevel::Debug),
            _ => None,
        }
    }
}

impl std::str::FromStr for LogLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            format!("invalid LogLevel '{}' (expected error, info, or debug)", s)
        })
    }
}

/// Global log level, set once at startup from the config file.
static LOG_LEVEL: OnceLock<LogLevel> = OnceLock::new();

/// Initialize the global log level. Called once from run_daemon().
pub fn init(level: LogLevel) {
    let _ = LOG_LEVEL.set(level);
}

/// Returns the current log level. Defaults to Info if not initialized.
pub fn level() -> LogLevel {
    *LOG_LEVEL.get().unwrap_or(&LogLevel::Info)
}

/// Write a pre-formatted message to stderr atomically without panicking on EPIPE.
pub fn write_stderr(line: &str) {
    let stderr = io::stderr();
    let mut handle = stderr.lock();
    let _ = handle.write_all(line.as_bytes());
    let _ = handle.flush();
}

/// Returns the path to the persistent error state file.
///
/// Uses $XDG_RUNTIME_DIR/psd-rs.error with a multi-user-safe fallback to
/// /tmp/psd-rs-<uid>.error on runit or non-systemd setups.
pub fn error_state_path() -> PathBuf {
    crate::sys::runtime_file_path("psd-rs.error")
}

/// Write the error state file to signal a critical failure.
pub fn write_error_state(msg: &str) {
    let path = error_state_path();
    let _ = fs::write(&path, msg);
}

/// Clear the error state file on successful startup.
pub fn clear_error_state() {
    let path = error_state_path();
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
}

/// Log an error message. Always printed. Emits BEL and writes error state file.
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {{
        let msg = format!($($arg)*);
        $crate::logging::write_stderr(&format!("[ERROR] {}\x07\n", msg));
        $crate::logging::write_error_state(&msg);
    }};
}

/// Log a warning message. Printed at Info and Debug levels without BEL/error file.
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {{
        if $crate::logging::level() >= $crate::logging::LogLevel::Info {
            $crate::logging::write_stderr(&format!("[WARN] {}\n", format!($($arg)*)));
        }
    }};
}

/// Log an informational message. Printed at Info and Debug levels.
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {{
        if $crate::logging::level() >= $crate::logging::LogLevel::Info {
            $crate::logging::write_stderr(&format!("[INFO] {}\n", format!($($arg)*)));
        }
    }};
}

/// Log a debug message. Only printed at Debug level.
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {{
        if $crate::logging::level() >= $crate::logging::LogLevel::Debug {
            $crate::logging::write_stderr(&format!("[DEBUG] {}\n", format!($($arg)*)));
        }
    }};
}
