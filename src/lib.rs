// lib.rs — psd-rs crate root.
//
// Declares the module tree, defines shared types (BrowserConfig, BrowserType,
// LockStatus), provides shared helper functions used across modules, and exposes
// run_daemon() and print_status().

use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// --- Module declarations ---
pub mod browser;
pub mod config;
pub mod logging;
pub mod recovery;
pub mod sync;
pub mod sys;

// --- Shared types ---

/// The type of browser engine, determining lock detection and cleanup behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserType {
    /// Chromium-based: SingletonLock, Preferences JSON sanitization.
    Chromium,
    /// Gecko-based (Firefox family): profiles.ini, .parentlock handling.
    Gecko,
    /// Generic: plain rsync, PID/name lock verification.
    Generic,
}

impl BrowserType {
    pub fn as_str(self) -> &'static str {
        match self {
            BrowserType::Chromium => "chromium",
            BrowserType::Gecko => "gecko",
            BrowserType::Generic => "generic",
        }
    }
}

/// Configuration for a single managed browser profile.
#[derive(Clone, Debug)]
pub struct BrowserConfig {
    pub name: String,
    pub base_dir: PathBuf,
    pub profile_dir_name: String,
    pub lock_file_name: String,
    pub exclude_patterns: Vec<String>,
    pub browser_type: BrowserType,
}

/// Outcome of checking a profile's browser lock files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockStatus {
    /// No lock files were present.
    Clear,
    /// Stale lock file(s) from a dead process were found (and cleaned if `clean_stale` was true).
    CleanedStale,
    /// A live browser/application process owns the profile lock.
    Running,
}

// --- Shared helper functions ---

/// Construct the volatile RAM profile path in a multi-user safe manner.
///
/// Produces paths like: /dev/shm/username-firefox-arp45dlc.Nihil
pub fn get_volatile_path(volatile_base: &Path, browser_name: &str, profile_leaf: &str) -> PathBuf {
    let username = env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("uid{}", unsafe { libc::getuid() }));
    let sanitized_leaf = profile_leaf.replace('/', "-");
    volatile_base.join(format!(
        "{}-{}-{}",
        username,
        browser_name.to_lowercase(),
        sanitized_leaf
    ))
}

