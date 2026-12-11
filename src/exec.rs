// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Local executor: schedules the step graphs of a run's jobs together, within
//! a step limit and the resource pools, runs each step's services and command
//! as process trees (see [`crate::sys::Proc`]), and measures what each step
//! took.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::cache::{Cache, OutputHash, Upstream};
use crate::clean::{self, Clean, Kind};
use crate::control::{Change, Control};
use crate::enforce::{Enforce, Measure, Measured, PartMeasured, Quota, Slice};
use crate::settings::{LicenceWait, Licences};
use crate::status::Phase;
use crate::step::{
    Action, Arg, HostEnv, Invocation, Judging, Outcome, Parse, Pattern, Precheck, Progress, Ready,
    STOP_TIMEOUT, Service, Stage, Step, StopRule,
};
use crate::sys::{Proc, is_listening};
use crate::tools::ToolEnv;
use crate::tree;
use crate::ui::Ui;

const POLL: Duration = Duration::from_millis(100);

/// Set by the SIGINT handler.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// Whether a step that was to be measured in a cgroup could not be, which
/// is said once.
static UNMEASURED: AtomicBool = AtomicBool::new(false);

fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub struct StepReport {
    pub name: String,
    pub outcome: Outcome,
    pub elapsed: Duration,
    /// The step's cache key. `None` if it is never cached, or didn't get as
    /// far as having one.
    pub key: Option<String>,
    /// Whether the outcome came from the cache, without running the step.
    pub cached: bool,
    /// When the step ran and what it used. `None` if it was skipped.
    pub timing: Option<Timing>,
    /// How each child of a cache unit ended, if the unit ran.
    pub children: Vec<ChildReport>,
}

/// What a step's processes used, as the kernel accounts for it when each is
/// waited for: the command, the services, and whatever they started and
/// waited for themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// User and system CPU time, summed over the processes.
    pub cpu: Duration,
    /// The most memory any one process had resident, in bytes.
    pub max_rss: u64,
}

impl From<crate::sys::ProcUsage> for Usage {
    fn from(u: crate::sys::ProcUsage) -> Usage {
        Usage {
            cpu: u.cpu,
            max_rss: u.max_rss,
        }
    }
}

impl Usage {
    fn add(&mut self, other: Usage) {
        self.cpu += other.cpu;
        self.max_rss = self.max_rss.max(other.max_rss);
    }
}

/// When a step ran, measured from the start of the run, and what it used.
#[derive(Clone, Debug)]
pub struct Timing {
    /// When it started: for a step that waited for a resource pool, when it
    /// got what it needed.
    pub started: Duration,
    pub ended: Duration,
    /// How long it was ready to go but held back, by the step limit or by a
    /// resource pool.
    pub waited: Duration,
    /// How long it took to work out its key and look for that in the
    /// cache: probing its tools and hashing its inputs. Part of its time,
    /// before `started`. For a step taken from the cache, nearly all of it.
    pub looking: Duration,
    /// `None` for a step that started no process: one taken from the cache,
    /// or run in-process.
    pub usage: Option<Usage>,
    /// What its cgroup accounted for: every process at once. `None` if it
    /// had no cgroup.
    pub measured: Option<Measured>,
    /// What it held from each resource pool. Empty if it was taken from the
    /// cache, which needs none of them.
    pub resources: BTreeMap<String, u64>,
    /// The parts of a step that runs a command: the command, then each
    /// service. Empty for any other step.
    pub parts: Vec<Part>,
    /// How many times its tool got no licence, the last time included
    /// when it was not started again.
    pub licence_waits: u32,
    /// The time that took: its runs that got no licence, and the waits
    /// before each next one. Not part of `waited`, nor of its own time.
    pub licence_waited: Duration,
}

/// One part of a step, as resources are given and measured: its command
/// or one of its services.
#[derive(Clone, Debug)]
pub struct Part {
    /// The service's name. `None` for the command.
    pub service: Option<String>,
    /// The tool it runs, if it runs one.
    pub tool: Option<String>,
    /// What it holds: its threads, and each pool its invocation names.
    pub held: BTreeMap<String, u64>,
    /// What its own cgroup accounted for, if it had one: only a step with
    /// services has a cgroup for each part.
    pub measured: Option<PartMeasured>,
}

/// The parts of `step`, as [`Timing::parts`] has them, where a step may
/// have `all_threads`, and with what each used if `measured` says.
fn parts(step: &Step, all_threads: u64, measured: Option<&Measured>) -> Vec<Part> {
    step.parts()
        .iter()
        .enumerate()
        .map(|(i, (svc, inv))| {
            let mut held: BTreeMap<String, u64> = inv.resources.iter().cloned().collect();
            held.insert(crate::step::THREADS.to_owned(), inv.granted(all_threads));
            Part {
                service: svc.map(str::to_owned),
                tool: inv.tool_name().map(str::to_owned),
                held,
                measured: measured.and_then(|m| m.parts.get(i)).cloned(),
            }
        })
        .collect()
}

/// What a run may use at once.
#[derive(Clone, Debug)]
pub struct Limits {
    /// The most steps running at once, over every job.
    pub steps: usize,
    /// The size of each resource pool that has one. A pool with no size is
    /// not limited.
    pub pools: BTreeMap<String, u64>,
    /// Where the `disk` pool is, if it has no size of its own: its size is
    /// then the space free there, looked at whenever a step asks.
    pub disk: Option<PathBuf>,
    /// Which steps' working directories are cleaned when they end.
    pub clean: Clean,
    /// Whether what a step holds is enforced, or only reserved.
    pub enforce: Enforce,
    /// The cgroup that `Enforce::Cgroup` makes a cgroup per step in, if
    /// not doris's own.
    pub cgroup: Option<PathBuf>,
    /// Whether each step is pinned to as many CPUs as it holds threads.
    pub pin: bool,
    /// How steps are measured when nothing is enforced.
    pub measure: Measure,
    /// How a step that gets no licence waits for one.
    pub licences: Licences,
}

pub use crate::sys::{free_space, total_memory};

/// The machine's CPU threads, as many as this process may use.
pub fn cpus() -> usize {
    thread::available_parallelism().map_or(1, |n| n.get())
}

impl Limits {
    #[cfg(test)]
    pub fn steps(steps: usize) -> Limits {
        Limits {
            steps,
            pools: BTreeMap::new(),
            disk: None,
            clean: Clean::NOTHING,
            enforce: Enforce::Off,
            cgroup: None,
            pin: false,
            measure: Measure::Off,
            licences: Licences::default(),
        }
    }

    /// As many threads as one step can have: the `threads` pool, or the
    /// machine's if the pool is not limited.
    pub fn threads(&self) -> u64 {
        let pool = self.pools.get(crate::step::THREADS).copied();
        pool.unwrap_or(cpus() as u64).max(1)
    }

    /// What `s` holds from each pool while it runs. A cache unit holds
    /// enough for its children that can run at once, but no more of a
    /// pool than the pool has, and no less than its hungriest child needs:
    /// with less room, its children take turns.
    pub fn needs(&self, s: &Step) -> BTreeMap<String, u64> {
        let mut needs = s.resources(self.threads());
        if let Action::Unit(children) = &s.action {
            for (pool, n) in needs.iter_mut() {
                if let Some(size) = self.size(pool) {
                    let most = children
                        .iter()
                        .map(|c| self.needs(c).get(pool).copied().unwrap_or(0))
                        .max()
                        .unwrap_or(0);
                    *n = (*n).min(size.max(most));
                }
            }
        }
        needs
    }

    /// The smallest size of each pool `s` holds some of that `s` can run
    /// with. What a cache unit holds, and the threads of a step that takes
    /// every thread, shrink with the pool, so this can be less than what
    /// `s` needs now.
    pub fn fits(&self, s: &Step) -> BTreeMap<String, u64> {
        let now = self.needs(s);
        let mut fits = BTreeMap::new();
        for (pool, &need) in &now {
            let at = |size: u64| {
                let mut limits = self.clone();
                limits.pools.insert(pool.clone(), size);
                limits.needs(s).get(pool).copied().unwrap_or(0)
            };
            // What it needs grows with the pool, up to what it needs now,
            // which the pool has: the first size it fits in is found by
            // giving it what it asks for until it asks for no more.
            let mut size = at(1);
            let mut fit = None;
            for _ in 0..64 {
                let asked = at(size.max(1));
                if asked <= size.max(1) {
                    fit = Some(size);
                    break;
                }
                size = asked;
            }
            fits.insert(pool.clone(), fit.unwrap_or(need));
        }
        fits
    }

    /// The size of a pool now, if it is limited.
    pub fn size(&self, pool: &str) -> Option<u64> {
        match (self.pools.get(pool), &self.disk) {
            (Some(&size), _) => Some(size),
            (None, Some(dir)) if pool == crate::step::DISK => free_space(dir),
            _ => None,
        }
    }

    /// The first pool that can't give `needs` on top of what is `in_use`:
    /// its name, what is needed and its size.
    fn short_of<'a>(
        &self,
        needs: &'a BTreeMap<String, u64>,
        in_use: &BTreeMap<String, u64>,
    ) -> Option<(&'a str, u64, u64)> {
        needs.iter().find_map(|(pool, &n)| {
            let size = self.size(pool)?;
            let used = in_use.get(pool).copied().unwrap_or(0);
            (used.saturating_add(n) > size).then_some((pool.as_str(), n, size))
        })
    }

    /// What a step needs more of than a pool has: `needs 2 of ..., which
    /// has 1`.
    fn too_much((pool, n, size): (&str, u64, u64)) -> String {
        use crate::step::amount;
        format!(
            "needs {} of resource pool `{pool}`, which has {}",
            amount(pool, n),
            amount(pool, size)
        )
    }

    /// Check that every step can run at all: none needs more of a pool than
    /// the pool holds. Every step that does is named.
    pub fn check<'a>(&self, jobs: impl IntoIterator<Item = (&'a str, &'a [Step])>) -> Result<()> {
        let none = BTreeMap::new();
        let mut errors = Vec::new();
        // Pinned, every thread a step holds is a CPU of its own.
        if self.pin {
            let cpus = crate::sys::allowed_cpus().len() as u64;
            match self.pools.get(crate::step::THREADS) {
                Some(&n) if n <= cpus => {}
                Some(&n) => errors.push(format!(
                    "resources.pin: the `threads` pool has {n}, more than the {cpus} CPUs doris may run on"
                )),
                None => errors.push(
                    "resources.pin: the `threads` pool is unlimited, so there are not CPUs enough to pin each thread to"
                        .to_owned(),
                ),
            }
        }
        for (job, steps) in jobs {
            for s in steps {
                let needs = self.needs(s);
                if let Some(short) = self.short_of(&needs, &none) {
                    errors.push(format!(
                        "{job}: step `{}` {}",
                        s.name,
                        Limits::too_much(short)
                    ));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("{}", errors.join("\n")))
        }
    }
}

/// How a run used one resource pool.
#[derive(Clone, Debug)]
pub struct PoolUse {
    pub name: String,
    /// `None` if the pool was not limited.
    pub size: Option<u64>,
    /// The most that was held at once.
    pub peak: u64,
    /// How many steps held some of it.
    pub steps: usize,
    /// How long steps were held back by it, summed over the steps.
    pub waited: Duration,
}

/// What the scheduler measured of a whole run.
#[derive(Clone, Debug)]
pub struct RunMetrics {
    pub wall: Duration,
    /// The step limit, and the most steps that ran at once.
    pub max_steps: usize,
    pub peak_steps: usize,
    /// How long steps were held back by the step limit, summed over the
    /// steps.
    pub waited: Duration,
    /// Every pool a step that ran held some of, by name.
    pub pools: Vec<PoolUse>,
}

/// The steps of one job, and the job's ID to print with them.
pub struct JobSteps<'a> {
    pub label: &'a str,
    pub steps: &'a [Step],
}

pub struct Run {
    /// Each job's steps, in the order given.
    pub jobs: Vec<Vec<StepReport>>,
    pub metrics: RunMetrics,
}

/// Check that step names are unique, every dependency exists and the graph has
/// no cycles.
pub fn validate(steps: &[Step]) -> Result<()> {
    let mut names = HashSet::new();
    for s in steps {
        if !names.insert(s.name.as_str()) {
            bail!("two steps are named `{}`", s.name);
        }
    }
    for s in steps {
        for d in &s.deps {
            if !names.contains(d.as_str()) {
                bail!("step `{}` depends on unknown step `{d}`", s.name);
            }
        }
        let declared: HashSet<_> = s
            .services
            .iter()
            .flat_map(|svc| svc.ports.iter().map(String::as_str))
            .collect();
        for inv in s.invocations() {
            for p in inv.ports() {
                if !declared.contains(p) {
                    bail!(
                        "step `{}` uses port `{p}`, which no service declares",
                        s.name
                    );
                }
            }
        }
    }
    for s in steps {
        // A reference to an artefact is to an output its step declares.
        for a in &s.reads {
            let declares =
                |o: &Step| o.name == a.step && o.outputs.iter().any(|x| x.name == a.name);
            if !steps.iter().any(declares) {
                bail!(
                    "step `{}` reads `{}.{}`, which is no output of a step",
                    s.name,
                    a.step,
                    a.name
                );
            }
        }
        for svc in &s.services {
            if let Ready::Log(regex) = &svc.ready {
                Pattern::regex("log", regex)
                    .compile()
                    .with_context(|| format!("step `{}`: service `{}`", s.name, svc.name))?;
            }
        }
        for p in s.pass_patterns.iter().chain(&s.fail_patterns) {
            p.compile().with_context(|| format!("step `{}`", s.name))?;
            if s.pattern_source(&p.output).is_none() {
                bail!(
                    "step `{}` has a pattern for `{}`, which is not one of its outputs, `stdout` or `stderr`",
                    s.name,
                    p.output
                );
            }
        }
    }
    for s in steps {
        let Action::Unit(children) = &s.action else {
            continue;
        };
        let bad = |what: &str| anyhow!("cache unit `{}`: {what}", s.name);
        if children.is_empty() {
            return Err(bad("it has no children"));
        }
        if !s.services.is_empty() {
            return Err(bad("a unit has no services of its own; its children do"));
        }
        for p in s.pass_patterns.iter().chain(&s.fail_patterns) {
            if !s.outputs.iter().any(|o| o.name == p.output) {
                return Err(bad(&format!(
                    "a unit's patterns are for what it exports, and `{}` is not",
                    p.output
                )));
            }
        }
        for child in children {
            let wrong = if !child.dir.starts_with(&s.dir) {
                Some("has a directory that is not in the unit's")
            } else if child.dir == s.dir && matches!(child.action, Action::Unit(_)) {
                Some("is a cache unit in the unit's own directory; it needs one of its own")
            } else if child.judge.is_some()
                || child.fail_on_exit.is_some()
                || !child.fail_patterns.is_empty()
            {
                Some("has a verdict of its own; only the unit has one")
            } else if child.volatile || child.run_after_fail {
                Some("is volatile or runs after a failure, which only a unit can")
            } else {
                None
            };
            if let Some(wrong) = wrong {
                return Err(bad(&format!("child `{}` {wrong}", child.name)));
            }
        }
        validate(children).with_context(|| format!("cache unit `{}`", s.name))?;
    }
    // Kahn's algorithm.
    let mut done: HashSet<&str> = HashSet::new();
    while done.len() < steps.len() {
        let ready: Vec<&str> = steps
            .iter()
            .filter(|s| !done.contains(s.name.as_str()))
            .filter(|s| s.deps.iter().all(|d| done.contains(d.as_str())))
            .map(|s| s.name.as_str())
            .collect();
        if ready.is_empty() {
            bail!("the step graph has a cycle");
        }
        done.extend(ready);
    }
    undeclared_paths(steps)
}

/// The steps `step` runs after, directly or not.
fn upstream_of<'a>(steps: &'a [Step], step: &'a Step) -> HashSet<&'a str> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut todo: Vec<&str> = step.deps.iter().map(String::as_str).collect();
    while let Some(name) = todo.pop() {
        if seen.insert(name) {
            if let Some(s) = steps.iter().find(|s| s.name == name) {
                todo.extend(s.deps.iter().map(String::as_str));
            }
        }
    }
    seen
}

/// Whether `text` names `dir` or something in it.
fn names_dir(text: &str, dir: &str) -> bool {
    text.match_indices(dir).any(|(i, _)| {
        let after = &text[i + dir.len()..];
        after.is_empty() || after.starts_with('/')
    })
}

/// An error if a step's command names a path in the directory of a step it
/// does not run after: the step it reads from must be a dependency, or it
/// could run before what it reads is written, and its cache key would not
/// hold it.
fn undeclared_paths(steps: &[Step]) -> Result<()> {
    for s in steps {
        let upstream = upstream_of(steps, s);
        let mut texts: Vec<String> = Vec::new();
        for inv in s.leaves().into_iter().flat_map(Step::invocations) {
            texts.push(inv.program.display().to_string());
            texts.extend(inv.cwd.iter().map(|d| d.display().to_string()));
            let args = inv.args.iter().chain(inv.env.iter().map(|(_, v)| v));
            texts.extend(args.filter_map(|a| match a {
                Arg::Lit(text) => Some(text.to_string_lossy().into_owned()),
                Arg::Port(_) | Arg::Threads(_) => None,
            }));
        }
        for other in steps {
            let dir = other.dir.display().to_string();
            // A step may name its own directory, and one its directory is
            // in.
            if other.name == s.name
                || upstream.contains(other.name.as_str())
                || s.dir.starts_with(&other.dir)
            {
                continue;
            }
            if let Some(text) = texts.iter().find(|t| names_dir(t, &dir)) {
                bail!(
                    "step `{}` names `{text}`, in the directory of step `{}`, which it does not run after: read the artefact, so that it does",
                    s.name,
                    other.name
                );
            }
        }
    }
    Ok(())
}

/// Keep only `until` and the steps it depends on, directly or not. A
/// composite step's name stands for all of its children, and a child is
/// named `PARENT/CHILD`.
pub fn prune_until(steps: Vec<Step>, until: &str) -> Result<Vec<Step>> {
    let by_name: HashMap<&str, &Step> = steps.iter().map(|s| (s.name.as_str(), s)).collect();
    let named = crate::group::named(&steps, until);
    if named.is_empty() {
        let names: Vec<_> = steps.iter().map(|s| s.name.as_str()).collect();
        bail!("no step named `{until}`; steps are: {}", names.join(", "));
    }
    let mut keep: HashSet<String> = HashSet::new();
    let mut todo: Vec<String> = named.iter().map(|s| s.name.clone()).collect();
    while let Some(n) = todo.pop() {
        if keep.insert(n.clone()) {
            todo.extend(by_name[n.as_str()].deps.iter().cloned());
        }
    }
    Ok(steps
        .into_iter()
        .filter(|s| keep.contains(&s.name))
        .collect())
}

/// Find a program the way `execvp` would.
#[cfg(all(test, unix))]
pub fn which(program: &Path) -> Option<PathBuf> {
    crate::tools::which_in(program, &[])
}

use crate::tools::is_executable;

/// A precheck of a run: a condition its steps need, and whether it holds.
pub struct Requirement {
    pub check: Precheck,
    /// How it is met, such as where a program is, or why it is not.
    pub met: Result<String, String>,
    /// The steps that need it, by job ID.
    pub needed_by: Vec<(String, Vec<String>)>,
}

impl Requirement {
    /// The steps that need it: `job: a, b; job2: c`.
    pub fn needed_by(&self) -> String {
        let parts: Vec<String> = self
            .needed_by
            .iter()
            .map(|(job, steps)| format!("{job}: {}", steps.join(", ")))
            .collect();
        parts.join("; ")
    }
}

/// The numbers of the first version in `text`: `[5, 30]` for `Verilator
/// 5.030 2024`.
fn version_numbers(text: &str) -> Option<Vec<u64>> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let version: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    version
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok())
        .collect()
}

/// Whether one precheck of `step` holds, and how. A program is looked for
/// on `PATH` with `dirs` in front: the directories settings give the tools
/// of the invocation that runs it.
fn precheck(
    check: &Precheck,
    step: &Step,
    env: &ToolEnv,
    dirs: &[PathBuf],
) -> Result<String, String> {
    match check {
        Precheck::Program(program) => crate::tools::which_in(program, dirs)
            .map(|path| path.display().to_string())
            .ok_or_else(|| match dirs.is_empty() {
                true => "not on PATH".to_owned(),
                false => "not on PATH, nor in the tool's directory from settings".to_owned(),
            }),
        Precheck::Version { tool, at_least } => {
            let found = step
                .invocations()
                .flat_map(|inv| &inv.tools)
                .find(|t| t.0.name() == tool)
                .ok_or_else(|| format!("the step uses no tool named `{tool}`"))?;
            let version = found
                .0
                .probe(&env.for_tool(tool))
                .map_err(|e| format!("{e:#}"))?
                .0;
            let first_line = version.lines().next().unwrap_or_default().to_owned();
            match (version_numbers(&version), version_numbers(at_least)) {
                (Some(has), Some(wants)) if has >= wants => Ok(first_line),
                (Some(_), Some(_)) => Err(format!("it is {first_line}")),
                _ => Err(format!("no version to compare in `{first_line}`")),
            }
        }
        Precheck::Env(var) => match env.var(var) {
            Some(_) => Ok("set".to_owned()),
            None => Err("not set".to_owned()),
        },
        Precheck::File(path) => match fs::symlink_metadata(path) {
            Ok(_) => Ok("there".to_owned()),
            Err(_) => Err("no such file or directory".to_owned()),
        },
        Precheck::Command(command) => {
            let command: Vec<&str> = command.iter().map(String::as_str).collect();
            env.output(&command)
                .map(|_| "exits with code 0".to_owned())
                .map_err(|e| format!("{e:#}"))
        }
        Precheck::Cgroup(dir) => crate::enforce::check_cgroup(dir.as_deref())
            .map(|dir| dir.display().to_string())
            .map_err(|e| format!("{e:#}")),
    }
}

/// What a set of jobs needs of the machine, checked before any step starts:
/// every program an invocation runs by name or declares as needed, and
/// every precheck a step, its command or a service declares. In first-use
/// order, each once, with the steps that need it.
///
/// Programs given as paths are usually built by an upstream step, so they
/// are only checked when they are started.
pub fn requirements<'a>(
    jobs: impl IntoIterator<Item = (&'a str, &'a [Step])>,
    limits: &Limits,
    env: &ToolEnv,
) -> Vec<Requirement> {
    let mut reqs: Vec<Requirement> = Vec::new();
    for (job, steps) in jobs {
        for s in steps.iter().flat_map(Step::leaves) {
            // Each check, with the directories its programs are looked
            // for in first.
            let mut checks: Vec<(Precheck, Vec<PathBuf>)> = Vec::new();
            for inv in s.invocations() {
                let dirs = inv.tool_dirs();
                let programs = std::iter::once(&inv.program).chain(&inv.needs);
                checks.extend(
                    programs
                        .filter(|p| p.components().count() == 1)
                        .map(|p| (Precheck::Program(p.clone()), dirs.clone())),
                );
                checks.extend(inv.prechecks.iter().map(|c| (c.clone(), dirs.clone())));
            }
            checks.extend(s.prechecks.iter().map(|c| (c.clone(), Vec::new())));
            if !matches!(s.action, Action::InProcess(_)) {
                checks.extend(
                    limits
                        .enforce
                        .prechecks(limits.cgroup.as_deref())
                        .into_iter()
                        .map(|c| (c, Vec::new())),
                );
            }
            for (check, dirs) in checks {
                let i = match reqs.iter().position(|r| r.check == check) {
                    Some(i) => i,
                    None => {
                        reqs.push(Requirement {
                            met: precheck(&check, s, env, &dirs),
                            check,
                            needed_by: Vec::new(),
                        });
                        reqs.len() - 1
                    }
                };
                let users = &mut reqs[i].needed_by;
                if users.last().is_none_or(|(j, _)| j != job) {
                    users.push((job.to_owned(), Vec::new()));
                }
                let steps = &mut users.last_mut().expect("pushed above").1;
                if !steps.contains(&s.name) {
                    steps.push(s.name.clone());
                }
            }
        }
    }
    reqs
}

