// sync.rs — Periodic synchronization and non-destructive graceful shutdown.
//
// sync_volatile_to_backup: rsync RAM profile back to the SSD backup, detecting
//   and reporting unexpected state loss rather than silently skipping.
//
// restore_profile_to_disk: wait for browser exit, perform final sync, verify
//   backup integrity BEFORE touching the profile path, restore backup with
//   rollback on failure, and delete the RAM copy only after SSD restore succeeds.

use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::recovery::resolve_symlink_target;
use crate::{
    cleanup_stale_locks, get_volatile_path, inspect_browser_lock, leaf_name, rsync, BrowserConfig,
    LockStatus, log_debug, log_error, log_info, log_warn,
};

/// Result of a periodic RAM-to-SSD synchronization attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Successfully synchronized volatile RAM profile to SSD backup.
    Synced,
    /// rsync reported an error; keep profile managed so it retries / alerts.
    Failed,
    /// The volatile RAM directory vanished externally; stop managing this profile.
    LostManagement,
}

/// Sync the volatile RAM copy back to the static SSD backup.
///
/// Unlike v0.2.0, this function never silently skips a managed profile:
/// - If the RAM directory disappeared, it logs an error and returns `LostManagement`
///   so the daemon will not touch the profile path at shutdown.
/// - If the SSD backup directory was accidentally removed while RAM is still intact,
///   it recreates the backup directory from RAM.
pub fn sync_volatile_to_backup(config: &BrowserConfig, volatile_base: &Path) -> SyncOutcome {
    let full_profile_path = config.base_dir.join(&config.profile_dir_name);
    let leaf = leaf_name(&full_profile_path, &config.profile_dir_name);

    let mut static_backup_path = full_profile_path.clone();
    static_backup_path.set_file_name(format!("{}-backup", leaf));

    let volatile_path = get_volatile_path(volatile_base, &config.name, &leaf);

    if !volatile_path.exists() {
        log_error!(
            "[{}] RAM directory {:?} disappeared (backup exists: {}). Releasing management to prevent data loss.",
            config.name,
            volatile_path,
            static_backup_path.exists()
        );
        return SyncOutcome::LostManagement;
    }

    if !static_backup_path.exists() {
        log_warn!(
            "[{}] SSD backup {:?} is missing while RAM session is active. Recreating backup directory...",
            config.name,
            static_backup_path
        );
        if let Err(e) = fs::create_dir_all(&static_backup_path) {
            log_error!(
                "[{}] Failed to recreate backup directory {:?}: {}",
                config.name,
                static_backup_path,
                e
            );
            return SyncOutcome::Failed;
        }
    }

    // Verify (and self-heal if missing) the symlink bridge
    match fs::symlink_metadata(&full_profile_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if let Ok(target) = fs::read_link(&full_profile_path) {
                let resolved = resolve_symlink_target(&full_profile_path, &target);
                if resolved != volatile_path {
                    log_warn!(
                        "[{}] Profile symlink {:?} points to {:?} instead of {:?}.",
                        config.name,
                        full_profile_path,
                        target,
                        volatile_path
                    );
                }
            }
        }
        Ok(meta) if meta.file_type().is_dir() => {
            log_warn!(
                "[{}] Profile path {:?} became a real directory while RAM session is active; continuing backup sync.",
                config.name,
                full_profile_path
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            log_warn!(
                "[{}] Symlink bridge {:?} was missing; recreating link to {:?}.",
                config.name,
                full_profile_path,
                volatile_path
            );
            let _ = symlink(&volatile_path, &full_profile_path);
        }
        _ => {}
    }

    log_info!("[{}] Syncing RAM back to SSD backup...", config.name);
    match rsync(&volatile_path, &static_backup_path, &config.exclude_patterns) {
        Ok(()) => {
            cleanup_stale_locks(&static_backup_path);
            log_info!("[{}] Successfully synced back to SSD.", config.name);
            SyncOutcome::Synced
        }
        Err(e) => {
            log_error!("[{}] Failed to sync back to SSD: {}", config.name, e);
            SyncOutcome::Failed
        }
    }
}

