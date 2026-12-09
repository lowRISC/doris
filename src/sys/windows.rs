// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Windows.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_LOCK_VIOLATION, HANDLE, INVALID_HANDLE_VALUE,
    NO_ERROR,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent,
    GetConsoleScreenBufferInfo, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_AFFINITY,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::{
    GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, GetCurrentProcess, GetProcessAffinityMask,
    OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
};

use super::{LocalTime, LockKind, ProcUsage};

/// What a process is asked to stop with, as messages name it.
pub const STOP_SIGNAL: &str = "Ctrl-Break";

/// Whether steps can be pinned to CPUs: to the first 64, a job object's
/// affinity being one processor group's.
pub const CAN_PIN: bool = true;

/// A NUL-terminated UTF-16 string.
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// A handle closed when it is dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is owned here and closed once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

// SAFETY: a kernel handle may be used from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// A process doris started, in a job object of its own with everything it
/// starts, so that the whole tree can be stopped and what it used is
/// known. Closing the job, as when doris exits however it exits, kills
/// what is left in it.
///
/// The process is started suspended and put in the job before it runs, so
/// nothing it starts can escape the job.
pub struct Proc {
    child: Child,
    job: Owned,
    exit: Option<(ExitStatus, ProcUsage)>,
}

impl Proc {
    /// Start `cmd` in a job object of its own, and in a console process
    /// group of its own so that Ctrl-C at doris's terminal reaches doris
    /// only, on `cpus` only if any are given.
    pub fn spawn(cmd: &mut Command, cpus: &[usize]) -> io::Result<Proc> {
        cmd.creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP);
        let mut child = cmd.spawn()?;
        let started = (|| {
            let job = new_job(cpus)?;
            // SAFETY: both handles are valid: the job's is owned here, and
            // the child's is open for as long as `child` is.
            if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            resume(child.id())?;
            Ok(job)
        })();
        match started {
            Ok(job) => Ok(Proc {
                child,
                job,
                exit: None,
            }),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some((status, _)) = self.exit {
            return Ok(Some(status));
        }
        let status = self.child.try_wait()?;
        if let Some(status) = status {
            self.exit = Some((status, self.job_usage()));
        }
        Ok(status)
    }

    pub fn wait(&mut self) {
        if self.exit.is_none() {
            if let Ok(status) = self.child.wait() {
                self.exit = Some((status, self.job_usage()));
            }
        }
    }

    /// What the process and everything it started used. Nothing until it
    /// has been waited for.
    pub fn usage(&self) -> ProcUsage {
        self.exit.map(|(_, usage)| usage).unwrap_or_default()
    }

    /// Ask the tree to stop: Ctrl-Break to its console process group. A
    /// process with no console, or that ignores it, is killed after.
    pub fn terminate(&self) {
        // SAFETY: a plain call; a group that is gone is an error ignored.
        unsafe {
            GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.child.id());
        }
    }

    /// Kill every process in the job.
    pub fn kill(&self) {
        // SAFETY: the job handle is valid for as long as `self` is.
        unsafe {
            TerminateJobObject(self.job.0, 1);
        }
    }

    /// The job's CPU time and the most memory any one process in it had
    /// committed.
    fn job_usage(&self) -> ProcUsage {
        // SAFETY: each query writes at most the size of the structure it
        // is given, which is valid for the call.
        unsafe {
            let mut acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            let cpu = match QueryInformationJobObject(
                self.job.0,
                JobObjectBasicAccountingInformation,
                (&raw mut acct).cast(),
                size_of_val(&acct) as u32,
                std::ptr::null_mut(),
            ) {
                0 => Duration::ZERO,
                // In units of 100ns.
                _ => Duration::from_nanos(
                    (acct.TotalUserTime.max(0) as u64 + acct.TotalKernelTime.max(0) as u64) * 100,
                ),
            };
            let max_rss = match QueryInformationJobObject(
                self.job.0,
                JobObjectExtendedLimitInformation,
                (&raw mut ext).cast(),
                size_of_val(&ext) as u32,
                std::ptr::null_mut(),
            ) {
                0 => 0,
                _ => ext.PeakProcessMemoryUsed as u64,
            };
            ProcUsage { cpu, max_rss }
        }
    }
}

