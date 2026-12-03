// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Cache garbage collection: runs write GC roots, roots keep cache entries
//! alive, and collection deletes every entry no root reaches. See the book's
//! "Cache garbage collection" chapter.
//!
//! On disk, next to the cache's `entries`:
//!
//! - `roots/<id>.json`: one root per run, with the keys of the entries each
//!   of its jobs used or stored.
//! - `roots/<id>.pin`: present if the root is pinned; holds the pin's name,
//!   if it has one. A separate file, so pinning never races with the run
//!   that is still adding keys to the root.
//! - `lock`: runs hold it shared, a sweep holds it exclusive.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::tree;

const ROOT_SCHEMA: &str = "doris/gc-root/1";

/// What one run keeps alive.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Root {
    schema: String,
    pub id: String,
    /// When the run started, in seconds since the Unix epoch.
    pub time: u64,
    pub repo: PathBuf,
    /// `None` on a detached HEAD or outside git.
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub dirty: bool,
    pub command: Vec<String>,
    pub jobs: Vec<RootJob>,
    /// The run's metrics file, once the run has ended, so its metrics page
    /// can be made for as long as the root lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<serde_json::Value>,
    /// Read from the pin file, not the root's own.
    #[serde(skip)]
    pub pinned: bool,
    #[serde(skip)]
    pub pin_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RootJob {
    pub id: String,
    /// The key of every entry the job used or stored.
    pub keys: BTreeSet<String>,
    /// The job's result file, once it has one, so a report on the run needs
    /// nothing from its working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

impl RootJob {
    fn new(id: impl Into<String>) -> RootJob {
        RootJob {
            id: id.into(),
            keys: BTreeSet::new(),
            result: None,
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A time as `YYYYMMDD-HHMMSS` in UTC, so root IDs sort by age.
fn stamp(time: u64) -> String {
    // SAFETY: `gmtime_r` only reads the time and writes the `tm` it is given.
    let tm = unsafe {
        let t = time as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::gmtime_r(&t, &mut tm);
        tm
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn roots_dir(dir: &Path) -> PathBuf {
    dir.join("roots")
}

fn root_file(dir: &Path, id: &str) -> PathBuf {
    roots_dir(dir).join(format!("{id}.json"))
}

fn pin_file(dir: &Path, id: &str) -> PathBuf {
    roots_dir(dir).join(format!("{id}.pin"))
}

/// Write a root so that a reader sees the old file or the new one, never
/// half of either.
fn write_root(dir: &Path, root: &Root) -> Result<()> {
    let roots = roots_dir(dir);
    fs::create_dir_all(&roots).with_context(|| format!("creating {}", roots.display()))?;
    let tmp = roots.join(format!(".{}.tmp", root.id));
    fs::write(&tmp, serde_json::to_string_pretty(root)? + "\n")
        .with_context(|| format!("writing {}", tmp.display()))?;
    let file = root_file(dir, &root.id);
    fs::rename(&tmp, &file).with_context(|| format!("writing {}", file.display()))
}

/// Every root, oldest first, and the root files that can't be read.
fn load_roots(dir: &Path) -> (Vec<Root>, Vec<PathBuf>) {
    let (mut roots, mut bad) = (Vec::new(), Vec::new());
    let Ok(files) = fs::read_dir(roots_dir(dir)) else {
        return (roots, bad);
    };
    for path in files.flatten().map(|f| f.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let root = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Root>(&text).ok())
            .filter(|r| r.schema == ROOT_SCHEMA && name == format!("{}.json", r.id));
        match root {
            Some(mut r) => {
                if let Ok(pin) = fs::read_to_string(pin_file(dir, &r.id)) {
                    r.pinned = true;
                    r.pin_name = Some(pin.trim().to_owned()).filter(|n| !n.is_empty());
                }
                roots.push(r);
            }
            None => bad.push(path),
        }
    }
    roots.sort_by(|a, b| (a.time, &a.id).cmp(&(b.time, &b.id)));
    (roots, bad)
}

/// The cache's lock. A run holds it shared for as long as it is adding to
/// its root; a sweep holds it exclusive, so it never deletes an entry a
/// running run has just hit or stored.
pub struct Lock(#[allow(dead_code)] File);

impl Lock {
    fn open(dir: &Path) -> Result<File> {
        crate::lock::open(dir, "lock")
    }

    /// `Ok(false)` if `op` is non-blocking and the lock is held.
    fn flock(file: &File, op: libc::c_int) -> Result<bool> {
        crate::lock::flock(file, op).context("locking the cache")
    }

    pub fn shared(dir: &Path) -> Result<Lock> {
        let file = Lock::open(dir)?;
        Lock::flock(&file, libc::LOCK_SH)?;
        Ok(Lock(file))
    }

    /// `None` if a run or another collection holds the lock.
    pub fn try_exclusive(dir: &Path) -> Result<Option<Lock>> {
        let file = Lock::open(dir)?;
        Ok(Lock::flock(&file, libc::LOCK_EX | libc::LOCK_NB)?.then_some(Lock(file)))
    }

    /// Waits for runs that are using the cache to finish.
    pub fn exclusive(dir: &Path) -> Result<Lock> {
        let file = Lock::open(dir)?;
        if !Lock::flock(&file, libc::LOCK_EX | libc::LOCK_NB)? {
            eprintln!("waiting for doris runs that are using the cache to finish");
            Lock::flock(&file, libc::LOCK_EX)?;
        }
        Ok(Lock(file))
    }
}

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The root of a run in progress. It is on disk from the start, and each
/// entry the run uses or stores is added as it happens, so a run that
/// crashes still protects what it got through.
pub struct LiveRoot {
    dir: PathBuf,
    root: Mutex<Root>,
    _lock: Lock,
}

impl LiveRoot {
    pub fn start(
        dir: &Path,
        repo: &Path,
        command: Vec<String>,
        jobs: impl IntoIterator<Item = String>,
    ) -> Result<LiveRoot> {
        let lock = Lock::shared(dir)?;
        let time = now();
        let base = format!("{}-{}", stamp(time), std::process::id());
        let mut id = base.clone();
        let mut n = 1;
        while root_file(dir, &id).exists() {
            n += 1;
            id = format!("{base}-{n}");
        }
        let root = Root {
            schema: ROOT_SCHEMA.to_owned(),
            id,
            time,
            repo: repo.to_owned(),
            branch: git(repo, &["symbolic-ref", "--short", "-q", "HEAD"]).filter(|b| !b.is_empty()),
            commit: git(repo, &["rev-parse", "HEAD"]),
            dirty: git(repo, &["status", "--porcelain"]).is_some_and(|s| !s.is_empty()),
            command,
            jobs: jobs.into_iter().map(RootJob::new).collect(),
            metrics: None,
            pinned: false,
            pin_name: None,
        };
        write_root(dir, &root)?;
        Ok(LiveRoot {
            dir: dir.to_owned(),
            root: Mutex::new(root),
            _lock: lock,
        })
    }

    pub fn id(&self) -> String {
        self.root
            .lock()
            .expect("no thread panics holding it")
            .id
            .clone()
    }

    /// Change `job`'s part of the root, and write the root if `change` says
    /// it did anything.
    fn update(&self, job: &str, change: impl FnOnce(&mut RootJob) -> bool) -> Result<()> {
        let mut root = self.root.lock().expect("no thread panics holding it");
        let i = match root.jobs.iter().position(|j| j.id == job) {
            Some(i) => i,
            None => {
                root.jobs.push(RootJob::new(job));
                root.jobs.len() - 1
            }
        };
        if change(&mut root.jobs[i]) {
            write_root(&self.dir, &root)?;
        }
        Ok(())
    }

    /// Record that `job` used or stored the entry under `key`.
    pub fn used(&self, job: &str, key: &str) -> Result<()> {
        self.update(job, |j| j.keys.insert(key.to_owned()))
    }

    /// Record the run's metrics file, which is JSON.
    pub fn set_metrics(&self, json: &[u8]) -> Result<()> {
        let metrics = serde_json::from_slice(json).context("a metrics file is not JSON")?;
        let mut root = self.root.lock().expect("no thread panics holding it");
        root.metrics = Some(metrics);
        write_root(&self.dir, &root)
    }

    /// Record `job`'s result file, which is JSON.
    pub fn set_result(&self, job: &str, json: &[u8]) -> Result<()> {
        let result = serde_json::from_slice(json).context("a result file is not JSON")?;
        self.update(job, |j| {
            j.result = Some(result);
            true
        })
    }
}

/// Which root is kept whatever its age.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepLatest {
    None,
    /// The newest root of each branch.
    Branch,
    /// The newest root of each job on each branch.
    JobBranch,
}

/// When a run collects after itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auto {
    Off,
    Size,
    AgeSize,
}

/// The `gc.*` settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Unpinned roots older than this are dropped. `None` is `never`.
    pub keep_age: Option<Duration>,
    pub keep_latest: KeepLatest,
    /// With `keep_latest`, protect only this many of the most recently run
    /// branches. 0 is all of them.
    pub keep_branches: usize,
    pub drop_missing_repo: bool,
    /// In bytes.
    pub max_size: Option<u64>,
    pub auto: Auto,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            keep_age: Some(Duration::from_secs(30 * 24 * 3600)),
            keep_latest: KeepLatest::JobBranch,
            keep_branches: 0,
            drop_missing_repo: true,
            max_size: None,
            auto: Auto::Off,
        }
    }
}

impl Settings {
    /// Apply one `gc.KEY=VALUE`, as `--set` gives it.
    pub fn set(&mut self, assignment: &str) -> Result<()> {
        let (key, value) = assignment
            .split_once('=')
            .ok_or_else(|| anyhow!("`{assignment}` is not KEY=VALUE"))?;
        let bad = |expected: &str| anyhow!("{key}: `{value}` is not {expected}");
        match key {
            "gc.keep_age" => {
                self.keep_age = match value {
                    "never" => None,
                    v => Some(
                        humantime::parse_duration(v)
                            .map_err(|_| bad("a duration such as `30d`, or `never`"))?,
                    ),
                }
            }
            "gc.keep_latest" => {
                self.keep_latest = match value {
                    "none" => KeepLatest::None,
                    "branch" => KeepLatest::Branch,
                    "job-branch" => KeepLatest::JobBranch,
                    _ => return Err(bad("`none`, `branch` or `job-branch`")),
                }
            }
            "gc.keep_branches" => {
                self.keep_branches = value.parse().map_err(|_| bad("a whole number"))?
            }
            "gc.drop_missing_repo" => {
                self.drop_missing_repo = value.parse().map_err(|_| bad("`true` or `false`"))?
            }
            "gc.max_size" => {
                self.max_size = match value {
                    "none" => None,
                    v => {
                        Some(parse_size(v).ok_or_else(|| bad("a size such as `200G`, or `none`"))?)
                    }
                }
            }
            "gc.auto" => {
                self.auto = match value {
                    "off" => Auto::Off,
                    "size" => Auto::Size,
                    "age+size" => Auto::AgeSize,
                    _ => return Err(bad("`off`, `size` or `age+size`")),
                }
            }
            _ if key.starts_with("gc.") => bail!("there is no setting `{key}`"),
            _ => bail!(
                "there is no setting `{key}`: the settings are gc.*, and on `doris run`, pools.NAME"
            ),
        }
        Ok(())
    }
}

/// A size such as `200G`, `1.5M` or `4096`, in powers of 1024.
pub fn parse_size(text: &str) -> Option<u64> {
    let upper = text.trim().to_ascii_uppercase();
    let number = upper
        .trim_end_matches('B')
        .trim_end_matches('I')
        .trim_end_matches(['K', 'M', 'G', 'T']);
    let unit = upper[number.len()..].chars().next();
    let scale: u64 = match unit {
        None | Some('B') => 1,
        Some('K') => 1 << 10,
        Some('M') => 1 << 20,
        Some('G') => 1 << 30,
        Some('T') => 1 << 40,
        _ => return None,
    };
    let n: f64 = number.trim().parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some((n * scale as f64) as u64)
}

/// A size for people: `512B`, `3.2G`.
pub fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    let mut unit = 0;
    while n >= 1024.0 && unit < 4 {
        n /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes}B"),
        _ => format!("{n:.1}{}", ["B", "K", "M", "G", "T"][unit]),
    }
}

