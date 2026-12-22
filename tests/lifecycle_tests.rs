// Integration tests for psd-rs lifecycle, recovery, safety invariants, and POSIX primitives.

use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use psd_rs::browser::{process_browser, BrowserInitOutcome};
use psd_rs::config;
use psd_rs::recovery;
use psd_rs::sync::{restore_profile_to_disk, sync_volatile_to_backup, SyncOutcome};
use psd_rs::sys::{InstanceLock, SignalMonitor, WaitEvent};
use psd_rs::{get_volatile_path, inspect_browser_lock, BrowserConfig, BrowserType, LockStatus};

static NEXT_SANDBOX_ID: AtomicUsize = AtomicUsize::new(1);

struct TempSandbox {
    root: PathBuf,
    ssd: PathBuf,
    ram: PathBuf,
}

impl TempSandbox {
    fn new(tag: &str) -> Self {
        let id = NEXT_SANDBOX_ID.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "psd-rs-test-{}-{}-{}",
            process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&root);
        let ssd = root.join("ssd");
        let ram = root.join("ram");
        fs::create_dir_all(&ssd).expect("create ssd dir");
        fs::create_dir_all(&ram).expect("create ram dir");
        TempSandbox { root, ssd, ram }
    }

    fn gecko_config(&self, name: &str, profile_dir: &str) -> BrowserConfig {
        BrowserConfig {
            name: name.to_string(),
            base_dir: self.ssd.clone(),
            profile_dir_name: profile_dir.to_string(),
            lock_file_name: "lock".to_string(),
            exclude_patterns: vec![
                "cache2".to_string(),
                "lock".to_string(),
                ".parentlock".to_string(),
            ],
            browser_type: BrowserType::Gecko,
        }
    }
}

impl Drop for TempSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        let err_path = psd_rs::logging::error_state_path();
        if let Ok(msg) = fs::read_to_string(&err_path)
            && msg.contains("psd-rs-test-")
        {
            let _ = fs::remove_file(&err_path);
        }
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

#[test]
fn test_regression_shutdown_never_moves_unmanaged_real_profile_to_stale() {
    let sb = TempSandbox::new("unmanaged-shutdown");
    let cfg = sb.gecko_config("firefox", "arp45dlc.Nihil");

    let profile = sb.ssd.join("arp45dlc.Nihil");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("places.sqlite"), b"precious-bookmarks").unwrap();

    // Neither volatile RAM folder nor -backup exists (exact 03:08:10 bug scenario).
    let restored = restore_profile_to_disk(&cfg, &sb.ram, 100);
    assert!(!restored);

    // Physical profile MUST remain completely untouched and -stale MUST NOT exist.
    assert!(is_real_dir(&profile));
    assert_eq!(
        fs::read(profile.join("places.sqlite")).unwrap(),
        b"precious-bookmarks"
    );
    assert!(!sb.ssd.join("arp45dlc.Nihil-stale").exists());
}

#[test]
fn test_orphaned_backup_recovery_and_move_to_ram() {
    let sb = TempSandbox::new("orphaned-backup");
    let cfg = sb.gecko_config("firefox", "arp45dlc.Nihil");

    // Primary profile is completely absent, while -backup exists with stale locks.
    let profile = sb.ssd.join("arp45dlc.Nihil");
    let backup = sb.ssd.join("arp45dlc.Nihil-backup");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("places.sqlite"), b"recovered-history").unwrap();
    symlink("127.0.1.1:+99999999", backup.join("lock")).unwrap();
    fs::write(backup.join(".parentlock"), b"").unwrap();

    let outcome = process_browser(&cfg, &sb.ram, 0, || false);
    assert_eq!(outcome, BrowserInitOutcome::Managed);

    let volatile = get_volatile_path(&sb.ram, "firefox", "arp45dlc.Nihil");
    assert!(is_symlink(&profile));
    assert_eq!(fs::read_link(&profile).unwrap(), volatile);
    assert_eq!(
        fs::read(volatile.join("places.sqlite")).unwrap(),
        b"recovered-history"
    );
    assert!(fs::symlink_metadata(volatile.join("lock")).is_err());
    assert!(!volatile.join(".parentlock").exists());
    assert!(is_real_dir(&backup));
}

#[test]
fn test_dangling_symlink_without_backup_is_not_silently_deleted() {
    let sb = TempSandbox::new("dangling-no-backup");
    let profile = sb.ssd.join("arp45dlc.Nihil");
    let backup = sb.ssd.join("arp45dlc.Nihil-backup");

    symlink(sb.ram.join("evaporated-dir"), &profile).unwrap();

    let res = recovery::recover_dangling_symlink(&profile, &backup, BrowserType::Gecko);
    assert!(res.is_err());
    // Dangling symlink is preserved for forensic/manual inspection rather than silently unlinked.
    assert!(is_symlink(&profile));
}

