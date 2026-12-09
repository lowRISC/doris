// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Linux and macOS.

use std::ffi::{CString, OsStr};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

use super::{LocalTime, LockKind, ProcUsage};

/// What a process is asked to stop with, as messages name it.
pub const STOP_SIGNAL: &str = "SIGTERM";

/// Whether steps can be pinned to CPUs.
pub const CAN_PIN: bool = cfg!(target_os = "linux");

/// A process doris started in a process group of its own, so that the
/// whole tree can be stopped, and waited for with `wait4` so that the
/// kernel says what it used: its own CPU time and memory, and that of the
/// processes it started and waited for itself.
pub struct Proc {
    pid: libc::pid_t,
    /// Its exit status and usage, once it has been waited for.
    exit: Option<(ExitStatus, ProcUsage)>,
}

impl Proc {
    /// Start `cmd` in a process group of its own, on `cpus` only if any
    /// are given.
    pub fn spawn(cmd: &mut Command, cpus: &[usize]) -> io::Result<Proc> {
        cmd.process_group(0);
        pin(cmd, cpus);
        let child = cmd.spawn()?;
        Ok(Proc {
            pid: child.id() as libc::pid_t,
            exit: None,
        })
    }

    /// Wait for the process, or with `block` false, only see whether it
    /// has exited.
    fn poll(&mut self, block: bool) -> io::Result<Option<ExitStatus>> {
        if let Some((status, _)) = self.exit {
            return Ok(Some(status));
        }
        let flags = if block { 0 } else { libc::WNOHANG };
        loop {
            let mut status = 0;
            // SAFETY: `wait4` only writes the status and the `rusage` it is
            // given, and both are valid for the call. The pid is a child of
            // this process that nothing else waits for, so it can't have
            // been reused.
            let (pid, used) = unsafe {
                let mut used: libc::rusage = std::mem::zeroed();
                (libc::wait4(self.pid, &mut status, flags, &mut used), used)
            };
            match pid {
                0 => return Ok(None),
                -1 => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
                _ => {
                    let time = |t: libc::timeval| {
                        Duration::new(t.tv_sec.max(0) as u64, t.tv_usec.max(0) as u32 * 1000)
                    };
                    let usage = ProcUsage {
                        cpu: time(used.ru_utime) + time(used.ru_stime),
                        max_rss: used.ru_maxrss.max(0) as u64 * MAXRSS_UNIT,
                    };
                    let status = ExitStatus::from_raw(status);
                    self.exit = Some((status, usage));
                    return Ok(Some(status));
                }
            }
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.poll(false)
    }

    pub fn wait(&mut self) {
        let _ = self.poll(true);
    }

    /// What the process used. Nothing until it has been waited for.
    pub fn usage(&self) -> ProcUsage {
        self.exit.map(|(_, usage)| usage).unwrap_or_default()
    }

    /// Ask the whole tree to stop: SIGTERM to the group.
    pub fn terminate(&self) {
        self.signal(libc::SIGTERM);
    }

    /// Kill the whole tree: SIGKILL to the group.
    pub fn kill(&self) {
        self.signal(libc::SIGKILL);
    }

    fn signal(&self, sig: libc::c_int) {
        // SAFETY: kill(2) with a negative pid signals a process group. The
        // group id is the child's pid, because it was started with
        // process_group(0).
        unsafe {
            libc::kill(-self.pid, sig);
        }
    }
}

/// The unit `ru_maxrss` is counted in: kibibytes on Linux, bytes on macOS.
const MAXRSS_UNIT: u64 = if cfg!(target_os = "macos") { 1 } else { 1024 };

/// The signal that ended a process, if one did.
pub fn killed_by(status: &ExitStatus) -> Option<String> {
    status.signal().map(|s| format!("signal {s}"))
}

/// Take a lock on `file`: `Ok(false)` if `wait` is false and another
/// holder has it.
pub fn lock(file: &File, kind: LockKind, wait: bool) -> io::Result<bool> {
    let mut op = match kind {
        LockKind::Shared => libc::LOCK_SH,
        LockKind::Exclusive => libc::LOCK_EX,
    };
    if !wait {
        op |= libc::LOCK_NB;
    }
    loop {
        // SAFETY: `flock` on a descriptor that is open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(e),
        }
    }
}