/// How long ago `time` was, to one unit: `40s`, `5m`, `3h`, `12d`.
pub fn age(time: u64) -> String {
    let secs = now().saturating_sub(time);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..172_800 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Why a root is kept, or why the age rules drop it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pinned,
    /// The root of the run that started this collection.
    Current,
    /// Protected by `keep_latest`.
    Latest,
    /// Younger than `keep_age`.
    Recent,
    MissingRepo,
    Expired,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pinned => "pinned",
            Status::Current => "current",
            Status::Latest => "latest",
            Status::Recent => "recent",
            Status::MissingRepo => "repo missing",
            Status::Expired => "expired",
        }
    }

    /// Whether the age rules drop the root.
    fn dropped(self) -> bool {
        matches!(self, Status::MissingRepo | Status::Expired)
    }

    /// Whether size-based collection may drop the root.
    fn evictable(self) -> bool {
        matches!(self, Status::Recent | Status::MissingRepo | Status::Expired)
    }
}

/// What the settings make of each root. `roots` is oldest first.
fn classify(roots: &[Root], s: &Settings, now: u64, current: Option<&str>) -> Vec<Status> {
    classify_why(roots, s, now, current).0
}

/// As [`classify`], with what each root `keep_latest` protects is the
/// newest of: the job IDs under `job-branch`, or nothing (its whole branch)
/// under `branch`. Empty for other roots.
fn classify_why(
    roots: &[Root],
    s: &Settings,
    now: u64,
    current: Option<&str>,
) -> (Vec<Status>, Vec<Vec<String>>) {
    let missing: Vec<bool> = roots
        .iter()
        .map(|r| s.drop_missing_repo && !r.repo.exists())
        .collect();
    // The newest root of each group `keep_latest` names. A root whose repo
    // is gone protects nothing, or a deleted worktree would hold the cache.
    type Branch<'a> = (&'a Path, Option<&'a str>);
    fn branch(r: &Root) -> Branch<'_> {
        (r.repo.as_path(), r.branch.as_deref())
    }
    let mut newest_run: BTreeMap<Branch, usize> = BTreeMap::new();
    let mut latest: HashSet<usize> = HashSet::new();
    let mut by_job: BTreeMap<(Branch, &str), usize> = BTreeMap::new();
    for (i, r) in roots.iter().enumerate() {
        if missing[i] {
            continue;
        }
        newest_run.insert(branch(r), i);
        for j in &r.jobs {
            by_job.insert((branch(r), j.id.as_str()), i);
        }
    }
    match s.keep_latest {
        KeepLatest::None => {}
        KeepLatest::Branch => latest.extend(newest_run.values()),
        KeepLatest::JobBranch => latest.extend(by_job.values()),
    }
    if s.keep_branches > 0 {
        let mut branches: Vec<(usize, Branch)> = newest_run.iter().map(|(b, i)| (*i, *b)).collect();
        branches.sort_by_key(|b| std::cmp::Reverse(b.0));
        let kept: HashSet<Branch> = branches
            .into_iter()
            .take(s.keep_branches)
            .map(|(_, b)| b)
            .collect();
        latest.retain(|i| kept.contains(&branch(&roots[*i])));
    }
    let mut protects: Vec<Vec<String>> = vec![Vec::new(); roots.len()];
    if s.keep_latest == KeepLatest::JobBranch {
        for ((_, job), i) in &by_job {
            if latest.contains(i) {
                protects[*i].push((*job).to_owned());
            }
        }
    }
    let statuses = roots
        .iter()
        .enumerate()
        .map(|(i, r)| {
            if r.pinned {
                Status::Pinned
            } else if current == Some(r.id.as_str()) {
                Status::Current
            } else if missing[i] {
                Status::MissingRepo
            } else if latest.contains(&i) {
                Status::Latest
            } else if s
                .keep_age
                .is_none_or(|a| now.saturating_sub(r.time) <= a.as_secs())
            {
                Status::Recent
            } else {
                Status::Expired
            }
        })
        .collect();
    (statuses, protects)
}

