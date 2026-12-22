// main.rs — CLI entry point for psd-rs.
//
// With no arguments, loads ~/.config/psd-rs/config and runs the daemon.
// Supports --status (-s), --version (-V), and --help (-h) without external crates.

use std::env;
use std::process;

fn print_usage() {
    println!(
        "psd-rs v{} — Profile Sync Daemon (Rust)\n\n\
         USAGE:\n    \
             psd-rs              Start the profile sync daemon\n    \
             psd-rs --status     Show read-only daemon and profile status (-s)\n    \
             psd-rs --version    Print version information (-V)\n    \
             psd-rs --help       Show this help message (-h)\n\n\
         SIGNALS:\n    \
             SIGUSR1             Trigger an immediate RAM-to-SSD sync\n    \
             SIGTERM / SIGINT    Gracefully sync and restore profiles to disk",
        env!("CARGO_PKG_VERSION")
    );
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);

    match args.next().as_deref() {
        None => {
            let cfg = psd_rs::config::load()?;
            psd_rs::run_daemon(cfg)
        }
        Some("--status" | "-s" | "status") => {
            if let Some(extra) = args.next() {
                return Err(format!("Unexpected argument after --status: '{}'", extra).into());
            }
            let cfg = psd_rs::config::load()?;
            psd_rs::print_status(&cfg);
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("psd-rs {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h") => {
            print_usage();
            Ok(())
        }
        Some(other) => Err(format!(
            "Unknown argument: '{}'\nRun 'psd-rs --help' for usage.",
            other
        )
        .into()),
    }
}

fn main() {
    if let Err(e) = run() {
        psd_rs::logging::write_stderr(&format!("[ERROR] {}\n", e));
        process::exit(1);
    }
}
