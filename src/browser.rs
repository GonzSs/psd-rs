// browser.rs — Browser initialization pipeline.
//
// For each configured browser: heal dangling symlinks or orphaned backups,
// adopt existing RAM sessions, verify the browser isn't running, resolve
// split-brain states, stage the profile into RAM via rsync FIRST, and finally
// perform a back-to-back rename + symlink swap.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::recovery::{self, resolve_symlink_target};
use crate::{
    cleanup_stale_locks, get_volatile_path, inspect_browser_lock, leaf_name, rsync, BrowserConfig,
    LockStatus, log_debug, log_error, log_info, log_warn,
};

/// Result of initializing a single browser profile at daemon startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserInitOutcome {
    /// Profile is active in volatile RAM and managed by this daemon instance.
    Managed,
    /// Profile was left untouched on disk (missing, running, custom symlink, or error).
    Skipped,
}

/// Process a single browser: recover, verify, stage to RAM, and swap with symlink.
///
/// `should_abort` is checked before and after long operations (cooldown sleep,
/// initial `rsync`) so a termination signal received during startup cancels
/// cleanly without leaving half-moved directories behind.
pub fn process_browser<F>(
    config: &BrowserConfig,
    volatile_base: &Path,
    cooldown_delay: u64,
    should_abort: F,
) -> BrowserInitOutcome
where
    F: Fn() -> bool,
{
    log_info!("[{}] Processing profile...", config.name);

    if !config.base_dir.exists() {
        log_info!(
            "[{}] Base directory {:?} does not exist. Skipping.",
            config.name,
            config.base_dir
        );
        return BrowserInitOutcome::Skipped;
    }

    let full_profile_path = config.base_dir.join(&config.profile_dir_name);
    let leaf = leaf_name(&full_profile_path, &config.profile_dir_name);

    let mut static_backup_path = full_profile_path.clone();
    static_backup_path.set_file_name(format!("{}-backup", leaf));

    let volatile_path = get_volatile_path(volatile_base, &config.name, &leaf);

    // --- 1. Dangling Symlink Recovery ---
    if let Err(e) = recovery::recover_dangling_symlink(
        &full_profile_path,
        &static_backup_path,
        config.browser_type,
    ) {
        log_error!("[{}] {}", config.name, e);
        return BrowserInitOutcome::Skipped;
    }

    // --- 2. Orphaned Backup Recovery ---
    if let Err(e) = recovery::recover_orphaned_backup(
        &full_profile_path,
        &static_backup_path,
        config.browser_type,
    ) {
        log_error!("[{}] {}", config.name, e);
        return BrowserInitOutcome::Skipped;
    }

    // --- 3. Adopt Existing RAM Symlink or Respect Custom External Symlink ---
    if let Ok(metadata) = fs::symlink_metadata(&full_profile_path) {
        if metadata.file_type().is_symlink() {
            match fs::read_link(&full_profile_path) {
                Ok(target) => {
                    let resolved = resolve_symlink_target(&full_profile_path, &target);
                    if resolved == volatile_path && volatile_path.exists() {
                        if !static_backup_path.exists() {
                            log_warn!(
                                "[{}] Profile is active in RAM at {:?}, but SSD backup {:?} is missing. Recreating backup...",
                                config.name,
                                volatile_path,
                                static_backup_path
                            );
                            if let Err(e) = fs::create_dir_all(&static_backup_path) {
                                log_error!(
                                    "[{}] Failed to create backup directory {:?}: {}",
                                    config.name,
                                    static_backup_path,
                                    e
                                );
                                return BrowserInitOutcome::Skipped;
                            }
                            if let Err(e) = rsync(
                                &volatile_path,
                                &static_backup_path,
                                &config.exclude_patterns,
                            ) {
                                log_error!(
                                    "[{}] Failed to seed missing backup from RAM: {}",
                                    config.name,
                                    e
                                );
                                return BrowserInitOutcome::Skipped;
                            }
                            cleanup_stale_locks(&static_backup_path);
                        }
                        log_info!(
                            "[{}] Profile is already active in RAM ({:?}). Adopting session.",
                            config.name,
                            volatile_path
                        );
                        return BrowserInitOutcome::Managed;
                    }

                    log_info!(
                        "[{}] Profile {:?} is an external symlink (-> {:?}). Skipping.",
                        config.name,
                        full_profile_path,
                        target
                    );
                    return BrowserInitOutcome::Skipped;
                }
                Err(e) => {
                    log_error!(
                        "[{}] Failed to read symlink {:?}: {}",
                        config.name,
                        full_profile_path,
                        e
                    );
                    return BrowserInitOutcome::Skipped;
                }
            }
        }
    }

    // --- 4. Verify Physical Profile Exists ---
    if !full_profile_path.exists() {
        let mut stale_path = full_profile_path.clone();
        stale_path.set_file_name(format!("{}-stale", leaf));
        if stale_path.exists() {
            log_warn!(
                "[{}] No profile found at {:?}, but {:?} exists! Inspect it manually. Skipping.",
                config.name,
                full_profile_path,
                stale_path
            );
        } else {
            log_info!(
                "[{}] No profile found at {:?}. Skipping.",
                config.name,
                full_profile_path
            );
        }
        return BrowserInitOutcome::Skipped;
    }

    // --- 5. Check Browser Liveness & Settle Stale Locks BEFORE Touching Folders ---
    match inspect_browser_lock(&full_profile_path, config, true) {
        LockStatus::Running => {
            log_info!(
                "[{}] Currently running on disk. Skipping to prevent data corruption.",
                config.name
            );
            return BrowserInitOutcome::Skipped;
        }
        LockStatus::CleanedStale => {
            if cooldown_delay > 0 {
                log_info!(
                    "[{}] Cleaned stale lock files. Waiting {}ms for filesystem to settle...",
                    config.name,
                    cooldown_delay
                );
                thread::sleep(Duration::from_millis(cooldown_delay));
                if should_abort() {
                    log_info!(
                        "[{}] Shutdown requested during cooldown. Leaving profile on disk.",
                        config.name
                    );
                    return BrowserInitOutcome::Skipped;
                }
                if inspect_browser_lock(&full_profile_path, config, true) == LockStatus::Running {
                    log_info!(
                        "[{}] Browser launched during cooldown. Skipping.",
                        config.name
                    );
                    return BrowserInitOutcome::Skipped;
                }
            }
        }
        LockStatus::Clear => {}
    }

    // --- 6. Split-Brain Recovery ---
    if let Err(e) = recovery::recover_split_brain(
        &full_profile_path,
        &static_backup_path,
        &leaf,
        &config.name,
        config.browser_type,
    ) {
        log_error!("[{}] {}", config.name, e);
        return BrowserInitOutcome::Skipped;
    }

    if should_abort() {
        log_info!(
            "[{}] Shutdown requested before RAM sync. Leaving profile on disk.",
            config.name
        );
        return BrowserInitOutcome::Skipped;
    }

    // --- 7. Stage Profile to RAM FIRST (While Physical Profile Remains Intact) ---
    log_debug!("[{}] Creating RAM directory {:?}", config.name, volatile_path);
    if let Err(e) = fs::create_dir_all(&volatile_path) {
        log_error!(
            "[{}] Failed to create RAM directory {:?}: {}",
            config.name,
            volatile_path,
            e
        );
        return BrowserInitOutcome::Skipped;
    }

    log_info!("[{}] Syncing files to RAM (excluding cache)...", config.name);
    if let Err(e) = rsync(&full_profile_path, &volatile_path, &config.exclude_patterns) {
        log_error!("[{}] rsync to RAM failed: {}", config.name, e);
        let _ = fs::remove_dir_all(&volatile_path);
        return BrowserInitOutcome::Skipped;
    }

    cleanup_stale_locks(&volatile_path);

    if should_abort() {
        log_info!(
            "[{}] Shutdown requested during RAM sync. Cleaning staging dir and leaving profile on disk.",
            config.name
        );
        let _ = fs::remove_dir_all(&volatile_path);
        return BrowserInitOutcome::Skipped;
    }

    // Re-check whether the user opened the browser while rsync was running.
    match inspect_browser_lock(&full_profile_path, config, true) {
        LockStatus::Running => {
            log_info!(
                "[{}] Browser launched while syncing to RAM. Leaving profile on disk and skipping.",
                config.name
            );
            let _ = fs::remove_dir_all(&volatile_path);
            return BrowserInitOutcome::Skipped;
        }
        LockStatus::CleanedStale => {
            // Browser opened and closed during rsync — perform a quick delta sync
            if let Err(e) = rsync(&full_profile_path, &volatile_path, &config.exclude_patterns) {
                log_error!("[{}] Delta rsync to RAM failed: {}", config.name, e);
                let _ = fs::remove_dir_all(&volatile_path);
                return BrowserInitOutcome::Skipped;
            }
            cleanup_stale_locks(&volatile_path);
        }
        LockStatus::Clear => {}
    }

    if static_backup_path.exists() {
        log_error!(
            "[{}] Unexpected backup directory {:?} present before swap. Aborting move to RAM.",
            config.name,
            static_backup_path
        );
        let _ = fs::remove_dir_all(&volatile_path);
        return BrowserInitOutcome::Skipped;
    }

    // --- 8. Back-to-Back Swap: Rename Profile -> Backup & Create Symlink Bridge ---
    log_debug!(
        "[{}] Swapping profile to backup {:?} and linking RAM...",
        config.name,
        static_backup_path
    );
    if let Err(e) = fs::rename(&full_profile_path, &static_backup_path) {
        log_error!(
            "[{}] Failed to rename profile {:?} -> {:?}: {}",
            config.name,
            full_profile_path,
            static_backup_path,
            e
        );
        let _ = fs::remove_dir_all(&volatile_path);
        return BrowserInitOutcome::Skipped;
    }

    if let Err(e) = symlink(&volatile_path, &full_profile_path) {
        log_error!(
            "[{}] Failed to create symlink {:?} -> {:?}: {}. Rolling back...",
            config.name,
            full_profile_path,
            volatile_path,
            e
        );
        if fs::symlink_metadata(&full_profile_path).is_ok() {
            let mut stale = full_profile_path.clone();
            stale.set_file_name(format!("{}-stale", leaf));
            let _ = fs::remove_dir_all(&stale);
            let _ = fs::rename(&full_profile_path, &stale);
        }
        let _ = fs::rename(&static_backup_path, &full_profile_path);
        let _ = fs::remove_dir_all(&volatile_path);
        return BrowserInitOutcome::Skipped;
    }

    cleanup_stale_locks(&static_backup_path);
    log_info!("[{}] Success! Profile is running from RAM.", config.name);
    BrowserInitOutcome::Managed
}