/// A cache entry as marking sees it.
struct Stored {
    size: u64,
    upstream: Vec<String>,
}

fn scan_entries(dir: &Path) -> HashMap<String, Stored> {
    let mut entries = HashMap::new();
    let subdirs = |d: &Path| {
        fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect::<Vec<_>>()
    };
    for shard in subdirs(&dir.join("entries")) {
        for path in subdirs(&shard) {
            let Some(key) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            entries.insert(
                key.to_owned(),
                Stored {
                    size: tree::size(&path),
                    // An entry that can't be read keeps nothing else alive.
                    upstream: cache::read_entry(&path)
                        .map(|e| e.upstream)
                        .unwrap_or_default(),
                },
            );
        }
    }
    entries
}

/// The entries a root keeps alive: those its jobs used, and the entries
/// those were built from.
fn reach<'a>(root: &'a Root, entries: &'a HashMap<String, Stored>) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    let mut todo: Vec<&str> = root
        .jobs
        .iter()
        .flat_map(|j| j.keys.iter().map(String::as_str))
        .collect();
    while let Some(key) = todo.pop() {
        if let Some((key, stored)) = entries.get_key_value(key) {
            if seen.insert(key.as_str()) {
                todo.extend(stored.upstream.iter().map(String::as_str));
            }
        }
    }
    seen
}