/// How a step finished, and what the cache knows about it.
#[derive(Clone)]
struct Done {
    outcome: Outcome,
    elapsed: Duration,
    key: Option<String>,
    cached: bool,
    /// The hashes of its outputs, if it passed and they are known. Steps
    /// downstream need them for their own keys.
    outputs: Option<Vec<OutputHash>>,
    /// What its processes used, if it started any.
    usage: Option<Usage>,
    /// What its cgroup accounted for, if it had one.
    measured: Option<Measured>,
    /// How each child of a cache unit ended.
    children: Vec<ChildReport>,
}

impl Done {
    fn uncached(outcome: Outcome) -> Done {
        Done {
            outcome,
            elapsed: Duration::ZERO,
            key: None,
            cached: false,
            outputs: None,
            usage: None,
            measured: None,
            children: Vec::new(),
        }
    }
}

enum State {
    Pending,
    /// On a thread: being looked up in the cache, or run.
    Running,
    /// Not in the cache, and waiting for what it holds from the resource
    /// pools while it runs.
    Parked(Parked),
    Done(Done),
}

/// A step that is to run, between being looked up and being run.
struct Parked {
    /// Its cache key, if it has one.
    key: Option<String>,
    upstream: Option<Vec<Dep>>,
}

/// What a step's thread found.
enum Found {
    Done(Done),
    Parked(Parked),
}

/// What the scheduler notes of a step as it goes.
#[derive(Default)]
struct Track {
    /// Since when it has been ready to go and held back.
    held_back: Option<Instant>,
    /// What held it back last, other than the step limit.
    held_by: Option<Held>,
    /// Whether its start has been printed.
    announced: bool,
    waited: Duration,
    /// When it last started, from the start of the run.
    started: Duration,
    ended: Duration,
    /// The time its threads took: looking it up, and running it.
    busy: Duration,
    /// The part of `busy` spent looking it up: working out its key, and
    /// looking for that in the cache.
    looking: Duration,
    /// Whether it holds what it needs from the pools.
    holds: bool,
    /// The CPUs it is pinned to while it runs, with `resources.pin`.
    cpus: Vec<usize>,
    /// How many times it got no licence, and when it first did.
    licence_tries: u32,
    licence_since: Option<Instant>,
    /// When it may be started again, after it got no licence.
    retry_at: Option<Instant>,
    /// The time it spent getting no licence: running without getting one,
    /// and waiting to try again.
    licence_waited: Duration,
}

/// What holds a step back when a thread is free for it.
enum Held {
    /// A resource pool with too little left.
    Pool(String),
    /// Another job running a step with the same cache key. When that ends,
    /// this one is looked up again and taken from the cache.
    Twin,
}

/// How a run's use of one pool adds up.
#[derive(Default)]
struct PoolCount {
    peak: u64,
    steps: usize,
    waited: Duration,
}

/// The outputs of each step `step` depends on, or `None` if any is unknown:
/// the dependency hasn't passed, or it is volatile or downstream of a
/// volatile step. Then `step` can't be cached either.
fn upstream_outputs<'a>(
    step: &'a Step,
    done: impl Fn(&str) -> Option<&'a [OutputHash]>,
) -> Option<Vec<Upstream<'a>>> {
    step.deps
        .iter()
        .map(|d| {
            Some(Upstream {
                step: d.as_str(),
                outputs: done(d)?,
            })
        })
        .collect()
}

/// A step that another depends on, once it has passed and is in the cache.
struct Dep {
    step: String,
    key: String,
    outputs: Vec<OutputHash>,
}

/// Whether a step would run or be taken from the cache.
pub enum CacheStatus {
    /// Its key is stored: it would not run.
    Hit(String),
    /// Its key is not stored: it would run.
    Miss(String),
    /// It is never cached.
    Volatile,
    /// Its key depends on the outputs of steps that have yet to run.
    Unknown,
    /// Its key can't be computed, for example because an input is missing.
    Error(String),
}

/// What the cache holds for each step, without running anything. A step's
/// key needs its upstream outputs, so only steps whose dependencies are all
/// hits can be looked up.
pub fn cache_status(steps: &[Step], cache: &Cache) -> Vec<CacheStatus> {
    let index: HashMap<&str, usize> = steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.as_str(), i))
        .collect();
    let mut status: Vec<Option<CacheStatus>> = steps.iter().map(|_| None).collect();
    let mut outputs: Vec<Option<Vec<OutputHash>>> = steps.iter().map(|_| None).collect();
    // Whether each step with outputs passed. A failed step has them too,
    // for a step that runs after a failure.
    let mut passed_steps: Vec<bool> = steps.iter().map(|_| false).collect();
    // The graph is validated, so each pass settles at least one step.
    while status.iter().any(Option::is_none) {
        for (i, step) in steps.iter().enumerate() {
            let settled = |d: &String| status[index[d.as_str()]].is_some();
            if status[i].is_some() || !step.deps.iter().all(settled) {
                continue;
            }
            let mut stored = None;
            let upstream = upstream_outputs(step, |d| {
                let d = index[d];
                outputs[d]
                    .as_deref()
                    .filter(|_| passed_steps[d] || step.run_after_fail)
            });
            let found = match upstream {
                _ if step.volatile => CacheStatus::Volatile,
                None => CacheStatus::Unknown,
                Some(up) => match cache.key(step, &up) {
                    Err(e) => CacheStatus::Error(format!("{e:#}")),
                    Ok(key) => match cache.usable(&key, &step.name) {
                        Some(entry) => {
                            passed_steps[i] = cache.outcome(&entry, step) == Outcome::Passed;
                            stored = Some(entry.outputs);
                            CacheStatus::Hit(key)
                        }
                        None => CacheStatus::Miss(key),
                    },
                },
            };
            status[i] = Some(found);
            outputs[i] = stored;
        }
    }
    status.into_iter().flatten().collect()
}

/// A step of one of a run's jobs, as the scheduler numbers them: every step
/// of every job, in one sequence.
struct Node<'a> {
    job: usize,
    step: &'a Step,
    /// The steps it runs after, by their numbers.
    deps: Vec<usize>,
    /// What it holds from each resource pool while it runs.
    needs: BTreeMap<String, u64>,
    /// As many threads as a step can have.
    all_threads: u64,
}

/// The steps `node` depends on, once they are done and cached, for its key.
/// Owned, so the step's thread doesn't borrow the state.
fn upstream_deps(node: &Node, state: &[State]) -> Option<Vec<Dep>> {
    node.deps
        .iter()
        .zip(&node.step.deps)
        .map(|(&d, name)| match &state[d] {
            State::Done(done) => Some(Dep {
                step: name.clone(),
                key: done.key.clone()?,
                outputs: done.outputs.clone()?,
            }),
            _ => None,
        })
        .collect()
}

/// What a step's thread is to do.
enum Work {
    /// Take the step from the cache, or find that it has to run.
    LookUp(Option<Vec<Dep>>),
    Run(Parked),
}

fn step_report(node: &Node, state: &State, track: &Track) -> StepReport {
    let done = match state {
        State::Done(d) => d.clone(),
        _ => Done::uncached(Outcome::Skipped),
    };
    let timing = (done.outcome != Outcome::Skipped).then(|| Timing {
        started: track.started,
        ended: track.ended,
        waited: track.waited,
        looking: track.looking,
        usage: done.usage,
        resources: match track.holds {
            true => node.needs.clone(),
            false => BTreeMap::new(),
        },
        parts: parts(node.step, node.all_threads, done.measured.as_ref()),
        measured: done.measured,
        licence_waits: track.licence_tries,
        licence_waited: track.licence_waited,
    });
    StepReport {
        name: node.step.name.clone(),
        outcome: done.outcome,
        elapsed: done.elapsed,
        key: done.key,
        cached: done.cached,
        timing,
        children: done.children,
    }
}

/// What a message calls each part of a step: its command, then each
/// service.
fn part_labels(step: &Step) -> Vec<String> {
    step.parts()
        .iter()
        .map(|(svc, _)| match svc {
            None => "command".to_owned(),
            Some(name) => format!("service `{name}`"),
        })
        .collect()
}

/// Report each job whose steps have all finished, once.
fn report_finished(
    jobs: &[JobSteps],
    nodes: &[Node],
    state: &[State],
    track: &[Track],
    reports: &mut [Option<Vec<StepReport>>],
    on_done: &mut dyn FnMut(usize, &[StepReport]),
) {
    let mut first = 0;
    for (j, job) in jobs.iter().enumerate() {
        let steps = first..first + job.steps.len();
        first = steps.end;
        let finished = |i: usize| matches!(state[i], State::Done(_));
        if reports[j].is_some() || !steps.clone().all(finished) {
            continue;
        }
        let done: Vec<StepReport> = steps
            .map(|i| step_report(&nodes[i], &state[i], &track[i]))
            .collect();
        on_done(j, &done);
        reports[j] = Some(done);
    }
}

/// Where a step is, as the status table and the control socket show it.
fn phase(state: &State, track: &Track) -> Phase {
    match state {
        State::Pending if track.held_back.is_some() => Phase::Waiting,
        State::Pending => Phase::Queued,
        State::Parked(_) => Phase::Waiting,
        State::Running => Phase::Running,
        State::Done(done) => match done.outcome {
            Outcome::Passed => Phase::Passed,
            Outcome::Failed(_) => Phase::Failed,
            Outcome::StepError(_) | Outcome::SetupError(_) | Outcome::NoLicence(_) => Phase::Error,
            Outcome::Skipped => Phase::Skipped,
        },
    }
}

/// What the scheduler sends itself: a step's thread, with what it found,
/// how long it took, and whether it was a look-up; or the control socket,
/// with a change to apply.
enum Msg {
    Ended(usize, Box<Found>, Duration, bool),
    Control,
}

/// A run as the control socket shows it, and what it has sent so far.
struct Steered<'c> {
    control: &'c Control,
    started: String,
    /// Bumped by each change applied.
    generation: u64,
    /// Each step's phase, as last sent.
    sent: Vec<Phase>,
    /// The smallest size of each pool each step can run with.
    fits: Vec<BTreeMap<String, u64>>,
    pin_cpus: Option<u64>,
    /// When the status was last published, and whether the run has moved
    /// on since.
    published: Option<Instant>,
    behind: bool,
}

/// The scheduler's state that the control socket reads, and that a change
/// of limits writes.
struct Sched<'s, 'a> {
    jobs: &'s [JobSteps<'a>],
    nodes: &'s mut [Node<'a>],
    state: &'s [State],
    track: &'s [Track],
    live: &'s mut Limits,
    max_steps: &'s mut usize,
    in_use: &'s BTreeMap<String, u64>,
}

impl Sched<'_, '_> {
    /// Every pool that has a size or that a step holds some of, with its
    /// size.
    fn pools(&self) -> BTreeMap<String, Option<u64>> {
        let mut names: BTreeSet<&str> = self.live.pools.keys().map(String::as_str).collect();
        for node in self.nodes.iter() {
            names.extend(node.needs.keys().map(String::as_str));
        }
        names
            .into_iter()
            .map(|p| (p.to_owned(), self.live.size(p)))
            .collect()
    }
}

impl<'c> Steered<'c> {
    fn new(control: &'c Control, limits: &Limits, nodes: &[Node]) -> Steered<'c> {
        Steered {
            control,
            started: crate::control::now(),
            generation: 0,
            sent: vec![Phase::Queued; nodes.len()],
            fits: nodes.iter().map(|n| limits.fits(n.step)).collect(),
            pin_cpus: limits.pin.then(|| crate::sys::allowed_cpus().len() as u64),
            published: None,
            behind: false,
        }
    }

    fn views<'v>(&'v self, s: &'v Sched) -> Vec<crate::control::View<'v>> {
        (0..s.nodes.len())
            .map(|i| crate::control::View {
                name: &s.nodes[i].step.name,
                phase: phase(&s.state[i], &s.track[i]),
                needs: &s.nodes[i].needs,
                fits: &self.fits[i],
                parked: matches!(s.state[i], State::Parked(_))
                    && !matches!(s.track[i].held_by, Some(Held::Twin)),
            })
            .collect()
    }

    fn status(&self, s: &Sched, ended: bool) -> serde_json::Value {
        let now = crate::control::Now {
            started: &self.started,
            ended,
            generation: self.generation,
            jobs_max: *s.max_steps,
            pools: s.pools(),
            in_use: s.in_use,
        };
        crate::control::status(&self.views(s), &now)
    }

    /// Publish the status, with an event for each step that moved on
    /// since the last, and `more` after them.
    fn publish(&mut self, s: &Sched, more: Vec<serde_json::Value>) {
        let mut events = Vec::new();
        for (i, sent) in self.sent.iter_mut().enumerate() {
            let now = phase(&s.state[i], &s.track[i]);
            if now != *sent {
                let node = &s.nodes[i];
                let job = s.jobs[node.job].label;
                events.push(crate::control::step_event(job, &node.step.name, now));
                *sent = now;
            }
        }
        events.extend(more);
        self.published = Some(Instant::now());
        self.behind = false;
        self.control.publish(self.status(s, false), &events);
    }

    /// How often the status is published while steps move on. Each time
    /// counts every step, which on a large run is worth not doing at every
    /// decision.
    const EVERY: Duration = Duration::from_millis(100);

    /// Publish the status if it has not been for a while, and otherwise
    /// note that it is behind.
    fn moved_on(&mut self, s: &Sched) {
        match self.published {
            Some(at) if at.elapsed() < Self::EVERY => self.behind = true,
            _ => self.publish(s, Vec::new()),
        }
    }

    /// How long the scheduler can wait for a step to end before the status
    /// is published.
    fn wait(&self) -> Duration {
        match self.behind {
            true => Self::EVERY,
            false => Duration::from_secs(1),
        }
    }

    /// Apply the changes clients asked for, each at once and as a whole,
    /// and answer each once the status shows it.
    fn apply(&mut self, s: &mut Sched) {
        for request in self.control.requests() {
            let views = self.views(s);
            let mins = crate::control::mins(&views);
            let rules = crate::control::Rules {
                pin_cpus: self.pin_cpus,
                mins: &mins,
            };
            let changes = crate::control::changes(&request.body, self.control.ceilings(), &rules);
            drop(views);
            let changes = match changes {
                Ok(changes) => changes,
                Err(reply) => {
                    request.answer(reply);
                    continue;
                }
            };
            for change in &changes {
                match change {
                    Change::JobsMax(n) => {
                        s.live.steps = *n;
                        *s.max_steps = (*n).max(1);
                    }
                    Change::Pool(pool, Some(n)) => {
                        s.live.pools.insert(pool.clone(), *n);
                    }
                    Change::Pool(pool, None) => {
                        s.live.pools.remove(pool);
                    }
                }
            }
            // A step that holds what it needs keeps it, and gives back
            // what it took. Every other needs what the pools ask now.
            let threads = s.live.threads();
            for (i, node) in s.nodes.iter_mut().enumerate() {
                if !s.track[i].holds && !matches!(s.state[i], State::Done(_)) {
                    node.needs = s.live.needs(node.step);
                    node.all_threads = threads;
                }
            }
            self.generation += 1;
            let event = crate::control::limits_event(self.generation, *s.max_steps, &s.pools());
            self.publish(s, vec![event]);
            request.answer(crate::control::Reply {
                code: 200,
                body: serde_json::json!({
                    "generation": self.generation,
                    "applied": crate::control::applied(&changes),
                }),
            });
        }
    }
}

/// Shows the run's status as it changes: on a terminal a table that is
/// redrawn in place, and otherwise a line for each step name when the last
/// step of that name ends. A running step that says how far it has got has
/// that beside its job in the table, or printed as a line when it changes.
struct Shown<'a> {
    ui: &'a Ui,
    drawn: Option<Instant>,
    /// The step names whose last line has been printed.
    said: HashSet<String>,
    /// Whether the interrupt has been seen.
    interrupted: bool,
    /// What each running step with a [`Step::progress`] last said, by node,
    /// and when it was asked, from the start of the run.
    progress: HashMap<usize, (Duration, Option<Progress>)>,
}

impl Shown<'_> {
    /// How long a table stays up before it is drawn again, so a burst of
    /// steps ending costs one redraw.
    const EVERY: Duration = Duration::from_millis(100);

    /// How often a running step is asked how far it has got. Its first
    /// answer is asked for this long after it starts, by when its
    /// directory has been emptied of what an earlier run left.
    const ASK_EVERY: Duration = Duration::from_secs(1);

    /// What node `i`, which is running, says it has done so far, asked
    /// again if it has not been asked for a while.
    fn progress(
        &mut self,
        i: usize,
        node: &Node,
        label: &str,
        track: &Track,
        elapsed: Duration,
    ) -> Option<&Progress> {
        let ask = node.step.progress.as_ref()?;
        // Only a step that is being run, not one being looked up in the
        // cache, has written anything of this run.
        if !track.holds || elapsed.saturating_sub(track.started) < Self::ASK_EVERY {
            return None;
        }
        let ui = self.ui;
        let (asked, said) = self.progress.entry(i).or_insert((Duration::ZERO, None));
        if elapsed.saturating_sub(*asked) >= Self::ASK_EVERY {
            *asked = elapsed;
            let now = ask(&node.step.dir);
            let text = |p: &Option<Progress>| p.as_ref().map(|p| p.text.clone());
            if let Some(line) = text(&now).filter(|t| !ui.live() && Some(t) != text(said).as_ref())
            {
                ui.progress(&format!("[       ] {label}: {}: {line}", node.step.name));
            }
            *said = now;
        }
        said.as_ref()
    }

    fn update(
        &mut self,
        jobs: &[JobSteps],
        nodes: &[Node],
        state: &[State],
        track: &[Track],
        elapsed: Duration,
        force: bool,
    ) {
        let ui = self.ui;
        if ui.live() {
            // The interrupt handler prints below the table, so the table
            // can't be redrawn where it was.
            if interrupted() && !std::mem::replace(&mut self.interrupted, true) {
                ui.status_done();
            }
            if !force && self.drawn.is_some_and(|at| at.elapsed() < Self::EVERY) {
                return;
            }
        }
        let mut board = crate::status::Board::default();
        for (i, node) in nodes.iter().enumerate() {
            let phase = phase(&state[i], &track[i]);
            let label = jobs[node.job].label;
            let (job, done) = match phase {
                Phase::Running => match self.progress(i, node, label, &track[i], elapsed) {
                    Some(said) => (format!("{label} ({})", said.text), said.done),
                    None => (label.to_owned(), None),
                },
                _ => {
                    self.progress.remove(&i);
                    (label.to_owned(), None)
                }
            };
            board.add(&node.step.name, phase, &job, done);
        }
        if ui.live() {
            ui.status(board.render(elapsed, ui.width(), ui));
            self.drawn = Some(Instant::now());
            return;
        }
        for row in &board.rows {
            if row.ended() == row.total() && self.said.insert(row.name.clone()) {
                ui.progress(&format!("[status ] {}: {}", row.name, row.sentence()));
            }
        }
    }
}

/// The line that ends a step's progress: its outcome, and how long it took.
fn print_outcome(ui: &Ui, label: &str, step: &str, done: &Done) {
    let mut line = format!(
        "[{:^7}] {label}: {step} ({})",
        short(&done.outcome),
        if done.cached {
            "cached".to_owned()
        } else {
            format!("{:.1}s", done.elapsed.as_secs_f64())
        }
    );
    if let Some(m) = done.outcome.message() {
        line.push_str(": ");
        line.push_str(&ui.text(m));
    }
    ui.progress(&line);
}

/// Run the validated step graphs of `jobs` as one graph, so steps of
/// different jobs run together: at most `limits.steps` at a time, and never
/// holding more of a resource pool than it has. Steps downstream of one that
/// did not pass are skipped. With a cache, a step whose key is stored is not
/// run: its outputs and verdict are reused, and it holds nothing from the
/// pools. A step with the key of one that is running waits for it, and is
/// then taken from the cache as well.
///
/// `on_done` is called with a job's number and its steps as soon as the last
/// of them has finished, while other jobs are still running.
#[cfg(test)]
pub fn run(
    ui: &Ui,
    jobs: &[JobSteps],
    limits: &Limits,
    cache: Option<&Cache>,
    on_done: &mut dyn FnMut(usize, &[StepReport]),
) -> Run {
    run_steered(ui, jobs, limits, cache, None, on_done)
}

