// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! What doris needs of the operating system, for Linux, macOS and Windows.
//!
//! Everything that differs between them is here, behind one set of
//! functions, so the rest of doris has no `cfg` of its own:
//!
//! - **A process tree** ([`Proc`]): started so that it and everything it
//!   starts can be stopped together, asked to stop, killed, and waited for
//!   with what it used. On Linux and macOS this is a process group and
//!   `wait4`; on Windows, a job object.
//! - **File locks** ([`lock`]): `flock`, or `LockFileEx`.
//! - **The machine**: its memory, free disk, CPUs, name and model, and
//!   whether a TCP port is listening.
//! - **Files**: whether one is executable, symlinks, and paths as bytes, so
//!   that a tree hashes the same whichever separator the OS uses.
//! - **The terminal and the clock.**
//!
//! Nothing here knows about steps or scheduling: it is what one machine
//! offers, for whatever runs processes on it.

use std::path::PathBuf;

#[cfg(unix)]
#[path = "unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

pub use imp::*;

/// The operating system, as messages name it.
pub const OS: &str = if cfg!(target_os = "linux") {
    "Linux"
} else if cfg!(target_os = "macos") {
    "macOS"
} else if cfg!(windows) {
    "Windows"
} else {
    "this platform"
};

/// Whether a lock is shared or exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockKind {
    Shared,
    Exclusive,
}

/// What a process tree used, as far as the OS says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcUsage {
    /// User and system CPU time.
    pub cpu: std::time::Duration,
    /// The most memory any one process had, in bytes: its resident set on
    /// Linux and macOS, its committed memory on Windows.
    pub max_rss: u64,
}

/// The per-user directory caches go in, before `doris` is added:
/// `$XDG_CACHE_HOME`, or the OS's own.
pub fn cache_home() -> Option<PathBuf> {
    xdg("XDG_CACHE_HOME").or_else(default_cache_home)
}

/// The per-user directory settings go in, before `doris` is added:
/// `$XDG_CONFIG_HOME`, or the OS's own.
pub fn config_home() -> Option<PathBuf> {
    xdg("XDG_CONFIG_HOME").or_else(default_config_home)
}

fn xdg(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `path` as text with `/` between its parts, as doris shows and writes
/// relative paths on every OS. Windows reads `/` as a separator too.
pub fn slashed(path: &std::path::Path) -> String {
    String::from_utf8_lossy(&path_bytes(path)).into_owned()
}

/// A local date and time of day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// The UTC date and time of `secs` since the Unix epoch, as
/// `(year, month, day, hour, minute, second)`, months and days from 1.
pub fn utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        (rem / 3600) as u32,
        (rem / 60 % 60) as u32,
        (rem % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0));
        // 2000-02-29T12:34:56Z, a leap day in a century leap year.
        assert_eq!(utc(951_827_696), (2000, 2, 29, 12, 34, 56));
        // 2026-12-09T14:07:52Z.
        assert_eq!(utc(1_796_825_272), (2026, 12, 9, 14, 7, 52));
    }

    #[test]
    fn a_file_lock_has_one_exclusive_holder() {
        let dir = std::env::temp_dir().join(format!("doris-sys-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lock");
        let open = || {
            std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let (a, b) = (open(), open());
        assert!(lock(&a, LockKind::Exclusive, false).unwrap());
        assert!(!lock(&b, LockKind::Exclusive, false).unwrap());
        assert!(!lock(&b, LockKind::Shared, false).unwrap());
        drop(a);
        // A process another test is starting may hold a copy of `a`'s
        // descriptor, and with it the lock, until it execs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !lock(&b, LockKind::Shared, false).unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lock was never let go"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let c = open();
        assert!(lock(&c, LockKind::Shared, false).unwrap());
        drop((b, c));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sees_a_listening_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(is_listening(port));
    }

    #[test]
    fn the_machine_is_described() {
        assert!(total_memory().is_some_and(|m| m > 0));
        assert!(!allowed_cpus().is_empty());
        assert!(free_space(&std::env::temp_dir()).is_some());
        assert!(host_name().is_some());
    }

    #[test]
    fn a_process_tree_is_waited_for_and_killed() {
        use std::process::Command;
        use std::time::{Duration, Instant};
        // A command that runs long enough to be killed.
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        cmd.stdout(std::process::Stdio::null());
        let mut p = Proc::spawn(&mut cmd, &[]).unwrap();
        assert!(p.try_wait().unwrap().is_none());
        let t = Instant::now();
        p.kill();
        p.wait();
        assert!(t.elapsed() < Duration::from_secs(10));
        let status = p.try_wait().unwrap().expect("it was waited for");
        assert!(!status.success());
    }
}