/// Clean up any leftover lock symlinks or socket files in a profile directory.
pub fn cleanup_stale_locks(profile_path: &Path) {
    let stale_files = [
        "SingletonLock",
        "SingletonSocket",
        "lockfile",
        "lock",
        ".parentlock",
    ];
    for file in &stale_files {
        let p = profile_path.join(file);
        if p.exists() || fs::symlink_metadata(&p).is_ok() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// Sanitize Chromium's Preferences file so that exit_type is marked as Normal
/// and exited_cleanly is true.
///
/// Prevents Chromium from showing "Closed unexpectedly" banners upon launch.
/// Only called during crash recovery, never during live sync.
pub fn sanitize_chromium_preferences(profile_path: &Path) {
    let pref_path = profile_path.join("Preferences");
    if pref_path.exists()
        && let Ok(content) = fs::read_to_string(&pref_path)
    {
        let sanitized = content
            .replace("\"exit_type\":\"Crashed\"", "\"exit_type\":\"Normal\"")
            .replace("\"exit_type\": \"Crashed\"", "\"exit_type\": \"Normal\"")
            .replace("\"exit_type\":\"SessionEnded\"", "\"exit_type\":\"Normal\"")
            .replace(
                "\"exit_type\": \"SessionEnded\"",
                "\"exit_type\":\"Normal\"",
            )
            .replace("\"exited_cleanly\":false", "\"exited_cleanly\":true")
            .replace("\"exited_cleanly\": false", "\"exited_cleanly\": true");

        if sanitized != content {
            let _ = fs::write(&pref_path, sanitized);
        }
    }
}

/// Extract a trailing numeric PID from a lock symlink target or PID text.
///
/// Works for Firefox (`127.0.1.1:+14523`), Chromium (`host-14523`), and raw PIDs.
fn extract_trailing_pid(text: &str) -> Option<i32> {
    let mut pid_str = String::new();
    for c in text.trim().chars().rev() {
        if c.is_ascii_digit() {
            pid_str.insert(0, c);
        } else if !pid_str.is_empty() {
            break;
        }
    }
    pid_str.parse::<i32>().ok().filter(|&pid| pid > 0)
}

/// Verify whether `/proc/<pid>` belongs to a live process matching `config`.
fn pid_matches_browser(pid: i32, config: &BrowserConfig) -> bool {
    let proc_dir = format!("/proc/{}", pid);
    if fs::metadata(&proc_dir).is_err() {
        return false;
    }

    let comm_opt = fs::read_to_string(format!("/proc/{}/comm", pid))
        .ok()
        .map(|s| s.trim().to_lowercase());
    let cmdline_opt = fs::read(format!("/proc/{}/cmdline", pid))
        .ok()
        .map(|bytes| {
            bytes
                .into_iter()
                .map(|b| if b == 0 { b' ' } else { b })
                .collect::<Vec<u8>>()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).to_lowercase());

    // If /proc/<pid> exists but neither comm nor cmdline is readable (e.g. hidepid),
    // treat Generic locks conservatively as live so we don't delete active locks.
    if comm_opt.is_none() && cmdline_opt.is_none() {
        return config.browser_type == BrowserType::Generic;
    }

    let comm = comm_opt.as_deref().unwrap_or("");
    let cmdline = cmdline_opt.as_deref().unwrap_or("");
    let matches_token = |tok: &str| !tok.is_empty() && (comm.contains(tok) || cmdline.contains(tok));

    let name_lower = config.name.to_lowercase();
    if matches_token(&name_lower) {
        return true;
    }

    match config.browser_type {
        BrowserType::Gecko => [
            "firefox",
            "geckomain",
            "xulrunner",
            "librewolf",
            "waterfox",
            "zen",
            "floorp",
            "thunderbird",
            "palemoon",
            "seamonkey",
        ]
        .iter()
        .any(|tok| matches_token(tok)),
        BrowserType::Chromium => [
            "chrome",
            "chromium",
            "brave",
            "vivaldi",
            "msedge",
            "opera",
            "thorium",
            "helium",
            "electron",
        ]
        .iter()
        .any(|tok| matches_token(tok)),
        BrowserType::Generic => {
            let profile_lower = config.profile_dir_name.to_lowercase();
            let last_segment = profile_lower.rsplit('.').next().unwrap_or(&profile_lower);
            let leaf = leaf_name(Path::new(&profile_lower), &profile_lower);
            matches_token(last_segment) || matches_token(&leaf)
        }
    }
}

/// Fallback check for Flatpak-sandboxed browsers (`~/.var/app/<app-id>/...`),
/// whose lock symlink records an internal container PID (typically PID 2) that
/// does not correspond to the host `/proc/<pid>`.
fn is_flatpak_browser_running(profile_path: &Path, config: &BrowserConfig) -> bool {
    if !profile_path.to_string_lossy().contains("/.var/app/") {
        return false;
    }

    let my_uid = unsafe { libc::getuid() };
    let entries = match fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return false,
    };

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Ok(host_pid) = name_str.parse::<i32>() else {
            continue;
        };
        if let Ok(meta) = entry.metadata()
            && meta.uid() == my_uid
            && pid_matches_browser(host_pid, config)
        {
            return true;
        }
    }
    false
}

/// Detect running `Type generic` applications that do not create a traditional
/// browser lock file (such as Tauri/WebKitGTK apps like `whatRust`).
///
/// Inspects `/proc/<pid>` processes owned by the current UID (excluding psd-rs)
/// for either:
/// 1. Executable / `comm` name matching `config.name` (or the trailing segment
///    of `config.profile_dir_name` when at least 4 characters long).
/// 2. Any open file descriptor in `/proc/<pid>/fd` pointing inside `profile_path`
///    (also catches helper processes like `WebKitNetworkProcess` flushing SQLite).
fn is_generic_app_running(profile_path: &Path, config: &BrowserConfig) -> bool {
    let my_uid = unsafe { libc::getuid() };
    let my_pid = std::process::id() as i32;
    let canonical_profile = fs::canonicalize(profile_path).ok();

    let name_token = config.name.trim().to_lowercase();
    let profile_lower = config.profile_dir_name.trim().to_lowercase();
    let segment_token = profile_lower
        .rsplit(['.', '/'])
        .next()
        .filter(|s| s.len() >= 4)
        .unwrap_or("");

    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<i32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }

        if let Ok(comm) = fs::read_to_string(format!("/proc/{}/comm", pid)) {
            let comm_lower = comm.trim().to_lowercase();
            if (!name_token.is_empty() && comm_lower.contains(&name_token))
                || (!segment_token.is_empty() && comm_lower.contains(segment_token))
            {
                return true;
            }
        }

        if let Ok(exe_path) = fs::read_link(format!("/proc/{}/exe", pid)) {
            let exe_str = exe_path.to_string_lossy();
            let clean_exe = exe_str.strip_suffix(" (deleted)").unwrap_or(&exe_str);
            if let Some(exe_name) = Path::new(clean_exe).file_name().and_then(|n| n.to_str()) {
                let exe_lower = exe_name.to_lowercase();
                if (!name_token.is_empty() && exe_lower.contains(&name_token))
                    || (!segment_token.is_empty() && exe_lower.contains(segment_token))
                {
                    return true;
                }
            }
        }

        if let Ok(fds) = fs::read_dir(format!("/proc/{}/fd", pid)) {
            for fd_entry in fds.flatten() {
                if let Ok(target) = fs::read_link(fd_entry.path()) {
                    let target_str = target.to_string_lossy();
                    let clean_target = Path::new(
                        target_str
                            .strip_suffix(" (deleted)")
                            .unwrap_or(&target_str),
                    );
                    if clean_target.starts_with(profile_path) {
                        return true;
                    }
                    if let Some(ref canon) = canonical_profile
                        && clean_target.starts_with(canon)
                    {
                        return true;
                    }
                }
            }
        }
    }

    false
}

