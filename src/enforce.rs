// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Enforcing what a step holds from the resource pools.
//!
//! The scheduler only reserves: a step that uses more memory or threads
//! than it holds is not stopped. With `resources.enforce` on, each step
//! that runs is given a cgroup of its own, with its memory limit set to
//! the memory it holds and its CPU quota to its threads, and every process
//! of the step, its command and its services, is started in it. A step
//! that goes over its memory is killed by the kernel, and doris says why.
//! A step that writes more to its working directory than the disk it
//! holds is stopped by doris.
//!
//! There are two ways to get the cgroup:
//!
//! - **`systemd`**: a transient slice of the user's systemd manager, made
//!   over D-Bus with `busctl`, which leaves no unit file behind. Each
//!   process is started in a scope in it, with `systemd-run --user
//!   --scope`. The slice is stopped when the step ends.
//! - **`cgroup`**: a directory doris makes itself in a cgroup v2 hierarchy
//!   it may write to: `resources.cgroup`, or the cgroup doris was started
//!   in, as in a container with a cgroup namespace of its own. Each
//!   process moves itself into it between `fork` and `exec`. The directory
//!   is removed when the step ends.
//!
//! Apart from either, `resources.pin` pins each step to as many CPUs as it
//! holds threads, which the scheduler hands out: see [`allowed_cpus`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::step::{DISK, MEMORY, Precheck, THREADS, amount};

/// How what steps hold is enforced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Enforce {
    /// Not at all: resources are reserved, not enforced.
    #[default]
    Off,
    /// With a systemd slice per step.
    Systemd,
    /// With a cgroup per step that doris makes itself.
    Cgroup,
}

impl Enforce {
    pub fn parse(value: &str) -> Result<Enforce> {
        match value {
            "off" => Ok(Enforce::Off),
            "systemd" => Ok(Enforce::Systemd),
            "cgroup" => Ok(Enforce::Cgroup),
            _ => bail!("resources.enforce: `{value}` is not `off`, `systemd` or `cgroup`"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Enforce::Off => "off",
            Enforce::Systemd => "systemd",
            Enforce::Cgroup => "cgroup",
        }
    }

    /// What a run that enforces needs of the machine. With systemd: the
    /// three programs, and a user manager that answers. Without: a cgroup
    /// doris may make others in, `cgroup` or its own.
    pub fn prechecks(self, cgroup: Option<&Path>) -> Vec<Precheck> {
        match self {
            Enforce::Off => Vec::new(),
            Enforce::Systemd => vec![
                Precheck::Program("systemd-run".into()),
                Precheck::Program("systemctl".into()),
                Precheck::Program("busctl".into()),
                Precheck::Command(SYSTEMD_PROBE.map(String::from).to_vec()),
            ],
            Enforce::Cgroup => vec![Precheck::Cgroup(cgroup.map(Path::to_owned))],
        }
    }
}

/// A command that succeeds only if steps can be started with systemd: a
/// scope in the user's manager, made as each step's processes are.
///
/// Not `systemctl --user show`, which is not the same question. Under a
/// chroot, as in an FHS sandbox such as Nix's `buildFHSEnv` makes,
/// `systemctl` says "Running in chroot, ignoring command" and exits 0
/// without asking a manager, while `systemd-run` has no such shortcut and
/// fails.
const SYSTEMD_PROBE: [&str; 5] = ["systemd-run", "--user", "--scope", "--quiet", "true"];

/// Where cgroup v2 is mounted.
const CGROUP_FS: &str = "/sys/fs/cgroup";

/// The controllers a step's cgroup needs.
const CONTROLLERS: [&str; 2] = ["memory", "cpu"];

/// The cgroup this process is in, on the cgroup v2 hierarchy.
fn own_cgroup() -> Result<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup").context("reading /proc/self/cgroup")?;
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| anyhow!("doris is not in a cgroup v2 hierarchy"))?;
    Ok(Path::new(CGROUP_FS).join(path.trim_start_matches('/')))
}

fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `access` only reads the NUL-terminated path.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// That `dir` is a cgroup doris can make a cgroup per step in: it has
/// the memory and CPU controllers, and this user may write to it. Its
/// path, or what is wrong. `dir` is doris's own cgroup if not given.
pub fn check_cgroup(dir: Option<&Path>) -> Result<PathBuf> {
    let dir = match dir {
        Some(dir) => dir.to_owned(),
        None => own_cgroup()?,
    };
    let controllers = fs::read_to_string(dir.join("cgroup.controllers")).map_err(|_| {
        anyhow!(
            "{} is not a cgroup v2 directory; set `resources.cgroup` to one",
            dir.display()
        )
    })?;
    let has: Vec<&str> = controllers.split_whitespace().collect();
    let missing: Vec<&str> = CONTROLLERS
        .into_iter()
        .filter(|c| !has.contains(c))
        .collect();
    if !missing.is_empty() {
        bail!(
            "{} does not have the {} controller{}: its parent must enable {}",
            dir.display(),
            missing.join(" and "),
            if missing.len() > 1 { "s" } else { "" },
            if missing.len() > 1 { "them" } else { "it" },
        );
    }
    for path in [
        dir.clone(),
        dir.join("cgroup.procs"),
        dir.join("cgroup.subtree_control"),
    ] {
        if !writable(&path) {
            bail!(
                "{} is not writable: the cgroup is not delegated to this user",
                path.display()
            );
        }
    }
    Ok(dir)
}