fn c_path(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

/// The space free for this user on the filesystem `dir` is on.
pub fn free_space(dir: &Path) -> Option<u64> {
    // The directory may not have been made yet: ask about what there is.
    let dir = dir.ancestors().find(|d| d.exists())?;
    let path = c_path(dir)?;
    // SAFETY: `statvfs` reads a NUL-terminated path and only writes the
    // structure it is given.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut stat) == 0).then_some(stat)?
    };
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// Whether this user may write to `path`.
pub fn writable(path: &Path) -> bool {
    let Some(path) = c_path(path) else {
        return false;
    };
    // SAFETY: `access` only reads the NUL-terminated path.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// The machine's name.
pub fn host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `gethostname` writes at most the length it is given.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned()).filter(|s| !s.is_empty())
}

/// How many characters fit on a line of the terminal, or 0 if stdout is
/// not one.
pub fn terminal_width() -> usize {
    // SAFETY: `ioctl` with `TIOCGWINSZ` only writes to the `winsize` it is
    // given, which is valid for the call.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        match libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) {
            0 => size.ws_col as usize,
            _ => 0,
        }
    }
}

/// The local time of day.
pub fn local_time() -> LocalTime {
    // SAFETY: `time` accepts a null pointer, and `localtime_r` only writes
    // to the `tm` it is given, which is valid for the call.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    LocalTime {
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        second: tm.tm_sec as u32,
    }
}

pub(super) fn default_cache_home() -> Option<PathBuf> {
    home().map(|h| h.join(".cache"))
}