/// [`run`], with a control socket that shows the run as it goes, and that
/// can change the step limit and the pools' sizes while it runs.
pub fn run_steered(
    ui: &Ui,
    jobs: &[JobSteps],
    limits: &Limits,
    cache: Option<&Cache>,
    control: Option<&Control>,
    on_done: &mut dyn FnMut(usize, &[StepReport]),
) -> Run {
    let mut live = limits.clone();
    let mut max_steps = live.steps.max(1);
    warn_dropped_queue_args(ui, jobs, limits.licences.wait);
    // Asked once: whether systemd answers is the same for every step.
    let cgroups = crate::enforce::cgroups(limits.enforce, limits.measure);
    let mut nodes: Vec<Node> = Vec::new();
    for (j, job) in jobs.iter().enumerate() {
        let base = nodes.len();
        let index: HashMap<&str, usize> = job
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.as_str(), base + i))
            .collect();
        nodes.extend(job.steps.iter().map(|s| Node {
            job: j,
            step: s,
            deps: s.deps.iter().map(|d| index[d.as_str()]).collect(),
            needs: limits.needs(s),
            all_threads: limits.threads(),
        }));
    }
    let n = nodes.len();
    let mut state: Vec<State> = (0..n).map(|_| State::Pending).collect();
    let mut track: Vec<Track> = (0..n).map(|_| Track::default()).collect();
    let mut reports: Vec<Option<Vec<StepReport>>> = jobs.iter().map(|_| None).collect();
    let mut in_use: BTreeMap<String, u64> = BTreeMap::new();
    // With `resources.pin`, the CPUs no running step is pinned to. As
    // the `threads` pool is no larger, there are always as many free as
    // the threads a step is given.
    let mut free_cpus: BTreeSet<usize> = match limits.pin {
        true => crate::sys::allowed_cpus().into_iter().collect(),
        false => BTreeSet::new(),
    };
    let mut pools: BTreeMap<String, PoolCount> = BTreeMap::new();
    // The key of each step that is running, and the step. Two jobs often
    // have a step in common, such as a build of the same sources, and only
    // one of them runs it.
    let mut executing: HashMap<String, usize> = HashMap::new();
    let mut slot_waited = Duration::ZERO;
    let mut peak_steps = 0;
    let (tx, rx) = mpsc::channel::<Msg>();
    let mut steered = control.map(|c| Steered::new(c, limits, &nodes));
    if let Some(control) = control {
        let tx = std::sync::Mutex::new(tx.clone());
        control.attach(Box::new(move || {
            let tx = tx.lock().unwrap_or_else(|e| e.into_inner());
            let _ = tx.send(Msg::Control);
        }));
    }
    // The scheduler's state, for the control socket.
    macro_rules! sched {
        () => {
            Sched {
                jobs,
                nodes: &mut nodes,
                state: &state,
                track: &track,
                live: &mut live,
                max_steps: &mut max_steps,
                in_use: &in_use,
            }
        };
    }
    let t0 = Instant::now();

    let mut shown = Shown {
        ui,
        drawn: None,
        said: HashSet::new(),
        interrupted: false,
        progress: HashMap::new(),
    };
    thread::scope(|scope| {
        let mut running = 0;
        'sched: loop {
            if let Some(steered) = &mut steered {
                steered.apply(&mut sched!());
            }
            // Skip anything downstream of a step that did not pass.
            let mut changed = true;
            while changed {
                changed = false;
                for i in 0..n {
                    if !matches!(state[i], State::Pending | State::Parked(_)) {
                        continue;
                    }
                    // A step that runs after a failure still needs every
                    // step before it to have completed.
                    let after_fail = nodes[i].step.run_after_fail;
                    let failed = |d: &usize| match &state[*d] {
                        State::Done(done) => match done.outcome {
                            Outcome::Passed => false,
                            Outcome::Failed(_) => !after_fail,
                            _ => true,
                        },
                        _ => false,
                    };
                    if interrupted() || nodes[i].deps.iter().any(failed) {
                        state[i] = State::Done(Done::uncached(Outcome::Skipped));
                        changed = true;
                    }
                }
            }
            report_finished(jobs, &nodes, &state, &track, &mut reports, on_done);

            let settled = |i: usize, d: &usize| match &state[*d] {
                State::Done(done) => match done.outcome {
                    Outcome::Passed => true,
                    Outcome::Failed(_) => nodes[i].step.run_after_fail,
                    _ => false,
                },
                _ => false,
            };
            let now = Instant::now();
            // A step that got no licence is ready again once its wait is up.
            let ready: Vec<usize> = (0..n)
                .filter(|&i| match state[i] {
                    State::Pending => nodes[i].deps.iter().all(|d| settled(i, d)),
                    State::Parked(_) => track[i].retry_at.is_none_or(|at| at <= now),
                    _ => false,
                })
                .collect();
            // The pools a step earlier in the order is waiting for. A later
            // step doesn't take from them, or a step that needs a lot, such
            // as every thread, would wait for as long as smaller ones kept
            // coming.
            let mut awaited: HashSet<&str> = HashSet::new();
            for i in ready {
                track[i].held_back.get_or_insert(now);
                if running >= max_steps {
                    continue;
                }
                let node = &nodes[i];
                let label = jobs[node.job].label;
                let step = node.step;
                let work = match std::mem::replace(&mut state[i], State::Running) {
                    State::Parked(parked) => {
                        let twin = parked.key.as_ref().and_then(|k| executing.get(k));
                        if let Some(&twin) = twin {
                            // Said once, however long the step waits.
                            if track[i].held_by.is_none() {
                                ui.progress(&format!(
                                    "[ wait  ] {label}: {}: {} is running the same step",
                                    step.name, jobs[nodes[twin].job].label
                                ));
                            }
                            track[i].held_by = Some(Held::Twin);
                            state[i] = State::Parked(parked);
                            continue;
                        }
                        let names = || node.needs.keys().map(String::as_str);
                        let short = live.short_of(&node.needs, &in_use).map(|s| s.0);
                        let behind = names().find(|p| awaited.contains(p));
                        if let Some(pool) = short.or(behind) {
                            if !matches!(track[i].held_by, Some(Held::Pool(_))) {
                                let amount = |n| crate::step::amount(pool, n);
                                ui.progress(&format!(
                                    "[ wait  ] {label}: {}: needs {} of resource pool `{pool}`, which has {} of {} in use",
                                    step.name,
                                    amount(node.needs[pool]),
                                    amount(in_use.get(pool).copied().unwrap_or(0)),
                                    live.size(pool).map_or("no limit".to_owned(), amount),
                                ));
                            }
                            track[i].held_by = Some(Held::Pool(pool.to_owned()));
                            awaited.extend(names().filter(|p| live.size(p).is_some()));
                            state[i] = State::Parked(parked);
                            continue;
                        }
                        for (pool, count) in &node.needs {
                            let used = in_use.entry(pool.clone()).or_insert(0);
                            *used += count;
                            let total = pools.entry(pool.clone()).or_default();
                            total.steps += 1;
                            total.peak = total.peak.max(*used);
                        }
                        track[i].holds = true;
                        if limits.pin {
                            let threads = node.needs.get(crate::step::THREADS).copied();
                            let take = threads.unwrap_or(0) as usize;
                            track[i].cpus = free_cpus.iter().copied().take(take).collect();
                            for cpu in &track[i].cpus {
                                free_cpus.remove(cpu);
                            }
                        }
                        if let Some(key) = &parked.key {
                            executing.insert(key.clone(), i);
                        }
                        Work::Run(parked)
                    }
                    _ => {
                        let upstream = upstream_deps(node, &state);
                        if !std::mem::replace(&mut track[i].announced, true) {
                            ui.progress(&format!("[ start ] {label}: {}", step.name));
                        }
                        Work::LookUp(upstream)
                    }
                };
                let t = &mut track[i];
                let wait = t.held_back.take().map(|since| now.duration_since(since));
                let wait = wait.unwrap_or_default();
                t.waited += wait;
                match t.held_by.take() {
                    Some(Held::Pool(pool)) => pools.entry(pool).or_default().waited += wait,
                    Some(Held::Twin) => {}
                    None => slot_waited += wait,
                }
                t.started = t0.elapsed();
                running += 1;
                peak_steps = peak_steps.max(running);
                let tx = tx.clone();
                let opts = Opts {
                    all_threads: live.threads(),
                    clean: limits.clean,
                    enforce: limits.enforce,
                    cgroups,
                    cgroup: limits.cgroup.as_deref(),
                    cpus: track[i].cpus.clone(),
                    wait: limits.licences.wait,
                };
                let holds = nodes[i].needs.clone();
                let note = Note {
                    ui,
                    label,
                    step: &step.name,
                };
                let looks = matches!(work, Work::LookUp(_));
                scope.spawn(move || {
                    let t = Instant::now();
                    let found = match work {
                        Work::LookUp(upstream) => {
                            match look_up(step, cache, upstream.as_deref(), &note) {
                                Looked::Done(done) => Found::Done(*done),
                                // Back to the scheduler, which knows what
                                // the step has to wait for before it runs.
                                Looked::Miss(key) => Found::Parked(Parked { key, upstream }),
                            }
                        }
                        Work::Run(p) => {
                            let upstream = p.upstream.as_deref();
                            Found::Done(execute(step, cache, p.key, upstream, &note, opts, &holds))
                        }
                    };
                    let _ = tx.send(Msg::Ended(i, Box::new(found), t.elapsed(), looks));
                });
            }
            shown.update(jobs, &nodes, &state, &track, t0.elapsed(), false);
            if let Some(steered) = &mut steered {
                steered.moved_on(&sched!());
            }
            // The soonest a step that got no licence may start again. A wait
            // that is up is not counted: such a step is ready, and if it is
            // still parked it waits for a step to end like any other, or
            // the wait below would not block and the loop would spin.
            let now = Instant::now();
            let next_retry = (0..n)
                .filter(|&i| matches!(state[i], State::Parked(_)))
                .filter_map(|i| track[i].retry_at)
                .filter(|&at| at > now)
                .min();
            // With nothing running but a step that waits to try for a
            // licence again, the scheduler waits with it below, where the
            // control socket is still answered.
            if running == 0 && next_retry.is_none() {
                // Nothing is running, so nothing is held: a step that is
                // still parked needs more of a pool than the pool has.
                let mut stuck = false;
                for i in 0..n {
                    if !matches!(state[i], State::Parked(_)) {
                        continue;
                    }
                    let message = match live.short_of(&nodes[i].needs, &in_use) {
                        Some(short) => Limits::too_much(short),
                        None => "could not be given its resources".to_owned(),
                    };
                    let mut done = Done::uncached(Outcome::SetupError(message));
                    done.elapsed = track[i].busy;
                    track[i].ended = t0.elapsed();
                    print_outcome(ui, jobs[nodes[i].job].label, &nodes[i].step.name, &done);
                    state[i] = State::Done(done);
                    stuck = true;
                }
                if stuck {
                    continue;
                }
                break;
            }
            // While nothing ends, the table's clock still moves on, and a
            // step whose wait for a licence is up is started.
            let ended = loop {
                let wait = steered
                    .as_ref()
                    .map_or(Duration::from_secs(1), Steered::wait);
                let wait = next_retry.map_or(wait, |at| {
                    at.saturating_duration_since(Instant::now()).min(wait)
                });
                match rx.recv_timeout(wait) {
                    Ok(Msg::Ended(i, found, took, looked)) => {
                        break Some((i, *found, took, looked));
                    }
                    // A change of limits is applied at the top.
                    Ok(Msg::Control) => continue 'sched,
                    Err(mpsc::RecvTimeoutError::Timeout)
                        if next_retry.is_some_and(|at| Instant::now() >= at) =>
                    {
                        break None;
                    }
                    // Nothing runs to end, so nothing else would see it.
                    Err(mpsc::RecvTimeoutError::Timeout) if running == 0 && interrupted() => {
                        break None;
                    }
                    // And running steps say how far they have got.
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(steered) = steered.as_mut().filter(|s| s.behind) {
                            steered.publish(&sched!(), Vec::new());
                        }
                        shown.update(jobs, &nodes, &state, &track, t0.elapsed(), true);
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => panic!("step thread vanished"),
                }
            };
            let Some((i, found, took, looked)) = ended else {
                continue;
            };
            running -= 1;
            track[i].busy += took;
            if looked {
                track[i].looking += took;
            }
            match found {
                Found::Parked(parked) => state[i] = State::Parked(parked),
                Found::Done(mut done) => {
                    track[i].ended = t0.elapsed();
                    if track[i].holds {
                        free_cpus.extend(track[i].cpus.drain(..));
                        for (pool, count) in &nodes[i].needs {
                            if let Some(used) = in_use.get_mut(pool) {
                                *used -= count;
                            }
                        }
                    }
                    // Steps that waited for this one to fill the cache
                    // are looked up again.
                    if let Some(key) = done.key.as_ref().filter(|k| executing.get(*k) == Some(&i)) {
                        executing.remove(key);
                        for s in state.iter_mut() {
                            if matches!(s, State::Parked(p) if p.key.as_ref() == Some(key)) {
                                *s = State::Pending;
                            }
                        }
                    }
                    if let Outcome::NoLicence(message) = &done.outcome {
                        let label = jobs[nodes[i].job].label;
                        match no_licence_wait(&limits.licences, &mut track[i], took) {
                            Some(wait) => {
                                ui.progress(&format!(
                                    "[ wait  ] {label}: {}: {message}; trying again in {}",
                                    nodes[i].step.name,
                                    humantime::format_duration(wait)
                                ));
                                let upstream = upstream_deps(&nodes[i], &state);
                                state[i] = State::Parked(Parked {
                                    key: done.key.clone(),
                                    upstream,
                                });
                                continue;
                            }
                            None => give_up_on_licence(&mut done, &limits.licences, &track[i]),
                        }
                    }
                    done.elapsed = track[i].busy;
                    print_outcome(ui, jobs[nodes[i].job].label, &nodes[i].step.name, &done);
                    state[i] = State::Done(done);
                }
            }
        }
    });

    // Whatever is left never became ready, and is reported as skipped.
    for s in &mut state {
        if !matches!(s, State::Done(_)) {
            *s = State::Done(Done::uncached(Outcome::Skipped));
        }
    }
    report_finished(jobs, &nodes, &state, &track, &mut reports, on_done);
    shown.update(jobs, &nodes, &state, &track, t0.elapsed(), true);
    ui.status_done();
    if let Some(mut steered) = steered {
        let sched = sched!();
        steered.publish(&sched, Vec::new());
        steered.control.end(steered.status(&sched, true));
    }
    Run {
        jobs: reports.into_iter().map(Option::unwrap_or_default).collect(),
        metrics: RunMetrics {
            wall: t0.elapsed(),
            max_steps,
            peak_steps,
            waited: slot_waited,
            pools: pools
                .into_iter()
                .map(|(name, count)| PoolUse {
                    size: live.size(&name),
                    name,
                    peak: count.peak,
                    steps: count.steps,
                    waited: count.waited,
                })
                .collect(),
        },
    }
}

/// Note that a step got no licence on a run that took `took`, and say how
/// long it waits before it is started again, or `None` if it is not to be:
/// the tool waits for licences itself, or nobody does, or it has gone
/// without one for `licences.timeout`.
fn no_licence_wait(licences: &Licences, track: &mut Track, took: Duration) -> Option<Duration> {
    let now = Instant::now();
    track.licence_tries += 1;
    let since = *track.licence_since.get_or_insert(now - took);
    // The run that got no licence is not the step's own time.
    track.busy = track.busy.saturating_sub(took);
    track.licence_waited += took;
    let timed_out = licences.timeout.is_some_and(|max| now - since >= max);
    if licences.wait != LicenceWait::Doris || timed_out {
        return None;
    }
    let wait = licences.backoff(track.licence_tries);
    track.retry_at = Some(now + wait);
    // It can't start before then; from then on, a wait is for a pool or a
    // slot, as for any step.
    track.licence_waited += wait;
    Some(wait)
}

/// Make a step that got no licence, and is not to be started again, a
/// setup error: it never ran, so it says nothing of the design.
fn give_up_on_licence(done: &mut Done, licences: &Licences, track: &Track) {
    let settle = |o: &mut Outcome, message: String| {
        if let Outcome::NoLicence(_) = o {
            *o = Outcome::SetupError(message);
        }
    };
    let message = done.outcome.message().unwrap_or_default().to_owned();
    let message = match (licences.wait, track.licence_since) {
        (LicenceWait::Doris, Some(since)) => {
            let secs = Duration::from_secs(since.elapsed().as_secs());
            format!(
                "{message}; gave up after {} without one, over {} tries (licences.timeout)",
                humantime::format_duration(secs),
                track.licence_tries
            )
        }
        _ => message,
    };
    settle(&mut done.outcome, message);
    for child in &mut done.children {
        let message = child.outcome.message().unwrap_or_default().to_owned();
        settle(&mut child.outcome, message);
    }
}

fn short(o: &Outcome) -> &'static str {
    match o {
        Outcome::Passed => "pass",
        Outcome::Failed(_) => "FAIL",
        Outcome::StepError(_) => "ERROR",
        Outcome::SetupError(_) | Outcome::NoLicence(_) => "SETUP",
        Outcome::Skipped => "skip",
    }
}

/// Prints what a running step is doing, between its start and outcome lines.
struct Note<'a> {
    ui: &'a Ui,
    label: &'a str,
    step: &'a str,
}

impl Note<'_> {
    fn say(&self, what: &str) {
        self.ui.progress(&format!(
            "[       ] {}: {}: {}",
            self.label,
            self.step,
            self.ui.text(what)
        ));
    }
}

/// A program's name, without its directory.
fn program_name(inv: &Invocation) -> String {
    match inv.program.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => inv.program.display().to_string(),
    }
}

/// What the cache has for a step.
enum Looked {
    /// The step is settled without running: taken from the cache, or its key
    /// can't be worked out.
    Done(Box<Done>),
    /// The step has to run. With its key, if it has one: a volatile step, or
    /// one downstream of it, has none and always runs.
    Miss(Option<String>),
}

/// Take the step from the cache, if it is there.
fn look_up(step: &Step, cache: Option<&Cache>, upstream: Option<&[Dep]>, note: &Note) -> Looked {
    let (Some(cache), Some(deps)) = (cache, upstream) else {
        return Looked::Miss(None);
    };
    if step.volatile {
        return Looked::Miss(None);
    }
    let up: Vec<Upstream> = deps
        .iter()
        .map(|d| Upstream {
            step: &d.step,
            outputs: &d.outputs,
        })
        .collect();
    let key = match cache.key(step, &up) {
        Ok(key) => key,
        Err(e) => {
            let outcome = Outcome::SetupError(format!("{e:#}"));
            return Looked::Done(Box::new(Done::uncached(outcome)));
        }
    };
    if let Some(entry) = cache.usable(&key, &step.name) {
        match cache.restore(&key, &entry, step) {
            Ok(()) => {
                cache.used(note.label, &key);
                let mut done = Done::uncached(cache.outcome(&entry, step));
                done.key = Some(key);
                done.cached = true;
                done.outputs = Some(entry.outputs);
                return Looked::Done(Box::new(done));
            }
            // A damaged entry is not fatal: run the step and replace it.
            Err(e) => eprintln!(
                "warning: step `{}`: cache entry {key} can't be used: {e:#}",
                step.name
            ),
        }
    }
    Looked::Miss(Some(key))
}

/// How the steps of a run are run, besides what each step declares.
#[derive(Clone)]
struct Opts<'a> {
    /// As many threads as one step can have.
    all_threads: u64,
    clean: Clean,
    enforce: Enforce,
    /// How each step gets a cgroup, if it does, and whether it has limits.
    cgroups: (Enforce, bool),
    /// `resources.cgroup`.
    cgroup: Option<&'a Path>,
    /// The CPUs the step is pinned to, if any.
    cpus: Vec<usize>,
    /// Who waits for a licence that is not free.
    wait: LicenceWait,
}

/// What starting a step's processes needs besides the step.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    note: &'a Note<'a>,
    all_threads: u64,
    /// The slice the processes are started in, if what the step holds is
    /// enforced.
    slice: Option<&'a Slice>,
    /// What the step may write to its directory, if that is enforced.
    quota: Option<&'a Quota>,
    /// The CPUs its processes are pinned to, if any.
    cpus: &'a [usize],
    /// Who waits for a licence that is not free: whether a tool's own
    /// queueing arguments are added to its commands, or taken out.
    wait: LicenceWait,
}

/// Run a step that was not in the cache, and store what it produced under
/// `key`, if it has one.
fn execute(
    step: &Step,
    cache: Option<&Cache>,
    key: Option<String>,
    upstream: Option<&[Dep]>,
    note: &Note,
    opts: Opts,
    holds: &BTreeMap<String, u64>,
) -> Done {
    let (all_threads, clean) = (opts.all_threads, opts.clean);
    let mut done = Done::uncached(Outcome::Passed);
    // A step that starts processes, with what it holds enforced, has a
    // slice of its own for as long as it runs.
    let starts = !matches!(step.action, Action::InProcess(_));
    // Measured only, a step that can't have one runs without, and is
    // measured as each process is waited for.
    let (way, limited) = opts.cgroups;
    // A step with services has a cgroup for each part, so each is measured.
    let parts = match step.services.is_empty() {
        true => 0,
        false => step.parts().len(),
    };
    let mut slice = match (way, starts) {
        (Enforce::Systemd | Enforce::Cgroup, true) => {
            match Slice::create(way, opts.cgroup, holds, limited, &step.dir, parts) {
                Ok(slice) => Some(slice),
                Err(e) if limited => {
                    let mut done = Done::uncached(Outcome::SetupError(format!("{e:#}")));
                    done.key = key;
                    return done;
                }
                Err(e) => {
                    if !UNMEASURED.swap(true, Ordering::SeqCst) {
                        note.ui.warning(&format!(
                            "steps are not measured in cgroups of their own, so their memory is that of their largest process: {e:#}"
                        ));
                    }
                    None
                }
            }
        }
        _ => None,
    };
    // And what it writes to its directory is held to the disk it holds.
    let quota = match (opts.enforce, starts) {
        (Enforce::Off, _) | (_, false) => None,
        _ => Quota::of(&step.dir, holds),
    };
    let ctx = Ctx {
        note,
        all_threads,
        slice: slice.as_ref(),
        quota: quota.as_ref(),
        cpus: &opts.cpus,
        wait: opts.wait,
    };
    if !opts.cpus.is_empty() {
        note.say(&format!(
            "pinned to CPUs {}",
            crate::enforce::cpu_list(&opts.cpus)
        ));
    }
    done.outcome = match &step.action {
        // A unit empties its own directory, unless it has work to resume.
        Action::Unit(children) => {
            let mut usage = Usage::default();
            let key = key.as_deref();
            let outcome = run_unit(
                step,
                children,
                key,
                holds,
                ctx,
                &mut usage,
                &mut done.children,
            );
            done.usage = Some(usage);
            outcome
        }
        action => match fresh_dir(&step.dir) {
            Err(e) => Outcome::SetupError(format!("{e:#}")),
            Ok(()) => match action {
                Action::InProcess(f) => match f(&step.dir) {
                    Ok(()) => verdict(step, 0),
                    Err(e) => Outcome::StepError(format!("{e:#}")),
                },
                Action::Exec(inv) => {
                    let mut usage = Usage::default();
                    let outcome = run_exec(step, inv, ctx, &mut usage, &mut None);
                    done.usage = Some(usage);
                    outcome
                }
                Action::Unit(_) => unreachable!("matched above"),
                Action::Group(_) => {
                    Outcome::SetupError("a composite step was not flattened".into())
                }
            },
        },
    };
    done.measured = slice.as_mut().and_then(Slice::finish);
    // A step the kernel stopped for going over its memory says so, rather
    // than only that it was killed.
    if let (Some(slice), Outcome::StepError(_) | Outcome::Failed(_)) = (&slice, &done.outcome) {
        if let Some(message) = slice.oom_message(&part_labels(step)) {
            done.outcome = Outcome::StepError(message);
        }
    }
    // One that wrote too much since it was last measured is not cached.
    if let (Some(quota), Outcome::Passed | Outcome::Failed(_)) = (&quota, &done.outcome) {
        if let Some(message) = quota.check_now() {
            done.outcome = Outcome::StepError(message);
        }
    }
    drop(slice);
    if let (Some(cache), Some(key)) = (cache, &key) {
        if matches!(done.outcome, Outcome::Passed | Outcome::Failed(_)) {
            if cache.store {
                note.say("storing the result and outputs in the cache");
            }
            let deps = upstream.unwrap_or_default();
            let upstream: Vec<String> = deps.iter().map(|d| d.key.clone()).collect();
            match cache.store(key, step, &done.outcome, &upstream) {
                Ok(entry) => {
                    if cache.store {
                        cache.used(note.label, key);
                    }
                    done.outputs = Some(entry.outputs);
                }
                // The step still ran; it just isn't cached, and neither is
                // anything downstream.
                Err(e) => eprintln!("warning: step `{}`: result not cached: {e:#}", step.name),
            }
        }
    }
    done.key = key;
    // What is left of the working directory. A step that passed leaves its
    // outputs, which are all that anything else may read. One that is kept
    // whole says why, for `doris clean`.
    let kept = match &done.outcome {
        Outcome::Passed if clean.passed => None,
        Outcome::Failed(_) if clean.failed => None,
        Outcome::Passed => Some(Kind::Debug),
        Outcome::Failed(_) => Some(Kind::Failed),
        _ => Some(Kind::Interrupted),
    };
    let tidied = match kept {
        None => clean::outputs_only(step),
        Some(kind) => clean::mark(&step.dir, kind),
    };
    if let Err(e) = tidied {
        eprintln!(
            "warning: step `{}`: working directory not cleaned: {e:#}",
            step.name
        );
    }
    done
}

fn fresh_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Run a step's command and services, and decide its outcome. One that did
/// not pass because a tool got no licence, as the tool's licensing says,
/// ends with [`Outcome::NoLicence`], whatever else it made of it.
fn run_exec(
    step: &Step,
    inv: &Invocation,
    ctx: Ctx,
    usage: &mut Usage,
    exit: &mut Option<i32>,
) -> Outcome {
    let outcome = run_parts(step, inv, ctx, usage, exit);
    if outcome == Outcome::Passed {
        return outcome;
    }
    match no_licence(step) {
        Some(found) => {
            *exit = None;
            Outcome::NoLicence(found)
        }
        None => outcome,
    }
}

/// The licensing of each tool an invocation runs that needs a licence.
fn licensing(inv: &Invocation) -> impl Iterator<Item = &crate::tools::Licensing> {
    inv.tools.iter().filter_map(|t| t.0.licensing())
}

/// A tool's queueing arguments that `jobs` give it but that are taken out
/// because the tool is not the one to wait, as `(program, argument)`. No
/// plugin gives them, so they come from the project or the command line.
fn dropped_queue_args(jobs: &[JobSteps], wait: LicenceWait) -> BTreeSet<(String, String)> {
    fn walk(s: &Step, found: &mut BTreeSet<(String, String)>) {
        match &s.action {
            Action::Unit(children) | Action::Group(children) => {
                children.iter().for_each(|c| walk(c, found));
            }
            _ => {
                for (_, inv) in s.parts() {
                    for q in licensing(inv).flat_map(|l| &l.queue_args) {
                        let given = inv
                            .args
                            .iter()
                            .any(|a| matches!(a, Arg::Lit(t) if t.as_os_str() == q.as_str()));
                        if given {
                            found.insert((program_name(inv), q.clone()));
                        }
                    }
                }
            }
        }
    }
    let mut found = BTreeSet::new();
    if wait != LicenceWait::Tool {
        for job in jobs {
            job.steps.iter().for_each(|s| walk(s, &mut found));
        }
    }
    found
}

/// Says once for each tool and argument what `dropped_queue_args` finds,
/// so that an argument someone gave is not lost without a word.
fn warn_dropped_queue_args(ui: &Ui, jobs: &[JobSteps], wait: LicenceWait) {
    let instead = match wait {
        LicenceWait::Fail => "a step that gets no licence fails at once",
        _ => "doris waits for the licence instead",
    };
    for (program, arg) in dropped_queue_args(jobs, wait) {
        ui.warning(&format!(
            "`{program}` is run without `{arg}`, which it was given: licences.wait \
             is `{}`, so {instead}. Set licences.wait=tool for the tool to queue \
             for its licence itself",
            wait.label()
        ));
    }
}