/// A job object that kills what is in it when it is closed, and keeps it
/// on `cpus` if any are given.
fn new_job(cpus: &[usize]) -> io::Result<Owned> {
    // SAFETY: no attributes and no name; the handle is owned once made.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = Owned(job);
    // SAFETY: the structure is zeroed and then filled in; the call reads
    // only the size it is told.
    unsafe {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let mask = cpus
            .iter()
            .filter(|&&c| c < usize::BITS as usize)
            .fold(0usize, |m, &c| m | (1 << c));
        if mask != 0 {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_AFFINITY;
            info.BasicLimitInformation.Affinity = mask;
        }
        if SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(job)
}

/// Resume every thread of the process `pid`, which was started suspended.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: the snapshot handle is owned once made; each thread handle
    // is opened, used and closed in turn; the entry is sized before use.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snap = Owned(snap);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snap.0, &mut entry) != 0;
        let mut resumed = false;
        while more {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let thread = Owned(thread);
                    resumed |= ResumeThread(thread.0) != u32::MAX;
                }
            }
            more = Thread32Next(snap.0, &mut entry) != 0;
        }
        match resumed {
            true => Ok(()),
            false => Err(io::Error::other(format!("could not resume process {pid}"))),
        }
    }
}

/// The signal that ended a process: Windows has none, only exit codes.
pub fn killed_by(_status: &ExitStatus) -> Option<String> {
    None
}

/// Take a lock on all of `file`: `Ok(false)` if `wait` is false and
/// another holder has it. Held until the file is closed.
pub fn lock(file: &File, kind: LockKind, wait: bool) -> io::Result<bool> {
    let mut flags = 0;
    if kind == LockKind::Exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    if !wait {
        flags |= LOCKFILE_FAIL_IMMEDIATELY;
    }
    // SAFETY: the file's handle is open for the call, and the zeroed
    // OVERLAPPED says the range starts at offset 0. The handle is not
    // overlapped, so the call returns once the lock is taken.
    let ok = unsafe {
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            flags,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(code) if code as u32 == ERROR_LOCK_VIOLATION => Ok(false),
        _ => Err(e),
    }
}

/// The space free for this user on the volume `dir` is on.
pub fn free_space(dir: &Path) -> Option<u64> {
    let dir = dir.ancestors().find(|d| d.exists())?;
    let path = wide(dir);
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path, and one count written.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// Whether this user may write to `path`: only whether it is read-only.
pub fn writable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
}

/// The machine's memory, in bytes.
pub fn total_memory() -> Option<u64> {
    // SAFETY: the structure is sized before the call, which fills it in.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.ullTotalPhys)
    }
}

/// The CPU's model name, from the registry.
pub fn cpu_model() -> Option<String> {
    let key = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let value = wide("ProcessorNameString");
    let mut buf = [0u16; 256];
    let mut len = size_of_val(&buf) as u32;
    // SAFETY: NUL-terminated names, and a buffer of the length given.
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if r != NO_ERROR {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]).trim().to_owned()).filter(|s| !s.is_empty())
}

/// The machine's name.
pub fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty())
}

/// Whether anything is listening on a TCP port, from the system's table
/// of sockets, so that the check doesn't use up the connection: an
/// RVFI-DII server accepts only one.
pub fn is_listening(port: u16) -> bool {
    let rows = |family: u32| -> Option<Vec<u8>> {
        let mut len = 0u32;
        for _ in 0..4 {
            let mut buf = vec![0u8; len as usize];
            // SAFETY: the buffer is as long as `len` says; the call writes
            // no more, or says how much it needs.
            let r = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            match r {
                NO_ERROR => return Some(buf),
                ERROR_INSUFFICIENT_BUFFER => continue,
                _ => return None,
            }
        }
        None
    };
    // The table is a count, then that many rows. The port is the low 16
    // bits, in network order.
    fn listens<R>(buf: &[u8], port: u16, row: impl Fn(&R) -> (u32, u32)) -> bool {
        if buf.len() < 4 {
            return false;
        }
        let n = u32::from_ne_bytes(buf[..4].try_into().expect("four bytes")) as usize;
        let start = std::mem::align_of::<R>().max(4);
        (0..n).any(|i| {
            let at = start + i * size_of::<R>();
            if at + size_of::<R>() > buf.len() {
                return false;
            }
            // SAFETY: the row is within the buffer; it is read unaligned.
            let r: R = unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
            let (state, local) = row(&r);
            state == MIB_TCP_STATE_LISTEN as u32 && u16::from_be(local as u16) == port
        })
    }
    rows(AF_INET as u32)
        .is_some_and(|b| listens::<MIB_TCPROW_OWNER_PID>(&b, port, |r| (r.dwState, r.dwLocalPort)))
        || rows(AF_INET6 as u32).is_some_and(|b| {
            listens::<MIB_TCP6ROW_OWNER_PID>(&b, port, |r| (r.dwState, r.dwLocalPort))
        })
}