pub(super) fn default_config_home() -> Option<PathBuf> {
    home().map(|h| h.join(".config"))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The machine-wide settings directory.
pub fn system_config_dir() -> PathBuf {
    PathBuf::from("/etc/doris")
}

/// The names `program` may have on disk: only itself.
pub fn executable_names(program: &Path) -> Vec<PathBuf> {
    vec![program.to_owned()]
}

/// Whether a file with this metadata can be run.
pub fn is_executable_meta(meta: &Metadata) -> bool {
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

/// Whether a file's mode lets it be run, as a tree's hash records.
pub fn has_exec_bit(meta: &Metadata) -> bool {
    meta.permissions().mode() & 0o111 != 0
}

/// The disk space a file takes, in bytes.
pub fn disk_bytes(meta: &Metadata) -> u64 {
    meta.blocks() * 512
}

/// `path`, absolute and with every symlink, `.` and `..` resolved.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// Make a symlink at `link` to `target`.
pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Copy the symlink at `from` to `to`.
pub fn copy_symlink(from: &Path, to: &Path) -> io::Result<()> {
    symlink(&std::fs::read_link(from)?, to)
}

/// Whether a run can serve a control socket: a Unix socket.
pub const LOCAL_SOCKETS: bool = true;

pub use std::os::unix::net::{UnixListener as LocalListener, UnixStream as LocalStream};

/// Whether `meta` is a socket's.
pub fn is_socket(meta: &Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;
    meta.file_type().is_socket()
}

/// Which file `meta` is, to tell a file from another made at its path
/// since.
pub fn file_id(meta: &Metadata) -> u64 {
    meta.ino()
}

/// A path's bytes. On Unix the separator is already `/`.
pub fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

/// A path from the bytes a tool such as git printed.
pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

#[cfg(target_os = "linux")]
mod os {
    use std::fs;
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// The machine's memory, in bytes.
    pub fn total_memory() -> Option<u64> {
        let info = fs::read_to_string("/proc/meminfo").ok()?;
        let line = info.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    }

    /// The CPU's model name.
    pub fn cpu_model() -> Option<String> {
        fs::read_to_string("/proc/cpuinfo").ok().and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_owned())
        })
    }

    /// Whether anything is listening on a TCP port, read from /proc so that
    /// the check doesn't use up the connection: an RVFI-DII server accepts
    /// only one.
    pub fn is_listening(port: u16) -> bool {
        const LISTEN: &str = "0A";
        ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|f| {
            let Ok(table) = fs::read_to_string(f) else {
                return false;
            };
            table.lines().skip(1).any(|line| {
                let cols: Vec<&str> = line.split_whitespace().collect();
                cols.len() > 3
                    && cols[3] == LISTEN
                    && cols[1]
                        .rsplit(':')
                        .next()
                        .and_then(|p| u16::from_str_radix(p, 16).ok())
                        == Some(port)
            })
        })
    }

    /// The CPUs this process may run on, by number, lowest first.
    pub fn allowed_cpus() -> Vec<usize> {
        // SAFETY: `sched_getaffinity` writes only the set it is given, of
        // the size it is told.
        let set = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return Vec::new();
            }
            set
        };
        (0..libc::CPU_SETSIZE as usize)
            // SAFETY: `CPU_ISSET` reads the set, for a CPU in range.
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
            .collect()
    }

    /// Start `cmd`'s process on `cpus` only, and those it starts, unless
    /// they set their own. Nothing if `cpus` is empty.
    pub fn pin(cmd: &mut Command, cpus: &[usize]) {
        if cpus.is_empty() {
            return;
        }
        // SAFETY: the set is plain data, filled in before the fork.
        let set = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for &cpu in cpus {
                libc::CPU_SET(cpu, &mut set);
            }
            set
        };
        // SAFETY: between fork and exec only `sched_setaffinity`, a system
        // call, on a set copied into the closure.
        unsafe {
            cmd.pre_exec(move || {
                if libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod os {
    use std::ffi::CString;
    use std::process::{Command, Stdio};

    /// A `sysctl` value by name, as raw bytes.
    fn sysctl(name: &str) -> Option<Vec<u8>> {
        let name = CString::new(name).ok()?;
        let mut len = 0;
        // SAFETY: a null buffer asks only for the length; then the buffer
        // is as long as was asked for, and `sysctlbyname` writes no more
        // than `len` into it.
        unsafe {
            if libc::sysctlbyname(
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            let mut buf = vec![0u8; len];
            if libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            buf.truncate(len);
            Some(buf)
        }
    }

    /// The machine's memory, in bytes.
    pub fn total_memory() -> Option<u64> {
        let bytes: [u8; 8] = sysctl("hw.memsize")?.try_into().ok()?;
        Some(u64::from_ne_bytes(bytes))
    }

    /// The CPU's model name.
    pub fn cpu_model() -> Option<String> {
        let bytes = sysctl("machdep.cpu.brand_string")?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Some(String::from_utf8_lossy(&bytes[..end]).trim().to_owned()).filter(|s| !s.is_empty())
    }

    /// Whether anything is listening on a TCP port, as `netstat` lists the
    /// sockets, so that the check doesn't use up the connection: an
    /// RVFI-DII server accepts only one.
    pub fn is_listening(port: u16) -> bool {
        let Ok(out) = Command::new("netstat")
            .args(["-an", "-p", "tcp"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        let suffix = format!(".{port}");
        String::from_utf8_lossy(&out.stdout).lines().any(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // tcp4  0  0  127.0.0.1.5000  *.*  LISTEN
            cols.len() >= 6
                && cols[0].starts_with("tcp")
                && cols[5] == "LISTEN"
                && cols[3].ends_with(&suffix)
        })
    }

    /// The CPUs this process may run on: macOS does not let a process say,
    /// so every one.
    pub fn allowed_cpus() -> Vec<usize> {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        (0..n).collect()
    }

    /// macOS cannot pin a process to CPUs; settings refuse `resources.pin`.
    pub fn pin(_cmd: &mut Command, cpus: &[usize]) {
        debug_assert!(cpus.is_empty(), "pinning is not supported on macOS");
    }
}

use os::pin;
pub use os::{allowed_cpus, cpu_model, is_listening, total_memory};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_bound_port_that_is_not_listening_does_not_count() {
        // (A port that was just closed can't be checked here: another
        // test's service may be given it straight away.)
        let (_fd, port) = socket_bound_not_listening();
        assert!(!is_listening(port));
    }

    /// A TCP socket bound to a free port without `listen`, and that port.
    fn socket_bound_not_listening() -> (std::os::fd::OwnedFd, u16) {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: plain socket calls on a descriptor owned here; the
        // address structure is zeroed, sized and filled in before use.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0);
            let fd = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_in = std::mem::zeroed();
            addr.sin_family = libc::AF_INET as libc::sa_family_t;
            addr.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
            let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            let p = &mut addr as *mut libc::sockaddr_in as *mut libc::sockaddr;
            assert_eq!(libc::bind(fd.as_raw_fd(), p, len), 0);
            assert_eq!(libc::getsockname(fd.as_raw_fd(), p, &mut len), 0);
            (fd, u16::from_be(addr.sin_port))
        }
    }

    #[test]
    fn paths_round_trip_as_bytes() {
        let p = Path::new("a/b c/d");
        assert_eq!(path_from_bytes(&path_bytes(p)), p);
    }

    #[test]
    fn executables_are_told_by_mode() {
        let meta = fs::metadata("/bin/sh").unwrap();
        assert!(is_executable_meta(&meta));
    }
}