/// Inspect a profile's lock symlink/file and verify process liveness.
///
/// When `clean_stale` is true, stale locks from dead processes are removed and
/// `LockStatus::CleanedStale` is returned (allowing callers to apply `CooldownDelay`).
/// When `clean_stale` is false (e.g. `psd-rs --status`), no files are modified.
pub fn inspect_browser_lock(
    profile_path: &Path,
    config: &BrowserConfig,
    clean_stale: bool,
) -> LockStatus {
    let lock_path = profile_path.join(&config.lock_file_name);

    // 1. Lock symlink (Firefox `lock -> 127.0.1.1:+PID`, Chromium `SingletonLock -> host-PID`)
    if let Ok(target) = fs::read_link(&lock_path) {
        if let Some(target_str) = target.to_str()
            && let Some(pid) = extract_trailing_pid(target_str)
            && (pid_matches_browser(pid, config)
                || is_flatpak_browser_running(profile_path, config))
        {
            return LockStatus::Running;
        }

        if clean_stale {
            log_info!(
                "[{}] Detected stale lock symlink {:?}. Cleaning up...",
                config.name,
                lock_path
            );
            let _ = fs::remove_file(&lock_path);
            let _ = fs::remove_file(profile_path.join(".parentlock"));
        }
        return LockStatus::CleanedStale;
    }

    // 2. Regular PID lock file (used by some Generic applications)
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && meta.file_type().is_file()
    {
        if let Ok(contents) = fs::read_to_string(&lock_path)
            && let Some(pid) = extract_trailing_pid(&contents)
            && (pid_matches_browser(pid, config)
                || is_flatpak_browser_running(profile_path, config))
        {
            return LockStatus::Running;
        }

        if clean_stale {
            log_info!(
                "[{}] Detected stale lock file {:?}. Cleaning up...",
                config.name,
                lock_path
            );
            let _ = fs::remove_file(&lock_path);
            let _ = fs::remove_file(profile_path.join(".parentlock"));
        }
        return LockStatus::CleanedStale;
    }

    // 3. Orphaned Firefox .parentlock without primary lock symlink
    let parentlock = profile_path.join(".parentlock");
    if parentlock.exists() {
        if clean_stale {
            log_info!(
                "[{}] Detected orphaned .parentlock in {:?}. Cleaning up...",
                config.name,
                profile_path
            );
            let _ = fs::remove_file(&parentlock);
        }
        return LockStatus::CleanedStale;
    }

    // 4. Lockfile-less Generic applications (e.g. Tauri/WebKitGTK apps like whatRust)
    if config.browser_type == BrowserType::Generic && is_generic_app_running(profile_path, config) {
        return LockStatus::Running;
    }

    LockStatus::Clear
}

/// Backwards-compatible helper: check if a browser is running, cleaning stale locks.
pub fn is_browser_running(profile_path: &Path, lock_file: &str) -> bool {
    let browser_type = match lock_file {
        "SingletonLock" => BrowserType::Chromium,
        "lock" => BrowserType::Gecko,
        _ => BrowserType::Generic,
    };
    let dummy = BrowserConfig {
        name: String::new(),
        base_dir: profile_path.parent().unwrap_or_else(|| Path::new("")).to_path_buf(),
        profile_dir_name: leaf_name(profile_path, ""),
        lock_file_name: lock_file.to_string(),
        exclude_patterns: Vec::new(),
        browser_type,
    };
    inspect_browser_lock(profile_path, &dummy, true) == LockStatus::Running
}

