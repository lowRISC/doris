// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The measurement store: what each step that ran a process used, kept
//! across runs and machines, and what it suggests each step should hold.
//!
//! The store is a directory of files, one per run, each a list of records
//! in JSON. A file per run means many machines can write to one directory
//! on a shared filesystem with no locking, and a CI job can upload its
//! run's file as an artefact for `doris measurements import`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::enforce::OOM_KILLED;
use crate::flows::StepResult;
use crate::step::{DISK, MEMORY, THREADS};

pub const SCHEMA: &str = "doris/measurements/1";

/// The directory the store is in, when no setting names one.
pub fn default_dir() -> Result<PathBuf> {
    Ok(crate::cache::default_dir()?.join("measurements"))
}

/// One run's measurements: one file in the store.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunFile {
    pub schema: String,
    pub produced_by: String,
    /// When the run ended, in seconds since the Unix epoch.
    pub time: u64,
    pub repo: Origin,
    pub host: Host,
    pub records: Vec<Record>,
}

/// The repo a run was of.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Origin {
    /// The `origin` remote's URL, which is the same in every clone. `None`
    /// outside git, or with no such remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// The repo root on the machine it ran on.
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub dirty: bool,
}

impl Origin {
    /// The repo at `root`, as git sees it.
    pub fn of(root: &Path) -> Origin {
        Origin {
            remote: git(root, &["remote", "get-url", "origin"]),
            root: root.to_owned(),
            commit: git(root, &["rev-parse", "HEAD"]),
            dirty: git(root, &["status", "--porcelain"]).is_some_and(|s| !s.is_empty()),
        }
    }

    /// Whether a record from `other` is of this repo: the same remote, or
    /// with no remote on either side, the same root.
    pub fn same_repo(&self, other: &Origin) -> bool {
        match (&self.remote, &other.remote) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.root == other.root,
            _ => false,
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The machine a run was on. Times are only comparable between like hosts.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Host {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    /// The CPUs doris may use.
    pub cpus: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

impl Host {
    pub fn this() -> Host {
        let read = |p: &str| fs::read_to_string(p).ok();
        Host {
            name: read("/proc/sys/kernel/hostname").map(|s| s.trim().to_owned()),
            cpu: read("/proc/cpuinfo").and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("model name"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_owned())
            }),
            cpus: crate::enforce::allowed_cpus().len(),
            memory_bytes: read("/proc/meminfo").and_then(|t| {
                let kb: u64 = t
                    .lines()
                    .find_map(|l| l.strip_prefix("MemTotal:"))?
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse()
                    .ok()?;
                Some(kb * 1024)
            }),
        }
    }
}

/// What one step used in one run: all of it, or for a step with services,
/// one part of it, its command or a service.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Record {
    /// The flow config file whose `resources` the step holds, relative to
    /// the repo root.
    pub config: PathBuf,
    pub flow: String,
    pub design: String,
    pub job: String,
    /// The tool the part runs, if it runs one. `resources` can give a
    /// part a value for each tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub step: String,
    /// The service, for a part of a step with services that is one. Not
    /// there for the step's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub outcome: String,
    /// Whether the kernel killed it for going over the memory it held.
    #[serde(default)]
    pub killed_for_memory: bool,
    /// What it held from each pool.
    #[serde(default)]
    pub held: BTreeMap<String, u64>,
    /// How long it ran, without working out its key.
    pub seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rss_bytes: Option<u64>,
    /// The rest is only there for a step measured in a cgroup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism_p95: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_peak_bytes: Option<u64>,
}

/// A job as the records name it.
pub struct JobOf<'a> {
    pub flow: &'a str,
    pub design: &'a str,
    pub id: &'a str,
    /// Its flow config file, relative to the repo root.
    pub config: PathBuf,
}

