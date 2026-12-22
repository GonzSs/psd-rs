// recovery.rs — Crash, orphaned-backup, and split-brain recovery.
//
// After a crash, power loss, or interrupted swap/restore, browser profiles may
// be left in an inconsistent state:
//   1. Dangling symlink pointing to an evaporated /dev/shm directory
//   2. Orphaned -backup directory with the primary profile path missing
//   3. Split-brain state where both profile and -backup directories exist
// This module detects and heals all three conditions non-destructively.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{cleanup_stale_locks, sanitize_chromium_preferences, BrowserType};
use crate::{log_debug, log_info, log_warn};

/// Resolve a symlink target path relative to the symlink's parent directory.
pub fn resolve_symlink_target(symlink_path: &Path, target: &Path) -> PathBuf {
    if target.is_relative() {
        symlink_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(target)
    } else {
        target.to_path_buf()
    }
}

/// Recover from a dangling symlink after a crash or reboot.
///
/// If the profile path is a symlink whose target no longer exists (the RAM
/// directory evaporated), verify the static backup exists, remove the symlink,
/// and restore the backup. If no backup exists, returns an error and leaves
/// the symlink untouched rather than silently deleting it.
pub fn recover_dangling_symlink(
    full_profile_path: &Path,
    static_backup_path: &Path,
    browser_type: BrowserType,
) -> Result<bool, String> {
    let metadata = match fs::symlink_metadata(full_profile_path) {
        Ok(m) => m,
        Err(_) => return Ok(false),
    };

    if !metadata.file_type().is_symlink() {
        return Ok(false);
    }

    let target = fs::read_link(full_profile_path).map_err(|e| {
        format!(
            "Failed to read symlink {:?}: {}",
            full_profile_path, e
        )
    })?;
    let resolved = resolve_symlink_target(full_profile_path, &target);

    if resolved.exists() {
        log_debug!(
            "Symlink at {:?} points to existing target {:?}.",
            full_profile_path,
            resolved
        );
        return Ok(false);
    }

    if !static_backup_path.exists() {
        return Err(format!(
            "Dangling symlink at {:?} (target {:?} gone), and backup {:?} is missing! Leaving symlink untouched for manual recovery.",
            full_profile_path, target, static_backup_path
        ));
    }

    log_info!(
        "Detected dangling symlink at {:?} (target {:?} gone). Recovering from backup...",
        full_profile_path,
        target
    );

    fs::remove_file(full_profile_path).map_err(|e| {
        format!(
            "Failed to remove dangling symlink {:?}: {}",
            full_profile_path, e
        )
    })?;

    prepare_recovered_dir(static_backup_path, browser_type);

    fs::rename(static_backup_path, full_profile_path).map_err(|e| {
        format!(
            "Failed to restore backup directory {:?} -> {:?}: {}",
            static_backup_path, full_profile_path, e
        )
    })?;

    prepare_recovered_dir(full_profile_path, browser_type);
    log_info!(
        "Successfully restored profile directory {:?} from backup.",
        full_profile_path
    );
    Ok(true)
}

/// Recover an orphaned `-backup` directory when the primary profile path is missing.
///
/// This heals crashes or kills that occurred after renaming `profile -> -backup`
/// (or removing the symlink during shutdown) but before the final rename/symlink
/// completed.
pub fn recover_orphaned_backup(
    full_profile_path: &Path,
    static_backup_path: &Path,
    browser_type: BrowserType,
) -> Result<bool, String> {
    let profile_missing = match fs::symlink_metadata(full_profile_path) {
        Ok(_) => false,
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => {
            return Err(format!(
                "Cannot inspect profile path {:?}: {}",
                full_profile_path, e
            ));
        }
    };

    if !profile_missing || !static_backup_path.exists() {
        return Ok(false);
    }

    log_info!(
        "Detected orphaned backup {:?} with missing profile {:?}. Restoring...",
        static_backup_path,
        full_profile_path
    );

    prepare_recovered_dir(static_backup_path, browser_type);

    fs::rename(static_backup_path, full_profile_path).map_err(|e| {
        format!(
            "Failed to restore orphaned backup {:?} -> {:?}: {}",
            static_backup_path, full_profile_path, e
        )
    })?;

    prepare_recovered_dir(full_profile_path, browser_type);
    log_info!(
        "Successfully restored orphaned backup to {:?}.",
        full_profile_path
    );
    Ok(true)
}

/// Resolve split-brain state where both profile and backup directories exist.
///
/// Must only be called after confirming the browser is NOT currently running
/// on `full_profile_path`. Preserves the backup and archives the conflicting
/// directory to a `-stale` suffix for manual inspection.
pub fn recover_split_brain(
    full_profile_path: &Path,
    static_backup_path: &Path,
    leaf_name: &str,
    browser_name: &str,
    browser_type: BrowserType,
) -> Result<bool, String> {
    let is_real_dir = fs::symlink_metadata(full_profile_path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);

    if !is_real_dir || !static_backup_path.exists() {
        return Ok(false);
    }

    log_warn!(
        "[{}] Detected split-brain state: both {:?} and {:?} exist. Resolving...",
        browser_name,
        full_profile_path,
        static_backup_path
    );

    let mut stale_path = full_profile_path.to_path_buf();
    stale_path.set_file_name(format!("{}-stale", leaf_name));

    if stale_path.exists() {
        let _ = fs::remove_dir_all(&stale_path);
    }

    fs::rename(full_profile_path, &stale_path).map_err(|e| {
        format!(
            "Failed to move conflicting profile {:?} to {:?}: {}",
            full_profile_path, stale_path, e
        )
    })?;
    log_info!(
        "[{}] Moved conflicting profile directory to {:?}",
        browser_name,
        stale_path
    );

    prepare_recovered_dir(static_backup_path, browser_type);

    if let Err(e) = fs::rename(static_backup_path, full_profile_path) {
        // Rollback: put the stale directory back so the profile path is never left empty
        let _ = fs::rename(&stale_path, full_profile_path);
        return Err(format!("Failed to restore backup directory: {}", e));
    }

    prepare_recovered_dir(full_profile_path, browser_type);
    log_info!(
        "[{}] Successfully restored backup directory to active profile slot.",
        browser_name
    );
    Ok(true)
}

/// Clean stale lock files and sanitize crash markers on a recovered profile.
fn prepare_recovered_dir(path: &Path, browser_type: BrowserType) {
    cleanup_stale_locks(path);
    if browser_type == BrowserType::Chromium {
        sanitize_chromium_preferences(path);
    }
}