/// Extract the leaf folder name from a profile path.
pub fn leaf_name(full_profile_path: &Path, fallback: &str) -> String {
    full_profile_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback)
        .to_string()
}

/// Run rsync to synchronize two directories.
///
/// Uses -a (archive mode), --delete, and --delete-excluded flags.
pub fn rsync(src: &Path, dst: &Path, excludes: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("rsync");
    cmd.arg("-a").arg("--delete").arg("--delete-excluded");
    for exclude in excludes {
        cmd.arg(format!("--exclude={}", exclude));
    }
    let status = cmd
        .arg(format!("{}/", src.display()))
        .arg(format!("{}/", dst.display()))
        .status()
        .map_err(|e| format!("Failed to execute rsync: {}", e))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!("rsync exited with status: {}", status))
    }
}

// --- Read-only Status Report (`psd-rs --status`) ---

/// Print a read-only summary of daemon state and every configured profile.
pub fn print_status(config: &config::PsdConfig) {
    println!("psd-rs v{}", env!("CARGO_PKG_VERSION"));

    match sys::InstanceLock::probe_running() {
        Some(Some(pid)) => println!("Daemon:    running (PID {})", pid),
        Some(None) => println!("Daemon:    running"),
        None => println!("Daemon:    stopped"),
    }

    if config.sync_interval > 0 {
        println!("Sync:      every {}s (send SIGUSR1 to sync immediately)", config.sync_interval);
    } else {
        println!("Sync:      periodic disabled (send SIGUSR1 to sync immediately)");
    }
    println!("Volatile:  {}", config.volatile_path.display());

    let err_path = logging::error_state_path();
    if let Ok(err_msg) = fs::read_to_string(&err_path) {
        let trimmed = err_msg.trim();
        if !trimmed.is_empty() {
            println!("LastError: {} ({})", trimmed, err_path.display());
        }
    }

    println!();
    println!(
        "{:<14} {:<10} {:<20} {:<10} PATH / TARGET",
        "PROFILE", "TYPE", "STATE", "PROCESS"
    );
    println!("{}", "-".repeat(78));

    for browser in &config.browsers {
        let full_profile_path = browser.base_dir.join(&browser.profile_dir_name);
        let leaf = leaf_name(&full_profile_path, &browser.profile_dir_name);

        let mut backup_path = full_profile_path.clone();
        backup_path.set_file_name(format!("{}-backup", leaf));

        let mut stale_path = full_profile_path.clone();
        stale_path.set_file_name(format!("{}-stale", leaf));

        let volatile_path = get_volatile_path(&config.volatile_path, &browser.name, &leaf);
        let backup_exists = backup_path.exists();

        let proc_check_path = if volatile_path.exists() {
            &volatile_path
        } else {
            &full_profile_path
        };
        let proc_state = match inspect_browser_lock(proc_check_path, browser, false) {
            LockStatus::Running => "running",
            LockStatus::CleanedStale => "stale-lock",
            LockStatus::Clear => "stopped",
        };

        let (state_str, detail_str) = match fs::symlink_metadata(&full_profile_path) {
            Ok(meta) if meta.file_type().is_symlink() => match fs::read_link(&full_profile_path) {
                Ok(target) => {
                    let resolved = recovery::resolve_symlink_target(&full_profile_path, &target);
                    if !resolved.exists() {
                        (
                            "Dangling Symlink!",
                            format!(
                                "-> {} (backup: {})",
                                target.display(),
                                if backup_exists { "present" } else { "MISSING" }
                            ),
                        )
                    } else if resolved == volatile_path {
                        (
                            "Active in RAM",
                            format!(
                                "{} (backup: {})",
                                volatile_path.display(),
                                if backup_exists { "ok" } else { "MISSING" }
                            ),
                        )
                    } else {
                        ("External Symlink", format!("-> {}", target.display()))
                    }
                }
                Err(e) => ("Unreadable Symlink", format!("{}", e)),
            },
            Ok(meta) if meta.file_type().is_dir() => {
                if backup_exists {
                    (
                        "Split-Brain!",
                        format!("both {} and -backup exist", full_profile_path.display()),
                    )
                } else {
                    ("On Disk", full_profile_path.display().to_string())
                }
            }
            Ok(_) => ("Other File", full_profile_path.display().to_string()),
            Err(_) => {
                if backup_exists {
                    (
                        "Orphaned Backup!",
                        format!("missing profile; backup at {}", backup_path.display()),
                    )
                } else if stale_path.exists() {
                    (
                        "Missing! (-stale)",
                        format!("found {}", stale_path.display()),
                    )
                } else {
                    ("Missing", full_profile_path.display().to_string())
                }
            }
        };

        println!(
            "{:<14} {:<10} {:<20} {:<10} {}",
            browser.name,
            browser.browser_type.as_str(),
            state_str,
            proc_state,
            detail_str
        );
    }
}