/// A record for each step of `steps` that ran a process in this run: not
/// cached, skipped or run in-process. A step with services has one for
/// each part instead, its command's with the step's disk.
pub fn records(job: &JobOf, steps: &[StepResult]) -> Vec<Record> {
    let mut out = Vec::new();
    for s in steps.iter().filter(|s| !s.cached) {
        let Some(m) = s.metrics.as_ref() else {
            continue;
        };
        if m.cpu_seconds.is_none() {
            continue;
        }
        let killed = s.message.as_deref().is_some_and(|m| m.contains(OOM_KILLED));
        let step = Record {
            config: job.config.clone(),
            flow: job.flow.to_owned(),
            design: job.design.to_owned(),
            job: job.id.to_owned(),
            tool: m.tool.clone(),
            step: s.name.clone(),
            service: None,
            key: s.key.clone(),
            outcome: s.outcome.clone(),
            killed_for_memory: killed,
            held: m.resources.clone(),
            seconds: (s.seconds - m.key_seconds).max(0.0),
            cpu_seconds: m.cpu_seconds,
            max_rss_bytes: m.max_rss_bytes,
            memory_peak_bytes: m.memory_peak_bytes,
            parallelism: m.parallelism,
            parallelism_p95: m.parallelism_p95,
            disk_peak_bytes: m.disk_peak_bytes,
        };
        if m.parts.is_empty() {
            out.push(step);
            continue;
        }
        for p in &m.parts {
            let mut held = p.resources.clone();
            if let (None, Some(&disk)) = (&p.service, m.resources.get(DISK)) {
                held.insert(DISK.to_owned(), disk);
            }
            out.push(Record {
                tool: p.tool.clone(),
                service: p.service.clone(),
                // The limit is the step's: a part is only known to be one
                // that went over it if its own process was killed.
                killed_for_memory: killed && p.killed_for_memory,
                held,
                cpu_seconds: p.cpu_seconds,
                // Not measured for each part.
                max_rss_bytes: None,
                memory_peak_bytes: p.memory_peak_bytes,
                parallelism: p.parallelism,
                parallelism_p95: p.parallelism_p95,
                disk_peak_bytes: step.disk_peak_bytes.filter(|_| p.service.is_none()),
                ..step.clone()
            });
        }
    }
    out
}