/// The cgroup steps' cgroups are made in, once it is ready, or why it
/// could not be made ready. The first step that asks makes it ready.
static PARENT: OnceLock<Result<PathBuf, String>> = OnceLock::new();

fn parent(dir: Option<&Path>) -> Result<&'static Path> {
    PARENT
        .get_or_init(|| prepare(dir).map_err(|e| format!("{e:#}")))
        .as_deref()
        .map_err(|e| anyhow!("{e}"))
}

/// Whether `dir` is the root of the whole cgroup hierarchy, the one cgroup
/// that may have processes of its own and hand controllers to its children.
///
/// Not whether it is where cgroup v2 is mounted: in a container with a
/// cgroup namespace of its own, `/sys/fs/cgroup` is the container's
/// cgroup, which the rule holds for. Every cgroup but the real root has a
/// `cgroup.type`.
fn is_real_root(dir: &Path) -> bool {
    !dir.join("cgroup.type").exists()
}

/// Make `dir` ready to have a cgroup per step. A cgroup that hands its
/// controllers to its children can't have processes of its own, unless it
/// is the real root, so those in it, doris among them, are moved to a child
/// named `doris_leaf` first.
fn prepare(dir: Option<&Path>) -> Result<PathBuf> {
    let dir = check_cgroup(dir)?;
    let enable = CONTROLLERS.map(|c| format!("+{c}")).join(" ");
    let root = is_real_root(&dir);
    // A process started meanwhile makes enabling them fail: try again.
    let mut tries = 0;
    loop {
        if !root {
            let procs = fs::read_to_string(dir.join("cgroup.procs"))?;
            if !procs.trim().is_empty() {
                let leaf = dir.join("doris_leaf");
                match fs::create_dir(&leaf) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(e).with_context(|| format!("making {}", leaf.display()));
                    }
                    _ => {}
                }
                for pid in procs.split_whitespace() {
                    // One that has ended since is no matter.
                    let _ = fs::write(leaf.join("cgroup.procs"), pid);
                }
            }
        }
        match fs::write(dir.join("cgroup.subtree_control"), &enable) {
            Ok(()) => return Ok(dir),
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && tries < 10 => tries += 1,
            Err(e) => {
                let busy = e.raw_os_error() == Some(libc::EBUSY);
                return Err(e).with_context(|| {
                    format!(
                        "enabling the {} controllers for the children of {}{}",
                        CONTROLLERS.join(" and "),
                        dir.display(),
                        if busy {
                            ": it still has processes doris could not move, such as ones \
                             outside its PID namespace; set `resources.cgroup` to an empty \
                             cgroup"
                        } else {
                            ""
                        }
                    )
                });
            }
        }
    }
}

static SLICES: AtomicUsize = AtomicUsize::new(0);

/// Where a step's processes are started.
enum Kind {
    /// A transient systemd slice, by its name.
    Systemd(String),
    /// A cgroup doris made, by its directory.
    Cgroup(PathBuf),
}

/// The cgroup one running step's processes are started in. It is removed
/// when it is dropped.
///
/// A step with services has a child cgroup for each part: its command,
/// part 0, and each service, in order. Each part is measured on its own,
/// and the limits, the total the step holds, are on the step's cgroup, so
/// one part may use what another leaves.
pub struct Slice {
    kind: Kind,
    /// The memory it may use, if it holds any.
    memory: Option<u64>,
    /// How many parts it has: none for a step without services.
    parts: usize,
    /// What measures the step while it runs.
    sampler: Option<Sampler>,
}