/// What says a tool of `step` got no licence, if anything does: the first
/// line one of its patterns matches, in the output of the part of the step
/// that ran it or a log the tool names, and the file.
fn no_licence(step: &Step) -> Option<String> {
    for (svc, inv) in step.parts() {
        let cwd = inv.cwd.as_deref().unwrap_or(&step.dir);
        let output = match svc {
            None => vec![step.stdout(), step.stderr()],
            Some(name) => step
                .services
                .iter()
                .filter(|s| s.name == name)
                .map(|s| s.log(&step.dir))
                .collect(),
        };
        for lic in licensing(inv) {
            let logs = lic.logs.iter().map(|l| cwd.join(l));
            for path in output.iter().cloned().chain(logs) {
                let Ok(bytes) = fs::read(&path) else { continue };
                let text = String::from_utf8_lossy(&bytes);
                for re in &lic.no_licence {
                    if let Some(m) = re.find(&text) {
                        let start = text[..m.start()].rfind('\n').map_or(0, |i| i + 1);
                        let end = text[m.end()..]
                            .find('\n')
                            .map_or(text.len(), |i| m.end() + i);
                        return Some(format!(
                            "no licence free: {}; see {}",
                            text[start..end].trim(),
                            path.display()
                        ));
                    }
                }
            }
        }
    }
    None
}

fn run_parts(
    step: &Step,
    inv: &Invocation,
    ctx: Ctx,
    usage: &mut Usage,
    exit: &mut Option<i32>,
) -> Outcome {
    let note = ctx.note;
    // Every port is held open until all are allocated, so no two are the
    // same.
    let mut ports = HashMap::new();
    let mut held = Vec::new();
    for name in step.services.iter().flat_map(|svc| &svc.ports) {
        match free_port() {
            Ok((p, listener)) => {
                ports.insert(name.clone(), p);
                held.push(listener);
            }
            Err(e) => return Outcome::SetupError(format!("allocating a port: {e:#}")),
        };
    }
    drop(held);

    let mut services: Vec<(&Service, Proc)> = Vec::new();
    let status = start_and_run(step, inv, &ports, &mut services, ctx, usage);
    // Once the step has gone wrong nothing is worth waiting for.
    let aborted = status.is_err();
    let mut service_error = None;
    for (svc, mut child) in services {
        let rule = if aborted {
            StopRule::Terminate
        } else {
            svc.stop
        };
        let t = Instant::now();
        note.say(&match rule {
            StopRule::Terminate => format!(
                "stopping service `{}` with {}",
                svc.name,
                crate::sys::STOP_SIGNAL
            ),
            StopRule::Wait(d) => format!(
                "waiting up to {} for service `{}` to exit",
                humantime::format_duration(d),
                svc.name
            ),
        });
        let problem = stop(rule, &mut child, svc.stop_timeout);
        usage.add(child.usage().into());
        note.say(&format!(
            "service `{}` stopped ({:.1}s)",
            svc.name,
            t.elapsed().as_secs_f64()
        ));
        if let Some(problem) = problem {
            service_error.get_or_insert(format!(
                "service `{}` {problem}; see {}",
                svc.name,
                svc.log(&step.dir).display()
            ));
        }
    }
    let status = match status {
        Ok(s) => s,
        Err(outcome) => return outcome,
    };
    // An implementation that died says nothing about the design, whatever
    // the command made of it. This also covers a service that died just as
    // the command finished, too late for the check made while it ran.
    if let Some(msg) = service_error {
        return Outcome::StepError(msg);
    }
    let code = match status.code() {
        Some(c) => c,
        None => {
            return Outcome::StepError(format!(
                "killed by {}",
                crate::sys::killed_by(&status).unwrap_or_else(|| status.to_string())
            ));
        }
    };
    if !step.complete_on.contains(code) {
        return Outcome::StepError(format!(
            "exited with code {code}; see {}",
            step.stderr().display()
        ));
    }
    *exit = Some(code);
    verdict(step, code)
}

/// The file in a cache unit's directory that says which of its children
/// are done, so a unit that was interrupted starts again at the first that
/// is not. It never enters the cache.
const JOURNAL: &str = ".doris-journal.json";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Journal {
    /// The unit's cache key when the children ran. A unit with another
    /// key is another piece of work, and starts from nothing.
    key: String,
    /// Each child whose outputs were collected, and its exit code.
    done: Vec<(String, i32)>,
}

/// The children of a unit in an order that has each after those it depends
/// on, and otherwise as declared. The graph was validated.
fn in_order(children: &[Step]) -> Vec<&Step> {
    let mut order: Vec<&Step> = Vec::new();
    while order.len() < children.len() {
        let placed = order.len();
        for child in children {
            let is_placed = |name: &str| order.iter().any(|c| c.name == name);
            if !is_placed(&child.name) && child.deps.iter().all(|d| is_placed(d)) {
                order.push(child);
            }
        }
        if order.len() == placed {
            break;
        }
    }
    order
}

/// How one child of a cache unit ended, for the unit's report.
#[derive(Clone, Debug)]
pub struct ChildReport {
    /// Its name in the unit; a child of a unit in the unit is `INNER/NAME`.
    pub name: String,
    pub outcome: Outcome,
    pub elapsed: Duration,
    /// Done in an earlier run that was interrupted, and not run again.
    pub resumed: bool,
}

/// What a child of a unit sends back when it ends.
struct ChildDone<'a> {
    child: &'a Step,
    outcome: Outcome,
    exit: Option<i32>,
    usage: Usage,
    elapsed: Duration,
    children: Vec<ChildReport>,
}

/// Run one child of a cache unit: in a fresh directory of its own, or in
/// the unit's, as it left it.
fn run_child<'a>(child: &'a Step, ctx: Ctx) -> ChildDone<'a> {
    let t = Instant::now();
    let mut usage = Usage::default();
    let mut exit = None;
    let mut children = Vec::new();
    let ready = match child.shares_dir {
        // Its own logs are all that is its own, and they are started
        // afresh.
        true => [child.stdout(), child.stderr()]
            .iter()
            .try_for_each(|log| match fs::remove_file(log) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            })
            .map_err(anyhow::Error::from),
        false => fresh_dir(&child.dir),
    };
    let outcome = match ready {
        Err(e) => Outcome::SetupError(format!("{e:#}")),
        Ok(()) => match &child.action {
            Action::InProcess(f) => match f(&child.dir) {
                Ok(()) => verdict(child, 0),
                Err(e) => Outcome::StepError(format!("{e:#}")),
            },
            Action::Exec(inv) => run_exec(child, inv, ctx, &mut usage, &mut exit),
            // A unit in a unit is cached only as part of the outer one, so
            // it keeps no journal of its own.
            Action::Unit(grandchildren) => run_unit(
                child,
                grandchildren,
                None,
                &child.resources(ctx.all_threads),
                ctx,
                &mut usage,
                &mut children,
            ),
            Action::Group(_) => Outcome::SetupError("a composite step was not flattened".into()),
        },
    };
    ChildDone {
        child,
        outcome,
        exit,
        usage,
        elapsed: t.elapsed(),
        children,
    }
}

/// Run a cache unit's children, then judge the unit from what it exports.
///
/// A child runs once the children it depends on are done. Children that
/// don't depend on each other run side by side, as long as what they hold
/// fits in what the unit holds; the first always runs.
///
/// A child only completes or not: a child that does not ends the unit with
/// its error once the children running beside it end, and leaves the
/// unit's directory and journal for the next run. With `key`, each child
/// that completes is recorded in the journal, and a child the journal of
/// this same key records, whose outputs are still there and whose
/// dependencies did not just run again, is not run.
fn run_unit(
    step: &Step,
    children: &[Step],
    key: Option<&str>,
    budget: &BTreeMap<String, u64>,
    ctx: Ctx,
    usage: &mut Usage,
    reports: &mut Vec<ChildReport>,
) -> Outcome {
    let note = ctx.note;
    let path = step.dir.join(JOURNAL);
    let resumed: Option<Journal> = key.and_then(|key| {
        let journal: Journal = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        (journal.key == key && !journal.done.is_empty()).then_some(journal)
    });
    let mut journal = match resumed {
        Some(journal) => journal,
        None => {
            if let Err(e) = fresh_dir(&step.dir) {
                return Outcome::SetupError(format!("{e:#}"));
            }
            Journal {
                key: key.unwrap_or_default().to_owned(),
                done: Vec::new(),
            }
        }
    };
    let order = in_order(children);
    let needs: HashMap<&str, BTreeMap<String, u64>> = order
        .iter()
        .map(|c| (c.name.as_str(), c.resources(ctx.all_threads)))
        .collect();
    // Each child that is done, and the exit code of one that ran a command.
    let mut done: HashMap<&str, Option<i32>> = HashMap::new();
    let mut started: HashSet<&str> = HashSet::new();
    let mut reran: HashSet<&str> = HashSet::new();
    let mut held: BTreeMap<String, u64> = BTreeMap::new();
    let mut failure: Option<Outcome> = None;
    let mut running = 0;
    let (tx, rx) = mpsc::channel::<ChildDone>();
    thread::scope(|scope| {
        loop {
            // Start every child that is ready and fits, in order.
            while failure.is_none() && !interrupted() {
                let ready = order.iter().find(|c| {
                    !started.contains(c.name.as_str())
                        && c.deps.iter().all(|d| done.contains_key(d.as_str()))
                });
                let Some(&child) = ready else { break };
                let recorded = journal.done.iter().find(|(name, _)| name == &child.name);
                let present = child
                    .outputs
                    .iter()
                    .all(|o| fs::symlink_metadata(&o.path).is_ok());
                let stale = child.deps.iter().any(|d| reran.contains(d.as_str()));
                if let (Some((_, code)), true, false) = (recorded, present, stale) {
                    note.say(&format!(
                        "child `{}` was done before the run was interrupted",
                        child.name
                    ));
                    let code = matches!(child.action, Action::Exec(_)).then_some(*code);
                    started.insert(&child.name);
                    done.insert(&child.name, code);
                    reports.push(ChildReport {
                        name: child.name.clone(),
                        outcome: Outcome::Passed,
                        elapsed: Duration::ZERO,
                        resumed: true,
                    });
                    continue;
                }
                let need = &needs[child.name.as_str()];
                let fits = need.iter().all(|(pool, n)| {
                    let used = held.get(pool).copied().unwrap_or(0);
                    budget.get(pool).is_none_or(|size| used + n <= *size)
                });
                // A child waits for one running beside it to make room. The
                // unit holds enough for any one child.
                if !fits && running > 0 {
                    break;
                }
                for (pool, n) in need {
                    *held.entry(pool.clone()).or_insert(0) += n;
                }
                journal.done.retain(|(name, _)| name != &child.name);
                started.insert(&child.name);
                running += 1;
                note.say(&format!("child `{}`", child.name));
                let tx = tx.clone();
                scope.spawn(move || {
                    let _ = tx.send(run_child(child, ctx));
                });
            }
            if running == 0 {
                break;
            }
            let Ok(ended) = rx.recv() else { break };
            running -= 1;
            let name = ended.child.name.as_str();
            for (pool, n) in &needs[name] {
                if let Some(h) = held.get_mut(pool) {
                    *h = h.saturating_sub(*n);
                }
            }
            usage.add(ended.usage);
            reports.push(ChildReport {
                name: name.to_owned(),
                outcome: ended.outcome.clone(),
                elapsed: ended.elapsed,
                resumed: false,
            });
            reports.extend(ended.children.into_iter().map(|mut r| {
                r.name = format!("{name}/{}", r.name);
                r
            }));
            match ended.outcome {
                Outcome::Passed => {
                    done.insert(name, ended.exit);
                    reran.insert(name);
                    if key.is_some() {
                        journal
                            .done
                            .push((name.to_owned(), ended.exit.unwrap_or(0)));
                        // A journal that can't be written only costs a resume.
                        if let Ok(json) = serde_json::to_vec(&journal) {
                            let _ = fs::write(&path, json);
                        }
                    }
                }
                Outcome::SetupError(m) => {
                    failure.get_or_insert(Outcome::SetupError(format!("child `{name}`: {m}")));
                }
                // The unit waits for the licence: its journal keeps the
                // children that are done, so it starts again at this one.
                Outcome::NoLicence(m) => {
                    failure.get_or_insert(Outcome::NoLicence(format!("child `{name}`: {m}")));
                }
                other => {
                    failure.get_or_insert(Outcome::StepError(format!(
                        "child `{name}`: {}",
                        other.message().unwrap_or("did not complete")
                    )));
                }
            }
        }
    });
    if let Some(failure) = failure {
        return failure;
    }
    if interrupted() {
        return Outcome::StepError("interrupted".into());
    }
    // The exit code the unit's judge is given: that of the last child, in
    // the order they were declared, that ran a command.
    let last_code = order
        .iter()
        .rev()
        .find_map(|c| done.get(c.name.as_str()).copied().flatten())
        .unwrap_or(0);
    let outcome = verdict(step, last_code);
    // The unit completed, so there is nothing to resume.
    let _ = fs::remove_file(&path);
    outcome
}

/// The first match of `pattern` in the output of `step` it names: the line
/// it is in, and the file. `None` if there is none, or no such file.
fn find_pattern(step: &Step, pattern: &Pattern) -> Option<(String, PathBuf)> {
    let path = step.pattern_source(&pattern.output)?;
    let text = String::from_utf8_lossy(&fs::read(&path).ok()?).into_owned();
    let found = pattern.compile().ok()?.find(&text)?;
    let start = text[..found.start()].rfind('\n').map_or(0, |i| i + 1);
    let end = text[found.end()..]
        .find('\n')
        .map_or(text.len(), |i| found.end() + i);
    Some((text[start..end].trim().to_owned(), path))
}

/// The outcome of a step whose command ended with an exit code it accepts.
///
/// It completed if every declared output exists and every pass pattern
/// matches; otherwise it is a step error. A step that completed fails if a
/// fail pattern matches, it exits with a code other than 0 and has a
/// `fail_on_exit` message, or its judge says so. Of several rules, a step
/// error wins, then a failure.
///
/// A step with a parse function has it run first, in-process, and the
/// results written to their output: its judge is given them.
fn verdict(step: &Step, code: i32) -> Outcome {
    let parsed = match &step.parse {
        None => None,
        Some(p) => match parse_results(step, p) {
            Ok(value) => Some(value),
            Err(e) => return Outcome::StepError(format!("parsing its results: {e:#}")),
        },
    };
    for out in &step.outputs {
        if fs::symlink_metadata(&out.path).is_err() {
            return Outcome::StepError(format!(
                "missing output `{}`: {}",
                out.name,
                out.path.display()
            ));
        }
    }
    for pattern in &step.pass_patterns {
        if find_pattern(step, pattern).is_none() {
            let path = step.pattern_source(&pattern.output).unwrap_or_default();
            return Outcome::StepError(format!(
                "exited with code {code} without `{}` in its {}, so it did not finish normally; see {}",
                pattern.regex,
                pattern.output,
                path.display()
            ));
        }
    }
    let judged = match (&step.fail_on_exit, &step.judge) {
        (Some(message), _) if code != 0 => {
            Outcome::Failed(message.replace("{code}", &code.to_string()))
        }
        (_, Some(judge)) => judge(&Judging {
            code,
            dir: &step.dir,
            parsed: parsed.as_ref(),
        }),
        (_, None) => Outcome::Passed,
    };
    let matched = step.fail_patterns.iter().find_map(|pattern| {
        let (line, path) = find_pattern(step, pattern)?;
        Some(Outcome::Failed(format!(
            "`{}` in its {}: {line}; see {}",
            pattern.regex,
            pattern.output,
            path.display()
        )))
    });
    match (judged, matched) {
        (Outcome::Passed, Some(failed)) => failed,
        (judged, _) => judged,
    }
}

/// Run a step's parse function in its directory, and write the results to
/// their output.
fn parse_results(step: &Step, p: &Parse) -> Result<serde_json::Value> {
    let value = (p.parse)(&step.dir)?;
    let out = step
        .outputs
        .iter()
        .find(|o| o.name == p.output)
        .with_context(|| format!("no output `{}` for the results", p.output))?;
    fs::write(&out.path, serde_json::to_string_pretty(&value)? + "\n")
        .with_context(|| format!("writing {}", out.path.display()))?;
    Ok(value)
}

/// Start the services, wait until each is listening, then run the command.
/// Returns the command's exit status, or the outcome that ended the step.
fn start_and_run<'a>(
    step: &'a Step,
    inv: &Invocation,
    ports: &HashMap<String, u16>,
    services: &mut Vec<(&'a Service, Proc)>,
    ctx: Ctx,
    usage: &mut Usage,
) -> Result<ExitStatus, Outcome> {
    let note = ctx.note;
    let started = Instant::now();
    for (i, svc) in step.services.iter().enumerate() {
        let log = svc.log(&step.dir);
        note.say(&format!(
            "starting service `{}` ({}) on port {}; log {}",
            svc.name,
            program_name(&svc.invocation),
            ports[svc.main_port()],
            log.display()
        ));
        let child = spawn(&svc.invocation, i + 1, &step.dir, ports, ctx, &log, &log)
            .map_err(|e| Outcome::SetupError(format!("starting service `{}`: {e:#}", svc.name)))?;
        services.push((svc, child));
    }

    for svc in &step.services {
        let port = ports[svc.main_port()];
        let deadline = Instant::now() + svc.ready_timeout;
        let log = svc.log(&step.dir);
        // What it is waited for, for the messages.
        let (ready, waiting) = match &svc.ready {
            Ready::Port => (
                "is listening".to_owned(),
                format!("was not listening on port {port}"),
            ),
            Ready::File(path) => (
                format!("wrote {}", path.display()),
                format!("had not written {}", path.display()),
            ),
            Ready::Log(regex) => (
                format!("logged `{regex}`"),
                format!("had not logged `{regex}`"),
            ),
        };
        let line = match &svc.ready {
            Ready::Log(regex) => Pattern::regex("log", regex).compile().ok(),
            _ => None,
        };
        loop {
            let is_ready = match &svc.ready {
                Ready::Port => is_listening(port),
                Ready::File(path) => fs::symlink_metadata(path).is_ok(),
                Ready::Log(_) => line.as_ref().is_some_and(|re| {
                    re.is_match(&String::from_utf8_lossy(
                        &fs::read(&log).unwrap_or_default(),
                    ))
                }),
            };
            if is_ready {
                note.say(&format!(
                    "service `{}` {ready} ({:.1}s)",
                    svc.name,
                    started.elapsed().as_secs_f64()
                ));
                break;
            }
            if let Some(o) = check_services(services, step, "before it was ready") {
                return Err(Outcome::SetupError(o));
            }
            if interrupted() {
                return Err(Outcome::StepError("interrupted".into()));
            }
            if Instant::now() > deadline {
                return Err(Outcome::SetupError(format!(
                    "service `{}` {waiting} after {}; see {}",
                    svc.name,
                    humantime::format_duration(svc.ready_timeout),
                    log.display()
                )));
            }
            thread::sleep(POLL);
        }
    }

    let program = program_name(inv);
    note.say(&format!(
        "running {program}; output {}",
        step.stdout().display()
    ));
    let t = Instant::now();
    let out = (step.stdout(), step.stderr());
    let mut child = spawn(inv, 0, &step.dir, ports, ctx, &out.0, &out.1)
        .map_err(|e| Outcome::SetupError(format!("{e:#}")))?;
    let deadline = step.timeout.map(|t| Instant::now() + t);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                note.say(&format!(
                    "{program} ended: {status} ({:.1}s)",
                    t.elapsed().as_secs_f64()
                ));
                usage.add(child.usage().into());
                return Ok(status);
            }
            Ok(None) => {}
            Err(e) => return Err(Outcome::StepError(format!("waiting for command: {e}"))),
        }
        let abort = if interrupted() {
            Some("interrupted".to_owned())
        } else if deadline.is_some_and(|d| Instant::now() > d) {
            Some(format!(
                "timed out after {}",
                humantime::format_duration(step.timeout.unwrap_or_default())
            ))
        } else if let Some(msg) = check_services(services, step, "while the command was running") {
            // A service that exits cleanly may be one that stops when the
            // command closes its connection, as a TestRIG model does once
            // the engine has finished: the command is then on its way out,
            // and only lost the race to be seen exiting first. Give it a
            // moment, and if it exits, let how it exited decide the step, as
            // when a service is seen to exit after the command.
            if services_exited_cleanly(services) {
                if let Some(status) = exit_within(&mut child, SERVICE_EXIT_GRACE) {
                    note.say(&format!(
                        "{program} ended: {status} ({:.1}s)",
                        t.elapsed().as_secs_f64()
                    ));
                    usage.add(child.usage().into());
                    return Ok(status);
                }
            }
            Some(msg)
        } else {
            ctx.quota.and_then(Quota::check)
        };
        if let Some(msg) = abort {
            let _ = stop(StopRule::Terminate, &mut child, STOP_TIMEOUT);
            usage.add(child.usage().into());
            return Err(Outcome::StepError(msg));
        }
        thread::sleep(POLL);
    }
}

/// How long a command has to exit after a service exits cleanly while it
/// runs, before the service's exit is a step error.
const SERVICE_EXIT_GRACE: Duration = Duration::from_secs(2);

/// Whether every service that has exited did so successfully.
fn services_exited_cleanly(services: &mut [(&Service, Proc)]) -> bool {
    services
        .iter_mut()
        .all(|(_, child)| match child.try_wait() {
            Ok(Some(status)) => status.success(),
            Ok(None) => true,
            Err(_) => false,
        })
}

/// The command's exit status if it exits within `grace`.
fn exit_within(child: &mut Proc, grace: Duration) -> Option<ExitStatus> {
    let until = Instant::now() + grace;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() > until {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A message if any service has exited.
fn check_services(services: &mut [(&Service, Proc)], step: &Step, when: &str) -> Option<String> {
    for (svc, child) in services.iter_mut() {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(format!(
                "service `{}` exited ({status}) {when}; see {}",
                svc.name,
                svc.log(&step.dir).display()
            ));
        }
    }
    None
}

fn spawn(
    inv: &Invocation,
    part: usize,
    step_dir: &Path,
    ports: &HashMap<String, u16>,
    ctx: Ctx,
    stdout: &Path,
    stderr: &Path,
) -> Result<Proc> {
    for s in &inv.stage {
        apply_stage(s)?;
    }
    // The directories settings give the invocation's tools are in front of
    // `PATH` for this command only, and the programs it runs.
    let dirs = inv.tool_dirs();
    let program = crate::tools::which_in(&inv.program, &dirs)
        .filter(|p| is_executable(p))
        .with_context(|| format!("`{}` not found or not executable", inv.program.display()))?;
    // With what the step holds enforced, the command is started in the
    // step's cgroup, in the cgroup of its part, 0 for the step's command
    // and one on for each service, if the step has parts. Pinned, it runs
    // on the step's CPUs only.
    let mut cmd = match ctx.slice {
        None => Command::new(program),
        Some(slice) => slice.command(&program, Some(part))?,
    };
    let threads = inv.granted(ctx.all_threads);
    // A licensed tool waits in the licence server's queue only if the site
    // says the tool is to wait, whoever gave the arguments that make it.
    let queue: Vec<&String> = licensing(inv).flat_map(|l| &l.queue_args).collect();
    for a in &inv.args {
        let a = a.resolve(ports, threads)?;
        if !queue.iter().any(|q| a == q.as_str()) {
            cmd.arg(a);
        }
    }
    if ctx.wait == LicenceWait::Tool {
        cmd.args(queue);
    }
    // The command gets the whole host environment, as a tool run by hand
    // would, with the invocation's own variables on top.
    for h in &inv.host_env {
        if let Some((var, value)) = host_env(h) {
            cmd.env(var, value);
        }
    }
    for (k, v) in &inv.env {
        cmd.env(k, v.resolve(ports, threads)?);
    }
    let set_path = cmd
        .get_envs()
        .find(|(k, _)| *k == "PATH")
        .and_then(|(_, v)| v.map(std::ffi::OsStr::to_owned));
    if let Some(path) = crate::tools::search_path(&dirs, set_path.as_deref()) {
        cmd.env("PATH", path);
    }
    let out = File::options().create(true).append(true).open(stdout)?;
    let err = if stdout == stderr {
        out.try_clone()?
    } else {
        File::options().create(true).append(true).open(stderr)?
    };
    cmd.current_dir(inv.cwd.as_deref().unwrap_or(step_dir))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    // In a tree of its own, so the whole tree can be stopped.
    Proc::spawn(&mut cmd, ctx.cpus).with_context(|| format!("starting `{}`", inv.program.display()))
}

/// Work out a host-dependent variable: its name and new value, or `None` if
/// there is nothing to add to it on this machine.
fn host_env(h: &HostEnv) -> Option<(&str, std::ffi::OsString)> {
    let (var, mut parts) = match h {
        HostEnv::PrependDirs { var, dirs } => {
            let dirs: Vec<PathBuf> = dirs.iter().filter(|d| d.is_dir()).cloned().collect();
            (var, dirs)
        }
        HostEnv::PrependOutput { var, command } => {
            let (program, args) = command.split_first()?;
            let out = Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .ok()?;
            let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
            // `gcc -print-file-name` prints the bare name back when it
            // can't find the file.
            (
                var,
                if path.is_absolute() {
                    vec![path]
                } else {
                    vec![]
                },
            )
        }
    };
    if parts.is_empty() {
        return None;
    }
    if let Some(old) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        parts.extend(std::env::split_paths(&old));
    }
    Some((var.as_str(), std::env::join_paths(parts).ok()?))
}