/// Restore a browser profile from RAM back to disk during graceful shutdown.
///
/// Safety guarantees:
/// 1. Waits up to `grace_period_ms` for a running browser to exit; refuses to
///    unlink or overwrite if the browser is still running.
/// 2. Never moves a real directory to `-stale` or deletes a symlink unless a
///    verified SSD `-backup` directory exists to take its place.
/// 3. Never deletes the `/dev/shm` RAM copy unless both the final `rsync` and
///    the `rename(-backup -> profile)` completed successfully.
/// 4. Rolls back `-stale -> profile` if `rename(-backup -> profile)` fails.
pub fn restore_profile_to_disk(
    config: &BrowserConfig,
    volatile_base: &Path,
    grace_period_ms: u64,
) -> bool {
    log_info!("[{}] Restoring profile to disk...", config.name);

    let full_profile_path = config.base_dir.join(&config.profile_dir_name);
    let leaf = leaf_name(&full_profile_path, &config.profile_dir_name);

    let mut static_backup_path = full_profile_path.clone();
    static_backup_path.set_file_name(format!("{}-backup", leaf));

    let volatile_path = get_volatile_path(volatile_base, &config.name, &leaf);

    let is_running = || {
        inspect_browser_lock(&full_profile_path, config, true) == LockStatus::Running
            || (volatile_path.exists()
                && inspect_browser_lock(&volatile_path, config, true) == LockStatus::Running)
    };

    // Wait for browser to finish shutting down (poll every 100ms up to grace_period_ms).
    let check_interval_ms: u64 = 100;
    let max_attempts = grace_period_ms / check_interval_ms;
    let mut wait_attempts: u64 = 0;

    while is_running() && wait_attempts < max_attempts {
        log_debug!("[{}] Browser is still shutting down. Waiting...", config.name);
        thread::sleep(Duration::from_millis(check_interval_ms));
        wait_attempts += 1;
    }

    if is_running() {
        log_error!(
            "[{}] Still running after {}ms grace period! Refusing to restore to prevent data corruption.",
            config.name,
            grace_period_ms
        );
        return false;
    }

    let has_volatile = volatile_path.exists();
    let mut has_backup = static_backup_path.exists();

    // Hard safety guard: if neither RAM copy nor SSD backup exists, NEVER touch
    // full_profile_path (fixes the v0.2.0 bug that moved real profiles to -stale).
    if !has_volatile && !has_backup {
        let is_real_dir = fs::symlink_metadata(&full_profile_path)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false);
        if is_real_dir {
            log_warn!(
                "[{}] Neither RAM copy nor backup exists, and {:?} is already a physical directory. Leaving untouched.",
                config.name,
                full_profile_path
            );
        } else {
            log_error!(
                "[{}] Cannot restore: neither RAM directory {:?} nor backup {:?} exists!",
                config.name,
                volatile_path,
                static_backup_path
            );
        }
        return false;
    }

    // Final sync from RAM to backup
    if has_volatile {
        if !has_backup {
            log_warn!(
                "[{}] Backup {:?} missing at shutdown; recreating from RAM...",
                config.name,
                static_backup_path
            );
            if let Err(e) = fs::create_dir_all(&static_backup_path) {
                log_error!(
                    "[{}] Failed to create backup {:?}: {}. Preserving RAM directory {:?}.",
                    config.name,
                    static_backup_path,
                    e,
                    volatile_path
                );
                return false;
            }
            has_backup = true;
        }

        log_info!("[{}] Performing final sync...", config.name);
        if let Err(e) = rsync(&volatile_path, &static_backup_path, &config.exclude_patterns) {
            log_error!(
                "[{}] Final sync failed: {}. Preserving RAM directory {:?} and symlink to prevent data loss.",
                config.name,
                e,
                volatile_path
            );
            return false;
        }
        cleanup_stale_locks(&static_backup_path);
    }

    if !has_backup || !static_backup_path.exists() {
        log_error!(
            "[{}] Backup {:?} is not present; aborting restore to protect {:?}.",
            config.name,
            static_backup_path,
            full_profile_path
        );
        return false;
    }

    // Clear the target slot now that static_backup_path is verified present and synced.
    let mut moved_to_stale: Option<PathBuf> = None;

    if let Ok(metadata) = fs::symlink_metadata(&full_profile_path) {
        if metadata.file_type().is_symlink() || metadata.file_type().is_file() {
            log_info!("[{}] Removing symlink bridge...", config.name);
            if let Err(e) = fs::remove_file(&full_profile_path) {
                log_error!(
                    "[{}] Failed to remove symlink {:?}: {}. Aborting restore.",
                    config.name,
                    full_profile_path,
                    e
                );
                return false;
            }
        } else if metadata.file_type().is_dir() {
            let mut stale = full_profile_path.clone();
            stale.set_file_name(format!("{}-stale", leaf));
            log_warn!(
                "[{}] Found conflicting real directory at {:?} alongside valid backup. Moving to {:?}...",
                config.name,
                full_profile_path,
                stale
            );
            if stale.exists() {
                let _ = fs::remove_dir_all(&stale);
            }
            if let Err(e) = fs::rename(&full_profile_path, &stale) {
                log_error!(
                    "[{}] Failed to move conflicting directory to {:?}: {}. Aborting restore.",
                    config.name,
                    stale,
                    e
                );
                return false;
            }
            moved_to_stale = Some(stale);
        }
    }

    // Rename backup folder back to original profile directory path
    log_info!("[{}] Restoring backup folder to original path...", config.name);
    if let Err(e) = fs::rename(&static_backup_path, &full_profile_path) {
        log_error!(
            "[{}] Error restoring backup {:?} -> {:?}: {}",
            config.name,
            static_backup_path,
            full_profile_path,
            e
        );
        if let Some(stale) = moved_to_stale {
            let _ = fs::rename(&stale, &full_profile_path);
        }
        return false;
    }

    cleanup_stale_locks(&full_profile_path);
    log_info!("[{}] Successfully restored profile to SSD.", config.name);

    // Only delete the volatile RAM folder AFTER full_profile_path is safely on SSD.
    if volatile_path.exists() {
        log_debug!("[{}] Cleaning up RAM directory {:?}...", config.name, volatile_path);
        let _ = fs::remove_dir_all(&volatile_path);
    }

    true
}