impl Slice {
    /// A cgroup for a step that holds `holds`, its threads given as how
    /// many it was granted, made as `enforce` says. `cgroup` is
    /// `resources.cgroup`, which only `Enforce::Cgroup` uses. `parts` is
    /// how many child cgroups it has, one for each process the step starts
    /// itself, or none.
    ///
    /// With `limited` false the cgroup has no limits: it is only there to
    /// measure the step. Either way it is measured, from now until
    /// [`Slice::finish`], with `dir`, the step's working directory, as
    /// what it writes to.
    pub fn create(
        enforce: Enforce,
        cgroup: Option<&Path>,
        holds: &BTreeMap<String, u64>,
        limited: bool,
        dir: &Path,
        parts: usize,
    ) -> Result<Slice> {
        let n = SLICES.fetch_add(1, Ordering::SeqCst);
        let memory = holds.get(MEMORY).copied().filter(|&m| m > 0);
        let threads = holds.get(THREADS).copied().unwrap_or(1).max(1);
        let limits = limited.then_some((memory, threads));
        let kind = match enforce {
            Enforce::Off => bail!("there is no cgroup to make"),
            // A part's slice is made when its first process starts in it.
            Enforce::Systemd => Kind::Systemd(systemd_slice(n, limits)?),
            Enforce::Cgroup => {
                let dir = own_dir(parent(cgroup)?, n, limits)?;
                if let Err(e) = part_dirs(&dir, parts) {
                    remove_cgroup(&dir);
                    return Err(e);
                }
                Kind::Cgroup(dir)
            }
        };
        let mut slice = Slice {
            kind,
            memory,
            parts,
            sampler: None,
        };
        slice.sampler = Some(Sampler::start(&slice, dir));
        Ok(slice)
    }

    /// Each part's cgroup, as a path under the step's.
    fn part_names(&self) -> Vec<String> {
        (0..self.parts)
            .map(|i| match &self.kind {
                Kind::Systemd(name) => part_slice(name, i),
                Kind::Cgroup(_) => format!("p{i}"),
            })
            .collect()
    }

    /// Stop measuring the step, and say what it used. `None` if its cgroup
    /// was never found.
    pub fn finish(&mut self) -> Option<Measured> {
        let sampler = self.sampler.take()?;
        let dir = self.cgroup();
        sampler.finish(dir.as_deref())
    }