fn apply_stage(s: &Stage) -> Result<()> {
    match s {
        Stage::CopyTree { from, to } => tree::copy_source(from, to),
        Stage::Mkdir(d) => {
            fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))
        }
        Stage::Symlink { target, link } => {
            if let Some(parent) = link.parent() {
                fs::create_dir_all(parent)?;
            }
            crate::sys::symlink(target, link)
                .with_context(|| format!("linking {} to {}", link.display(), target.display()))
        }
    }
}

fn wait_for(child: &mut Proc, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return true;
        }
        thread::sleep(POLL);
    }
    false
}

/// Stop a process and its tree: optionally wait for it to exit by itself,
/// then ask it to stop (SIGTERM, or Ctrl-Break on Windows), then kill it.
/// Stragglers in the tree are always killed.
///
/// Returns what went wrong, if the process did not end as its rule expects:
/// something else killed it, it had to be stopped when its rule says to wait
/// for it, or it ignored being asked to stop and had to be killed. A non-zero exit code is not a problem here. Simulators exit
/// non-zero for assertion failures in a run that is otherwise complete, and
/// an RVFI-DII server's exit code after its peer has gone means little.
fn stop(rule: StopRule, child: &mut Proc, term_timeout: Duration) -> Option<String> {
    let mut problem = None;
    let exited = match rule {
        StopRule::Wait(d) => {
            let exited = wait_for(child, d);
            if !exited {
                problem = Some(format!(
                    "had not exited {} after the command finished and was killed, so its outputs may be incomplete",
                    humantime::format_duration(d)
                ));
            }
            exited
        }
        StopRule::Terminate => matches!(child.try_wait(), Ok(Some(_))),
    };
    if exited {
        // It ended before doris signalled it, so a signal was someone else's.
        if let Ok(Some(by)) = child
            .try_wait()
            .map(|s| s.and_then(|s| crate::sys::killed_by(&s)))
        {
            problem = Some(format!("was killed by {by}"));
        }
    }
    if !exited {
        child.terminate();
        if !wait_for(child, term_timeout) {
            child.kill();
            problem.get_or_insert_with(|| {
                format!(
                    "had not exited {} after {} and was killed, so its outputs may be incomplete",
                    humantime::format_duration(term_timeout),
                    crate::sys::STOP_SIGNAL
                )
            });
        }
    }
    child.kill();
    child.wait();
    problem
}

/// A free port, and the listener that holds it until it is dropped.
fn free_port() -> Result<(u16, TcpListener)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok((listener.local_addr()?.port(), listener))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)] // Runs `sh`, `echo`, `true` and `false`, which Windows does not have.
    fn lists_programs_run_by_name() {
        let step = |name: &str, program: &str| {
            Step::exec(name, PathBuf::from("/w"), Invocation::new(program))
        };
        let a = [
            step("one", "sh"),
            step("two", "doris-no-such-tool"),
            step("three", "sh"),
            // Built by an earlier step, so not looked for on PATH.
            step("four", "/w/bin/tool"),
        ];
        let b = [step("one", "doris-no-such-tool")];
        let (limits, env) = (Limits::steps(1), ToolEnv::host());
        let reqs = requirements([("a", &a[..]), ("b", &b[..])], &limits, &env);
        let checks: Vec<_> = reqs.iter().map(|r| r.check.to_string()).collect();
        assert_eq!(
            checks,
            [
                "program `sh` on PATH",
                "program `doris-no-such-tool` on PATH"
            ]
        );
        assert!(reqs[0].met.as_ref().is_ok_and(|path| path.ends_with("/sh")));
        assert_eq!(reqs[0].needed_by(), "a: one, three");
        assert_eq!(reqs[1].met, Err("not on PATH".to_owned()));
        assert_eq!(reqs[1].needed_by(), "a: two; b: one");
    }

    /// A tool whose probe prints `version`.
    #[cfg(unix)]
    struct Versioned(&'static str);

    #[cfg(unix)]
    impl crate::tools::Tool for Versioned {
        fn name(&self) -> &str {
            "tool"
        }

        fn probe(&self, env: &ToolEnv) -> Result<crate::tools::ToolVersion> {
            crate::tools::version_of(env, "echo", &[self.0])
        }
    }

    #[test]
    #[cfg(unix)] // Runs `sh`, `echo`, `true` and `false`, which Windows does not have.
    fn checks_what_a_step_its_command_and_its_services_declare() {
        let version = |at_least: &str| Precheck::Version {
            tool: "tool".into(),
            at_least: at_least.into(),
        };
        let service = Service::new(
            "svc",
            "p",
            Invocation::new("sh").precheck(Precheck::File("/".into())),
        );
        let steps = [Step::exec(
            "build",
            PathBuf::from("/w"),
            Invocation::new("sh")
                .tool(Versioned("Tool 5.030 2024-10-27"))
                .precheck(version("5.8"))
                .precheck(version("5.31"))
                .precheck(Precheck::Env("PATH".into()))
                .precheck(Precheck::Env("DORIS_TEST_NOT_SET".into())),
        )
        .service(service)
        .precheck(Precheck::File("/".into()))
        .precheck(Precheck::File("/doris/no/such/file".into()))
        .precheck(Precheck::Command(vec!["true".into()]))
        .precheck(Precheck::Command(vec!["false".into()]))];
        let limits = Limits::steps(1);
        let env = ToolEnv::host();
        let met: Vec<(String, bool)> = requirements([("a", &steps[..])], &limits, &env)
            .iter()
            .map(|r| (r.check.to_string(), r.met.is_ok()))
            .collect();
        assert_eq!(
            met,
            vec![
                ("program `sh` on PATH".to_owned(), true),
                ("`tool` 5.8 or later".to_owned(), true),
                ("`tool` 5.31 or later".to_owned(), false),
                ("environment variable `PATH` set".to_owned(), true),
                (
                    "environment variable `DORIS_TEST_NOT_SET` set".to_owned(),
                    false,
                ),
                ("`/` exists".to_owned(), true),
                ("`/doris/no/such/file` exists".to_owned(), false),
                ("`true` exits with code 0".to_owned(), true),
                ("`false` exits with code 0".to_owned(), false),
            ]
        );
        let reqs = requirements([("a", &steps[..])], &limits, &env);
        assert_eq!(reqs[2].met, Err("it is Tool 5.030 2024-10-27".to_owned()));
        assert_eq!(version_numbers("Verilator 5.030 2024"), Some(vec![5, 30]));
        assert_eq!(version_numbers("no digits"), None);
    }

    #[test]
    fn lists_programs_an_invocation_needs() {
        let steps = [
            Step::exec(
                "build",
                PathBuf::from("/w"),
                Invocation::new("sh").needs(["doris-no-such-compiler", "sh"]),
            ),
            // Needs are checked even when the program itself is a path.
            Step::exec(
                "link",
                PathBuf::from("/w"),
                Invocation::new("/w/bin/tool").needs(["doris-no-such-compiler"]),
            ),
        ];
        let reqs = requirements([("a", &steps[..])], &Limits::steps(1), &ToolEnv::host());
        let programs: Vec<_> = reqs.iter().map(|r| r.check.clone()).collect();
        assert_eq!(
            programs,
            [
                Precheck::Program("sh".into()),
                Precheck::Program("doris-no-such-compiler".into())
            ]
        );
        assert_eq!(reqs[0].needed_by(), "a: build");
        assert!(reqs[1].met.is_err());
        assert_eq!(reqs[1].needed_by(), "a: build, link");
    }
}

#[cfg(all(test, unix))]
mod run_tests {
    use super::*;
    use crate::cache;
    use crate::step::{Artefact, DISK, ExitCodes, MEMORY, STDOUT, THREADS, Threads, judge_by};
    use std::sync::{Arc, Mutex};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("doris-exec-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sh(script: &str) -> Invocation {
        Invocation::new("sh").arg("-c").arg(script)
    }

    /// A step that appends a line to `<root>/ran`, so runs can be counted,
    /// and writes its output.
    fn counted(root: &Path, name: &str, text: &str) -> Step {
        let dir = root.join("work").join(name);
        let script = format!("echo {name} >> ../../ran; echo {text} > out.txt");
        Step::exec(name, dir.clone(), sh(&script)).output("out", dir.join("out.txt"))
    }

    fn ran(root: &Path) -> Vec<String> {
        let text = fs::read_to_string(root.join("ran")).unwrap_or_default();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    }

    fn run_all(root: &Path, steps: &[Step]) -> Vec<StepReport> {
        validate(steps).unwrap();
        let cache = Cache::at(root.join("cache"), root, false);
        run_one(root, steps, &Limits::steps(4), &cache)
    }

    /// Run one job, named `test`.
    fn run_one(root: &Path, steps: &[Step], limits: &Limits, cache: &Cache) -> Vec<StepReport> {
        let jobs = [JobSteps {
            label: "test",
            steps,
        }];
        let ran = run(&Ui::new(root), &jobs, limits, Some(cache), &mut |_, _| {});
        ran.jobs.into_iter().next().unwrap()
    }