/// The CPUs this process may run on, by number, lowest first: in its
/// processor group.
pub fn allowed_cpus() -> Vec<usize> {
    let (mut process, mut system) = (0usize, 0usize);
    // SAFETY: the pseudo-handle of this process, and two masks written.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) };
    if ok == 0 || process == 0 {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        return (0..n).collect();
    }
    (0..usize::BITS as usize)
        .filter(|&c| process & (1 << c) != 0)
        .collect()
}

/// How many characters fit on a line of the console, or 0 if stdout is
/// not one.
pub fn terminal_width() -> usize {
    // SAFETY: the structure is written by the call, if it succeeds.
    unsafe {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        match GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) {
            0 => 0,
            _ => (info.srWindow.Right - info.srWindow.Left + 1).max(0) as usize,
        }
    }
}

/// The local time of day.
pub fn local_time() -> LocalTime {
    // SAFETY: the call writes the structure it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    LocalTime {
        hour: t.wHour.into(),
        minute: t.wMinute.into(),
        second: t.wSecond.into(),
    }
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `%LOCALAPPDATA%`: caches stay on this machine.
pub(super) fn default_cache_home() -> Option<PathBuf> {
    env_dir("LOCALAPPDATA")
}

/// `%APPDATA%`: settings roam with the user.
pub(super) fn default_config_home() -> Option<PathBuf> {
    env_dir("APPDATA")
}

/// The machine-wide settings directory: `%ProgramData%\doris`.
pub fn system_config_dir() -> PathBuf {
    env_dir("ProgramData")
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("doris")
}

/// The names `program` may have on disk: itself if it has an extension,
/// and with each of `%PATHEXT%`'s otherwise, as `cmd.exe` looks for it.
pub fn executable_names(program: &Path) -> Vec<PathBuf> {
    if program.extension().is_some() {
        return vec![program.to_owned()];
    }
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    pathext
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| {
            let mut name = program.as_os_str().to_owned();
            name.push(e.to_ascii_lowercase());
            PathBuf::from(name)
        })
        .collect()
}

/// Whether a file with this metadata can be run: Windows decides by the
/// name, so any file.
pub fn is_executable_meta(meta: &Metadata) -> bool {
    meta.is_file()
}

/// Whether a file's mode lets it be run, as a tree's hash records: Windows
/// files have no such mode.
pub fn has_exec_bit(_meta: &Metadata) -> bool {
    false
}

/// The disk space a file takes, in bytes: its length, as Windows does not
/// say how many clusters it has without opening it.
pub fn disk_bytes(meta: &Metadata) -> u64 {
    meta.len()
}

/// `path`, absolute and with every symlink, `.` and `..` resolved, in the
/// form other programs and a user would write it: `C:\x`, not the
/// `\\?\C:\x` that Windows gives, in which `/` is not a separator.
/// The verbatim form is kept only where the plain one would mean something
/// else: a path too long for it, or a part that is a device name.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let full = std::fs::canonicalize(path)?;
    Ok(plain(&full).unwrap_or(full))
}

/// A verbatim path in its plain form, if that means the same.
fn plain(path: &Path) -> Option<PathBuf> {
    let s = path.to_str()?;
    let (head, rest) = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        (r"\\", rest)
    } else {
        let rest = s.strip_prefix(r"\\?\")?;
        let drive = rest.as_bytes();
        if drive.len() < 3 || !drive[0].is_ascii_alphabetic() || &drive[1..3] != b":\\" {
            return None;
        }
        ("", rest)
    };
    const MAX_PATH: usize = 260;
    const DEVICES: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let reserved = rest.split('\\').any(|part| {
        let stem = part.split('.').next().unwrap_or(part).trim_end();
        part.ends_with(['.', ' ']) || DEVICES.iter().any(|d| d.eq_ignore_ascii_case(stem))
    });
    let plain = format!("{head}{rest}");
    (plain.len() < MAX_PATH && !reserved).then(|| PathBuf::from(plain))
}

