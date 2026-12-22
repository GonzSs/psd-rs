// Subprocess chaos & stress QA tests for the compiled psd-rs binary.
//
// Every test runs in a completely isolated temporary XDG_CONFIG_HOME,
// XDG_RUNTIME_DIR, and VolatilePath sandbox so a live psd-rs daemon running
// on the host is never touched.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_STRESS_ID: AtomicUsize = AtomicUsize::new(1);

struct StressSandbox {
    root: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    ssd: PathBuf,
    ram: PathBuf,
}

struct ManagedChild(Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl StressSandbox {
    fn new(tag: &str) -> Self {
        let id = NEXT_STRESS_ID.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "psd-rs-stress-{}-{}-{}",
            process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&root);

        let config_home = root.join("config");
        let runtime_dir = root.join("runtime");
        let ssd = root.join("ssd");
        let ram = root.join("ram");

        fs::create_dir_all(config_home.join("psd-rs")).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::create_dir_all(&ssd).unwrap();
        fs::create_dir_all(&ram).unwrap();

        StressSandbox {
            root,
            config_home,
            runtime_dir,
            ssd,
            ram,
        }
    }

    fn write_config(&self, body: &str) {
        fs::write(self.config_home.join("psd-rs").join("config"), body).unwrap();
    }

    fn spawn_daemon(&self, stderr: Stdio) -> ManagedChild {
        let child = Command::new(env!("CARGO_BIN_EXE_psd-rs"))
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HOME", &self.root)
            .env("USER", "stresstest")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("spawn psd-rs binary");
        ManagedChild(child)
    }

    fn run_status(&self) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_psd-rs"))
            .arg("--status")
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HOME", &self.root)
            .env("USER", "stresstest")
            .output()
            .expect("run psd-rs --status");
        assert!(out.status.success(), "--status must exit 0");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for StressSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

fn wait_until<F>(timeout: Duration, mut predicate: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

#[test]
fn stress_20_concurrent_daemon_stampede() {
    let sb = StressSandbox::new("stampede");
    let ff_dir = sb.ssd.join("firefox").join("prof.default");
    let brave_dir = sb.ssd.join("brave").join("Default");
    fs::create_dir_all(&ff_dir).unwrap();
    fs::create_dir_all(&brave_dir).unwrap();
    fs::write(ff_dir.join("places.sqlite"), b"ff-initial").unwrap();
    fs::write(brave_dir.join("Bookmarks"), b"brave-initial").unwrap();

    sb.write_config(&format!(
        "SyncInterval 3600\n\
         VolatilePath {}\n\n\
         Browser firefox\n    BaseDir {}\n    ProfileDir prof.default\n    Type gecko\n\
         Browser brave\n    BaseDir {}\n    ProfileDir Default\n    Type chromium\n",
        sb.ram.display(),
        sb.ssd.join("firefox").display(),
        sb.ssd.join("brave").display(),
    ));

    // Launch 20 daemon processes simultaneously against the exact same config & lockfile.
    let mut children: Vec<ManagedChild> = (0..20)
        .map(|_| sb.spawn_daemon(Stdio::null()))
        .collect();

    // Wait for both profiles to activate in RAM and the 19 losing processes to exit.
    let settled = wait_until(Duration::from_secs(5), || {
        let exited = children
            .iter_mut()
            .filter_map(|c| c.0.try_wait().unwrap())
            .count();
        exited == 19 && is_symlink(&ff_dir) && is_symlink(&brave_dir)
    });
    assert!(settled, "1 winner must activate profiles while 19 losers exit");

    let mut winner_idx = None;
    let mut loser_failures = 0;
    for (idx, child) in children.iter_mut().enumerate() {
        match child.0.try_wait().unwrap() {
            Some(status) => {
                assert!(!status.success(), "rejected duplicate instance must exit non-zero");
                loser_failures += 1;
            }
            None => {
                assert!(winner_idx.is_none(), "at most one daemon may survive");
                winner_idx = Some(idx);
            }
        }
    }
    assert_eq!(loser_failures, 19);
    let winner = &mut children[winner_idx.expect("one winner must be running")];

    // Mutate data in RAM, then cleanly terminate the winning daemon.
    fs::write(ff_dir.join("places.sqlite"), b"ff-survived-stampede").unwrap();
    unsafe {
        libc::kill(winner.0.id() as i32, libc::SIGTERM);
    }
    let exit_status = winner.0.wait().unwrap();
    assert!(exit_status.success());

    assert!(is_real_dir(&ff_dir));
    assert!(is_real_dir(&brave_dir));
    assert_eq!(
        fs::read(ff_dir.join("places.sqlite")).unwrap(),
        b"ff-survived-stampede"
    );
    assert!(!sb.ssd.join("firefox").join("prof.default-backup").exists());
    assert!(!sb.ssd.join("firefox").join("prof.default-stale").exists());
}

#[test]
fn stress_sigkill_reboot_wipe_and_double_signal_shutdown_across_4_profiles() {
    let sb = StressSandbox::new("sigkill-reboot");

    let ff_base = sb.ssd.join("firefox");
    let ff_prof = ff_base.join("arp45dlc.Nihil");
    let brave_prof = sb.ssd.join("brave").join("Default");
    let chrome_prof = sb.ssd.join("chrome").join("Default");
    let generic_prof = sb.ssd.join("share").join("com.psdtest.vault");

    for dir in [&ff_prof, &brave_prof, &chrome_prof, &generic_prof] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        ff_base.join("profiles.ini"),
        "[Install1234]\nDefault=arp45dlc.Nihil\n",
    )
    .unwrap();
    fs::write(ff_prof.join("places.sqlite"), b"ff-v1").unwrap();
    fs::write(
        brave_prof.join("Preferences"),
        r#"{"profile":{"exit_type":"Normal","exited_cleanly":true}}"#,
    )
    .unwrap();
    fs::write(chrome_prof.join("Cookies"), b"chrome-v1").unwrap();
    fs::write(generic_prof.join("vault.db"), b"vault-v1").unwrap();

    sb.write_config(&format!(
        "SyncInterval 3600\n\
         CooldownDelay 0\n\
         VolatilePath {}\n\n\
         Browser firefox\n    BaseDir {}\n    ProfileDir auto\n    Type gecko\n\
         Browser brave\n    BaseDir {}\n    ProfileDir Default\n    Type chromium\n\
         Browser chrome\n    BaseDir {}\n    ProfileDir Default\n    Type chromium\n\
         Browser testvault\n    BaseDir {}\n    ProfileDir com.psdtest.vault\n    Type generic\n",
        sb.ram.display(),
        ff_base.display(),
        sb.ssd.join("brave").display(),
        sb.ssd.join("chrome").display(),
        sb.ssd.join("share").display(),
    ));

    // 1. Boot #1: wait for all 4 profiles to enter RAM
    let mut daemon1 = sb.spawn_daemon(Stdio::null());
    assert!(wait_until(Duration::from_secs(5), || {
        is_symlink(&ff_prof)
            && is_symlink(&brave_prof)
            && is_symlink(&chrome_prof)
            && is_symlink(&generic_prof)
    }));

    // Verify `--status` reports all 4 active in RAM
    let status_out = sb.run_status();
    assert!(status_out.contains("Daemon:    running"));
    assert_eq!(status_out.matches("Active in RAM").count(), 4);

    // 2. Write updates in RAM and flush to SSD backup via SIGUSR1
    fs::write(ff_prof.join("places.sqlite"), b"ff-v2-synced").unwrap();
    fs::write(
        brave_prof.join("Preferences"),
        r#"{"profile":{"exit_type":"Crashed","exited_cleanly":false}}"#,
    )
    .unwrap();
    fs::write(chrome_prof.join("Cookies"), b"chrome-v2-synced").unwrap();
    fs::write(generic_prof.join("vault.db"), b"vault-v2-synced").unwrap();

    unsafe {
        libc::kill(daemon1.0.id() as i32, libc::SIGUSR1);
    }

    let ff_backup = ff_base.join("arp45dlc.Nihil-backup");
    let generic_backup = sb.ssd.join("share").join("com.psdtest.vault-backup");
    assert!(wait_until(Duration::from_secs(5), || {
        fs::read(ff_backup.join("places.sqlite")).ok().as_deref() == Some(b"ff-v2-synced")
            && fs::read(generic_backup.join("vault.db")).ok().as_deref()
                == Some(b"vault-v2-synced")
    }));

    // 3. Simulate sudden power loss / hard crash: SIGKILL + wipe volatile tmpfs
    unsafe {
        libc::kill(daemon1.0.id() as i32, libc::SIGKILL);
    }
    let _ = daemon1.0.wait();
    fs::remove_dir_all(&sb.ram).unwrap();
    fs::create_dir_all(&sb.ram).unwrap();

    // All 4 symlinks are now dangling!
    assert!(!ff_prof.exists() && is_symlink(&ff_prof));

    // 4. Boot #2: daemon must auto-recover all 4 dangling symlinks and re-enter RAM
    let mut daemon2 = sb.spawn_daemon(Stdio::null());
    assert!(wait_until(Duration::from_secs(5), || {
        ff_prof.join("places.sqlite").exists()
            && brave_prof.join("Preferences").exists()
            && chrome_prof.join("Cookies").exists()
            && generic_prof.join("vault.db").exists()
    }));

    // Chromium crash flags must have been sanitized during dangling-symlink recovery
    let healed_prefs = fs::read_to_string(brave_prof.join("Preferences")).unwrap();
    assert!(healed_prefs.contains(r#""exit_type":"Normal""#));
    assert!(healed_prefs.contains(r#""exited_cleanly":true"#));

    // 5. Send double shutdown signals back-to-back (SIGHUP + SIGTERM, like runit)
    unsafe {
        libc::kill(daemon2.0.id() as i32, libc::SIGHUP);
        libc::kill(daemon2.0.id() as i32, libc::SIGTERM);
    }
    assert!(daemon2.0.wait().unwrap().success());

    for dir in [&ff_prof, &brave_prof, &chrome_prof, &generic_prof] {
        assert!(is_real_dir(dir), "{:?} must be restored as real dir", dir);
    }
    assert_eq!(
        fs::read(ff_prof.join("places.sqlite")).unwrap(),
        b"ff-v2-synced"
    );
    assert_eq!(
        fs::read(generic_prof.join("vault.db")).unwrap(),
        b"vault-v2-synced"
    );
}

#[test]
fn stress_broken_stderr_pipe_epipe_never_aborts_daemon() {
    let sb = StressSandbox::new("epipe");
    let ff_prof = sb.ssd.join("arp45dlc.Nihil");
    fs::create_dir_all(&ff_prof).unwrap();
    fs::write(ff_prof.join("places.sqlite"), b"before-pipe-close").unwrap();

    sb.write_config(&format!(
        "SyncInterval 3600\n\
         VolatilePath {}\n\n\
         Browser firefox\n    BaseDir {}\n    ProfileDir arp45dlc.Nihil\n    Type gecko\n",
        sb.ram.display(),
        sb.ssd.display(),
    ));

    let mut daemon = sb.spawn_daemon(Stdio::piped());
    assert!(wait_until(Duration::from_secs(5), || is_symlink(&ff_prof)));

    // Simulate svlogd dying: close the read end of the daemon's stderr pipe so
    // every subsequent log_info!/log_error! hits EPIPE (BrokenPipe).
    drop(daemon.0.stderr.take());

    fs::write(ff_prof.join("places.sqlite"), b"after-epipe-sync-data").unwrap();
    unsafe {
        libc::kill(daemon.0.id() as i32, libc::SIGUSR1);
    }

    let ff_backup = sb.ssd.join("arp45dlc.Nihil-backup");
    assert!(wait_until(Duration::from_secs(5), || {
        fs::read(ff_backup.join("places.sqlite")).ok().as_deref()
            == Some(b"after-epipe-sync-data")
    }));

    fs::write(
        ff_prof.join("places.sqlite"),
        b"final-shutdown-despite-epipe",
    )
    .unwrap();
    unsafe {
        libc::kill(daemon.0.id() as i32, libc::SIGTERM);
    }

    let status = daemon.0.wait().unwrap();
    assert!(
        status.success(),
        "daemon must exit 0 cleanly even when stderr pipe is closed"
    );
    assert!(is_real_dir(&ff_prof));
    assert_eq!(
        fs::read(ff_prof.join("places.sqlite")).unwrap(),
        b"final-shutdown-despite-epipe"
    );
}