// --- Daemon entry point ---

/// Sync all profiles currently owned in RAM, dropping management if a profile's
/// volatile RAM folder vanished externally.
fn sync_managed_browsers(config: &config::PsdConfig, managed: &[AtomicBool]) {
    for (idx, browser_config) in config.browsers.iter().enumerate() {
        if !managed[idx].load(Ordering::SeqCst) {
            continue;
        }
        if sync::sync_volatile_to_backup(browser_config, &config.volatile_path)
            == sync::SyncOutcome::LostManagement
        {
            managed[idx].store(false, Ordering::SeqCst);
        }
    }
}

/// Main daemon lifecycle: acquire lock, install signal pipe, initialize profiles
/// in parallel, block on zero-wakeup `poll()`, and restore in parallel on shutdown.
pub fn run_daemon(config: config::PsdConfig) -> Result<(), Box<dyn std::error::Error>> {
    logging::init(config.log_level);

    if config.browsers.is_empty() {
        return Err("No browsers configured. Check your config file.".into());
    }

    // 1. Enforce single-instance execution BEFORE touching error state or profiles.
    let _instance_lock = sys::InstanceLock::acquire()?;

    logging::clear_error_state();

    // 2. Install POSIX signal handlers BEFORE initializing browsers so SIGTERM
    //    during startup rsync is caught gracefully instead of killing mid-swap.
    let signals = sys::SignalMonitor::install()?;

    log_info!("psd-rs v{} starting", env!("CARGO_PKG_VERSION"));

    // 3. Parallel browser initialization (recovery + rsync to RAM + symlink).
    let managed: Vec<AtomicBool> = config
        .browsers
        .iter()
        .map(|_| AtomicBool::new(false))
        .collect();

    std::thread::scope(|s| {
        for (idx, browser_config) in config.browsers.iter().enumerate() {
            let volatile_path = &config.volatile_path;
            let cooldown_delay = config.cooldown_delay;
            let signals_ref = &signals;
            let managed_slot = &managed[idx];

            s.spawn(move || {
                if signals_ref.is_shutdown_requested() {
                    return;
                }
                let outcome = browser::process_browser(
                    browser_config,
                    volatile_path,
                    cooldown_delay,
                    || signals_ref.is_shutdown_requested(),
                );
                if outcome == browser::BrowserInitOutcome::Managed {
                    managed_slot.store(true, Ordering::SeqCst);
                }
            });
        }
    });

    let active_count = managed.iter().filter(|m| m.load(Ordering::SeqCst)).count();
    let wait_timeout = if config.sync_interval > 0 {
        log_info!(
            "Daemon started ({}/{} profiles active in RAM). Syncing every {}s (SIGUSR1 for immediate sync).",
            active_count,
            config.browsers.len(),
            config.sync_interval
        );
        Some(Duration::from_secs(config.sync_interval))
    } else {
        log_info!(
            "Daemon started ({}/{} profiles active in RAM). Periodic sync disabled (SIGUSR1 for immediate sync).",
            active_count,
            config.browsers.len()
        );
        None
    };

    // 4. Zero-wakeup poll() event loop.
    loop {
        match signals.wait(wait_timeout) {
            sys::WaitEvent::Shutdown => {
                log_info!("Termination signal received. Initiating graceful shutdown...");
                break;
            }
            sys::WaitEvent::SyncNow => {
                log_info!("--- Manual sync triggered (SIGUSR1) ---");
                sync_managed_browsers(&config, &managed);
            }
            sys::WaitEvent::Timeout => {
                log_info!("--- Periodic sync triggered ---");
                sync_managed_browsers(&config, &managed);
            }
        }
    }

    // 5. Parallel graceful shutdown ONLY for profiles actively managed in RAM.
    std::thread::scope(|s| {
        for (idx, browser_config) in config.browsers.iter().enumerate() {
            if !managed[idx].load(Ordering::SeqCst) {
                log_debug!(
                    "[{}] Skipping shutdown restore (not managed in RAM).",
                    browser_config.name
                );
                continue;
            }
            let volatile_path = &config.volatile_path;
            let grace = config.shutdown_grace_period;
            s.spawn(move || {
                sync::restore_profile_to_disk(browser_config, volatile_path, grace);
            });
        }
    });

    log_info!("Daemon shutdown complete. Goodbye!");
    Ok(())
}