#[test]
fn test_dangling_symlink_recovery_sanitizes_chromium_preferences() {
    let sb = TempSandbox::new("chromium-dangling");
    let cfg = BrowserConfig {
        name: "brave".to_string(),
        base_dir: sb.ssd.clone(),
        profile_dir_name: "Default".to_string(),
        lock_file_name: "SingletonLock".to_string(),
        exclude_patterns: vec!["Cache".to_string(), "SingletonLock".to_string()],
        browser_type: BrowserType::Chromium,
    };

    let profile = sb.ssd.join("Default");
    let backup = sb.ssd.join("Default-backup");
    fs::create_dir_all(&backup).unwrap();
    fs::write(
        backup.join("Preferences"),
        r#"{"profile":{"exit_type":"Crashed","exited_cleanly":false}}"#,
    )
    .unwrap();
    symlink("host-99999999", backup.join("SingletonLock")).unwrap();
    symlink(sb.ram.join("gone"), &profile).unwrap();

    let outcome = process_browser(&cfg, &sb.ram, 0, || false);
    assert_eq!(outcome, BrowserInitOutcome::Managed);

    let prefs = fs::read_to_string(profile.join("Preferences")).unwrap();
    assert!(prefs.contains(r#""exit_type":"Normal""#));
    assert!(prefs.contains(r#""exited_cleanly":true"#));
    assert!(fs::symlink_metadata(profile.join("SingletonLock")).is_err());
}

#[test]
fn test_full_lifecycle_ram_sync_and_clean_shutdown() {
    let sb = TempSandbox::new("full-lifecycle");
    let cfg = sb.gecko_config("firefox", "arp45dlc.Nihil");

    let profile = sb.ssd.join("arp45dlc.Nihil");
    let backup = sb.ssd.join("arp45dlc.Nihil-backup");
    let volatile = get_volatile_path(&sb.ram, "firefox", "arp45dlc.Nihil");

    fs::create_dir_all(profile.join("cache2")).unwrap();
    fs::write(profile.join("places.sqlite"), b"v1").unwrap();
    fs::write(profile.join("cache2").join("entry"), b"transient").unwrap();

    // 1. Move to RAM
    assert_eq!(
        process_browser(&cfg, &sb.ram, 0, || false),
        BrowserInitOutcome::Managed
    );
    assert!(is_symlink(&profile));
    assert!(is_real_dir(&backup));
    assert!(!volatile.join("cache2").exists());

    // 2. Write new data via the symlink (in RAM) and trigger periodic sync.
    //    Use a distinct byte length so rsync's 1-second quick-check (size + mtime_sec)
    //    transfers the update even when the test runs within a single wall-clock second.
    fs::write(profile.join("places.sqlite"), b"v2-updated").unwrap();
    fs::write(profile.join("sessionstore.jsonlz4"), b"tabs-open").unwrap();

    assert_eq!(
        sync_volatile_to_backup(&cfg, &sb.ram),
        SyncOutcome::Synced
    );
    assert_eq!(
        fs::read(backup.join("places.sqlite")).unwrap(),
        b"v2-updated"
    );
    assert_eq!(
        fs::read(backup.join("sessionstore.jsonlz4")).unwrap(),
        b"tabs-open"
    );

    // 3. Mutate RAM again, then run graceful shutdown restore
    fs::write(profile.join("places.sqlite"), b"v3-final").unwrap();
    assert!(restore_profile_to_disk(&cfg, &sb.ram, 200));

    assert!(is_real_dir(&profile));
    assert!(!backup.exists());
    assert!(!volatile.exists());
    assert_eq!(
        fs::read(profile.join("places.sqlite")).unwrap(),
        b"v3-final"
    );
    assert_eq!(
        fs::read(profile.join("sessionstore.jsonlz4")).unwrap(),
        b"tabs-open"
    );
}

#[test]
fn test_lost_ram_directory_releases_management() {
    let sb = TempSandbox::new("lost-ram");
    let cfg = sb.gecko_config("firefox", "arp45dlc.Nihil");

    let profile = sb.ssd.join("arp45dlc.Nihil");
    let backup = sb.ssd.join("arp45dlc.Nihil-backup");
    let volatile = get_volatile_path(&sb.ram, "firefox", "arp45dlc.Nihil");

    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("places.sqlite"), b"data").unwrap();

    assert_eq!(
        process_browser(&cfg, &sb.ram, 0, || false),
        BrowserInitOutcome::Managed
    );

    // Simulate external interference restoring the profile out from under the daemon
    fs::remove_file(&profile).unwrap();
    fs::rename(&backup, &profile).unwrap();
    fs::remove_dir_all(&volatile).unwrap();

    assert_eq!(
        sync_volatile_to_backup(&cfg, &sb.ram),
        SyncOutcome::LostManagement
    );
}

#[test]
fn test_adopt_existing_ram_session_and_recreate_missing_backup() {
    let sb = TempSandbox::new("adopt-ram");
    let cfg = sb.gecko_config("firefox", "arp45dlc.Nihil");

    let profile = sb.ssd.join("arp45dlc.Nihil");
    let backup = sb.ssd.join("arp45dlc.Nihil-backup");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("places.sqlite"), b"live-ram-data").unwrap();

    assert_eq!(
        process_browser(&cfg, &sb.ram, 0, || false),
        BrowserInitOutcome::Managed
    );

    // Remove SSD backup while RAM session and symlink remain intact
    fs::remove_dir_all(&backup).unwrap();
    assert!(!backup.exists());

    // Re-running process_browser (daemon restart) should adopt RAM and re-seed backup
    assert_eq!(
        process_browser(&cfg, &sb.ram, 0, || false),
        BrowserInitOutcome::Managed
    );
    assert!(is_real_dir(&backup));
    assert_eq!(
        fs::read(backup.join("places.sqlite")).unwrap(),
        b"live-ram-data"
    );
}

#[test]
fn test_live_browser_lock_blocks_split_brain_clobber() {
    let sb = TempSandbox::new("live-lock-split-brain");
    let self_comm = fs::read_to_string("/proc/self/comm")
        .unwrap()
        .trim()
        .to_string();

    let cfg = BrowserConfig {
        name: self_comm,
        base_dir: sb.ssd.clone(),
        profile_dir_name: "app.profile".to_string(),
        lock_file_name: "lockfile".to_string(),
        exclude_patterns: vec!["lockfile".to_string()],
        browser_type: BrowserType::Generic,
    };

    let profile = sb.ssd.join("app.profile");
    let backup = sb.ssd.join("app.profile-backup");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir_all(&backup).unwrap();
    fs::write(profile.join("live.db"), b"active").unwrap();
    fs::write(backup.join("live.db"), b"older").unwrap();

    // Point lock symlink at our own live test runner PID
    symlink(
        format!("127.0.0.1:+{}", process::id()),
        profile.join("lockfile"),
    )
    .unwrap();

    let outcome = process_browser(&cfg, &sb.ram, 0, || false);
    assert_eq!(outcome, BrowserInitOutcome::Skipped);

    // Split-brain must NOT have moved the live directory out from under the running process
    assert!(is_real_dir(&profile));
    assert_eq!(fs::read(profile.join("live.db")).unwrap(), b"active");
    assert!(!sb.ssd.join("app.profile-stale").exists());
}

#[test]
fn test_stale_lock_readonly_probe_vs_cleanup() {
    let sb = TempSandbox::new("stale-lock");
    let cfg = sb.gecko_config("firefox", "arp45dlc.Nihil");
    let profile = sb.ssd.join("arp45dlc.Nihil");
    fs::create_dir_all(&profile).unwrap();

    let lock_path = profile.join("lock");
    let parentlock_path = profile.join(".parentlock");
    symlink("127.0.1.1:+99999999", &lock_path).unwrap();
    fs::write(&parentlock_path, b"").unwrap();

    // Read-only probe (--status) must detect stale lock WITHOUT deleting files
    assert_eq!(
        inspect_browser_lock(&profile, &cfg, false),
        LockStatus::CleanedStale
    );
    assert!(fs::symlink_metadata(&lock_path).is_ok());
    assert!(parentlock_path.exists());

    // Cleaning probe must remove both stale lock files
    assert_eq!(
        inspect_browser_lock(&profile, &cfg, true),
        LockStatus::CleanedStale
    );
    assert!(fs::symlink_metadata(&lock_path).is_err());
    assert!(!parentlock_path.exists());
    assert_eq!(inspect_browser_lock(&profile, &cfg, false), LockStatus::Clear);
}

#[test]
fn test_instance_lock_prevents_concurrent_daemons() {
    let sb = TempSandbox::new("flock");
    let lock_path = sb.root.join("psd-rs.lock");

    assert!(InstanceLock::probe_running_at(&lock_path).is_none());

    let guard = InstanceLock::acquire_at(&lock_path).expect("first lock succeeds");
    assert_eq!(
        InstanceLock::probe_running_at(&lock_path),
        Some(Some(process::id()))
    );

    let err = match InstanceLock::acquire_at(&lock_path) {
        Ok(_) => panic!("second lock must fail while first is held"),
        Err(e) => e,
    };
    assert!(err.contains("already running"));

    drop(guard);
    assert!(InstanceLock::probe_running_at(&lock_path).is_none());
    let _reacquired = InstanceLock::acquire_at(&lock_path).expect("reacquire after drop succeeds");
}

#[test]
fn test_signal_monitor_timeout_and_sigusr1() {
    let monitor = SignalMonitor::install().expect("install SignalMonitor");

    assert_eq!(
        monitor.wait(Some(Duration::from_millis(20))),
        WaitEvent::Timeout
    );

    unsafe {
        libc::raise(libc::SIGUSR1);
    }
    assert_eq!(
        monitor.wait(Some(Duration::from_secs(5))),
        WaitEvent::SyncNow
    );
}

#[test]
fn test_config_inline_comments_auto_gecko_and_duplicate_rejection() {
    let sb = TempSandbox::new("config");
    let ff_base = sb.ssd.join("firefox");
    fs::create_dir_all(&ff_base).unwrap();
    fs::write(
        ff_base.join("profiles.ini"),
        "[Install4F96D1932A9F858E]\nDefault=arp45dlc.Nihil\nLocked=1\n",
    )
    .unwrap();

    let cfg_path = sb.root.join("config");
    fs::write(
        &cfg_path,
        format!(
            "# Global options\n\
             SyncInterval 1800 # every 30m\n\
             VolatilePath {}\n\n\
             Browser firefox\n    \
                 BaseDir {}  # inline comment like config.example\n    \
                 ProfileDir auto\n    \
                 Type gecko\n    \
                 Exclude cache2 \"#keephash#\" \"Code Cache\" # trailing comment\n",
            sb.ram.display(),
            ff_base.display()
        ),
    )
    .unwrap();

    let parsed = config::load_from_path(&cfg_path).expect("valid config");
    assert_eq!(parsed.sync_interval, 1800);
    assert_eq!(parsed.browsers.len(), 1);
    assert_eq!(parsed.browsers[0].profile_dir_name, "arp45dlc.Nihil");
    assert_eq!(
        parsed.browsers[0].exclude_patterns,
        vec!["cache2", "#keephash#", "Code Cache"]
    );

    // Duplicate target validation
    let dup_cfg_path = sb.root.join("dup_config");
    fs::write(
        &dup_cfg_path,
        format!(
            "VolatilePath {}\n\
             Browser ff1\n    BaseDir {}\n    ProfileDir auto\n    Type gecko\n\
             Browser ff2\n    BaseDir {}\n    ProfileDir arp45dlc.Nihil\n    Type gecko\n",
            sb.ram.display(),
            ff_base.display(),
            ff_base.display()
        ),
    )
    .unwrap();
    assert!(config::load_from_path(&dup_cfg_path).is_err());
}

#[test]
fn test_generic_app_detected_via_open_fd_without_lockfile() {
    let sb = TempSandbox::new("generic-open-fd");
    let cfg = BrowserConfig {
        name: "nonexistent_app_binary_xyz".to_string(),
        base_dir: sb.ssd.clone(),
        profile_dir_name: "com.example.xyzapp".to_string(),
        lock_file_name: "lockfile".to_string(),
        exclude_patterns: Vec::new(),
        browser_type: BrowserType::Generic,
    };

    let profile = sb.ssd.join("com.example.xyzapp");
    fs::create_dir_all(&profile).unwrap();
    let db_file = profile.join("cookies.sqlite");
    fs::write(&db_file, b"sqlite-data").unwrap();

    assert_eq!(inspect_browser_lock(&profile, &cfg, false), LockStatus::Clear);

    // Spawn a child process holding an open descriptor on cookies.sqlite (no lockfile!).
    // Use `exec sleep` so the shell replaces itself in-place (same PID, no orphaned grandchild).
    let mut holder = process::Command::new("sh")
        .arg("-c")
        .arg(format!("exec 3<'{}'; exec sleep 30", db_file.display()))
        .spawn()
        .expect("spawn fd holder");

    // Wait briefly for `sh` to open fd 3
    let mut detected = false;
    for _ in 0..50 {
        if inspect_browser_lock(&profile, &cfg, false) == LockStatus::Running {
            detected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = holder.kill();
    let _ = holder.wait();

    assert!(detected, "generic app holding open fd inside profile must be detected as Running");
    assert_eq!(inspect_browser_lock(&profile, &cfg, false), LockStatus::Clear);
}