/// A root with what `doris gc roots` shows for it.
pub struct Listed {
    pub root: Root,
    pub status: Status,
    /// The size of everything the root reaches. Roots share entries, so
    /// dropping it may free less.
    pub size: u64,
}

/// Every root, as written, without measuring what each keeps.
pub fn roots(dir: &Path) -> Vec<Root> {
    load_roots(dir).0
}

/// Every root, oldest first.
pub fn list(dir: &Path, s: &Settings) -> Vec<Listed> {
    let (roots, _) = load_roots(dir);
    let entries = scan_entries(dir);
    let statuses = classify(&roots, s, now(), None);
    let sizes: Vec<u64> = roots
        .iter()
        .map(|r| reach(r, &entries).iter().map(|k| entries[*k].size).sum())
        .collect();
    roots
        .into_iter()
        .zip(statuses)
        .zip(sizes)
        .map(|((root, status), size)| Listed { root, status, size })
        .collect()
}

/// The root `spec` names: by ID, by pin name, by a prefix of the ID that
/// only one root has, or `latest` for the newest.
pub fn find(dir: &Path, spec: &str) -> Result<Root> {
    let (roots, _) = load_roots(dir);
    if spec == "latest" {
        return roots
            .last()
            .cloned()
            .context("there are no GC roots yet; `doris run` writes one");
    }
    if let Some(r) = roots
        .iter()
        .find(|r| r.id == spec || r.pin_name.as_deref() == Some(spec))
    {
        return Ok(r.clone());
    }
    let mut matches = roots.iter().filter(|r| r.id.starts_with(spec));
    match (matches.next(), matches.next()) {
        (Some(r), None) if !spec.is_empty() => Ok(r.clone()),
        (Some(_), Some(_)) => {
            bail!("more than one GC root starts with `{spec}`; `doris gc roots` lists them")
        }
        _ => bail!("there is no GC root `{spec}`; `doris gc roots` lists them"),
    }
}