/// Make a symlink at `link` to `target`: a directory link if the target
/// is a directory. Windows allows it with Developer Mode on, or to an
/// administrator.
pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    let resolved = link.parent().unwrap_or(Path::new(".")).join(target);
    make_symlink(target, link, resolved.is_dir())
}

/// Copy the symlink at `from` to `to`, as the same kind of link. What it
/// points at counts for nothing, so a copy made before its target is, or
/// of a link that dangles, keeps its kind.
pub fn copy_symlink(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    let dir = std::fs::symlink_metadata(from)?
        .file_type()
        .is_symlink_dir();
    make_symlink(&std::fs::read_link(from)?, to, dir)
}

fn make_symlink(target: &Path, link: &Path, dir: bool) -> io::Result<()> {
    let made = match dir {
        true => std::os::windows::fs::symlink_dir(target, link),
        false => std::os::windows::fs::symlink_file(target, link),
    };
    made.map_err(|e| match e.raw_os_error() {
        // ERROR_PRIVILEGE_NOT_HELD
        Some(1314) => io::Error::new(
            e.kind(),
            "making a symlink needs Developer Mode on, or an administrator",
        ),
        _ => e,
    })
}

/// Whether a run can serve a control socket. Not on Windows: the setting
/// `control.socket` is refused, and a [`LocalListener`] or
/// [`LocalStream`] can't be made.
pub const LOCAL_SOCKETS: bool = false;

fn no_local_sockets() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{} has no control socket", super::OS),
    )
}

/// A control socket's listener. There is none on Windows: one can't be
/// bound.
pub struct LocalListener(());

impl LocalListener {
    pub fn bind(_path: &Path) -> io::Result<LocalListener> {
        Err(no_local_sockets())
    }

    pub fn accept(&self) -> io::Result<(LocalStream, ())> {
        Err(no_local_sockets())
    }
}

/// A connection to a control socket. There is none on Windows: one can't
/// be made.
pub struct LocalStream(());

impl LocalStream {
    pub fn connect(_path: &Path) -> io::Result<LocalStream> {
        Err(no_local_sockets())
    }

    pub fn try_clone(&self) -> io::Result<LocalStream> {
        Err(no_local_sockets())
    }

    pub fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
        Err(no_local_sockets())
    }

    pub fn set_write_timeout(&self, _: Option<Duration>) -> io::Result<()> {
        Err(no_local_sockets())
    }
}

impl io::Read for LocalStream {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(no_local_sockets())
    }
}

impl io::Write for LocalStream {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(no_local_sockets())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(no_local_sockets())
    }
}

/// Whether `meta` is a socket's. Windows has no control socket to find.
pub fn is_socket(_meta: &Metadata) -> bool {
    false
}

/// Which file `meta` is, to tell a file from another made at its path
/// since: when it was made, which is as near as Windows' stable API comes.
pub fn file_id(meta: &Metadata) -> u64 {
    std::os::windows::fs::MetadataExt::creation_time(meta)
}

/// A path's bytes, as UTF-8 with `/` between its parts, so that a tree
/// hashes and is named as on Linux and macOS.
pub fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().replace('\\', "/").into_bytes()
}

/// A path from the bytes a tool such as git printed, which are UTF-8.
pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_found_by_their_extensions() {
        let names = executable_names(Path::new("verilator"));
        assert!(names.contains(&PathBuf::from("verilator.exe")));
        assert_eq!(
            executable_names(Path::new("run.bat")),
            [PathBuf::from("run.bat")]
        );
    }

    #[test]
    fn verbatim_paths_are_made_plain_where_that_means_the_same() {
        let p = |s: &str| plain(Path::new(s)).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            p(r"\\?\C:\Users\x\a.txt").as_deref(),
            Some(r"C:\Users\x\a.txt")
        );
        assert_eq!(
            p(r"\\?\UNC\server\share\a").as_deref(),
            Some(r"\\server\share\a")
        );
        assert_eq!(p(r"\\?\C:\x\nul.txt"), None);
        assert_eq!(p(r"\\?\C:\x\trailing."), None);
        assert_eq!(p(r"C:\already\plain"), None);
        assert_eq!(p(&format!(r"\\?\C:\{}", "a".repeat(300))), None);
    }

    #[test]
    fn paths_hash_with_forward_slashes() {
        assert_eq!(path_bytes(Path::new(r"a\b\c")), b"a/b/c");
    }
}