    #[test]
    fn a_running_step_is_asked_how_far_it_has_got() {
        let root = tmp("progress");
        let dir = root.join("work/slow");
        // What an earlier run left, which this run must not report.
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stdout.log"), "stale\n").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let step = Step::exec("slow", dir, sh("echo one; sleep 1.5; echo two; sleep 1.5"))
            .progress(Arc::new(move |dir: &Path| {
                let text = fs::read_to_string(dir.join("stdout.log")).ok()?;
                let last = text.lines().last()?.to_owned();
                log.lock().unwrap().push(last.clone());
                Some(Progress {
                    text: last,
                    done: None,
                })
            }));
        let reports = run_all(&root, &[step]);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "never asked");
        assert!(seen.iter().all(|s| s == "one" || s == "two"), "{seen:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_fail_pattern_fails_and_a_missing_pass_pattern_is_a_step_error() {
        let root = tmp("patterns");
        let step = |name: &str, script: &str| {
            let dir = root.join("work").join(name);
            Step::exec(name, dir.clone(), sh(script)).output("log", dir.join("tool.log"))
        };
        let mut failing = step("failing", "echo 'Error: bad' > tool.log; echo done");
        failing.fail_patterns = vec![Pattern::regex("log", "^Error:")];
        failing.pass_patterns = vec![Pattern::text(STDOUT, "done")];
        // The pattern is anchored to a line, so this is no match.
        let mut clean = step("clean", "echo 'no Error: here' > tool.log; echo done");
        clean.fail_patterns = failing.fail_patterns.clone();
        // A pass pattern can be looked for in any output.
        let mut crashed = step("crashed", "echo 'Error: bad' > tool.log");
        crashed.fail_patterns = failing.fail_patterns.clone();
        crashed.pass_patterns = vec![Pattern::text("log", "Thank you for using")];
        // A step error from the judge wins over a failure from a pattern.
        let mut judged = step("judged", "echo 'Error: bad' > tool.log");
        judged.fail_patterns = failing.fail_patterns.clone();
        judged.judge = Some(judge_by(|_, _| {
            Outcome::StepError("the judge could not tell".into())
        }));

        let reports = run_all(&root, &[failing, clean, crashed, judged]);
        let log = root.join("work/failing/tool.log");
        assert_eq!(
            reports[0].outcome,
            Outcome::Failed(format!(
                "`^Error:` in its log: Error: bad; see {}",
                log.display()
            ))
        );
        assert_eq!(reports[1].outcome, Outcome::Passed);
        let Outcome::StepError(message) = &reports[2].outcome else {
            panic!("{:?}", reports[2].outcome);
        };
        assert!(
            message.starts_with("exited with code 0 without `Thank you for using` in its log"),
            "{message}"
        );
        assert_eq!(
            reports[3].outcome,
            Outcome::StepError("the judge could not tell".into())
        );

        // A pattern must compile and name an output of the step.
        let mut bad = step("bad", "true");
        bad.fail_patterns = vec![Pattern::regex("log", "(")];
        let e = validate(&[bad]).unwrap_err();
        assert!(
            format!("{e:#}").starts_with("step `bad`: pattern `(`: "),
            "{e:#}"
        );
        let mut bad = step("bad", "true");
        bad.pass_patterns = vec![Pattern::text("report", "x")];
        assert_eq!(
            validate(&[bad]).unwrap_err().to_string(),
            "step `bad` has a pattern for `report`, which is not one of its outputs, `stdout` or `stderr`"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_can_run_after_a_failure_but_not_after_a_step_error() {
        let root = tmp("afterfail");
        let steps = |script: &str| {
            let mut run = counted(&root, "run", "x");
            if let Action::Exec(inv) = &mut run.action {
                *inv = sh(&format!(
                    "echo run >> ../../ran; echo x > out.txt; {script}"
                ));
            }
            run.complete_on = ExitCodes::Only(vec![0, 3]);
            run.judge = Some(judge_by(|code, _| match code {
                0 => Outcome::Passed,
                n => Outcome::Failed(format!("{n} failing tests")),
            }));
            let out = run.artefact("out");
            let mut report = counted(&root, "report", "r").reads(&out);
            report.run_after_fail = true;
            let after = counted(&root, "after", "a").reads(&out);
            vec![run, report, after]
        };
        let labels = |reports: &[StepReport]| -> Vec<&'static str> {
            reports.iter().map(|r| r.outcome.label()).collect()
        };
        // After a failure, only the step that asks to runs.
        let failed = run_all(&root, &steps("exit 3"));
        assert_eq!(labels(&failed), ["failed", "passed", "skipped"]);
        assert_eq!(ran(&root), ["report", "run"]);
        // The failure and what ran after it are both cached, and `doris
        // plan` knows it.
        let again = run_all(&root, &steps("exit 3"));
        assert_eq!(labels(&again), ["failed", "passed", "skipped"]);
        assert!(again[0].cached && again[1].cached);
        let cache = Cache::at(root.join("cache"), &root, false);
        let status = cache_status(&steps("exit 3"), &cache);
        assert!(matches!(status[1], CacheStatus::Hit(_)));
        assert!(matches!(status[2], CacheStatus::Unknown));
        // A step that did not complete has nothing to report on.
        let errored = run_all(&root, &steps("exit 9"));
        assert_eq!(labels(&errored), ["step error", "skipped", "skipped"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_path_into_another_steps_directory_needs_the_dependency() {
        let root = tmp("paths");
        let a = counted(&root, "a", "x");
        let out = a.artefact("out");
        let dir = root.join("work").join("b");
        let reader = |name: &str| {
            Step::exec(
                name,
                dir.clone(),
                sh("true").arg(format!("--in={}", out.path.display())),
            )
        };
        // Reading the artefact is the dependency.
        let b = reader("b").reads(&out);
        assert_eq!(b.deps, ["a"]);
        validate(&[counted(&root, "a", "x"), b]).unwrap();
        // So is running after a step that runs after it.
        let mid = counted(&root, "mid", "x").after("a");
        validate(&[counted(&root, "a", "x"), mid, reader("b").after("mid")]).unwrap();
        // Naming the path alone is caught.
        let e = validate(&[counted(&root, "a", "x"), reader("b")]).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!(
                "step `b` names `--in={}`, in the directory of step `a`, which it does not run after: read the artefact, so that it does",
                out.path.display()
            )
        );
        // A directory that only starts with the same text is another one.
        let other = Step::exec(
            "b",
            dir.clone(),
            sh("true").arg(root.join("work/ab").display().to_string()),
        );
        validate(&[counted(&root, "a", "x"), other]).unwrap();
        // An artefact must be an output its step declares.
        let mut stale = out.clone();
        stale.name = "report".into();
        let e = validate(&[
            counted(&root, "a", "x"),
            reader("b").reads(&out).reads(&stale),
        ])
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "step `b` reads `a.report`, which is no output of a step"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_working_directory_is_cleaned_by_how_the_step_ended() {
        let root = tmp("tidy");
        let step = |name: &str, script: &str| {
            let dir = root.join("work").join(name);
            let mut s = Step::exec(
                name,
                dir.clone(),
                sh(&format!(
                    "echo x > out.txt; echo raw > raw.log; echo s > scratch.tmp; {script}"
                )),
            )
            .output("out", dir.join("out.txt"))
            .debug_output("raw", dir.join("raw.log"));
            s.complete_on = ExitCodes::Only(vec![0, 3]);
            s.judge = Some(judge_by(|code, _| match code {
                0 => Outcome::Passed,
                _ => Outcome::Failed("it failed".into()),
            }));
            s
        };
        let steps = || {
            vec![
                step("ok", "true"),
                step("bad", "exit 3"),
                step("broken", "exit 9"),
            ]
        };
        let files = |name: &str| {
            let mut names: Vec<String> = fs::read_dir(root.join("work").join(name))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names.join(" ")
        };
        let whole = "out.txt raw.log scratch.tmp stderr.log stdout.log";
        let cache = Cache::at(root.join("cache"), &root, false);
        let mut limits = Limits::steps(4);
        limits.clean = Clean {
            passed: true,
            failed: false,
        };
        // A step that passed leaves its outputs. One that failed or did not
        // complete is kept whole, and says why.
        run_one(&root, &steps(), &limits, &cache);
        assert_eq!(files("ok"), "out.txt");
        assert_eq!(files("bad"), format!(".doris-kept {whole}"));
        assert_eq!(files("broken"), format!(".doris-kept {whole}"));
        let kinds: Vec<Kind> = clean::kept(&root.join("work"))
            .iter()
            .map(|k| k.kind)
            .collect();
        assert_eq!(kinds, [Kind::Failed, Kind::Interrupted]);
        // With `dirs.keep_failed` off, a failure is cleaned like a pass.
        // It is in the cache, so it has to be asked to run again.
        limits.clean.failed = true;
        let rerun = Cache::at(root.join("cache"), &root, true);
        run_one(&root, &steps(), &limits, &rerun);
        assert_eq!(files("bad"), "out.txt");

        // A debug run takes nothing from an entry stored without the debug
        // outputs: the steps run again, are kept whole, and are stored
        // with them. Downstream keys don't change.
        let key = |c: &Cache| c.key(&steps()[0], &[]).unwrap();
        assert!(cache.lookup(&key(&cache)).unwrap().debug_outputs.is_empty());
        let mut debug = Cache::at(root.join("cache"), &root, false);
        debug.debug = true;
        limits.clean = Clean::NOTHING;
        let reports = run_one(&root, &steps(), &limits, &debug);
        assert!(!reports[0].cached && !reports[1].cached);
        assert_eq!(files("ok"), format!(".doris-kept {whole}"));
        let entry = debug.lookup(&key(&debug)).unwrap();
        assert_eq!(entry.debug_outputs.len(), 1);
        assert_eq!(entry.outputs.len(), 1);
        // The debug run's entries serve both kinds of run, and a debug run
        // restores the debug outputs too.
        fs::remove_dir_all(root.join("work")).unwrap();
        let reports = run_one(&root, &steps(), &limits, &debug);
        assert!(reports[0].cached && reports[1].cached);
        assert_eq!(files("ok"), "out.txt raw.log");
        fs::remove_dir_all(root.join("work")).unwrap();
        let reports = run_one(&root, &steps(), &limits, &cache);
        assert!(reports[0].cached);
        fs::remove_dir_all(root).unwrap();
    }

    /// A cache unit `compile` with two children: `run` writes a raw log,
    /// with `extra` run after it has, and `summarise` reduces the log to a
    /// summary, which is all the unit exports. Each child that runs adds a
    /// line to `<root>/ran`.
    fn unit(root: &Path, extra: &str) -> Step {
        let dir = root.join("work").join("compile");
        let ran = root.join("ran");
        let child = |name: &str, script: &str, out: &str| {
            let dir = dir.join(name);
            let script = format!("echo {name} >> {}; {script}", ran.display());
            Step::exec(name, dir.clone(), sh(&script)).output(out, dir.join(out))
        };
        let run = child(
            "run",
            &format!("echo \"at $$: 2 errors\" > raw.log; {extra}"),
            "raw.log",
        );
        let log = run.artefact("raw.log");
        let summarise = child(
            "summarise",
            "sed 's/^at [0-9]*: //' ../run/raw.log > summary.txt",
            "summary.txt",
        )
        .reads(&log);
        let summary = summarise.artefact("summary.txt");
        let mut unit = Step::unit("compile", dir, vec![run, summarise]).export(&summary);
        unit.fail_patterns = vec![Pattern::regex(
            "summarise.summary.txt",
            "^[1-9][0-9]* errors",
        )];
        unit
    }

    #[test]
    fn a_cache_unit_is_cached_whole_and_stores_only_what_it_exports() {
        let root = tmp("unit");
        let cache = Cache::at(root.join("cache"), &root, false);
        let mut limits = Limits::steps(4);
        limits.clean = Clean {
            passed: true,
            failed: true,
        };
        // A step after the unit reads what the unit exports.
        let steps = || {
            let unit = unit(&root, "true");
            let summary = unit.artefact("summarise.summary.txt");
            let report = counted(&root, "report", "r").reads(&summary);
            let mut report = report;
            report.run_after_fail = true;
            vec![unit, report]
        };
        validate(&steps()).unwrap();
        let first = run_one(&root, &steps(), &limits, &cache);
        // The children completed. The unit has the verdict, from its
        // export: the tool found errors, and the summary still was made.
        let summary = root.join("work/compile/summarise/summary.txt");
        assert_eq!(
            first[0].outcome,
            Outcome::Failed(format!(
                "`^[1-9][0-9]* errors` in its summarise.summary.txt: 2 errors; see {}",
                summary.display()
            ))
        );
        assert_eq!(first[1].outcome, Outcome::Passed);
        assert_eq!(ran(&root), ["report", "run", "summarise"]);
        // The raw log, which has a process ID in it, is scratch: it is
        // gone, and so is the journal. Only the export is stored.
        assert!(summary.exists());
        assert!(!root.join("work/compile/run").exists());
        assert!(!root.join("work/compile").join(JOURNAL).exists());
        let key = first[0].key.clone().unwrap();
        let entry = cache.lookup(&key).unwrap();
        assert_eq!(entry.outputs.len(), 1);
        assert_eq!(entry.outputs[0].name, "summarise.summary.txt");

        // The whole unit is taken from the cache: no child runs.
        fs::remove_dir_all(root.join("work")).unwrap();
        let second = run_one(&root, &steps(), &limits, &cache);
        assert!(second[0].cached && second[1].cached);
        assert_eq!(second[0].key.as_ref(), Some(&key));
        assert_eq!(fs::read_to_string(&summary).unwrap(), "2 errors\n");
        assert_eq!(ran(&root), ["report", "run", "summarise"]);
        // A change to a child is a change to the unit.
        assert_ne!(cache.key(&unit(&root, "echo more"), &[]).unwrap(), key);
        // It holds the most any child needs, not the sum.
        let mut wide = unit(&root, "true");
        if let Action::Unit(children) = &mut wide.action {
            if let Action::Exec(inv) = &mut children[0].action {
                *inv = inv.clone().threads(Threads::Count(4)).resource("dc", 1);
            }
        }
        let held = wide.resources(16);
        assert_eq!((held[THREADS], held["dc"]), (4, 1));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_interrupted_unit_starts_again_at_its_first_unfinished_child() {
        let root = tmp("resume");
        let cache = Cache::at(root.join("cache"), &root, false);
        let limits = Limits::steps(4);
        // `summarise` can't complete until the file it needs is there.
        let steps = || {
            let mut unit = unit(&root, "true");
            if let Action::Unit(children) = &mut unit.action {
                if let Action::Exec(inv) = &mut children[1].action {
                    *inv = sh(&format!(
                        "echo summarise >> {0}/ran; cat {0}/licence > summary.txt",
                        root.display()
                    ));
                }
            }
            unit.fail_patterns.clear();
            vec![unit]
        };
        let first = run_one(&root, &steps(), &limits, &cache);
        let Outcome::StepError(message) = &first[0].outcome else {
            panic!("{:?}", first[0].outcome);
        };
        assert!(
            message.starts_with("child `summarise`: exited with code 1"),
            "{message}"
        );
        // The first child's work is kept, with a journal of it.
        let journal = root.join("work/compile").join(JOURNAL);
        assert!(journal.exists());
        assert!(root.join("work/compile/run/raw.log").exists());
        assert_eq!(ran(&root), ["run", "summarise"]);

        // The next run does only what was not done.
        fs::write(root.join("licence"), "ok\n").unwrap();
        let second = run_one(&root, &steps(), &limits, &cache);
        assert_eq!(second[0].outcome, Outcome::Passed);
        assert!(!second[0].cached);
        assert_eq!(ran(&root), ["run", "summarise", "summarise"]);
        assert!(!journal.exists());

        // A journal of another key is of other work: everything runs.
        let rerun = Cache::at(root.join("cache"), &root, true);
        fs::write(&journal, r#"{"key": "other", "done": [["run", 0]]}"#).unwrap();
        run_one(&root, &steps(), &limits, &rerun);
        assert_eq!(
            ran(&root),
            ["run", "run", "summarise", "summarise", "summarise"]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cache_unit_has_the_only_verdict_and_holds_its_children() {
        let root = tmp("unitrules");
        let message = |change: &dyn Fn(&mut Step, &mut Vec<Step>)| {
            let mut unit = unit(&root, "true");
            let Action::Unit(mut children) =
                std::mem::replace(&mut unit.action, Action::Unit(vec![]))
            else {
                panic!("a unit");
            };
            change(&mut unit, &mut children);
            unit.action = Action::Unit(children);
            format!("{:#}", validate(&[unit]).unwrap_err())
        };
        assert_eq!(
            message(&|_, c| c[0].judge = Some(judge_by(|_, _| Outcome::Passed))),
            "cache unit `compile`: child `run` has a verdict of its own; only the unit has one"
        );
        assert_eq!(
            message(&|_, c| c[1].dir = root.join("work/elsewhere")),
            "cache unit `compile`: child `summarise` has a directory that is not in the unit's"
        );
        assert_eq!(
            message(&|_, c| c.clear()),
            "cache unit `compile`: it has no children"
        );
        assert_eq!(
            message(&|u, _| u.pass_patterns = vec![Pattern::text(STDOUT, "done")]),
            "cache unit `compile`: a unit's patterns are for what it exports, and `stdout` is not"
        );
        assert_eq!(
            message(&|_, c| c[1].deps.push("link".into())),
            "cache unit `compile`: step `summarise` depends on unknown step `link`"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_second_run_is_fully_cached() {
        let root = tmp("cached");
        let steps = |text: &str| {
            vec![
                counted(&root, "a", text),
                counted(&root, "b", "fixed").after("a"),
            ]
        };
        let first = run_all(&root, &steps("one"));
        assert!(
            first
                .iter()
                .all(|r| r.outcome == Outcome::Passed && !r.cached)
        );
        assert_eq!(ran(&root), ["a", "b"]);

        // Nothing runs again, even with the working directories gone.
        fs::remove_dir_all(root.join("work")).unwrap();
        let second = run_all(&root, &steps("one"));
        assert!(
            second
                .iter()
                .all(|r| r.outcome == Outcome::Passed && r.cached)
        );
        assert_eq!(ran(&root), ["a", "b"]);
        assert_eq!(first[1].key, second[1].key);
        let out = fs::read_to_string(root.join("work/b/out.txt")).unwrap();
        assert_eq!(out, "fixed\n");
        let statuses = cache_status(&steps("one"), &Cache::at(root.join("cache"), &root, false));
        assert!(statuses.iter().all(|s| matches!(s, CacheStatus::Hit(_))));

        // A changed step reruns, and so does what depends on its output.
        let third = run_all(&root, &steps("two"));
        assert!(third.iter().all(|r| !r.cached));
        assert_ne!(first[1].key, third[1].key);
        assert_eq!(ran(&root), ["a", "a", "b", "b"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_run_roots_what_it_uses_and_collection_keeps_it() {
        use crate::gc;
        let root = tmp("rooted");
        let dir = root.join("cache");
        let steps = |text: &str| {
            vec![
                counted(&root, "a", text),
                counted(&root, "b", text).after("a"),
            ]
        };
        let rooted = |steps: &[Step]| {
            let mut cache = Cache::at(dir.clone(), &root, false);
            let live = gc::LiveRoot::start(&dir, &root, vec![], ["test".to_owned()]).unwrap();
            cache.live = Some(live);
            run_one(&root, steps, &Limits::steps(4), &cache)
        };
        let collect = || {
            let o = gc::Options {
                dry_run: false,
                age: true,
                current: None,
                wait: false,
            };
            gc::tests::unheld(&dir, &gc::Settings::default(), &o).entries
        };
        // Entries stored outside any run have no root, and are collected.
        run_all(&root, &steps("unrooted"));
        assert_eq!(collect(), 2);

        let first = rooted(&steps("one"));
        let found = gc::find(&dir, "latest").unwrap();
        let keys: Vec<_> = first.iter().map(|r| r.key.clone().unwrap()).collect();
        assert_eq!(found.jobs[0].keys, keys.iter().cloned().collect());
        let b = cache::read_entry(&cache::entry_dir(&dir, &keys[1])).unwrap();
        assert_eq!(b.upstream, [keys[0].clone()]);
        // A hit roots the entry as a miss does, so a second run is cached
        // even after a collection.
        assert_eq!(collect(), 0);
        assert!(rooted(&steps("one")).iter().all(|r| r.cached));
        assert_eq!(gc::list(&dir, &gc::Settings::default()).len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unchanged_output_cuts_off_reruns_downstream() {
        let root = tmp("cutoff");
        // `a` changes but writes the same output, so `b` is still a hit.
        let steps = |comment: &str| {
            let dir = root.join("work/a");
            let script = format!("echo a >> ../../ran; echo same > out.txt # {comment}");
            vec![
                Step::exec("a", dir.clone(), sh(&script)).output("out", dir.join("out.txt")),
                counted(&root, "b", "x").after("a"),
            ]
        };
        run_all(&root, &steps("one"));
        let second = run_all(&root, &steps("two"));
        assert!(!second[0].cached);
        assert!(second[1].cached);
        assert_eq!(ran(&root), ["a", "a", "b"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn named_steps_rerun_and_a_run_need_not_store() {
        let root = tmp("rerun-steps");
        let steps = || {
            let dir = root.join("work/a");
            let script = "echo a >> ../../ran; echo same > out.txt";
            vec![
                Step::exec("a", dir.clone(), sh(script)).output("out", dir.join("out.txt")),
                counted(&root, "b", "x").after("a"),
                counted(&root, "c", "x"),
            ]
        };
        let limits = Limits::steps(1);
        let mut cache = Cache::at(root.join("cache"), &root, false);
        // Nothing is stored, but `b` still gets a key from `a`'s outputs.
        cache.store = false;
        let first = run_one(&root, &steps(), &limits, &cache);
        assert!(first.iter().all(|r| r.key.is_some()));
        let again = run_one(&root, &steps(), &limits, &cache);
        assert!(again.iter().all(|r| !r.cached));
        cache.store = true;
        run_one(&root, &steps(), &limits, &cache);
        assert_eq!(ran(&root), ["a", "a", "a", "b", "b", "b", "c", "c", "c"]);
        // Only `a` reruns: its output is the same, so `b` is still a hit.
        cache.rerun = crate::cache::Rerun::Steps(["a".to_owned()].into());
        let rerun = run_one(&root, &steps(), &limits, &cache);
        assert_eq!(
            rerun.iter().map(|r| r.cached).collect::<Vec<_>>(),
            [false, true, true]
        );
        assert_eq!(ran(&root).len(), 10);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failures_are_cached_and_volatile_steps_never_are() {
        let root = tmp("volatile");
        let steps = || {
            let mut fails = counted(&root, "fails", "x");
            fails.complete_on = ExitCodes::Any;
            fails.judge = Some(judge_by(|_, _| Outcome::Failed("bad".into())));
            let mut random = counted(&root, "random", "x");
            random.volatile = true;
            vec![fails, random, counted(&root, "after", "x").after("random")]
        };
        run_all(&root, &steps());
        let second = run_all(&root, &steps());
        assert_eq!(second[0].outcome, Outcome::Failed("bad".into()));
        assert!(second[0].cached);
        // Nothing downstream of a volatile step is cached either.
        assert!(!second[1].cached && second[1].key.is_none());
        assert!(!second[2].cached && second[2].key.is_none());
        assert_eq!(ran(&root), ["after", "after", "fails", "random", "random"]);
        fs::remove_dir_all(root).unwrap();
    }

    /// A step that sleeps, holding `count` of the pool `lic`.
    fn licensed(root: &Path, job: &str, name: &str, count: u64) -> Step {
        let dir = root.join("work").join(job).join(name);
        let inv = sh("sleep 0.4; echo done > out.txt").resource("lic", count);
        Step::exec(name, dir.clone(), inv).output("out", dir.join("out.txt"))
    }

    fn pool(size: u64) -> Limits {
        Limits {
            steps: 8,
            pools: [("lic".to_owned(), size)].into(),
            disk: None,
            clean: Clean::NOTHING,
            enforce: Enforce::Off,
            cgroup: None,
            pin: false,
            measure: Measure::Off,
            licences: Licences::default(),
        }
    }

    /// How a run used the pool `name`.
    fn used<'a>(ran: &'a Run, name: &str) -> &'a PoolUse {
        let pool = ran.metrics.pools.iter().find(|p| p.name == name);
        pool.unwrap_or_else(|| panic!("no step held any of `{name}`"))
    }

    #[test]
    fn a_pool_limits_the_steps_that_hold_it_across_jobs() {
        let root = tmp("pool");
        let cache = Cache::at(root.join("cache"), &root, false);
        // The steps differ, or the second would wait and then be cached.
        let a = [licensed(&root, "a", "sim", 1), counted(&root, "free", "x")];
        let b = [licensed(&root, "b", "sim-b", 1)];
        let jobs = [
            JobSteps {
                label: "a",
                steps: &a,
            },
            JobSteps {
                label: "b",
                steps: &b,
            },
        ];
        let mut finished = Vec::new();
        let mut note = |j: usize, reports: &[StepReport]| finished.push((j, reports.len()));
        let ran = run(&Ui::new(&root), &jobs, &pool(1), Some(&cache), &mut note);
        let passed = |r: &StepReport| r.outcome == Outcome::Passed;
        assert!(ran.jobs.iter().flatten().all(passed));
        // The jobs ran together, but the two steps that hold the pool ran
        // one after the other, and the second waited for the first.
        assert!(ran.metrics.peak_steps >= 2);
        let lic = used(&ran, "lic");
        assert_eq!(lic.size, Some(1));
        assert_eq!((lic.peak, lic.steps), (1, 2));
        assert!(lic.waited >= Duration::from_millis(300), "{:?}", lic.waited);
        let timing = |j: usize, s: usize| ran.jobs[j][s].timing.clone().unwrap();
        // Which of the two got the pool first is not decided.
        let (mut first, mut second) = (timing(0, 0), timing(1, 0));
        if second.started < first.started {
            std::mem::swap(&mut first, &mut second);
        }
        assert!(second.started >= first.ended);
        assert_eq!(second.waited, lic.waited);
        let held = |pools: &[(&str, u64)]| -> BTreeMap<String, u64> {
            pools.iter().map(|(p, n)| (p.to_string(), *n)).collect()
        };
        assert_eq!(second.resources, held(&[("lic", 1), ("threads", 1)]));
        // A step that holds nothing is not held back.
        assert!(timing(0, 1).waited < Duration::from_millis(300));
        assert_eq!(timing(0, 1).resources, held(&[("threads", 1)]));
        finished.sort();
        assert_eq!(finished, [(0, 2), (1, 1)]);

        // From the cache, a step holds nothing.
        let again = run(
            &Ui::new(&root),
            &jobs,
            &pool(1),
            Some(&cache),
            &mut |_, _| {},
        );
        assert!(again.jobs.iter().flatten().all(|r| r.cached));
        assert!(again.metrics.pools.is_empty());
        assert!(
            again.jobs[1][0]
                .timing
                .clone()
                .unwrap()
                .resources
                .is_empty()
        );

        // With room for both, they run together.
        let cache = Cache::at(root.join("cache"), &root, true);
        let both = run(
            &Ui::new(&root),
            &jobs,
            &pool(2),
            Some(&cache),
            &mut |_, _| {},
        );
        assert_eq!(used(&both, "lic").peak, 2);
        // And a pool that is given no size is not limited.
        let free = Limits::steps(8);
        let unlimited = run(&Ui::new(&root), &jobs, &free, Some(&cache), &mut |_, _| {});
        assert_eq!(used(&unlimited, "lic").peak, 2);
        assert_eq!(used(&unlimited, "lic").size, None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_that_needs_more_than_a_pool_has_never_starts() {
        let root = tmp("pool-small");
        let steps = [
            licensed(&root, "a", "sim", 2),
            counted(&root, "after", "x").after("sim"),
        ];
        let e = pool(1).check([("a", &steps[..])]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a: step `sim` needs 2 of resource pool `lic`, which has 1"
        );
        assert!(pool(2).check([("a", &steps[..])]).is_ok());
        assert!(Limits::steps(1).check([("a", &steps[..])]).is_ok());
        // Run all the same, it is a setup error, and the run ends.
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &steps, &pool(1), &cache);
        assert!(matches!(&reports[0].outcome, Outcome::SetupError(m) if m.contains("which has 1")));
        assert_eq!(reports[1].outcome, Outcome::Skipped);
        assert!(reports[1].timing.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_step_limit_holds_steps_back() {
        let root = tmp("step-limit");
        let cache = Cache::at(root.join("cache"), &root, false);
        let slow = |name: &str| Step::exec(name, root.join("work").join(name), sh("sleep 0.3"));
        let steps = [slow("a"), slow("b")];
        let jobs = [JobSteps {
            label: "test",
            steps: &steps,
        }];
        let ran = run(
            &Ui::new(&root),
            &jobs,
            &Limits::steps(1),
            Some(&cache),
            &mut |_, _| {},
        );
        assert_eq!(ran.metrics.peak_steps, 1);
        assert!(ran.metrics.waited >= Duration::from_millis(250));
        assert!(ran.metrics.wall >= Duration::from_millis(600));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn measures_what_a_step_and_its_children_used() {
        let root = tmp("usage");
        let cache = Cache::at(root.join("cache"), &root, false);
        // The work is done by a child of the command, which waits for it.
        let busy = "sh -c 'i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done'; true";
        let steps = [
            Step::exec("busy", root.join("work/busy"), sh(busy)),
            Step::in_process("inside", root.join("work/inside"), Box::new(|_| Ok(()))),
        ];
        let reports = run_one(&root, &steps, &Limits::steps(2), &cache);
        let timing = reports[0].timing.clone().unwrap();
        let usage = timing.usage.unwrap();
        assert!(usage.cpu >= Duration::from_millis(20), "{usage:?}");
        assert!(usage.max_rss >= 256 * 1024, "{usage:?}");
        assert!(usage.cpu <= reports[0].elapsed * 2, "{usage:?}");
        assert!(timing.ended >= timing.started + usage.cpu / 2);
        // A step run in-process starts no process to measure.
        assert!(reports[1].timing.clone().unwrap().usage.is_none());
        // Nor does one taken from the cache.
        let again = run_one(&root, &steps, &Limits::steps(2), &cache);
        assert!(again[0].cached && again[0].timing.clone().unwrap().usage.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_two_jobs_share_runs_once() {
        let root = tmp("twin");
        let cache = Cache::at(root.join("cache"), &root, false);
        // The same step in each job's own directory, so with the same key.
        let shared = |job: &str| {
            let dir = root.join("work").join(job).join("model");
            let script = "echo model >> ../../../ran; sleep 0.3; echo built > out.txt";
            Step::exec("model", dir.clone(), sh(script)).output("out", dir.join("out.txt"))
        };
        let (a, b) = ([shared("a")], [shared("b")]);
        let jobs = [
            JobSteps {
                label: "a",
                steps: &a,
            },
            JobSteps {
                label: "b",
                steps: &b,
            },
        ];
        let ran_jobs = run(
            &Ui::new(&root),
            &jobs,
            &Limits::steps(4),
            Some(&cache),
            &mut |_, _| {},
        );
        // Which job runs it is not decided.
        let (mut first, mut second) = (&ran_jobs.jobs[0][0], &ran_jobs.jobs[1][0]);
        if first.cached {
            std::mem::swap(&mut first, &mut second);
        }
        assert_eq!(first.outcome, Outcome::Passed);
        assert_eq!(second.outcome, Outcome::Passed);
        assert!(!first.cached && second.cached);
        assert_eq!(first.key, second.key);
        assert_eq!(ran(&root), ["model"]);
        for job in ["a", "b"] {
            let out = root.join("work").join(job).join("model/out.txt");
            assert_eq!(fs::read_to_string(out).unwrap(), "built\n");
        }
        // The wait is the second step's, and is not put down to `-j`.
        let waited = second.timing.clone().unwrap().waited;
        assert!(waited >= Duration::from_millis(200), "{waited:?}");
        assert!(ran_jobs.metrics.waited < Duration::from_millis(200));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_that_takes_every_thread_runs_alone_and_is_told_how_many() {
        let root = tmp("threads");
        let cache = Cache::at(root.join("cache"), &root, false);
        let dir = root.join("work/build");
        let slow = |name: &str, seconds: &str| {
            let script = format!("sleep {seconds}");
            Step::exec(name, root.join("work").join(name), sh(&script))
        };
        // `sh -c SCRIPT sh N`: the script's `$1` is the thread count.
        let build = sh("sleep 0.2; echo $1 > out.txt")
            .arg("sh")
            .arg(Arg::threads("jobs="))
            .threads(Threads::All);
        let steps = [
            slow("small", "0.8"),
            // Ready while `small` has one of the four threads.
            slow("first", "0.1"),
            Step::exec("build", dir.clone(), build)
                .output("out", dir.join("out.txt"))
                .after("first"),
            // Ready while `build` is waiting, with three threads free.
            slow("second", "0.4"),
            slow("late", "0.1").after("second"),
        ];
        let limits = Limits {
            steps: 8,
            pools: [(THREADS.to_owned(), 4)].into(),
            disk: None,
            clean: Clean::NOTHING,
            enforce: Enforce::Off,
            cgroup: None,
            pin: false,
            measure: Measure::Off,
            licences: Licences::default(),
        };
        let reports = run_one(&root, &steps, &limits, &cache);
        assert!(reports.iter().all(|r| r.outcome == Outcome::Passed));
        assert_eq!(fs::read_to_string(dir.join("out.txt")).unwrap(), "jobs=4\n");
        let timing = |i: usize| reports[i].timing.clone().unwrap();
        let (small, build, late) = (timing(0), timing(2), timing(4));
        assert_eq!(build.resources[THREADS], 4);
        assert_eq!(small.resources[THREADS], 1);
        // It waits for the step that has a thread, and a step that is ready
        // later doesn't take a thread that is free from under it.
        assert!(build.started >= small.ended);
        assert!(late.started >= build.ended);
        // The count is not part of the key: another machine's is a hit.
        let other = Limits {
            pools: [(THREADS.to_owned(), 2)].into(),
            ..limits
        };
        assert!(run_one(&root, &steps, &other, &cache)[2].cached);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn memory_and_disk_are_pools_counted_in_bytes() {
        let root = tmp("bytes");
        let cache = Cache::at(root.join("cache"), &root, false);
        let holding = |name: &str, pool: &str, bytes: u64| {
            let mut step = Step::exec(name, root.join("work").join(name), sh("sleep 0.3"));
            step.holds.insert(pool.to_owned(), bytes);
            step
        };
        // Two steps that each need more than half the memory run in turn.
        let steps = [holding("a", MEMORY, 3 << 30), holding("b", MEMORY, 3 << 30)];
        let limits = Limits {
            steps: 8,
            pools: [(MEMORY.to_owned(), 4 << 30)].into(),
            disk: Some(root.clone()),
            clean: Clean::NOTHING,
            enforce: Enforce::Off,
            cgroup: None,
            pin: false,
            measure: Measure::Off,
            licences: Licences::default(),
        };
        let jobs = [JobSteps {
            label: "test",
            steps: &steps,
        }];
        let ran = run(
            &Ui::new(&root),
            &jobs,
            &limits,
            Some(&cache),
            &mut |_, _| {},
        );
        let memory = used(&ran, MEMORY);
        assert_eq!((memory.peak, memory.steps), (3 << 30, 2));
        assert!(memory.waited >= Duration::from_millis(250));
        let big = [holding("big", MEMORY, 8 << 30)];
        assert_eq!(
            limits.check([("j", &big[..])]).unwrap_err().to_string(),
            "j: step `big` needs 8.0G of resource pool `memory`, which has 4.0G"
        );

        // With no size of its own, the disk pool is the space that is free.
        let free = free_space(&root).unwrap();
        assert_eq!(limits.size(DISK), Some(free));
        let fits = [holding("fits", DISK, 1)];
        assert!(limits.check([("j", &fits[..])]).is_ok());
        assert_eq!(
            run_one(&root, &fits, &limits, &cache)[0].outcome,
            Outcome::Passed
        );
        let huge = [holding("huge", DISK, u64::MAX / 2)];
        let e = limits.check([("j", &huge[..])]).unwrap_err().to_string();
        assert!(e.contains("of resource pool `disk`, which has"), "{e}");
        // A directory that is yet to be made is on its parent's filesystem.
        assert!(free_space(&root.join("not/made/yet")).is_some());
        assert!(total_memory().unwrap() > 1 << 20);
        fs::remove_dir_all(root).unwrap();
    }

    /// A step whose command exits 0 after `command`, with one service that
    /// listens on its port and then runs `after_listening`.
    fn with_service(root: &Path, command: &str, after_listening: &str, stop: StopRule) -> Step {
        let dir = root.join("work/run");
        let serve = Invocation::new("sh")
            .arg("-c")
            .arg(format!(
                "echo $$ > svc.pid; socat TCP-LISTEN:$PORT,fork /dev/null & sleep 0.5; {after_listening}"
            ))
            .env("PORT", Arg::port("p"));
        Step::exec("run", dir, sh(command)).service(Service {
            ready_timeout: Duration::from_secs(10),
            stop,
            ..Service::new("svc", "p", serve)
        })
    }

    #[test]
    fn a_service_can_be_ready_by_a_file_or_a_line_of_its_log() {
        let root = tmp("ready");
        let step = |name: &str, ready: Ready, serve: &str| {
            let dir = root.join("work").join(name);
            Step::exec(name, dir, sh("cat ready.txt")).service(Service {
                ready,
                ready_timeout: Duration::from_secs(3),
                // It ignores SIGTERM for no longer than this.
                stop_timeout: Duration::from_millis(300),
                ..Service::new("svc", "p", sh(serve))
            })
        };
        let serve = "sleep 0.3; echo up > ready.txt; echo 'server: ready on 1234'; sleep 30";
        let file = root.join("work/file/ready.txt");
        let by_file = step("file", Ready::File(file), serve);
        let by_log = step("log", Ready::Log("^server: ready on [0-9]+$".into()), serve);
        // The command reads what the service wrote, so it started after.
        let reports = run_all(&root, &[by_file, by_log]);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        assert_eq!(reports[1].outcome, Outcome::Passed);
        // One that never says so is a setup error, naming what was awaited.
        let never = step("never", Ready::Log("^listening$".into()), "sleep 30");
        let mut never = never;
        never.services[0].ready_timeout = Duration::from_millis(300);
        let Outcome::SetupError(message) = outcome_of(&root, never) else {
            panic!("a service that is never ready is a setup error");
        };
        assert!(
            message.starts_with("service `svc` had not logged `^listening$` after 300ms; see "),
            "{message}"
        );
        // A service that ignores SIGTERM is killed after its own timeout.
        let stubborn = step(
            "stubborn",
            Ready::Log("ready".into()),
            "trap '' TERM; echo ready; echo x > ready.txt; while :; do sleep 0.1; done",
        );
        let t = Instant::now();
        let Outcome::StepError(message) = outcome_of(&root, stubborn) else {
            panic!("a service that had to be killed is a step error");
        };
        assert!(
            message.contains("had not exited 300ms after SIGTERM and was killed"),
            "{message}"
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        fs::remove_dir_all(root).unwrap();
    }

    fn outcome_of(root: &Path, step: Step) -> Outcome {
        run_all(root, &[step]).remove(0).outcome
    }

    #[test]
    fn enforced_memory_stops_a_step_that_uses_more_than_it_holds() {
        // Only where a user systemd manager answers, as on a desktop.
        let manager = Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !manager.is_ok_and(|s| s.success()) || which(Path::new("systemd-run")).is_none() {
            return;
        }
        let root = tmp("enforce");
        let step = |name: &str, script: &str| {
            let mut s = Step::exec(name, root.join("work").join(name), sh(script));
            s.holds.insert(MEMORY.to_owned(), 64 << 20);
            s
        };
        // It reads its own cgroup's limit, from inside the slice.
        let small = step(
            "small",
            "cat /sys/fs/cgroup$(dirname $(cut -d: -f3 /proc/self/cgroup))/memory.max",
        );
        let big = step(
            "big",
            "x=$(head -c 400000000 /dev/zero | tr '\\0' a); echo ${#x}",
        );
        let mut limits = Limits::steps(2);
        limits.enforce = Enforce::Systemd;
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &[small, big], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        let stdout = fs::read_to_string(root.join("work/small/stdout.log")).unwrap_or_default();
        assert_eq!(stdout.trim(), (64u64 << 20).to_string());
        match &reports[1].outcome {
            Outcome::StepError(m) => {
                assert!(m.starts_with("used more than the 64.0M of memory"), "{m}")
            }
            other => panic!("{other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn enforced_steps_get_arguments_with_a_dollar_as_they_are() {
        // Only where a user systemd manager answers, as on a desktop.
        let manager = Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !manager.is_ok_and(|s| s.success()) || which(Path::new("systemd-run")).is_none() {
            return;
        }
        let root = tmp("dollar");
        // Verilator expands `$UVM_HOME/src/uvm_pkg.sv` itself. systemd-run
        // must not, or the argument is gone.
        let step = Step::exec(
            "print",
            root.join("work/print"),
            Invocation::new("printf").args(["%s\\n", "$HOME/x", "${HOME}"]),
        );
        let mut limits = Limits::steps(1);
        limits.enforce = Enforce::Systemd;
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &[step], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        let stdout = fs::read_to_string(root.join("work/print/stdout.log")).unwrap();
        assert_eq!(stdout, "$HOME/x\n${HOME}\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn enforced_disk_stops_a_step_that_writes_more_than_it_holds() {
        let manager = Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !manager.is_ok_and(|s| s.success()) || which(Path::new("systemd-run")).is_none() {
            return;
        }
        let root = tmp("enforce-disk");
        let step = |name: &str, script: &str| {
            let mut s = Step::exec(name, root.join("work").join(name), sh(script));
            s.holds.insert(DISK.to_owned(), 1 << 20);
            s
        };
        let small = step("small", "head -c 100000 /dev/urandom > out.bin");
        // Too quick to be caught while it runs: it is measured at the end.
        let big = step("big", "head -c 4000000 /dev/urandom > out.bin");
        // Caught while it runs, and stopped long before it would end.
        let slow = step("slow", "head -c 4000000 /dev/urandom > out.bin; sleep 60");
        let mut limits = Limits::steps(3);
        limits.enforce = Enforce::Systemd;
        let cache = Cache::at(root.join("cache"), &root, false);
        let t = Instant::now();
        let reports = run_one(&root, &[small, big, slow], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        for r in &reports[1..] {
            match &r.outcome {
                Outcome::StepError(m) => {
                    assert!(m.contains("more than the 1.0M of disk it holds"), "{m}")
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(t.elapsed() < Duration::from_secs(30));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_measured_step_counts_all_its_processes_at_once() {
        let manager = Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !manager.is_ok_and(|s| s.success()) || which(Path::new("systemd-run")).is_none() {
            return;
        }
        let root = tmp("measure");
        // Two processes, each holding 100M and keeping a CPU busy for 3
        // seconds, at the same time, and a file of 2M.
        let one = "x=$(head -c 100000000 /dev/zero | tr '\\0' a); \
                   end=$(($(date +%s) + 3)); while [ $(date +%s) -lt $end ]; do :; done; \
                   echo ${#x} > /dev/null";
        let script = format!("head -c 2000000 /dev/urandom > out.bin; ({one}) & ({one}) & wait");
        let step = Step::exec("both", root.join("work/both"), sh(&script));
        let mut limits = Limits::steps(1);
        limits.measure = Measure::Systemd;
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &[step], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        let timing = reports[0].timing.as_ref().unwrap();
        let m = timing.measured.clone().expect("measured");
        let rss = timing.usage.unwrap().max_rss;
        let peak = m.memory_peak.unwrap();
        // The largest process is one of them; the step is both.
        assert!(rss < 250 << 20, "{rss}");
        assert!(peak > 300 << 20, "{peak} {rss}");
        let busy = m.parallelism.unwrap();
        assert!((1.3..2.5).contains(&busy), "{busy}");
        assert!(m.parallelism_p95.unwrap() > busy * 0.8, "{m:?}");
        assert!(m.disk_peak >= 2_000_000, "{m:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn each_part_of_a_step_with_services_is_measured_on_its_own() {
        let manager = Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let systemd =
            manager.is_ok_and(|s| s.success()) && which(Path::new("systemd-run")).is_some();
        // Without systemd, only where doris may make cgroups: see
        // `enforced_cgroup_limits_memory_without_systemd`.
        let cgroup = crate::enforce::check_cgroup(None).is_ok();
        for (way, can) in [(Measure::Systemd, systemd), (Measure::Cgroup, cgroup)] {
            if !can {
                continue;
            }
            let root = tmp("parts");
            let dir = root.join("work/run");
            // The service holds 100M and keeps a CPU busy until it is
            // stopped; the command only waits.
            let serve = sh("x=$(head -c 100000000 /dev/zero | tr '\\0' a); touch up; \
                 trap 'echo ${#x} > /dev/null; exit 0' TERM; while :; do :; done");
            let service = Service {
                ready: Ready::File(dir.join("up")),
                ready_timeout: Duration::from_secs(10),
                ..Service::new("busy", "p", serve)
            };
            let step = Step::exec("run", dir, sh("sleep 2")).service(service);
            let mut limits = Limits::steps(1);
            limits.measure = way;
            let cache = Cache::at(root.join("cache"), &root, false);
            let reports = run_one(&root, &[step], &limits, &cache);
            assert_eq!(reports[0].outcome, Outcome::Passed, "{way:?}");
            let timing = reports[0].timing.as_ref().unwrap();
            let names: Vec<Option<&str>> =
                timing.parts.iter().map(|p| p.service.as_deref()).collect();
            assert_eq!(names, [None, Some("busy")]);
            let m = |i: usize| timing.parts[i].measured.clone().expect("measured");
            let (command, service) = (m(0), m(1));
            let (small, big) = (command.memory_peak.unwrap(), service.memory_peak.unwrap());
            assert!(small < 50 << 20, "{way:?} {command:?}");
            assert!(big > 150 << 20, "{way:?} {service:?}");
            assert!(service.parallelism.unwrap() > 0.5, "{way:?} {service:?}");
            assert!(command.parallelism.unwrap() < 0.2, "{way:?} {command:?}");
            // The step is both.
            let step = timing.measured.as_ref().unwrap();
            assert!(step.memory_peak.unwrap() >= big, "{way:?} {step:?}");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_step_over_its_memory_says_which_part_was_killed() {
        let manager = Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !manager.is_ok_and(|s| s.success()) || which(Path::new("systemd-run")).is_none() {
            return;
        }
        let root = tmp("part-oom");
        let dir = root.join("work/run");
        // The limit is the step's, 64M, and the service takes more. The
        // kernel kills by score, not by who went over, and under load it
        // has killed the command as well: the service raises its own score
        // so the kernel kills it first.
        let serve = sh("echo 1000 > /proc/self/oom_score_adj; touch up; \
             x=$(head -c 400000000 /dev/zero | tr '\\0' a); sleep 30");
        let service = Service {
            ready: Ready::File(dir.join("up")),
            ready_timeout: Duration::from_secs(10),
            ..Service::new("hog", "p", serve)
        };
        let mut step = Step::exec("run", dir, sh("sleep 10")).service(service);
        step.holds.insert(MEMORY.to_owned(), 64 << 20);
        let mut limits = Limits::steps(1);
        limits.enforce = Enforce::Systemd;
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &[step], &limits, &cache);
        match &reports[0].outcome {
            Outcome::StepError(m) => assert!(
                m.starts_with("used more than the 64.0M of memory it holds, and was killed (its service `hog`)"),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
        let parts = &reports[0].timing.as_ref().unwrap().parts;
        let killed: Vec<bool> = parts
            .iter()
            .map(|p| p.measured.as_ref().is_some_and(|m| m.killed_for_memory))
            .collect();
        assert_eq!(killed, [false, true]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn enforced_cgroup_limits_memory_without_systemd() {
        // Only where doris is alone in a cgroup delegated to it, as in a
        // container, or in `systemd-run --user --scope -p Delegate=yes
        // cargo test enforced_cgroup`.
        let own = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let Some(own) = own.lines().find_map(|l| l.strip_prefix("0::")) else {
            return;
        };
        let own = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/'));
        let procs = fs::read_to_string(own.join("cgroup.procs")).unwrap_or_default();
        let alone = procs
            .split_whitespace()
            .eq([std::process::id().to_string().as_str()]);
        if !alone || crate::enforce::check_cgroup(None).is_err() {
            return;
        }
        let root = tmp("enforce-cgroup");
        let step = |name: &str, script: &str| {
            let inv = sh(script).threads(Threads::Count(2));
            let mut s = Step::exec(name, root.join("work").join(name), inv);
            s.holds.insert(MEMORY.to_owned(), 64 << 20);
            s
        };
        let small = step(
            "small",
            "d=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup); cat $d/memory.max $d/cpu.max",
        );
        let big = step(
            "big",
            "x=$(head -c 400000000 /dev/zero | tr '\\0' a); echo ${#x}",
        );
        let mut limits = Limits::steps(2);
        limits.enforce = Enforce::Cgroup;
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &[small, big], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        let stdout = fs::read_to_string(root.join("work/small/stdout.log")).unwrap_or_default();
        assert_eq!(stdout, format!("{}\n200000 100000\n", 64u64 << 20));
        match &reports[1].outcome {
            Outcome::StepError(m) => {
                assert!(m.starts_with("used more than the 64.0M of memory"), "{m}")
            }
            other => panic!("{other:?}"),
        }
        // The steps' cgroups are gone; doris is in the leaf.
        let left: Vec<String> = fs::read_dir(&own)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["doris_leaf"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn pinned_steps_run_on_cpus_of_their_own() {
        let cpus = crate::sys::allowed_cpus();
        if cpus.len() < 2 {
            return;
        }
        let root = tmp("pin");
        let step = |name: &str, threads| {
            let script = "grep Cpus_allowed_list /proc/self/status | cut -f2; sleep 0.3";
            let inv = sh(script).threads(Threads::Count(threads));
            Step::exec(name, root.join("work").join(name), inv)
        };
        let mut limits = Limits::steps(2);
        limits.pools.insert(THREADS.to_owned(), 2);
        limits.pin = true;
        let cache = Cache::at(root.join("cache"), &root, false);
        let reports = run_one(&root, &[step("a", 1), step("b", 1)], &limits, &cache);
        assert!(reports.iter().all(|r| r.outcome == Outcome::Passed));
        let read = |name: &str| {
            fs::read_to_string(root.join("work").join(name).join("stdout.log")).unwrap()
        };
        // Side by side, each has one of the first two CPUs.
        let mut got = [read("a"), read("b")];
        got.sort();
        assert_eq!(got, [format!("{}\n", cpus[0]), format!("{}\n", cpus[1])]);
        // Once one ends, its CPU is given to the next.
        let reports = run_one(&root, &[step("c", 2)], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        let both = crate::enforce::cpu_list(&cpus[..2]);
        assert_eq!(read("c"), format!("{both}\n"));
        // A pool larger than the CPUs can't be pinned.
        limits
            .pools
            .insert(THREADS.to_owned(), cpus.len() as u64 + 1);
        let e = limits.check([("j", &[][..])]).unwrap_err().to_string();
        assert!(e.contains("more than the"), "{e}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_service_has_ports_inputs_and_outputs_of_its_own() {
        let root = tmp("svc-io");
        let dir = root.join("work/run");
        fs::write(root.join("seed.txt"), "1\n").unwrap();
        // The service writes its output only when it is stopped, as a
        // simulator writes its coverage.
        let serve = sh(&format!(
            "trap 'echo \"$A $B\" > ports.txt; exit 0' TERM; cat {} > /dev/null; touch up; while :; do sleep 0.05; done",
            root.join("seed.txt").display()
        ))
        .env("A", Arg::port("a"))
        .env("B", Arg::port("b"));
        let service = Service {
            ready: Ready::File(dir.join("up")),
            ready_timeout: Duration::from_secs(5),
            ..Service::new("svc", "a", serve)
        }
        .port("b")
        .input("seed", root.join("seed.txt"))
        .output("ports", dir.join("ports.txt"));
        let run = Step::exec("run", dir.clone(), sh("true")).service(service);
        // The service's output is an artefact of the step, like any other.
        let ports = run.artefact("svc.ports");
        let read = Step::exec(
            "read",
            root.join("work/read"),
            sh(&format!("cat {}", ports.path.display())),
        )
        .reads(&ports);
        let reports = run_all(&root, &[run, read]);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        assert_eq!(reports[1].outcome, Outcome::Passed);
        let text = fs::read_to_string(dir.join("ports.txt")).unwrap();
        let ports: Vec<u16> = text
            .split_whitespace()
            .map(|p| p.parse().unwrap())
            .collect();
        assert_eq!(ports.len(), 2);
        assert_ne!(ports[0], ports[1]);
        // The service's input is keyed: changing it runs the step again.
        let key = reports[0].key.clone();
        fs::write(root.join("seed.txt"), "2\n").unwrap();
        let again = Step::exec("run", dir.clone(), sh("true")).service(Service {
            ready: Ready::File(dir.join("up")),
            ready_timeout: Duration::from_secs(5),
            ..Service::new("svc", "a", sh("touch up; sleep 30"))
                .input("seed", root.join("seed.txt"))
        });
        let cache = Cache::at(root.join("cache"), &root, false);
        let upstream: Vec<Upstream> = Vec::new();
        assert_ne!(cache.key(&again, &upstream).ok(), key);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_service_that_exits_cleanly_as_the_command_finishes_is_not_an_error() {
        if which(Path::new("socat")).is_none() {
            return;
        }
        let root = tmp("svc-clean");
        // As a TestRIG model does when the engine closes its connection:
        // the service exits 0 a little before the command is seen to exit.
        let step = with_service(&root, "sleep 1", "exit 0", StopRule::Terminate);
        assert_eq!(outcome_of(&root, step), Outcome::Passed);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_service_that_exits_cleanly_while_the_command_runs_on_is_a_step_error() {
        if which(Path::new("socat")).is_none() {
            return;
        }
        let root = tmp("svc-clean-early");
        let step = with_service(&root, "sleep 30", "exit 0", StopRule::Terminate);
        match outcome_of(&root, step) {
            Outcome::StepError(m) => {
                assert!(
                    m.contains("exited (exit status: 0) while the command was running"),
                    "{m}"
                )
            }
            other => panic!("{other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_service_killed_as_the_command_finishes_is_a_step_error() {
        if which(Path::new("socat")).is_none() {
            return;
        }
        let root = tmp("svc-killed");
        // The command kills the service and exits 0 straight after,
        // inside one poll of the executor.
        let step = with_service(
            &root,
            "sleep 0.3; kill -KILL $(cat svc.pid)",
            "sleep 30",
            StopRule::Terminate,
        );
        match outcome_of(&root, step) {
            Outcome::StepError(m) => assert!(m.contains("was killed by signal 9"), "{m}"),
            other => panic!("{other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_service_that_must_exit_by_itself_but_does_not_is_a_step_error() {
        if which(Path::new("socat")).is_none() {
            return;
        }
        let root = tmp("svc-wait");
        let wait = StopRule::Wait(Duration::from_millis(300));
        let step = with_service(&root, "true", "sleep 30", wait);
        match outcome_of(&root, step) {
            Outcome::StepError(m) => assert!(m.contains("was killed"), "{m}"),
            other => panic!("{other:?}"),
        }
        // One that exits in time is fine, whatever its exit code.
        let step = with_service(
            &root,
            "sleep 0.2",
            "exit 3",
            StopRule::Wait(Duration::from_secs(5)),
        );
        assert_eq!(outcome_of(&root, step), Outcome::Passed);
        // And one that is simply stopped is fine too.
        let step = with_service(&root, "true", "sleep 30", StopRule::Terminate);
        assert_eq!(outcome_of(&root, step), Outcome::Passed);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_units_children_run_side_by_side_and_a_unit_can_hold_a_unit() {
        let root = tmp("unit-parallel");
        let dir = root.join("work/u");
        let child = |name: &str, dir: &Path, script: &str| {
            let d = dir.join(name);
            Step::exec(name, d.clone(), sh(script)).output("out", d.join("out"))
        };
        // `a` and `b` depend on nothing in the unit, so they run at once.
        let a = child("a", &dir, "sleep 1; echo a > out");
        let b = child("b", &dir, "sleep 1; echo b > out");
        let inner_dir = dir.join("inner");
        let x = child("x", &inner_dir, "echo x > out");
        let x_out = x.artefact("out");
        let inner = Step::unit("inner", inner_dir, vec![x]).export(&x_out);
        let c = child("c", &dir, "cat ../a/out ../b/out ../inner/x/out > out")
            .reads(&Artefact {
                step: "a".into(),
                name: "out".into(),
                path: dir.join("a/out"),
            })
            .reads(&Artefact {
                step: "b".into(),
                name: "out".into(),
                path: dir.join("b/out"),
            })
            .reads(&Artefact {
                step: "inner".into(),
                name: "x.out".into(),
                path: dir.join("inner/x/out"),
            });
        let c_out = c.artefact("out");
        let unit = Step::unit("u", dir.clone(), vec![a, b, inner, c]).export(&c_out);
        // The unit holds a thread for each child that can run at once.
        assert_eq!(unit.resources(8)[THREADS], 3);
        let t = Instant::now();
        let reports = run_all(&root, &[unit]);
        assert!(
            // One after the other, `a` and `b` alone would take 2s; side
            // by side they leave room for a slow machine to start shells.
            t.elapsed() < Duration::from_millis(1800),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(reports[0].outcome, Outcome::Passed);
        assert_eq!(fs::read_to_string(dir.join("c/out")).unwrap(), "a\nb\nx\n");
        let mut names: Vec<&str> = reports[0]
            .children
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["a", "b", "c", "inner", "inner/x"]);
        assert!(
            reports[0]
                .children
                .iter()
                .all(|c| c.outcome == Outcome::Passed)
        );
        // With room for one child at a time, they take turns: the unit
        // holds no more of a pool than the pool has.
        let mut limits = Limits::steps(1);
        limits.pools.insert("lic".to_owned(), 1);
        let licensed = |name: &str| {
            let d = dir.join(name);
            let inv = sh(&format!("sleep 0.4; echo {name} > out")).resource("lic", 1);
            Step::exec(name, d.clone(), inv).output("out", d.join("out"))
        };
        let unit = Step::unit("u", dir.clone(), vec![licensed("a"), licensed("b")]);
        assert_eq!(unit.resources(8)["lic"], 2);
        assert_eq!(limits.needs(&unit)["lic"], 1);
        limits
            .check([("test", std::slice::from_ref(&unit))])
            .unwrap();
        let cache = Cache::at(root.join("cache"), &root, true);
        let t = Instant::now();
        let reports = run_one(&root, &[unit], &limits, &cache);
        assert_eq!(reports[0].outcome, Outcome::Passed);
        assert!(
            t.elapsed() >= Duration::from_millis(800),
            "{:?}",
            t.elapsed()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_composite_steps_children_are_each_cached() {
        let root = tmp("group");
        let build = |second: &str| {
            let dir = root.join("work/build");
            let a = counted(&dir, "a", "A");
            let b = counted(&dir, "b", second);
            let b_out = b.artefact("out");
            Step::group("build", dir, vec![a, b]).export(&b_out)
        };
        let plan = |second: &str| {
            let group = build(second);
            let read = group.artefact("b.out");
            let use_it = Step::exec(
                "use",
                root.join("work/use"),
                sh(&format!("cat {}", read.path.display())),
            )
            .reads(&read);
            crate::group::flatten(vec![group, use_it]).unwrap()
        };
        let reports = run_all(&root, &plan("B"));
        let names: Vec<&str> = reports.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["build/a", "build/b", "use"]);
        assert!(reports.iter().all(|r| r.outcome == Outcome::Passed));
        // A change to one child runs it and what reads it, not its sibling.
        let reports = run_all(&root, &plan("C"));
        let cached: Vec<bool> = reports.iter().map(|r| r.cached).collect();
        assert_eq!(cached, [true, false, false]);
        // `--until` names a child, or the composite step for all of them.
        let kept = prune_until(plan("C"), "build/a").unwrap();
        assert_eq!(kept.len(), 1);
        let kept = prune_until(plan("C"), "build").unwrap();
        assert_eq!(kept.len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_that_fails_on_its_exit_code_says_the_code() {
        let root = tmp("fail-on-exit");
        let step = |code: i32| {
            let mut s = Step::exec(
                "engine",
                root.join("work/engine"),
                sh(&format!("exit {code}")),
            );
            s.complete_on = ExitCodes::Any;
            s.fail_on_exit = Some("{code} failing test(s)".into());
            s
        };
        assert_eq!(outcome_of(&root, step(0)), Outcome::Passed);
        assert_eq!(
            outcome_of(&root, step(3)),
            Outcome::Failed("3 failing test(s)".into())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_judge_is_given_the_parsed_results() {
        let root = tmp("parsed");
        let dir = root.join("work/count");
        let step = |errors: u32| {
            let parse: crate::step::ParseFn = std::sync::Arc::new(|dir: &Path| {
                let text = fs::read_to_string(dir.join("log"))?;
                let errors: u64 = text.trim().trim_end_matches(" errors").parse()?;
                Ok(serde_json::json!({ "errors": errors }))
            });
            let mut s = Step::exec(
                "count",
                dir.clone(),
                sh(&format!("echo '{errors} errors' > log")),
            )
            .output("log", dir.join("log"))
            .parsed("results", dir.join("results.json"), parse);
            s.judge = Some(std::sync::Arc::new(|j: &Judging| {
                match j.parsed.and_then(|p| p["errors"].as_u64()) {
                    Some(0) => Outcome::Passed,
                    Some(n) => Outcome::Failed(format!("{n} errors")),
                    None => Outcome::StepError("not parsed".into()),
                }
            }));
            s
        };
        assert_eq!(outcome_of(&root, step(0)), Outcome::Passed);
        assert_eq!(
            outcome_of(&root, step(2)),
            Outcome::Failed("2 errors".into())
        );
        // The results are an output, so a cached step has them.
        let text = fs::read_to_string(dir.join("results.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap()["errors"],
            2
        );
        let reports = run_all(&root, &[step(2)]);
        assert!(reports[0].cached);
        assert_eq!(reports[0].outcome, Outcome::Failed("2 errors".into()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_units_children_can_share_its_directory() {
        let root = tmp("unit-shared");
        let dir = root.join("work/compile");
        // Both children work in the unit's directory: the second reads what
        // the first left there, by a path relative to it.
        let run = Step::exec(
            "run",
            dir.clone(),
            sh("echo \"at $$: 0 errors\" > raw.log; echo ran"),
        )
        .output("raw.log", dir.join("raw.log"));
        let log = run.artefact("raw.log");
        let summarise = Step::exec(
            "summarise",
            dir.clone(),
            sh("sed 's/^at [0-9]*: //' raw.log > summary.txt; echo summarised"),
        )
        .reads(&log)
        .output("summary.txt", dir.join("summary.txt"));
        let summary = summarise.artefact("summary.txt");
        let unit = Step::unit("compile", dir.clone(), vec![run, summarise]).export(&summary);
        let mut limits = Limits::steps(1);
        // Kept whole, to look at what the children left.
        limits.clean = Clean::NOTHING;
        let cache = Cache::at(root.join("cache"), &root, false);
        validate(std::slice::from_ref(&unit)).unwrap();
        let reports = run_one(&root, std::slice::from_ref(&unit), &limits, &cache);
        assert_eq!(
            reports[0].outcome,
            Outcome::Passed,
            "{:?}",
            reports[0].children
        );
        assert_eq!(
            fs::read_to_string(dir.join("summary.txt")).unwrap(),
            "0 errors\n"
        );
        // Each child's logs are its own.
        assert_eq!(
            fs::read_to_string(dir.join("run.stdout.log")).unwrap(),
            "ran\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("summarise.stdout.log")).unwrap(),
            "summarised\n"
        );
        // The unit is cached whole, as one in directories of their own is.
        let reports = run_one(&root, &[unit], &limits, &cache);
        assert!(reports[0].cached);
        // A unit in a unit needs a directory of its own, to empty.
        let inner = Step::unit("inner", dir.clone(), vec![counted(&dir, "x", "X")]);
        let outer = Step::unit("outer", dir.clone(), vec![inner]);
        let err = validate(&[outer]).unwrap_err().to_string();
        assert!(err.contains("needs one of its own"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    /// A licensed tool whose queueing argument is `--queue`, and that says
    /// it got no licence as FlexNet does.
    struct Licensed(crate::tools::Licensing);

    impl crate::tools::Tool for Licensed {
        fn name(&self) -> &str {
            "licensed"
        }

        fn probe(&self, _env: &ToolEnv) -> Result<crate::tools::ToolVersion> {
            Ok(crate::tools::ToolVersion("1".into()))
        }

        fn licensing(&self) -> Option<&crate::tools::Licensing> {
            Some(&self.0)
        }
    }

    fn licensed_tool() -> Licensed {
        Licensed(
            crate::tools::Licensing::new(
                vec!["--queue".into()],
                &["Licensed number of users already reached".into()],
                vec!["tool.log".into()],
            )
            .unwrap(),
        )
    }

    /// A step of the licensed tool that gets no licence the first `busy`
    /// times it runs, counted in `<root>/tries`, saying so in its log, and
    /// writes the arguments it was given to its output.
    fn no_licence_at_first(root: &Path, name: &str, busy: u32) -> Step {
        let dir = root.join("work").join(name);
        let script = format!(
            "echo x >> ../../tries-{name}; \
             if [ $(wc -l < ../../tries-{name}) -le {busy} ]; then \
               echo 'Licensed number of users already reached' > tool.log; exit 3; \
             fi; echo \"$@\" > out.txt"
        );
        let inv = Invocation::new("sh")
            .args(["-c", script.as_str(), "sh", "--queue", "-x"])
            .tool(licensed_tool())
            .resource("lic", 1);
        Step::exec(name, dir.clone(), inv).output("out", dir.join("out.txt"))
    }

    fn licences(wait: LicenceWait, timeout: Option<Duration>) -> Limits {
        Limits {
            licences: Licences {
                wait,
                retry: Duration::from_millis(100),
                retry_max: Duration::from_millis(200),
                timeout,
            },
            ..pool(1)
        }
    }

    #[test]
    fn a_step_that_gets_no_licence_gives_it_back_and_runs_again_later() {
        let root = tmp("licence-retry");
        let cache = Cache::at(root.join("cache"), &root, false);
        let limits = licences(LicenceWait::Doris, Some(Duration::from_secs(60)));
        // `other` needs the one licence too, and gets it while `busy` waits.
        let steps = [
            no_licence_at_first(&root, "busy", 2),
            licensed(&root, "j", "other", 1),
        ];
        let reports = run_one(&root, &steps, &limits, &cache);
        assert_eq!(
            reports[0].outcome,
            Outcome::Passed,
            "{:?}",
            reports[0].outcome
        );
        assert_eq!(reports[1].outcome, Outcome::Passed);
        let timing = reports[0].timing.clone().unwrap();
        let other = reports[1].timing.clone().unwrap();
        assert!(other.started < timing.started);
        assert_eq!(timing.licence_waits, 2);
        // Two waits of 100 and 200 ms at the least, which are not its time.
        assert!(timing.licence_waited >= Duration::from_millis(300));
        assert!(reports[0].elapsed < timing.licence_waited);
        // The tool's own queueing argument is taken out.
        let out = root.join("work/busy/out.txt");
        assert_eq!(fs::read_to_string(out).unwrap(), "-x\n");
        assert_eq!(
            fs::read_to_string(root.join("tries-busy")).unwrap(),
            "x\nx\nx\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_gives_up_on_a_licence_after_the_timeout() {
        let root = tmp("licence-timeout");
        let cache = Cache::at(root.join("cache"), &root, false);
        let limits = licences(LicenceWait::Doris, Some(Duration::from_millis(250)));
        let reports = run_one(
            &root,
            &[no_licence_at_first(&root, "s", 99)],
            &limits,
            &cache,
        );
        let Outcome::SetupError(message) = &reports[0].outcome else {
            panic!("{:?}", reports[0].outcome)
        };
        assert!(
            message.starts_with("no licence free: Licensed number"),
            "{message}"
        );
        assert!(message.contains("tool.log"), "{message}");
        assert!(message.contains("(licences.timeout)"), "{message}");
        assert!(reports[0].timing.as_ref().unwrap().licence_waits >= 2);
        // Never cached: it never ran.
        let tries = fs::read_to_string(root.join("tries-s"))
            .unwrap()
            .lines()
            .count();
        run_one(
            &root,
            &[no_licence_at_first(&root, "s", 99)],
            &limits,
            &cache,
        );
        let again = fs::read_to_string(root.join("tries-s"))
            .unwrap()
            .lines()
            .count();
        assert!(again > tries);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn with_licences_wait_fail_a_step_that_gets_no_licence_fails_at_once() {
        let root = tmp("licence-fail");
        let cache = Cache::at(root.join("cache"), &root, false);
        let limits = licences(LicenceWait::Fail, None);
        let reports = run_one(
            &root,
            &[no_licence_at_first(&root, "s", 1)],
            &limits,
            &cache,
        );
        let Outcome::SetupError(message) = &reports[0].outcome else {
            panic!("{:?}", reports[0].outcome)
        };
        assert!(!message.contains("gave up"), "{message}");
        assert_eq!(reports[0].timing.as_ref().unwrap().licence_waits, 1);
        assert_eq!(fs::read_to_string(root.join("tries-s")).unwrap(), "x\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn with_licences_wait_tool_the_tool_queues_itself() {
        let root = tmp("licence-tool");
        let cache = Cache::at(root.join("cache"), &root, false);
        let limits = licences(LicenceWait::Tool, None);
        let reports = run_one(
            &root,
            &[no_licence_at_first(&root, "s", 0)],
            &limits,
            &cache,
        );
        assert_eq!(reports[0].outcome, Outcome::Passed);
        // Given once, at the end, wherever the step had it.
        let out = root.join("work/s/out.txt");
        assert_eq!(fs::read_to_string(out).unwrap(), "-x --queue\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_queueing_argument_that_is_taken_out_is_found_to_warn_of() {
        let root = tmp("licence-dropped");
        let step = no_licence_at_first(&root, "s", 0);
        let unit = Step::unit("unit", root.join("work/u"), vec![step]);
        let steps = [unit];
        let jobs = [JobSteps {
            label: "j",
            steps: &steps,
        }];
        let dropped = |wait| {
            dropped_queue_args(&jobs, wait)
                .into_iter()
                .collect::<Vec<_>>()
        };
        let found = vec![("sh".to_owned(), "--queue".to_owned())];
        assert_eq!(dropped(LicenceWait::Doris), found);
        assert_eq!(dropped(LicenceWait::Fail), found);
        // Given to the tool, so nothing to say.
        assert!(dropped(LicenceWait::Tool).is_empty());
        // A step that doesn't give the argument has nothing to say either.
        let plain = [licensed(&root, "j", "other", 1)];
        let jobs = [JobSteps {
            label: "j",
            steps: &plain,
        }];
        assert!(dropped_queue_args(&jobs, LicenceWait::Doris).is_empty());
    }

    #[test]
    fn a_unit_whose_child_gets_no_licence_starts_again_at_that_child() {
        let root = tmp("licence-unit");
        let cache = Cache::at(root.join("cache"), &root, false);
        let limits = licences(LicenceWait::Doris, Some(Duration::from_secs(60)));
        let dir = root.join("work/unit");
        let first = counted(&dir, "first", "1");
        let second = no_licence_at_first(&dir, "second", 1).after("first");
        let unit = Step::unit("unit", dir.clone(), vec![first, second]);
        let reports = run_one(&root, &[unit], &limits, &cache);
        assert_eq!(
            reports[0].outcome,
            Outcome::Passed,
            "{:?}",
            reports[0].children
        );
        assert_eq!(reports[0].timing.as_ref().unwrap().licence_waits, 1);
        // The child that was done is not run again.
        assert_eq!(ran(&dir), ["first"]);
        fs::remove_dir_all(root).unwrap();
    }

    /// A step that holds `count` of `pool` and runs until `gate` exists.
    fn gated(root: &Path, gate: &Path, name: &str, pool: &str, count: u64) -> Step {
        let dir = root.join("work").join(name);
        let script = format!(
            "while [ ! -e '{}' ]; do sleep 0.02; done; echo {name} > out.txt",
            gate.display()
        );
        let inv = sh(&script).resource(pool, count);
        Step::exec(name, dir.clone(), inv).output("out", dir.join("out.txt"))
    }

    /// Ask the control socket, and wait until `done` says yes to the status.
    fn status_until(socket: &Path, done: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok((200, body)) = crate::control::request(socket, "GET", "/v1/status", None) {
                let status: serde_json::Value = serde_json::from_str(&body).unwrap();
                if done(&status) {
                    return status;
                }
            }
            assert!(Instant::now() < deadline, "the status never came");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn put(socket: &Path, body: serde_json::Value) -> (u16, serde_json::Value) {
        let (code, body) =
            crate::control::request(socket, "PUT", "/v1/limits", Some(&body)).unwrap();
        (code, serde_json::from_str(&body).unwrap())
    }

    /// Every count of a status's steps adds up to its total.
    fn counts_add_up(status: &serde_json::Value) {
        let sum = |c: &serde_json::Value| -> u64 {
            Phase::ALL
                .iter()
                .map(|p| c[p.key()].as_u64().unwrap())
                .sum()
        };
        let steps = &status["steps"];
        assert_eq!(sum(steps), steps["total"].as_u64().unwrap(), "{status}");
        let mut names = 0;
        for row in status["by_name"].as_array().unwrap() {
            assert_eq!(sum(row), row["total"].as_u64().unwrap(), "{status}");
            names += sum(row);
        }
        assert_eq!(names, steps["total"].as_u64().unwrap(), "{status}");
    }

    #[test]
    fn a_control_socket_shows_the_run_and_resizes_its_pools() {
        use std::io::{BufRead, Read, Write};
        use std::os::unix::net::UnixStream;

        let root = tmp("control");
        let gate = root.join("gate");
        let socket = root.join("control.sock");
        let cache = Cache::at(root.join("cache"), &root, false);
        let steps = [
            gated(&root, &gate, "sim-0", "lic", 1),
            gated(&root, &gate, "sim-1", "lic", 1),
            gated(&root, &gate, "sim-2", "lic", 1),
            gated(&root, &gate, "sim-3", "lic", 1),
            gated(&root, &gate, "wide", "big", 2),
        ];
        let jobs = [JobSteps {
            label: "j",
            steps: &steps,
        }];
        let mut limits = pool(2);
        limits.pools.insert("big".to_owned(), 2);
        let ceilings = crate::settings::Ceilings {
            jobs_max: Some(6),
            pools: [("big".to_owned(), 4)].into(),
        };
        let control = Control::bind(&socket, ceilings).unwrap();
        // Before the run starts, there is nothing to show or change.
        let (code, _) = crate::control::request(&socket, "GET", "/v1/status", None).unwrap();
        assert_eq!(code, 503);

        // Opened however the test ends, so a failure doesn't leave the
        // steps waiting for ever.
        struct Gate<'g>(&'g Path);
        impl Drop for Gate<'_> {
            fn drop(&mut self) {
                let _ = fs::write(self.0, "");
            }
        }
        thread::scope(|scope| {
            let _gate = Gate(&gate);
            let ran = scope.spawn(|| {
                let ui = Ui::new(&root);
                run_steered(
                    &ui,
                    &jobs,
                    &limits,
                    Some(&cache),
                    Some(&control),
                    &mut |_, _| {},
                )
            });
            // Two of the four hold the pool, and two wait for it.
            let status = status_until(&socket, |s| {
                s["pools"]["lic"]["in_use"] == 2 && s["pools"]["lic"]["waiting"] == 2
            });
            counts_add_up(&status);
            assert_eq!(status["schema"], "dv/control-status/1");
            assert_eq!(status["state"], "running");
            assert_eq!(status["generation"], 0);
            assert_eq!(status["steps"]["total"], 5);
            assert_eq!(status["limits"]["jobs.max"], 8);
            let lic = &status["pools"]["lic"];
            assert_eq!(
                (&lic["size"], &lic["remaining"], &lic["min"]),
                (&2.into(), &4.into(), &1.into())
            );
            assert_eq!(status["pools"]["big"]["min"], 2);
            // `threads` has no size here, and every step takes one.
            assert_eq!(status["pools"]["threads"]["size"], serde_json::Value::Null);

            // Events from here on: the status first.
            let events = scope.spawn(|| {
                let mut out = Vec::new();
                crate::control::follow_events(&socket, &mut out).unwrap();
                String::from_utf8(out).unwrap()
            });
            status_until(&socket, |_| true);

            // A change that can't be made in full is not made at all.
            let (code, body) = put(&socket, serde_json::json!({"pools.lic": 1, "pools.big": 1}));
            assert_eq!(code, 409, "{body}");
            assert_eq!(
                (&body["key"], &body["min"]),
                (&"pools.big".into(), &2.into())
            );
            let (code, body) = put(&socket, serde_json::json!({"pools.lic": 1, "nope": 1}));
            assert_eq!(code, 400, "{body}");
            assert_eq!(body["key"], "nope");
            for bad in [
                serde_json::json!({"pools.disk": "1G"}),
                serde_json::json!({"pools.lic": 0}),
                serde_json::json!({"jobs.max": -1}),
                serde_json::json!({}),
                serde_json::json!([1]),
            ] {
                assert_eq!(put(&socket, bad.clone()).0, 400, "{bad}");
            }
            assert_eq!(status_until(&socket, |_| true)["generation"], 0);

            // Shrunk below what is in use: the running steps go on, and
            // the change shows at once.
            let (code, body) = put(
                &socket,
                serde_json::json!({"pools.lic": 1, "pools.big": "unlimited", "jobs.max": 99}),
            );
            assert_eq!(code, 200, "{body}");
            assert_eq!(body["generation"], 1);
            // Clamped to the site's limits.
            assert_eq!(
                body["applied"],
                serde_json::json!({"pools.lic": 1, "pools.big": 4, "jobs.max": 6})
            );
            let status = status_until(&socket, |_| true);
            assert_eq!(status["generation"], 1);
            assert_eq!(status["limits"]["jobs.max"], 6);
            let lic = &status["pools"]["lic"];
            assert_eq!((&lic["size"], &lic["in_use"]), (&1.into(), &2.into()));

            // A bare request is answered with its length, and closed.
            let mut stream = UnixStream::connect(&socket).unwrap();
            stream
                .write_all(
                    b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).unwrap();
            let answer = String::from_utf8(answer).unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .unwrap();
            assert_eq!(length.parse::<usize>().unwrap(), body.len());
            assert!(head.contains("Connection: close"), "{head}");
            for (request, code) in [
                ("POST /v1/limits HTTP/1.1\r\n\r\n", "405"),
                ("GET /v2/status HTTP/1.1\r\n\r\n", "404"),
                ("PUT /v1/limits HTTP/1.1\r\n\r\n", "411"),
            ] {
                let mut stream = UnixStream::connect(&socket).unwrap();
                stream.write_all(request.as_bytes()).unwrap();
                let mut line = String::new();
                std::io::BufReader::new(stream)
                    .read_line(&mut line)
                    .unwrap();
                assert!(
                    line.starts_with(&format!("HTTP/1.1 {code} ")),
                    "{request}: {line}"
                );
            }

            // Let them go: with one licence, the two left run one by one.
            fs::write(&gate, "").unwrap();
            let ran = ran.join().unwrap();
            assert!(ran.jobs[0].iter().all(|r| r.outcome == Outcome::Passed));
            let status = status_until(&socket, |s| s["state"] == "ended");
            counts_add_up(&status);
            assert_eq!(status["steps"]["passed"], 5);
            let lic = &status["pools"]["lic"];
            assert_eq!(
                (
                    &lic["in_use"],
                    &lic["waiting"],
                    &lic["remaining"],
                    &lic["min"]
                ),
                (&0.into(), &0.into(), &0.into(), &0.into())
            );
            assert_eq!(put(&socket, serde_json::json!({"pools.lic": 2})).0, 503);

            let events = events.join().unwrap();
            let events: Vec<serde_json::Value> = events
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(events[0]["event"], "status");
            assert_eq!(events.last().unwrap()["event"], "ended");
            // Each batch of changes is followed by the status they led to,
            // so a client that joins mid-run never has to work one out: the
            // last is the run's end, before `ended`.
            for (i, e) in events.iter().enumerate() {
                if e["event"] == "step" || e["event"] == "limits" {
                    let batch = events[i + 1..]
                        .iter()
                        .find(|n| n["event"] != "step" && n["event"] != "limits");
                    assert_eq!(batch.unwrap()["event"], "status", "{e}");
                }
                if e["event"] == "status" {
                    counts_add_up(e);
                }
            }
            let last = &events[events.len() - 2];
            assert_eq!(last["event"], "status");
            assert_eq!(last["state"], "ended");
            assert_eq!(last["steps"]["passed"], 5);
            assert_eq!(last["generation"], 1);
            let limits: Vec<_> = events.iter().filter(|e| e["event"] == "limits").collect();
            assert_eq!(limits.len(), 1);
            assert_eq!(limits[0]["generation"], 1);
            assert_eq!(limits[0]["pools"]["lic"]["size"], 1);
            let passed = events
                .iter()
                .filter(|e| e["event"] == "step" && e["phase"] == "passed")
                .count();
            assert_eq!(passed, 5);
            // After the shrink, no more than one step started from the
            // pool at a time: the two that waited ran one after the other.
            let waited: Vec<_> = ["sim-0", "sim-1", "sim-2", "sim-3"]
                .iter()
                .map(|s| ran.jobs[0].iter().find(|r| r.name == *s).unwrap())
                .map(|r| r.timing.clone().unwrap())
                .filter(|t| t.waited > Duration::ZERO)
                .collect();
            assert_eq!(waited.len(), 2);
            let (a, b) = (&waited[0], &waited[1]);
            assert!(a.ended <= b.started || b.ended <= a.started);
        });
        drop(control);
        assert!(!socket.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_control_socket_replaces_only_a_stale_one() {
        let root = tmp("control-stale");
        fs::create_dir_all(&root).unwrap();
        let socket = root.join("s");
        // Left by a run that died: nothing listens.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let control = Control::bind(&socket, Default::default()).unwrap();
        // One that answers is another run's.
        let e = Control::bind(&socket, Default::default()).err().unwrap();
        assert!(format!("{e:#}").contains("another process"), "{e:#}");
        drop(control);
        fs::write(&socket, "").unwrap();
        let e = Control::bind(&socket, Default::default()).err().unwrap();
        assert!(format!("{e:#}").contains("is not a socket"), "{e:#}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_step_fits_a_pool_smaller_than_it_asks_for() {
        let root = tmp("fits");
        let mut limits = pool(8);
        limits.pools.insert(THREADS.to_owned(), 8);
        // Fixed needs fit only as large a pool.
        let fixed = licensed(&root, "j", "sim", 3);
        assert_eq!(limits.fits(&fixed)["lic"], 3);
        // A step that takes every thread runs with one.
        let all = Step::exec("build", root.join("b"), sh("true").threads(Threads::All));
        assert_eq!(limits.needs(&all)[THREADS], 8);
        assert_eq!(limits.fits(&all)[THREADS], 1);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_step_is_given_the_threads_it_holds_when_the_pool_shrinks() {
        let root = tmp("shrunk");
        let mut limits = pool(8);
        limits.pools.insert(THREADS.to_owned(), 8);
        let inv = sh("true").threads(Threads::Count(8));
        let step = Step::exec("sim", root.join("s"), inv.clone());
        assert_eq!(limits.needs(&step)[THREADS], 8);
        assert_eq!(inv.granted(limits.threads()), 8);
        // Asked for eight, with one in the pool, it holds one and its
        // command is told one, not eight.
        limits.pools.insert(THREADS.to_owned(), 1);
        assert_eq!(limits.needs(&step)[THREADS], 1);
        assert_eq!(inv.granted(limits.threads()), 1);
        fs::remove_dir_all(root).ok();
    }
}

/// Steps run on Windows, through `cmd`: a job object for each, waited for,
/// timed out and killed with all it started.
#[cfg(all(test, windows))]
mod windows_run_tests {
    use super::*;

    fn cmd(script: &str) -> Invocation {
        Invocation::new("cmd").arg("/C").arg(script)
    }

    #[test]
    fn steps_run_fail_and_time_out_with_their_whole_tree() {
        let root = std::env::temp_dir().join(format!("doris-exec-win-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("work").join("one");
        let ok = Step::exec("one", dir.clone(), cmd("echo hello> out.txt"))
            .output("out", dir.join("out.txt"));
        let failing = Step::exec("two", root.join("work").join("two"), cmd("exit 3"));
        // `cmd` starts `ping`, which only the job's end stops in time.
        let mut slow = Step::exec(
            "slow",
            root.join("work").join("slow"),
            cmd("ping -n 30 127.0.0.1 > nul"),
        );
        slow.timeout = Some(Duration::from_millis(500));
        let steps = [ok, failing, slow];
        validate(&steps).unwrap();
        let cache = Cache::at(root.join("cache"), &root, false);
        let jobs = [JobSteps {
            label: "test",
            steps: &steps,
        }];
        let t = Instant::now();
        let ran = run(
            &Ui::new(&root),
            &jobs,
            &Limits::steps(4),
            Some(&cache),
            &mut |_, _| {},
        );
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        let reports = ran.jobs.into_iter().next().unwrap();
        assert_eq!(reports[0].outcome, Outcome::Passed);
        assert!(
            fs::read_to_string(dir.join("out.txt"))
                .unwrap()
                .contains("hello")
        );
        let Outcome::StepError(m) = &reports[1].outcome else {
            panic!("{:?}", reports[1].outcome);
        };
        assert!(m.starts_with("exited with code 3"), "{m}");
        let Outcome::StepError(m) = &reports[2].outcome else {
            panic!("{:?}", reports[2].outcome);
        };
        assert!(m.starts_with("timed out after 500ms"), "{m}");
        let _ = fs::remove_dir_all(&root);
    }
}