/// The name `resources` gives a record's part: `STEP` or `STEP.SERVICE`.
pub fn part_key(r: &Record) -> String {
    match &r.service {
        None => r.step.clone(),
        Some(svc) => format!("{}.{svc}", r.step),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl RunFile {
    pub fn new(repo: Origin, records: Vec<Record>) -> RunFile {
        RunFile {
            schema: SCHEMA.to_owned(),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            time: now(),
            repo,
            host: Host::this(),
            records,
        }
    }

    /// Write the file into the store at `dir`, under a name of its own, and
    /// say where.
    pub fn write(&self, dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let host = self.host.name.as_deref().unwrap_or("host");
        let base = format!("{}-{host}-{}", self.time, std::process::id());
        let json = serde_json::to_vec_pretty(self)?;
        let path = new_name(dir, &base);
        // Written beside and renamed, so a reader never sees half a file.
        let tmp = dir.join(format!(".{base}.tmp"));
        fs::write(&tmp, &json).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
        Ok(path)
    }

    pub fn read(path: &Path) -> Result<RunFile> {
        let json = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let file: RunFile = serde_json::from_slice(&json)
            .with_context(|| format!("{}: not a measurements file", path.display()))?;
        if file.schema != SCHEMA {
            bail!(
                "{}: schema `{}` is not `{SCHEMA}`",
                path.display(),
                file.schema
            );
        }
        Ok(file)
    }
}

/// `dir/base.json`, or with a number added if that is taken.
fn new_name(dir: &Path, base: &str) -> PathBuf {
    let mut path = dir.join(format!("{base}.json"));
    let mut n = 1;
    while path.exists() {
        n += 1;
        path = dir.join(format!("{base}-{n}.json"));
    }
    path
}

/// The store's files, oldest first.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .collect();
    files.sort();
    files
}

/// Every file in the store, and the ones that could not be read.
pub fn load(dir: &Path) -> (Vec<RunFile>, Vec<String>) {
    let mut runs = Vec::new();
    let mut errors = Vec::new();
    for path in files(dir) {
        match RunFile::read(&path) {
            Ok(run) => runs.push(run),
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    (runs, errors)
}

/// Copy measurement files into the store at `dir`. A directory given is
/// imported file by file. Every file is checked before any is copied.
/// Returns how many were added, and how many the store had already.
pub fn import(dir: &Path, sources: &[PathBuf]) -> Result<(usize, usize)> {
    let mut found = Vec::new();
    for source in sources {
        if source.is_dir() {
            let inside = files(source);
            if inside.is_empty() {
                bail!("{}: no measurement files in it", source.display());
            }
            found.extend(inside);
        } else {
            found.push(source.clone());
        }
    }
    let mut checked = Vec::new();
    for path in found {
        RunFile::read(&path)?;
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        checked.push((path, bytes));
    }
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let (mut added, mut present) = (0, 0);
    for (path, bytes) in checked {
        let name = path.file_name().context("a file has a name")?;
        let same = dir.join(name);
        if fs::read(&same).is_ok_and(|b| b == bytes) {
            present += 1;
            continue;
        }
        let stem = Path::new(name)
            .file_stem()
            .unwrap_or(name)
            .to_string_lossy();
        let to = new_name(dir, &stem);
        fs::write(&to, &bytes).with_context(|| format!("writing {}", to.display()))?;
        added += 1;
    }
    Ok((added, present))
}

/// Remove the files of runs older than `max_age`, or with `dry_run` only
/// say which. Returns them.
pub fn prune(dir: &Path, max_age: Duration, dry_run: bool) -> Result<Vec<PathBuf>> {
    let cutoff = now().saturating_sub(max_age.as_secs());
    let mut removed = Vec::new();
    for path in files(dir) {
        // A file that can't be read is left for a person to look at.
        let Ok(run) = RunFile::read(&path) else {
            continue;
        };
        if run.time < cutoff {
            if !dry_run {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
            removed.push(path);
        }
    }
    Ok(removed)
}

/// What `doris resources` works a suggestion out with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rules {
    /// Records needed before anything is suggested.
    pub min_samples: usize,
    /// The fraction a value must change by to be suggested, unless it was
    /// too low.
    pub min_change: f64,
}

impl Default for Rules {
    fn default() -> Rules {
        Rules {
            min_samples: 5,
            min_change: 0.2,
        }
    }
}

/// The percentile of the records a value is worked out from.
const PERCENTILE: f64 = 0.95;
/// Room added on top of it.
const HEADROOM: f64 = 1.25;
/// The most recent records of a step that count: older ones are of the
/// design as it was.
pub const RECENT: usize = 50;

/// What the records say one resource of one step should be.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub pool: &'static str,
    /// What the flow config says now.
    pub now: Option<u64>,
    /// `None` when there are too few records, or the change is too small.
    pub value: Option<u64>,
    /// How many records it is from.
    pub samples: usize,
    /// How it was worked out, or why there is none.
    pub why: String,
}

/// What `records`, those of one step of one flow config, newest last, say
/// it should hold of each pool, against what it holds now.
pub fn suggest(
    records: &[&Record],
    now: &crate::config::StepResources,
    rules: Rules,
) -> Vec<Suggestion> {
    let recent = &records[records.len().saturating_sub(RECENT)..];
    let mut out = Vec::new();

    // Memory, from the whole step's peak. A step killed for its memory
    // needs more than it held, whatever the others say.
    let peaks: Vec<f64> = recent
        .iter()
        .filter_map(|r| r.memory_peak_bytes)
        .map(|b| b as f64)
        .collect();
    let killed = recent
        .iter()
        .filter(|r| r.killed_for_memory)
        .filter_map(|r| r.held.get(MEMORY).copied())
        .max();
    out.push(sized(MEMORY, &peaks, now.memory, killed, rules));

    let disks: Vec<f64> = recent
        .iter()
        .filter_map(|r| r.disk_peak_bytes)
        .map(|b| b as f64)
        .collect();
    out.push(sized(DISK, &disks, now.disk, None, rules));

    // Threads, from how many CPUs it kept busy in its busiest seconds.
    let busy: Vec<f64> = recent.iter().filter_map(|r| r.parallelism_p95).collect();
    let now_threads = now.threads.map(u64::from);
    out.push(match busy.len() {
        n if n < rules.min_samples => too_few(THREADS, now_threads, n, rules),
        n => {
            let p = percentile(&busy, PERCENTILE);
            let value = (p.ceil() as u64).max(1);
            let why = format!("p95 {p:.1} CPUs busy, from runs: no sweep");
            changed(THREADS, now_threads, value, n, why, false, rules)
        }
    });
    out
}

/// The suggestions of one step, `per_tool` each tool's, put together as a
/// flow config would set them: where every tool's value for a pool agrees,
/// within `min_change`, or exactly for threads, one value for the step,
/// the largest; where they don't, one for each tool. `step_now` is what
/// the config sets for the part itself. Each comes with the key it goes
/// under: `PART` or `PART@TOOL`, where `PART` is `step`, as `STEP` or
/// `STEP.SERVICE`. A part that runs no tool, or only ever one, has only
/// `PART`.
pub fn combine(
    step: &str,
    per_tool: &[(Option<String>, Vec<Suggestion>)],
    step_now: &crate::config::StepResources,
    rules: Rules,
) -> Vec<(String, Suggestion)> {
    let mut out = Vec::new();
    let pools = per_tool.first().map_or(0, |(_, s)| s.len());
    for p in 0..pools {
        let each: Vec<(Option<&str>, &Suggestion)> = per_tool
            .iter()
            .map(|(t, s)| (t.as_deref(), &s[p]))
            .collect();
        let pool = each[0].1.pool;
        // What each tool would hold with the suggestion taken.
        let values: Option<Vec<u64>> = each.iter().map(|(_, s)| s.value.or(s.now)).collect();
        let agree = values.as_ref().filter(|v| v.len() > 1).is_some_and(|v| {
            let (lo, hi) = (*v.iter().min().unwrap(), *v.iter().max().unwrap());
            match pool {
                THREADS => lo == hi,
                _ => hi as f64 <= lo as f64 * (1.0 + rules.min_change),
            }
        });
        if !agree {
            for (tool, s) in each {
                // A part that only ever runs one tool needs no `@TOOL`.
                let key = match (tool, per_tool.len()) {
                    (Some(t), 2..) => format!("{step}@{t}"),
                    _ => step.to_owned(),
                };
                out.push((key, s.clone()));
            }
            continue;
        }
        let values = values.expect("agreeing values are all there");
        let i = (0..values.len()).max_by_key(|&i| values[i]).unwrap_or(0);
        let now = match pool {
            MEMORY => step_now.memory,
            DISK => step_now.disk,
            _ => step_now.threads.map(u64::from),
        };
        let top = each[i].1;
        let samples = each.iter().map(|(_, s)| s.samples).sum();
        let why = format!(
            "{} tools agree; the largest: {}",
            each.len(),
            top.why.split(": within").next().unwrap_or(&top.why)
        );
        let too_low = each.iter().any(|(_, s)| s.why.starts_with("killed"));
        out.push((
            step.to_owned(),
            changed(pool, now, values[i], samples, why, too_low, rules),
        ));
    }
    // Each key's rows together, the step's own first.
    out.sort_by_key(|(key, _)| (key.contains('@'), key.clone()));
    out
}
fn too_few(pool: &'static str, now: Option<u64>, n: usize, rules: Rules) -> Suggestion {
    Suggestion {
        pool,
        now,
        value: None,
        samples: n,
        why: format!("{n} of the {} records needed", rules.min_samples),
    }
}

/// A memory or disk suggestion: the 95th percentile plus headroom, rounded
/// up, and at least the next size up from what a step was killed holding.
fn sized(
    pool: &'static str,
    values: &[f64],
    now: Option<u64>,
    killed: Option<u64>,
    rules: Rules,
) -> Suggestion {
    let n = values.len();
    let over = killed.map(|held| round_up(held as f64 * 1.5));
    if n < rules.min_samples && over.is_none() {
        return too_few(pool, now, n, rules);
    }
    let from_runs = (n >= rules.min_samples).then(|| percentile(values, PERCENTILE));
    let mut value = from_runs.map_or(0, |p| round_up(p * HEADROOM));
    let mut why = from_runs.map_or_else(String::new, |p| {
        format!("p95 {} + 25%", crate::gc::size(p as u64))
    });
    if let (Some(over), Some(held)) = (over.filter(|&o| o > value), killed) {
        value = over;
        why = format!(
            "killed holding {}; half as much again",
            crate::gc::size(held)
        );
    }
    changed(pool, now, value, n, why, over.is_some(), rules)
}

/// The suggestion, unless it is too close to what the config says now. A
/// value that was too low is always changed.
fn changed(
    pool: &'static str,
    now: Option<u64>,
    value: u64,
    samples: usize,
    why: String,
    too_low: bool,
    rules: Rules,
) -> Suggestion {
    let value = match now {
        Some(now) if !too_low && now > 0 => {
            let change = (value as f64 - now as f64).abs() / now as f64;
            (change > rules.min_change).then_some(value)
        }
        _ => Some(value),
    };
    let why = match value {
        None => format!("{why}: within {:.0}% of now", rules.min_change * 100.0),
        Some(_) => why,
    };
    Suggestion {
        pool,
        now,
        value,
        samples,
        why,
    }
}

/// The value `p` of the way up `values`, `p` from 0 to 1.
fn percentile(values: &[f64], p: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

/// A size rounded up to a quarter of its power of two, so a suggestion is
/// a round number such as `12G` or `1.25G`, never under 1M.
pub fn round_up(bytes: f64) -> u64 {
    let bytes = bytes.max((1u64 << 20) as f64);
    let step = 2f64.powi(bytes.log2().floor() as i32 - 2);
    ((bytes / step).ceil() * step) as u64
}

/// A size as a flow config writes it: `12G`, `1.25G`, `56M`.
pub fn config_size(bytes: u64) -> String {
    for (unit, scale) in [
        ("T", 1u64 << 40),
        ("G", 1 << 30),
        ("M", 1 << 20),
        ("K", 1 << 10),
    ] {
        if bytes >= scale {
            let n = bytes as f64 / scale as f64;
            let text = format!("{n:.2}");
            let text = text.trim_end_matches('0').trim_end_matches('.');
            return format!("{text}{unit}");
        }
    }
    bytes.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StepResources;

    fn record(peak: u64, busy: f64) -> Record {
        Record {
            config: "lint.hjson".into(),
            flow: "lint".into(),
            design: "uart".into(),
            job: "lint/uart@verilator".into(),
            tool: Some("verilator".into()),
            step: "lint".into(),
            service: None,
            key: None,
            outcome: "passed".into(),
            killed_for_memory: false,
            held: BTreeMap::new(),
            seconds: 1.0,
            cpu_seconds: Some(1.0),
            max_rss_bytes: None,
            memory_peak_bytes: Some(peak),
            parallelism: Some(busy),
            parallelism_p95: Some(busy),
            disk_peak_bytes: Some(1 << 20),
        }
    }

    #[test]
    fn sizes_are_rounded_up_to_round_numbers() {
        assert_eq!(
            config_size(round_up(9.4 * (1u64 << 30) as f64 * 1.25)),
            "12G"
        );
        assert_eq!(config_size(round_up(1.1 * (1u64 << 30) as f64)), "1.25G");
        assert_eq!(
            config_size(round_up(41.0 * (1u64 << 20) as f64 * 1.25)),
            "56M"
        );
        assert_eq!(config_size(round_up(10.0)), "1M");
        assert_eq!(config_size(16 << 30), "16G");
    }

    #[test]
    fn suggests_from_enough_records_only() {
        let gib = 1u64 << 30;
        let recs: Vec<Record> = (1..=4).map(|i| record(i * gib, 1.5)).collect();
        let refs: Vec<&Record> = recs.iter().collect();
        let none = StepResources::default();
        let s = suggest(&refs, &none, Rules::default());
        assert!(s.iter().all(|s| s.value.is_none()), "{s:?}");
        assert_eq!(s[0].why, "4 of the 5 records needed");

        let recs: Vec<Record> = (1..=20).map(|i| record(i * gib / 2, 3.2)).collect();
        let refs: Vec<&Record> = recs.iter().collect();
        let s = suggest(&refs, &none, Rules::default());
        // p95 of 0.5G..10G is 9.5G; with 25% 11.9G, rounded up to 12G.
        assert_eq!(s[0].pool, MEMORY);
        assert_eq!(s[0].value, Some(12 * gib));
        assert_eq!(s[0].why, "p95 9.5G + 25%");
        assert_eq!(s[2].pool, THREADS);
        assert_eq!(s[2].value, Some(4));

        // A config already within 20% is left as it is.
        let near = StepResources {
            memory: Some(11 * gib),
            threads: Some(4),
            ..StepResources::default()
        };
        let s = suggest(&refs, &near, Rules::default());
        assert_eq!(s[0].value, None);
        assert!(s[0].why.ends_with("within 20% of now"), "{}", s[0].why);
        assert_eq!(s[2].value, None);
    }

    #[test]
    fn a_step_killed_for_its_memory_gets_more_whatever_else_was_measured() {
        let gib = 1u64 << 30;
        let mut killed = record(2 * gib, 1.0);
        killed.killed_for_memory = true;
        killed.memory_peak_bytes = None;
        killed.held.insert(MEMORY.into(), 4 * gib);
        let refs = vec![&killed];
        let now = StepResources {
            memory: Some(4 * gib),
            ..StepResources::default()
        };
        let s = suggest(&refs, &now, Rules::default());
        assert_eq!(s[0].value, Some(6 * gib));
        assert_eq!(s[0].why, "killed holding 4.0G; half as much again");
    }

    #[test]
    fn a_store_is_written_read_imported_and_pruned() {
        let root = std::env::temp_dir().join(format!("doris-meas-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (ci, store) = (root.join("ci"), root.join("store"));
        let mut run = RunFile::new(Origin::default(), vec![record(1 << 30, 1.0)]);
        let written = run.write(&ci).unwrap();
        assert_eq!(RunFile::read(&written).unwrap().records, run.records);

        // Importing twice copies once.
        assert_eq!(import(&store, std::slice::from_ref(&ci)).unwrap(), (1, 0));
        assert_eq!(
            import(&store, std::slice::from_ref(&written)).unwrap(),
            (0, 1)
        );

        // A file that is not a measurement file stops the import.
        fs::write(root.join("bad.json"), "{}").unwrap();
        assert!(import(&store, &[root.join("bad.json")]).is_err());

        // An old run is pruned; a new one is kept.
        run.time = now() - 400 * 86_400;
        run.write(&store).unwrap();
        let year = Duration::from_secs(365 * 86_400);
        assert_eq!(prune(&store, year, true).unwrap().len(), 1);
        assert_eq!(load(&store).0.len(), 2);
        assert_eq!(prune(&store, year, false).unwrap().len(), 1);
        let (left, errors) = load(&store);
        assert_eq!((left.len(), errors.len()), (1, 0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tools_that_agree_share_one_value_and_the_others_have_their_own() {
        let mib = 1u64 << 20;
        let recs =
            |peak: u64, busy: f64| -> Vec<Record> { (0..5).map(|_| record(peak, busy)).collect() };
        let (slang, verible) = (recs(57 * mib, 2.6), recs(52 * mib, 0.8));
        let none = StepResources::default();
        let per_tool =
            |r: &Vec<Record>| suggest(&r.iter().collect::<Vec<_>>(), &none, Rules::default());
        let found = combine(
            "lint",
            &[
                (Some("slang".into()), per_tool(&slang)),
                (Some("verible".into()), per_tool(&verible)),
            ],
            &none,
            Rules::default(),
        );
        let keys: Vec<(&str, &str, Option<u64>)> = found
            .iter()
            .map(|(k, s)| (k.as_str(), s.pool, s.value))
            .collect();
        // Memory within 20%, and disk, are one value: the larger. Threads
        // differ, so each tool has its own.
        assert_eq!(
            keys,
            [
                ("lint", MEMORY, Some(80 * mib)),
                ("lint", DISK, Some(mib + mib / 4)),
                ("lint@slang", THREADS, Some(3)),
                ("lint@verible", THREADS, Some(1)),
            ]
        );
        assert_eq!(found[0].1.samples, 10);
        assert!(
            found[0]
                .1
                .why
                .starts_with("2 tools agree; the largest: p95"),
            "{}",
            found[0].1.why
        );
    }

    #[test]
    fn a_step_with_services_has_a_record_for_each_part() {
        let steps: Vec<StepResult> = serde_json::from_str(
            r#"[{
                "name": "run", "outcome": "passed", "seconds": 12.0, "cached": false,
                "metrics": {
                    "started": 0.0, "ended": 12.0, "waited": 0.0, "key_seconds": 2.0,
                    "cpu_seconds": 30.0, "memory_peak_bytes": 300, "disk_peak_bytes": 50,
                    "resources": {"threads": 3, "memory": 400, "disk": 64},
                    "parts": [
                        {"resources": {"threads": 1}, "cpu_seconds": 1.0, "memory_peak_bytes": 10},
                        {"service": "dut", "tool": "xcelium", "resources": {"threads": 2, "memory": 300},
                         "cpu_seconds": 29.0, "memory_peak_bytes": 290, "parallelism_p95": 2.0}
                    ]
                }
            }, {
                "name": "build", "outcome": "passed", "seconds": 5.0, "cached": true,
                "metrics": {"started": 0.0, "ended": 5.0, "waited": 0.0, "cpu_seconds": 5.0}
            }]"#,
        )
        .unwrap();
        let job = JobOf {
            flow: "testrig",
            design: "my_core",
            id: "testrig/my_core",
            config: "testrig.hjson".into(),
        };
        let recs = records(&job, &steps);
        // The cached step has none; the run step one for its command and
        // one for its service.
        type Row<'a> = (String, Option<&'a str>, Option<u64>, Option<u64>, f64);
        let parts: Vec<Row> = recs
            .iter()
            .map(|r| {
                (
                    part_key(r),
                    r.tool.as_deref(),
                    r.memory_peak_bytes,
                    r.disk_peak_bytes,
                    r.seconds,
                )
            })
            .collect();
        assert_eq!(
            parts,
            [
                ("run".into(), None, Some(10), Some(50), 10.0),
                ("run.dut".into(), Some("xcelium"), Some(290), None, 10.0),
            ]
        );
        // The command holds the step's disk; the service only its own.
        assert_eq!(recs[0].held.get(DISK), Some(&64));
        assert_eq!(recs[1].held.get(DISK), None);
        assert_eq!(recs[1].held.get(MEMORY), Some(&300));
    }
}