    /// A command that runs `program` in the cgroup. With systemd it is
    /// `systemd-run`, which starts a scope of its own and then runs the
    /// program in the same process, so its process group and what `wait4`
    /// reports are the program's. Without, the process moves itself into
    /// the cgroup before it runs the program.
    ///
    /// `part` is which part of the step the program is, if the step has
    /// parts: it is started in that part's cgroup.
    pub fn command(&self, program: &Path, part: Option<usize>) -> Result<Command> {
        let part = part.filter(|&i| i < self.parts);
        match &self.kind {
            Kind::Systemd(name) => {
                let slice = part.map_or(name.clone(), |i| part_slice(name, i));
                let mut cmd = Command::new("systemd-run");
                cmd.args(systemd_prefix(&slice, systemd_run_expands()))
                    .arg(program);
                Ok(cmd)
            }
            Kind::Cgroup(dir) => {
                let dir = part.map_or(dir.clone(), |i| dir.join(format!("p{i}")));
                let procs = dir.join("cgroup.procs");
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(&procs)
                    .with_context(|| format!("opening {}", procs.display()))?;
                let mut cmd = Command::new(program);
                // SAFETY: between fork and exec only `write`, which is
                // async-signal-safe, on a descriptor opened before the
                // fork and kept open by the closure.
                unsafe {
                    cmd.pre_exec(move || {
                        use std::os::fd::AsRawFd;
                        // `0` is the process that writes it.
                        let r = libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1);
                        if r < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                Ok(cmd)
            }
        }
    }

    /// The cgroup's directory.
    fn cgroup(&self) -> Option<PathBuf> {
        match &self.kind {
            Kind::Cgroup(dir) => Some(dir.clone()),
            Kind::Systemd(name) => systemd_cgroup(name),
        }
    }

    /// If the kernel killed a process of the step for going over its
    /// memory, what to say about it. `parts` names each part, such as
    /// "service `dut`", to say which was killed.
    pub fn oom_message(&self, parts: &[String]) -> Option<String> {
        let cgroup = self.cgroup()?;
        (oom_kills(&cgroup)? > 0).then(|| {
            let held = self
                .memory
                .map_or("its memory".to_owned(), |m| amount(MEMORY, m));
            // The limit is the step's, but the kernel counts a kill in the
            // part whose process it killed too.
            let killed: Vec<&str> = self
                .part_names()
                .iter()
                .zip(parts)
                .filter(|(dir, _)| oom_kills(&cgroup.join(dir)).is_some_and(|k| k > 0))
                .map(|(_, name)| name.as_str())
                .collect();
            let which = match killed.is_empty() {
                true => String::new(),
                false => format!(" (its {})", killed.join(" and ")),
            };
            format!(
                "used more than the {held} {OOM_KILLED}{which}; give it more with the flow config's `resources`"
            )
        })
    }
}

/// How many processes in a cgroup, or its children, the kernel killed for
/// going over a memory limit.
fn oom_kills(cgroup: &Path) -> Option<u64> {
    let events = fs::read_to_string(cgroup.join("memory.events")).ok()?;
    events
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

/// The systemd slice of part `i` of the step whose slice is `step`: a `-`
/// makes it a child of the step's.
fn part_slice(step: &str, i: usize) -> String {
    let stem = step.strip_suffix(".slice").unwrap_or(step);
    format!("{stem}-p{i}.slice")
}

/// Make a child cgroup in `dir` for each of `parts`, with the controllers
/// to measure each. A cgroup that hands its controllers to children may not
/// have processes of its own, so with parts, all of a step's processes are
/// in them.
fn part_dirs(dir: &Path, parts: usize) -> Result<()> {
    if parts == 0 {
        return Ok(());
    }
    let enable = CONTROLLERS.map(|c| format!("+{c}")).join(" ");
    fs::write(dir.join("cgroup.subtree_control"), &enable)
        .with_context(|| format!("enabling controllers in {}", dir.display()))?;
    for i in 0..parts {
        let part = dir.join(format!("p{i}"));
        fs::create_dir(&part).with_context(|| format!("making cgroup {}", part.display()))?;
    }
    Ok(())
}

/// What the message of a step the kernel killed for its memory says, after
/// the memory it held.
pub const OOM_KILLED: &str = "of memory it holds, and was killed";

/// The name of a slice for a step, made with the limits if there are any.
fn systemd_slice(n: usize, limits: Option<(Option<u64>, u64)>) -> Result<String> {
    // No `-` in the name: systemd reads it as a parent slice.
    let name = format!("doris_{}_{n}.slice", std::process::id());
    // Without limits there is nothing to make: `systemd-run --slice=` makes
    // the slice when the first scope starts in it, and systemd accounts for
    // its memory and CPU time by default.
    let Some((memory, threads)) = limits else {
        return Ok(name);
    };
    // With limits it is a transient unit, made over D-Bus, which leaves no
    // file behind. `systemctl set-property --runtime` would leave drop-ins
    // in `/run`, and removing them with `systemctl revert` reloads all of
    // systemd's configuration, which takes a fifth of a second.
    let mut props: Vec<String> = vec![
        "CPUQuotaPerSecUSec".into(),
        "t".into(),
        (threads * 1_000_000).to_string(),
    ];
    if let Some(bytes) = memory {
        // Swapping instead of being stopped would only hide it.
        for (prop, value) in [("MemoryMax", bytes), ("MemorySwapMax", 0)] {
            props.extend([prop.into(), "t".into(), value.to_string()]);
        }
    }
    let out = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &name,
            "fail",
        ])
        .arg((props.len() / 3).to_string())
        .args(&props)
        .arg("0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting `busctl`")?;
    if !out.status.success() {
        bail!(
            "making slice {name}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(name)
}

/// What goes between `systemd-run` and the program. `expands` is whether
/// this `systemd-run` expands environment variables in the command.
fn systemd_prefix(slice: &str, expands: bool) -> Vec<String> {
    let mut prefix: Vec<String> = ["--user", "--scope", "--quiet", "--collect"]
        .map(String::from)
        .to_vec();
    // From systemd 254, `systemd-run` expands `$VAR` and `${VAR}` in the
    // command, as `ExecStart=` does, before it runs it. The command's
    // arguments are the tool's, which may hold a `$` for the tool itself to
    // read: Verilator expands `$UVM_HOME/src/uvm_pkg.sv`, where systemd would
    // take all of it as a variable's name and drop the argument.
    if expands {
        prefix.push("--expand-environment=no".into());
    }
    prefix.push(format!("--slice={slice}"));
    prefix.push("--".into());
    prefix
}

/// The first systemd version whose `systemd-run` expands variables in the
/// command, and has `--expand-environment` to stop it.
const SYSTEMD_EXPANDS: u32 = 254;

/// Whether `systemd-run` expands environment variables in the command it
/// runs. An older one would reject `--expand-environment`. Asked once.
fn systemd_run_expands() -> bool {
    static EXPANDS: OnceLock<bool> = OnceLock::new();
    *EXPANDS.get_or_init(|| {
        Command::new("systemd-run")
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|o| systemd_version(&String::from_utf8_lossy(&o.stdout)))
            .is_some_and(|v| v >= SYSTEMD_EXPANDS)
    })
}

/// The version in what `systemd-run --version` prints, such as
/// `systemd 260 (260.5)`.
fn systemd_version(text: &str) -> Option<u32> {
    text.lines()
        .next()?
        .strip_prefix("systemd ")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Make a cgroup in `parent`, with the limits if there are any, and return
/// its directory.
fn own_dir(parent: &Path, n: usize, limits: Option<(Option<u64>, u64)>) -> Result<PathBuf> {
    let dir = parent.join(format!("doris_{}_{n}", std::process::id()));
    fs::create_dir(&dir).with_context(|| format!("making cgroup {}", dir.display()))?;
    let set = |file: &str, value: String| {
        fs::write(dir.join(file), &value)
            .with_context(|| format!("setting {} to {value}", dir.join(file).display()))
    };
    let set_limits = || -> Result<()> {
        let Some((memory, threads)) = limits else {
            return Ok(());
        };
        // A period of 100ms, and as much of it as there are threads.
        set("cpu.max", format!("{} 100000", threads * 100_000))?;
        if let Some(bytes) = memory {
            set("memory.max", bytes.to_string())?;
            // Swapping instead of being stopped would only hide it. There
            // is no such file with swap accounting off.
            if dir.join("memory.swap.max").exists() {
                set("memory.swap.max", "0".to_owned())?;
            }
        }
        Ok(())
    };
    if let Err(e) = set_limits() {
        let _ = fs::remove_dir(&dir);
        return Err(e);
    }
    Ok(dir)
}

impl Drop for Slice {
    fn drop(&mut self) {
        // The sampler reads the cgroup, so it stops first.
        drop(self.sampler.take());
        match &self.kind {
            Kind::Systemd(name) => {
                // Neither kind of slice leaves a file, so stopping it is all.
                let _ = Command::new("systemctl")
                    .args(["--user", "stop", name])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            Kind::Cgroup(dir) => remove_cgroup(dir),
        }
    }
}

/// Kill whatever is left in a cgroup doris made, and remove it.
fn remove_cgroup(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // A cgroup with no processes left, in it or its children, is
        // removed at once, its children first.
        remove_children(dir);
        if fs::remove_dir(dir).is_ok() || !dir.exists() {
            return;
        }
        if Instant::now() > deadline {
            eprintln!(
                "warning: cgroup {} still has processes; not removed",
                dir.display()
            );
            return;
        }
        // `cgroup.kill` is in Linux 5.14 and later; before that, each.
        if fs::write(dir.join("cgroup.kill"), "1").is_err() {
            let procs = fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
            for pid in procs.split_whitespace().filter_map(|p| p.parse().ok()) {
                // SAFETY: kill(2) only sends a signal.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Remove the child cgroups of `dir` that have no processes, deepest first.
/// A cgroup's own files are files, and its children are directories.
fn remove_children(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_children(&entry.path());
            let _ = fs::remove_dir(entry.path());
        }
    }
}

/// The cgroup directory of a systemd unit, once systemd has made it.
fn systemd_cgroup(unit: &str) -> Option<PathBuf> {
    let out = Command::new("systemctl")
        .args(["--user", "show", "--property=ControlGroup", "--value", unit])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let group = String::from_utf8(out.stdout).ok()?;
    let group = group.trim();
    (!group.is_empty()).then(|| PathBuf::from(format!("{CGROUP_FS}{group}")))
}

/// Whether steps are measured in cgroups of their own when nothing is
/// enforced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Measure {
    /// With systemd if a user manager answers, and not otherwise.
    #[default]
    Auto,
    Systemd,
    Cgroup,
    Off,
}

impl Measure {
    pub fn parse(value: &str) -> Result<Measure> {
        match value {
            "auto" => Ok(Measure::Auto),
            "systemd" => Ok(Measure::Systemd),
            "cgroup" => Ok(Measure::Cgroup),
            "off" => Ok(Measure::Off),
            _ => bail!("resources.measure: `{value}` is not `auto`, `systemd`, `cgroup` or `off`"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Measure::Auto => "auto",
            Measure::Systemd => "systemd",
            Measure::Cgroup => "cgroup",
            Measure::Off => "off",
        }
    }
}

/// How a run's steps get cgroups: with systemd, by doris, or not at all,
/// and whether the cgroups have limits. Enforcement has them, and
/// measures too; otherwise `measure` says how steps are measured.
pub fn cgroups(enforce: Enforce, measure: Measure) -> (Enforce, bool) {
    match (enforce, measure) {
        (Enforce::Off, Measure::Off) => (Enforce::Off, false),
        (Enforce::Off, Measure::Systemd) => (Enforce::Systemd, false),
        (Enforce::Off, Measure::Cgroup) => (Enforce::Cgroup, false),
        (Enforce::Off, Measure::Auto) => match systemd_answers() {
            true => (Enforce::Systemd, false),
            false => (Enforce::Off, false),
        },
        (enforce, _) => (enforce, true),
    }
}

/// Whether `systemd-run` is there and can start a scope in the user's
/// systemd manager. Asked once.
fn systemd_answers() -> bool {
    static ANSWERS: OnceLock<bool> = OnceLock::new();
    *ANSWERS.get_or_init(|| {
        let [program, args @ ..] = SYSTEMD_PROBE;
        crate::tools::which_in(Path::new(program), &[]).is_some()
            && Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    })
}

/// What a step used, as its cgroup accounted for it: every process the
/// step started, at once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measured {
    /// The most memory the step had at once, page cache included.
    pub memory_peak: Option<u64>,
    /// The CPU time of all its processes.
    pub cpu: Option<Duration>,
    /// How many CPUs it kept busy on average: its CPU time over its time.
    pub parallelism: Option<f64>,
    /// How many CPUs it kept busy in its busiest seconds: the 95th
    /// percentile of each second's. The same as the average for a step that
    /// took less than two seconds.
    pub parallelism_p95: Option<f64>,
    /// The most its working directory took on disk.
    pub disk_peak: u64,
    /// What each part of a step with parts used, in the order of its
    /// parts: its command, then each service.
    pub parts: Vec<PartMeasured>,
}

/// What one part of a step used: its command or a service, and what that
/// started.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartMeasured {
    pub memory_peak: Option<u64>,
    pub cpu: Option<Duration>,
    pub parallelism: Option<f64>,
    pub parallelism_p95: Option<f64>,
    /// Whether the kernel killed a process of it for going over the step's
    /// memory.
    pub killed_for_memory: bool,
}

/// How often a cgroup is read while its step runs.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// A thread that reads a step's cgroup, and measures its working
/// directory, while the step runs.
struct Sampler {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<Samples>>,
    started: Instant,
    workdir: PathBuf,
    /// Each part's cgroup, under the step's.
    parts: Vec<String>,
}

#[derive(Default)]
struct Samples {
    /// The cgroup, once it was found.
    cgroup: Option<PathBuf>,
    step: Readings,
    parts: Vec<Readings>,
    disk: u64,
}

/// What reading one cgroup every second has found.
#[derive(Default)]
struct Readings {
    /// The most `memory.current` was.
    memory: u64,
    /// The CPUs kept busy in each second.
    parallelism: Vec<f64>,
    /// When the CPU time was last read, and what it was.
    last: Option<(Instant, u64)>,
}

impl Readings {
    fn read(&mut self, cgroup: &Path) {
        if let Some(m) = read_number(&cgroup.join("memory.current")) {
            self.memory = self.memory.max(m);
        }
        if let Some(used) = cpu_usage(cgroup) {
            let now = Instant::now();
            if let Some((then, before)) = self.last {
                let secs = now.duration_since(then).as_secs_f64();
                if secs > 0.0 {
                    let busy = used.saturating_sub(before) as f64 / 1e6;
                    self.parallelism.push(busy / secs);
                }
            }
            self.last = Some((now, used));
        }
    }

    /// The readings put together with what `cgroup` says in the end, over
    /// `wall`: its peak memory, CPU time, and average and p95 parallelism.
    fn end(&self, cgroup: &Path, wall: Duration) -> PartMeasured {
        // `memory.peak` is in Linux 5.19 and later; before, the samples.
        let memory_peak =
            read_number(&cgroup.join("memory.peak")).or((self.memory > 0).then_some(self.memory));
        let cpu = cpu_usage(cgroup).map(Duration::from_micros);
        let parallelism = cpu.map(|c| c.as_secs_f64() / wall.as_secs_f64().max(1e-3));
        let parallelism_p95 = match self.parallelism.len() {
            0 | 1 => parallelism,
            _ => Some(percentile(&self.parallelism, 0.95)),
        };
        PartMeasured {
            memory_peak,
            cpu,
            parallelism,
            parallelism_p95,
            killed_for_memory: oom_kills(cgroup).is_some_and(|k| k > 0),
        }
    }
}

/// A cgroup's CPU time so far, in microseconds.
fn cpu_usage(cgroup: &Path) -> Option<u64> {
    let stat = fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    stat.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

fn read_number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl Sampler {
    fn start(slice: &Slice, workdir: &Path) -> Sampler {
        use std::sync::atomic::AtomicBool;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let known = match &slice.kind {
            Kind::Cgroup(dir) => Ok(dir.clone()),
            Kind::Systemd(name) => Err(name.clone()),
        };
        let parts = slice.part_names();
        let handle = {
            let (stop, workdir, parts) = (stop.clone(), workdir.to_owned(), parts.clone());
            std::thread::spawn(move || sample(known, &parts, &workdir, &stop))
        };
        Sampler {
            stop,
            handle: Some(handle),
            started: Instant::now(),
            workdir: workdir.to_owned(),
            parts,
        }
    }

    /// Stop sampling, and put the samples together with what the cgroup,
    /// `cgroup` if it is known by now, says in the end.
    fn finish(mut self, cgroup: Option<&Path>) -> Option<Measured> {
        let samples = self.stop_thread()?;
        let wall = self.started.elapsed();
        let cgroup = cgroup.map(Path::to_owned).or(samples.cgroup);
        let disk_peak = samples.disk.max(disk_used(&self.workdir));
        let Some(cgroup) = cgroup else {
            return Some(Measured {
                disk_peak,
                ..Measured::default()
            });
        };
        let step = samples.step.end(&cgroup, wall);
        let none = Readings::default();
        let parts = self
            .parts
            .iter()
            .enumerate()
            .map(|(i, dir)| {
                samples
                    .parts
                    .get(i)
                    .unwrap_or(&none)
                    .end(&cgroup.join(dir), wall)
            })
            .collect();
        Some(Measured {
            memory_peak: step.memory_peak,
            cpu: step.cpu,
            parallelism: step.parallelism,
            parallelism_p95: step.parallelism_p95,
            disk_peak,
            parts,
        })
    }

    fn stop_thread(&mut self) -> Option<Samples> {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.take()?.join().ok()
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.stop_thread();
    }
}

/// Sample a cgroup, `known` or a systemd unit's, and its `parts`, every
/// second until `stop`, and the working directory as often as is cheap.
fn sample(
    known: Result<PathBuf, String>,
    parts: &[String],
    workdir: &Path,
    stop: &std::sync::atomic::AtomicBool,
) -> Samples {
    let mut s = Samples {
        parts: parts.iter().map(|_| Readings::default()).collect(),
        ..Samples::default()
    };
    let mut next_disk = Instant::now();
    loop {
        if s.cgroup.is_none() {
            s.cgroup = match &known {
                Ok(dir) => Some(dir.clone()),
                // Made when the first process is started in it.
                Err(unit) => systemd_cgroup(unit).filter(|d| d.is_dir()),
            };
        }
        if let Some(cgroup) = &s.cgroup {
            s.step.read(cgroup);
            for (dir, readings) in parts.iter().zip(&mut s.parts) {
                readings.read(&cgroup.join(dir));
            }
        }
        if Instant::now() >= next_disk {
            let t = Instant::now();
            s.disk = s.disk.max(disk_used(workdir));
            next_disk = Instant::now() + QUOTA_EVERY.max(t.elapsed() * 20);
        }
        let until = Instant::now() + SAMPLE_EVERY;
        while Instant::now() < until {
            if stop.load(Ordering::SeqCst) {
                return s;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The value `p` of the way up `values`, `p` from 0 to 1.
fn percentile(values: &[f64], p: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

/// The CPUs this process may run on, by number, lowest first.
pub fn allowed_cpus() -> Vec<usize> {
    // SAFETY: `sched_getaffinity` writes only the set it is given, of the
    // size it is told.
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

/// Start `cmd`'s process on `cpus` only, and those it starts, unless they
/// set their own. Nothing if `cpus` is empty.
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

/// CPUs as `0-3,6`, as `taskset` and systemd's `AllowedCPUs` write them.
pub fn cpu_list(cpus: &[usize]) -> String {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &cpu in cpus {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == cpu => *end = cpu,
            _ => ranges.push((cpu, cpu)),
        }
    }
    ranges
        .iter()
        .map(|&(a, b)| match a == b {
            true => a.to_string(),
            false => format!("{a}-{b}"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// What a step writes to its working directory, held to the disk it holds
/// from the `disk` pool. The directory is measured while the step runs, no
/// more often than measuring it is cheap, and once more when it ends.
pub struct Quota {
    dir: PathBuf,
    bytes: u64,
    /// When it is next measured while the step runs.
    next: Mutex<Instant>,
}

/// The least time between two measurements.
const QUOTA_EVERY: Duration = Duration::from_secs(2);

impl Quota {
    /// The quota of a step that holds `holds` and works in `dir`, if it
    /// holds any disk.
    pub fn of(dir: &Path, holds: &BTreeMap<String, u64>) -> Option<Quota> {
        let bytes = holds.get(DISK).copied().filter(|&b| b > 0)?;
        Some(Quota {
            dir: dir.to_owned(),
            bytes,
            next: Mutex::new(Instant::now()),
        })
    }

    /// What to say if the step has written more than it holds, measured
    /// only if it is time to.
    pub fn check(&self) -> Option<String> {
        {
            let next = self.next.lock().expect("quota lock");
            if Instant::now() < *next {
                return None;
            }
        }
        let t = Instant::now();
        let message = self.check_now();
        // A directory that takes long to measure is measured less often,
        // so measuring it takes no more than a twentieth of the time.
        let every = QUOTA_EVERY.max(t.elapsed() * 20);
        *self.next.lock().expect("quota lock") = Instant::now() + every;
        message
    }

    /// What to say if the step has written more than it holds.
    pub fn check_now(&self) -> Option<String> {
        let used = disk_used(&self.dir);
        (used > self.bytes).then(|| {
            format!(
                "wrote {} to {}, more than the {} of disk it holds; give it more with the flow config's `resources`",
                amount(DISK, used),
                self.dir.display(),
                amount(DISK, self.bytes)
            )
        })
    }
}

/// The disk space the files under `dir` take, without following symbolic
/// links. A file with more than one link is counted once for each.
pub fn disk_used(dir: &Path) -> u64 {
    let mut total = 0;
    let mut dirs = vec![dir.to_owned()];
    while let Some(d) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            // A file removed meanwhile is no matter.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            total += meta.blocks() * 512;
            if meta.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_systemd_version_is_read_from_systemd_run() {
        let text = "systemd 260 (260.5)\n+PAM +AUDIT -SELINUX\n";
        assert_eq!(systemd_version(text), Some(260));
        assert_eq!(
            systemd_version("systemd 249 (249.11-0ubuntu3)\n"),
            Some(249)
        );
        assert_eq!(systemd_version("systemd-run: unknown option\n"), None);
        assert_eq!(systemd_version(""), None);
    }

    #[test]
    fn a_slice_is_named_without_dashes_and_wraps_commands_in_a_scope() {
        let slice = Slice {
            kind: Kind::Systemd("doris_1_2.slice".into()),
            memory: None,
            parts: 0,
            sampler: None,
        };
        let cmd = slice.command(Path::new("make"), Some(0)).unwrap();
        assert_eq!(cmd.get_program(), "systemd-run");
        let mut expected = systemd_prefix("doris_1_2.slice", systemd_run_expands());
        expected.push("make".into());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, expected);
        assert_eq!(
            systemd_prefix("doris_1_2.slice", false),
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--slice=doris_1_2.slice",
                "--",
            ]
        );
        // A systemd-run that expands variables in the command is told not
        // to: the arguments are the program's.
        assert_eq!(
            systemd_prefix("doris_1_2.slice", true),
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--expand-environment=no",
                "--slice=doris_1_2.slice",
                "--",
            ]
        );
        std::mem::forget(slice);
        assert_eq!(Enforce::parse("systemd").unwrap(), Enforce::Systemd);
        assert_eq!(Enforce::parse("cgroup").unwrap(), Enforce::Cgroup);
        assert!(Enforce::parse("cgroups").is_err());
        assert_eq!(Enforce::Off.prechecks(None), []);
        assert_eq!(
            Enforce::Cgroup.prechecks(Some(Path::new("/x"))),
            [Precheck::Cgroup(Some("/x".into()))]
        );
    }

    #[test]
    fn a_directory_that_is_not_a_cgroup_fails_the_check() {
        let e = check_cgroup(Some(Path::new("/tmp"))).unwrap_err();
        assert!(
            e.to_string().contains("is not a cgroup v2 directory"),
            "{e}"
        );
    }

    #[test]
    fn cpus_are_listed_as_ranges() {
        assert_eq!(cpu_list(&[0, 1, 2, 3, 6, 8, 9]), "0-3,6,8-9");
        assert_eq!(cpu_list(&[5]), "5");
        assert_eq!(cpu_list(&[]), "");
        assert!(!allowed_cpus().is_empty());
    }

    #[test]
    fn only_a_cgroup_without_a_type_is_the_real_root() {
        let dir = std::env::temp_dir().join(format!("doris-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(is_real_root(&dir));
        // A cgroup namespace's root, as a container's /sys/fs/cgroup is.
        fs::write(dir.join("cgroup.type"), "domain\n").unwrap();
        assert!(!is_real_root(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_quota_counts_what_is_written_below_the_directory() {
        let dir = std::env::temp_dir().join(format!("doris-quota-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/big"), vec![1u8; 1 << 20]).unwrap();
        // A link to something big outside is not counted.
        std::os::unix::fs::symlink("/usr", dir.join("usr")).unwrap();
        let used = disk_used(&dir);
        assert!((1 << 20..4 << 20).contains(&used), "{used}");
        let holds = |b: u64| BTreeMap::from([(DISK.to_owned(), b)]);
        assert!(Quota::of(&dir, &BTreeMap::new()).is_none());
        assert!(Quota::of(&dir, &holds(8 << 20)).unwrap().check().is_none());
        let small = Quota::of(&dir, &holds(64 << 10)).unwrap();
        let m = small.check().unwrap();
        assert!(m.starts_with("wrote 1.0M to "), "{m}");
        assert!(m.contains("more than the 64.0K of disk it holds"), "{m}");
        // Not measured again so soon, but at the end it is.
        assert!(small.check().is_none());
        assert!(small.check_now().is_some());
        fs::remove_dir_all(dir).unwrap();
    }
}