/// Protect a root from collection, optionally under a name.
pub fn pin(dir: &Path, spec: &str, name: Option<&str>) -> Result<Root> {
    let mut root = find(dir, spec)?;
    if let Some(name) = name {
        let (roots, _) = load_roots(dir);
        if name.is_empty() || name == "latest" || name.contains(['/', '\n']) {
            bail!("`{name}` is not usable as a pin name");
        }
        if let Some(other) = roots
            .iter()
            .find(|r| r.id != root.id && (r.pin_name.as_deref() == Some(name) || r.id == name))
        {
            bail!("the name `{name}` is taken by root {}", other.id);
        }
    }
    // Pinning again without a name keeps the name it has.
    let name = name.map(str::to_owned).or(root.pin_name.take());
    let file = pin_file(dir, &root.id);
    fs::write(
        &file,
        name.as_deref()
            .map(|n| format!("{n}\n"))
            .unwrap_or_default(),
    )
    .with_context(|| format!("writing {}", file.display()))?;
    root.pinned = true;
    root.pin_name = name;
    Ok(root)
}

/// Remove a root's pin. `None` if it wasn't pinned.
pub fn unpin(dir: &Path, spec: &str) -> Result<Option<Root>> {
    let mut root = find(dir, spec)?;
    if !root.pinned {
        return Ok(None);
    }
    tree::remove(&pin_file(dir, &root.id))?;
    root.pinned = false;
    Ok(Some(root))
}

/// Where the cache keeps the outputs of `job`'s step `step` in the run that
/// wrote `root`, by output name. Empty if the step was not cached. The paths
/// last as long as the root does.
pub fn stored_outputs(dir: &Path, root: &Root, job: &str, step: &str) -> Vec<(String, PathBuf)> {
    let keys = root
        .jobs
        .iter()
        .filter(|j| j.id == job)
        .flat_map(|j| &j.keys);
    for key in keys {
        let entry_dir = cache::entry_dir(dir, key);
        if let Some(entry) = cache::read_entry(&entry_dir).filter(|e| e.step == step) {
            return entry
                .outputs
                .iter()
                .enumerate()
                .map(|(i, o)| (o.name.clone(), entry_dir.join("out").join(i.to_string())))
                .collect();
        }
    }
    Vec::new()
}

pub struct Options<'a> {
    /// Work out what would go, and change nothing.
    pub dry_run: bool,
    /// Apply the age rules. Without them only size-based collection runs,
    /// and only if the cache is over `max_size`.
    pub age: bool,
    /// The root of the run that started the collection, which is kept.
    pub current: Option<&'a str>,
    /// Wait for runs that are using the cache, instead of giving up.
    pub wait: bool,
}

pub struct Dropped {
    pub root: Root,
    /// The rule that dropped it.
    pub why: &'static str,
}

/// A root old enough for the age rules to drop, kept by `keep_latest`.
pub struct Kept {
    pub root: Root,
    /// The jobs it is the newest root of on its branch, under `job-branch`.
    /// Empty under `branch`, where it is the newest root of its branch.
    pub jobs: Vec<String>,
}

/// What a collection removed, or would remove.
#[derive(Default)]
pub struct Report {
    pub dropped: Vec<Dropped>,
    /// Roots the age rules would have dropped but for `keep_latest`.
    pub kept: Vec<Kept>,
    /// Root files that could not be read, which are removed.
    pub unreadable: Vec<PathBuf>,
    /// How many entries were deleted.
    pub entries: usize,
    /// The cache's size before and after, in bytes.
    pub before: u64,
    pub after: u64,
    /// `max_size`, if the cache is still over it with only pinned and
    /// `keep_latest` roots left.
    pub over: Option<u64>,
}

/// Drop roots as the settings say, then delete every entry no remaining root
/// reaches. `None` if runs are using the cache and `wait` is off.
pub fn collect(dir: &Path, s: &Settings, o: &Options) -> Result<Option<Report>> {
    let _lock = match (o.dry_run, o.wait) {
        (true, _) => None,
        (false, true) => Some(Lock::exclusive(dir)?),
        (false, false) => match Lock::try_exclusive(dir)? {
            Some(lock) => Some(lock),
            None => return Ok(None),
        },
    };
    // Read under the lock: no run is adding to a root or the entries now.
    let (roots, unreadable) = load_roots(dir);
    let entries = scan_entries(dir);
    let leftovers = dir.join("tmp");
    let before = entries.values().map(|e| e.size).sum::<u64>() + tree::size(&leftovers);
    let mut report = Report {
        before,
        after: before,
        ..Report::default()
    };
    if !o.age && s.max_size.is_none_or(|max| before <= max) {
        return Ok(Some(report));
    }
    report.unreadable = unreadable;

    let now = now();
    let (statuses, mut protects) = classify_why(&roots, s, now, o.current);
    if let (true, Some(age)) = (o.age, s.keep_age) {
        for (i, root) in roots.iter().enumerate() {
            if statuses[i] == Status::Latest && now.saturating_sub(root.time) > age.as_secs() {
                report.kept.push(Kept {
                    root: root.clone(),
                    jobs: std::mem::take(&mut protects[i]),
                });
            }
        }
    }
    let mut live: Vec<bool> = statuses.iter().map(|st| !(o.age && st.dropped())).collect();
    let mut why: Vec<&'static str> = statuses.iter().map(|st| st.label()).collect();

    // How many live roots reach each entry. An entry is deleted when its
    // count is zero, so dropping one more root costs only what it reached.
    let reached: Vec<HashSet<&str>> = roots.iter().map(|r| reach(r, &entries)).collect();
    let mut count: HashMap<&str, usize> = HashMap::new();
    for (i, keys) in reached.iter().enumerate() {
        if live[i] {
            for &k in keys {
                *count.entry(k).or_default() += 1;
            }
        }
    }
    let mut total: u64 = count.keys().map(|k| entries[*k].size).sum();

    if let Some(max) = s.max_size {
        // `roots` is oldest first.
        for i in 0..roots.len() {
            if total <= max {
                break;
            }
            if !live[i] || !statuses[i].evictable() {
                continue;
            }
            live[i] = false;
            why[i] = "size";
            for &k in &reached[i] {
                let n = count.get_mut(k).expect("counted for every live root");
                *n -= 1;
                if *n == 0 {
                    count.remove(k);
                    total -= entries[k].size;
                }
            }
        }
        if total > max {
            report.over = Some(max);
        }
    }

    let delete: Vec<&String> = entries
        .keys()
        .filter(|k| !count.contains_key(k.as_str()))
        .collect();
    report.entries = delete.len();
    report.after = total;
    if !o.dry_run {
        // Roots go first: if this is cut short, what is left is unreachable
        // entries, which the next collection deletes.
        for (i, root) in roots.iter().enumerate() {
            if !live[i] {
                tree::remove(&root_file(dir, &root.id))?;
                tree::remove(&pin_file(dir, &root.id))?;
            }
        }
        for path in &report.unreadable {
            tree::remove(path)?;
        }
        for key in delete {
            let entry = cache::entry_dir(dir, key);
            tree::remove(&entry)?;
            // The shard directory, if that was its last entry.
            let _ = fs::remove_dir(entry.parent().expect("an entry directory has a parent"));
        }
        // Nothing is being stored, so anything here was left by a crash.
        tree::remove(&leftovers)?;
    }
    report.dropped = roots
        .into_iter()
        .zip(live)
        .zip(why)
        .filter(|((_, live), _)| !live)
        .map(|((root, _), why)| Dropped { root, why })
        .collect();
    Ok(Some(report))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("doris-gc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Store an entry of about `bytes` bytes, built from `upstream`.
    fn entry(dir: &Path, key: &str, bytes: usize, upstream: &[&str]) {
        let e = cache::entry_dir(dir, key);
        fs::create_dir_all(e.join("out")).unwrap();
        fs::write(e.join("out/0"), vec![b'x'; bytes]).unwrap();
        let json = serde_json::json!({
            "schema": "doris/cache-entry/1",
            "step": "s",
            "passed": true,
            "outputs": [{"name": "o", "hash": "h"}],
            "upstream": upstream,
        });
        fs::write(e.join("entry.json"), json.to_string()).unwrap();
    }

    fn has(dir: &Path, key: &str) -> bool {
        cache::entry_dir(dir, key).exists()
    }

    /// A root that is `days` old, for one job on `branch` of `repo`.
    fn root(dir: &Path, id: &str, days: u64, repo: &Path, branch: &str, job: &str, keys: &[&str]) {
        let root = Root {
            schema: ROOT_SCHEMA.to_owned(),
            id: id.to_owned(),
            time: now() - days * 86_400,
            repo: repo.to_owned(),
            branch: Some(branch.to_owned()),
            commit: None,
            dirty: false,
            command: vec![],
            jobs: vec![RootJob {
                keys: keys.iter().map(|k| k.to_string()).collect(),
                ..RootJob::new(job)
            }],
            metrics: None,
            pinned: false,
            pin_name: None,
        };
        write_root(dir, &root).unwrap();
    }

    /// A collection that doesn't wait, when nothing in the test holds the
    /// lock. A test on another thread that is starting a command holds a
    /// copy of every open descriptor between its fork and its exec, a lock
    /// just released among them, so the lock can look held for a moment.
    pub(crate) fn unheld(dir: &Path, s: &Settings, o: &Options) -> Report {
        for _ in 0..5000 {
            if let Some(report) = collect(dir, s, o).unwrap() {
                return report;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the lock is still held");
    }

    fn gc(dir: &Path, s: &Settings, dry_run: bool) -> Report {
        let o = Options {
            dry_run,
            age: true,
            current: None,
            wait: false,
        };
        unheld(dir, s, &o)
    }

    fn ids(report: &Report) -> Vec<(&str, &str)> {
        report
            .dropped
            .iter()
            .map(|d| (d.root.id.as_str(), d.why))
            .collect()
    }

    #[test]
    fn sweeps_what_no_root_reaches() {
        let d = tmp("sweep");
        entry(&d, "aa1", 100, &[]);
        entry(&d, "bb1", 100, &["aa1"]);
        entry(&d, "cc1", 100, &[]);
        fs::create_dir_all(d.join("tmp/left-by-a-crash")).unwrap();
        // The root names only the final entry; its upstream is kept too.
        root(&d, "r1", 0, &d, "main", "j", &["bb1", "gone"]);

        let dry = gc(&d, &Settings::default(), true);
        assert_eq!((dry.entries, dry.dropped.len()), (1, 0));
        assert!(dry.before > dry.after);
        assert!(has(&d, "cc1"));

        let report = gc(&d, &Settings::default(), false);
        assert_eq!(report.entries, 1);
        assert!(has(&d, "aa1") && has(&d, "bb1") && !has(&d, "cc1"));
        assert!(!d.join("entries/cc").exists());
        assert!(!d.join("tmp").exists());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn age_rules_pick_the_roots_to_drop() {
        let d = tmp("age");
        let repo = d.join("repo");
        fs::create_dir_all(&repo).unwrap();
        for k in ["aa1", "bb1", "cc1", "dd1", "ee1", "ff1"] {
            entry(&d, k, 10, &[]);
        }
        root(&d, "old-a", 90, &repo, "main", "a", &["aa1"]);
        root(&d, "new-a", 60, &repo, "main", "a", &["bb1"]);
        root(&d, "old-b", 50, &repo, "main", "b", &["cc1"]);
        root(&d, "pinned", 80, &repo, "main", "a", &["dd1"]);
        root(
            &d,
            "gone",
            0,
            &d.join("deleted-worktree"),
            "main",
            "a",
            &["ee1"],
        );
        root(&d, "recent", 1, &repo, "other", "a", &["ff1"]);
        root(&d, "stale", 70, &repo, "other", "a", &[]);
        pin(&d, "pinned", Some("release-1")).unwrap();

        // Newest of each job on each branch stays, whatever its age, and the
        // report says which old roots that kept and for which jobs.
        let report = gc(&d, &Settings::default(), true);
        assert_eq!(
            ids(&report),
            [
                ("old-a", "expired"),
                ("stale", "expired"),
                ("gone", "repo missing")
            ]
        );
        let kept: Vec<(&str, Vec<String>)> = report
            .kept
            .iter()
            .map(|k| (k.root.id.as_str(), k.jobs.clone()))
            .collect();
        assert_eq!(
            kept,
            [
                ("new-a", vec!["a".to_owned()]),
                ("old-b", vec!["b".to_owned()])
            ]
        );
        // Without `keep_latest` age alone decides; the pin still holds.
        let mut s = Settings::default();
        s.set("gc.keep_latest=none").unwrap();
        let report = gc(&d, &s, true);
        assert!(report.kept.is_empty());
        assert_eq!(
            ids(&report),
            [
                ("old-a", "expired"),
                ("stale", "expired"),
                ("new-a", "expired"),
                ("old-b", "expired"),
                ("gone", "repo missing")
            ]
        );
        // Newest of each branch only.
        let mut s = Settings::default();
        s.set("gc.keep_latest=branch").unwrap();
        let dropped = gc(&d, &s, true);
        let kept: Vec<_> = dropped
            .kept
            .iter()
            .map(|k| (k.root.id.as_str(), k.jobs.len()))
            .collect();
        assert_eq!(kept, [("old-b", 0)]);
        assert_eq!(
            ids(&dropped)[..3],
            [
                ("old-a", "expired"),
                ("stale", "expired"),
                ("new-a", "expired")
            ]
        );
        assert!(!ids(&dropped).contains(&("old-b", "expired")));
        // Only the most recently run branch is protected: `other`.
        s.set("gc.keep_branches=1").unwrap();
        assert!(ids(&gc(&d, &s, true)).contains(&("old-b", "expired")));
        // No age limit, and missing repos left alone: nothing goes.
        let mut s = Settings::default();
        s.set("gc.keep_age=never").unwrap();
        s.set("gc.drop_missing_repo=false").unwrap();
        assert!(gc(&d, &s, true).dropped.is_empty());

        let report = gc(&d, &Settings::default(), false);
        assert_eq!(report.entries, 2);
        assert!(!has(&d, "aa1") && !has(&d, "ee1"));
        assert!(has(&d, "bb1") && has(&d, "cc1") && has(&d, "dd1") && has(&d, "ff1"));
        let left: Vec<String> = list(&d, &Settings::default())
            .into_iter()
            .map(|l| format!("{} {}", l.root.id, l.status.label()))
            .collect();
        assert_eq!(
            left,
            [
                "pinned pinned",
                "new-a latest",
                "old-b latest",
                "recent latest"
            ]
        );

        // An unpinned root ages out like any other.
        assert!(unpin(&d, "release-1").unwrap().is_some());
        assert!(unpin(&d, "pinned").unwrap().is_none());
        assert_eq!(
            ids(&gc(&d, &Settings::default(), false)),
            [("pinned", "expired")]
        );
        assert!(!has(&d, "dd1"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn size_rule_drops_oldest_roots_until_the_cache_fits() {
        let d = tmp("size");
        entry(&d, "sh1", 4000, &[]);
        entry(&d, "aa1", 4000, &["sh1"]);
        entry(&d, "bb1", 4000, &["sh1"]);
        entry(&d, "cc1", 4000, &["sh1"]);
        entry(&d, "dd1", 4000, &[]);
        root(&d, "r1", 4, &d, "main", "a", &["aa1"]);
        root(&d, "r2", 3, &d, "main", "a", &["bb1"]);
        root(&d, "r3", 2, &d, "main", "a", &["cc1"]);
        root(&d, "r4", 1, &d, "main", "b", &["dd1"]);

        // Room for three entries: `sh1` is shared, so dropping r1 frees only
        // `aa1` and r2 has to go as well. r3 and r4 are each job's newest.
        let mut s = Settings::default();
        s.set("gc.max_size=14K").unwrap();
        let report = gc(&d, &s, false);
        assert_eq!(ids(&report), [("r1", "size"), ("r2", "size")]);
        assert_eq!((report.entries, report.over), (2, None));
        assert!(has(&d, "sh1") && has(&d, "cc1") && has(&d, "dd1"));
        assert!(!has(&d, "aa1") && !has(&d, "bb1"));

        // Only protected roots are left: nothing more goes, and it says so.
        s.set("gc.max_size=1K").unwrap();
        let report = gc(&d, &s, false);
        assert!(report.dropped.is_empty());
        assert_eq!(report.over, Some(1024));

        // A run's own collection never drops its own root, and without the
        // age rules it does nothing while the cache fits.
        s.set("gc.keep_latest=none").unwrap();
        let o = Options {
            dry_run: false,
            age: false,
            current: Some("r4"),
            wait: false,
        };
        let report = unheld(&d, &s, &o);
        assert_eq!(ids(&report), [("r3", "size")]);
        assert_eq!(report.over, Some(1024));
        s.set("gc.max_size=1G").unwrap();
        entry(&d, "zz1", 10, &[]);
        assert_eq!(unheld(&d, &s, &o).entries, 0);
        assert!(has(&d, "zz1"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_run_holds_off_collection() {
        let d = tmp("lock");
        entry(&d, "aa1", 10, &[]);
        let live = LiveRoot::start(&d, &d, vec!["doris".into()], ["j".to_owned()]).unwrap();
        live.used("j", "aa1").unwrap();
        live.used("other", "aa1").unwrap();
        live.set_result("j", br#"{"outcome": "passed"}"#).unwrap();
        assert!(live.set_result("j", b"not json").is_err());
        let o = Options {
            dry_run: false,
            age: true,
            current: None,
            wait: false,
        };
        assert!(collect(&d, &Settings::default(), &o).unwrap().is_none());
        let id = live.id();
        drop(live);
        let report = unheld(&d, &Settings::default(), &o);
        assert_eq!(report.entries, 0);
        assert!(has(&d, "aa1"));
        // Roots are found by ID, by a prefix only one has, or by pin name.
        assert_eq!(find(&d, &id[..id.len() - 1]).unwrap().id, id);
        pin(&d, &id, Some("keep")).unwrap();
        let found = find(&d, "keep").unwrap();
        assert_eq!((&found.id, found.jobs.len()), (&id, 2));
        assert_eq!(find(&d, "latest").unwrap().id, id);
        assert_eq!(found.jobs[0].result.as_ref().unwrap()["outcome"], "passed");
        let (name, path) = stored_outputs(&d, &found, "j", "s").remove(0);
        assert_eq!((name.as_str(), path.exists()), ("o", true));
        assert!(stored_outputs(&d, &found, "j", "other-step").is_empty());
        assert!(find(&d, "nothing").is_err());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn parses_settings() {
        let mut s = Settings::default();
        s.set("gc.keep_age=7d").unwrap();
        s.set("gc.max_size=1.5G").unwrap();
        s.set("gc.auto=age+size").unwrap();
        assert_eq!(s.keep_age, Some(Duration::from_secs(7 * 86_400)));
        assert_eq!(s.max_size, Some(3 << 29));
        assert_eq!(s.auto, Auto::AgeSize);
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("2k"), Some(2048));
        assert_eq!(parse_size("1GiB"), Some(1 << 30));
        assert_eq!(parse_size("big"), None);
        assert_eq!(parse_size("-1G"), None);
        for bad in ["gc.max_size=lots", "gc.nope=1", "jobs.max=4", "gc.auto"] {
            assert!(s.set(bad).is_err(), "{bad}");
        }
        assert_eq!(size(512), "512B");
        assert_eq!(size(3 << 29), "1.5G");
    }
}
