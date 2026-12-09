// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Settings: how and where a run happens on this machine, never what it
//! makes. They are read in layers, each overriding the one before key by
//! key: built-in defaults, `/etc/doris/settings.*` (`%ProgramData%\doris`
//! on Windows), the user's `$XDG_CONFIG_HOME/doris/settings.*` (by default
//! `~/.config`, or `%APPDATA%` on Windows), the checkout's untracked
//! `.doris/settings.*`, a `--settings FILE`, `-j`, then each `--set`. The
//! system and user files can put a ceiling on some keys under `limits`.
//!
//! No setting is part of a cache key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::enforce::{Enforce, Measure};
use crate::{config, gc, step, tools};

/// Where one layer's settings came from, as `doris settings` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Default,
    File(PathBuf),
    /// A file's `limits`, which capped a later value.
    Limit(PathBuf),
    /// A command-line flag, such as `-j` or `--set`.
    Flag(&'static str),
}

impl Origin {
    pub fn label(&self) -> String {
        match self {
            Origin::Default => "default".to_owned(),
            Origin::File(p) => p.display().to_string(),
            Origin::Limit(p) => format!("{} (limit)", p.display()),
            Origin::Flag(f) => f.to_string(),
        }
    }
}

/// The layer a settings file was found at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// `/etc/doris/settings.*`.
    System,
    /// `$XDG_CONFIG_HOME/doris/settings.*`.
    User,
    /// The checkout's `.doris/settings.*`.
    Checkout,
    /// `--settings FILE`.
    Flag,
}

impl Layer {
    /// Whether a file at this layer may set `limits`. A limit is a policy
    /// for the machine or the person, so the checkout's file and a one-off
    /// `--settings FILE` can't set one.
    fn may_limit(self) -> bool {
        matches!(self, Layer::System | Layer::User)
    }
}

/// The files and flags settings are read from, in the order they apply.
#[derive(Default)]
pub struct Sources {
    /// Settings files, each with the layer it was found at.
    pub files: Vec<(Layer, PathBuf)>,
    /// `-j N`.
    pub jobs: Option<usize>,
    /// `--set KEY=VALUE`, in the order given.
    pub set: Vec<String>,
}

/// The directories settings files are looked for in, other than a
/// `--settings FILE`: the system's, the user's, and the checkout's.
pub fn layer_dirs(repo_root: Option<&Path>) -> Vec<(Layer, PathBuf)> {
    let mut dirs = vec![(Layer::System, crate::sys::system_config_dir())];
    if let Some(user) = crate::sys::config_home() {
        dirs.push((Layer::User, user.join("doris")));
    }
    if let Some(root) = repo_root {
        dirs.push((Layer::Checkout, root.join(".doris")));
    }
    dirs
}

/// The settings file in `dir`, if there is one. Two, in different formats,
/// is an error rather than one silently winning.
pub fn find(dir: &Path) -> Result<Option<PathBuf>> {
    let found: Vec<PathBuf> = config::EXTENSIONS
        .iter()
        .map(|ext| dir.join(format!("settings.{ext}")))
        .filter(|p| p.is_file())
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        _ => {
            let names: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
            bail!(
                "two settings files at the same layer: {}; keep one",
                names.join(" and ")
            )
        }
    }
}

/// The sources for a command: the settings files of every layer that has
/// one, then `--settings FILE`, `-j` and `--set`.
pub fn sources(
    repo_root: Option<&Path>,
    file: Option<&Path>,
    jobs: Option<usize>,
    set: &[String],
) -> Result<Sources> {
    let mut files = Vec::new();
    for (layer, dir) in layer_dirs(repo_root) {
        files.extend(find(&dir)?.map(|f| (layer, f)));
    }
    if let Some(file) = file {
        if !file.is_file() {
            bail!("--settings: no file `{}`", file.display());
        }
        files.push((Layer::Flag, file.to_owned()));
    }
    Ok(Sources {
        files,
        jobs,
        set: set.to_vec(),
    })
}

/// The `dirs.*` settings a run reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    /// Keep the working directory of a step that failed, so the failure can
    /// be looked into without running it again.
    pub keep_failed: bool,
    /// Working directories kept whole are removed once they are older than
    /// this. `None` is `never`.
    pub work_max_age: Option<Duration>,
}

impl Default for Dirs {
    fn default() -> Dirs {
        Dirs {
            keep_failed: true,
            work_max_age: Some(Duration::from_secs(14 * 24 * 3600)),
        }
    }
}

/// The `measurements.*` settings, and the `resources.*` ones that say what
/// `doris resources` needs of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Measurements {
    /// The store. `None` is `off`: nothing is kept.
    pub dir: Option<PathBuf>,
    /// Runs older than this are removed by `doris gc`. `None` is `never`.
    pub max_age: Option<Duration>,
    pub rules: crate::measurements::Rules,
}

impl Default for Measurements {
    fn default() -> Measurements {
        Measurements {
            dir: crate::measurements::default_dir().ok(),
            max_age: Some(Duration::from_secs(365 * 24 * 3600)),
            rules: crate::measurements::Rules::default(),
        }
    }
}

/// Who waits for a licence that is not free: `licences.wait`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LicenceWait {
    /// doris: the tool is run without its own queueing, and a step that got
    /// no licence gives back what it holds and is started again later.
    #[default]
    Doris,
    /// The tool, in the licence server's queue, holding the step's place
    /// while it waits.
    Tool,
    /// Nobody: a step that gets no licence fails at once.
    Fail,
}

impl LicenceWait {
    pub fn parse(value: &str) -> Result<LicenceWait> {
        match value {
            "doris" => Ok(LicenceWait::Doris),
            "tool" => Ok(LicenceWait::Tool),
            "fail" => Ok(LicenceWait::Fail),
            _ => bail!("licences.wait: `{value}` is not `doris`, `tool` or `fail`"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LicenceWait::Doris => "doris",
            LicenceWait::Tool => "tool",
            LicenceWait::Fail => "fail",
        }
    }
}

/// The `licences.*` settings: how a step that gets no licence waits for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Licences {
    pub wait: LicenceWait,
    /// How long doris waits before it first starts such a step again. Each
    /// wait after is twice the one before, up to `retry_max`.
    pub retry: Duration,
    pub retry_max: Duration,
    /// How long a step goes without a licence before it is given up on.
    /// `None` is `never`.
    pub timeout: Option<Duration>,
}

impl Default for Licences {
    fn default() -> Licences {
        Licences {
            wait: LicenceWait::Doris,
            retry: Duration::from_secs(30),
            retry_max: Duration::from_secs(5 * 60),
            timeout: Some(Duration::from_secs(60 * 60)),
        }
    }
}

impl Licences {
    /// How long to wait after the `tries`th time a step got no licence: the
    /// first wait is `retry`, and each after it twice the one before, up to
    /// `retry_max`.
    pub fn backoff(&self, tries: u32) -> Duration {
        let doubling = 2u32.saturating_pow(tries.saturating_sub(1).min(16));
        self.retry
            .saturating_mul(doubling)
            .min(self.retry_max.max(self.retry))
    }
}

/// The ceilings the system and user files' `limits` put on `jobs.max`
/// and each pool's size, which a change while a run runs is held to as
/// well.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ceilings {
    pub jobs_max: Option<usize>,
    pub pools: BTreeMap<String, u64>,
}

/// Every setting, as the layers leave it.
#[derive(Debug)]
pub struct Settings {
    pub gc: gc::Settings,
    /// The sizes of resource pools that a layer set, with `None` for
    /// `unlimited`. The rest are the machine's: see the book's "Resource
    /// pools".
    pub pools: BTreeMap<String, Option<u64>>,
    pub dirs: Dirs,
    /// Where each tool that is not on `PATH` is, by tool name. Only that
    /// tool's commands and probes see the directory.
    pub tool_paths: BTreeMap<String, PathBuf>,
    /// The directories plugins are loaded from, beside those built in.
    pub plugin_dirs: Vec<PathBuf>,
    /// The most steps run at once. `None` is one per CPU thread.
    pub jobs_max: Option<usize>,
    /// Whether what a step holds is enforced, or only reserved.
    pub enforce: Enforce,
    /// The cgroup `resources.enforce = cgroup` makes a cgroup per step
    /// in. `None` is doris's own.
    pub cgroup: Option<PathBuf>,
    /// Whether each step is pinned to as many CPUs as it holds threads.
    pub pin: bool,
    /// How steps are measured when nothing is enforced.
    pub measure: Measure,
    /// Where measurements are kept, and for how long, and what
    /// `doris resources` needs of them.
    pub measurements: Measurements,
    /// How steps wait for licences.
    pub licences: Licences,
    /// Where `doris run` serves its control socket, if it does.
    pub control_socket: Option<PathBuf>,
    /// What `limits` caps `jobs.max` and the pools at.
    pub ceilings: Ceilings,
    /// Each key a layer set: its value as written, and where from.
    pub origins: BTreeMap<String, (String, Origin)>,
    /// Values a limit lowered.
    pub warnings: Vec<String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            gc: gc::Settings::default(),
            pools: BTreeMap::new(),
            dirs: Dirs::default(),
            tool_paths: BTreeMap::new(),
            plugin_dirs: Vec::new(),
            jobs_max: None,
            enforce: Enforce::Off,
            cgroup: None,
            pin: false,
            measure: Measure::Auto,
            measurements: Measurements::default(),
            licences: Licences::default(),
            control_socket: None,
            ceilings: Ceilings::default(),
            origins: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }
}

/// One key as a layer gives it.
struct Assignment {
    key: String,
    value: String,
    origin: Origin,
    /// What a relative path in the value is relative to.
    base: PathBuf,
}

/// The ceilings the system and user files' `limits` set. Where both limit
/// a key the lower one holds, so a user can tighten a site's limit but not
/// raise it.
#[derive(Default)]
struct Limits {
    jobs_max: Option<(usize, PathBuf)>,
    pools: BTreeMap<String, (u64, PathBuf)>,
}

impl Settings {
    /// Read every source, in order.
    pub fn load(sources: &Sources) -> Result<Settings> {
        let mut assignments = Vec::new();
        let mut limits = Limits::default();
        for (layer, file) in &sources.files {
            let (values, file_limits) = read_file(file)?;
            if !file_limits.is_empty() && !layer.may_limit() {
                bail!(
                    "{}: only the system and user settings files can set `limits`",
                    file.display()
                );
            }
            let base = file.parent().unwrap_or(Path::new("/")).to_owned();
            for (key, value) in file_limits {
                limits
                    .add(&key, &value, file)
                    .with_context(|| file.display().to_string())?;
            }
            assignments.extend(values.into_iter().map(|(key, value)| Assignment {
                key,
                value,
                origin: Origin::File(file.clone()),
                base: base.clone(),
            }));
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if let Some(n) = sources.jobs {
            assignments.push(Assignment {
                key: "jobs.max".to_owned(),
                value: n.to_string(),
                origin: Origin::Flag("-j"),
                base: cwd.clone(),
            });
        }
        for set in &sources.set {
            let (key, value) = set
                .split_once('=')
                .ok_or_else(|| anyhow!("--set `{set}` is not KEY=VALUE"))?;
            assignments.push(Assignment {
                key: key.to_owned(),
                value: value.to_owned(),
                origin: Origin::Flag("--set"),
                base: cwd.clone(),
            });
        }
        let mut settings = Settings::default();
        for a in &assignments {
            settings.apply(a).with_context(|| a.origin.label())?;
            settings
                .origins
                .insert(a.key.clone(), (a.value.clone(), a.origin.clone()));
        }
        settings.cap(&limits);
        settings.ceilings = Ceilings {
            jobs_max: limits.jobs_max.as_ref().map(|(max, _)| *max),
            pools: limits
                .pools
                .iter()
                .map(|(p, (max, _))| (p.clone(), *max))
                .collect(),
        };
        Ok(settings)
    }

    fn apply(&mut self, a: &Assignment) -> Result<()> {
        let (key, value) = (a.key.as_str(), a.value.as_str());
        if key.starts_with("gc.") {
            return self.gc.set(&format!("{key}={value}"));
        }
        if let Some(pool) = key.strip_prefix("pools.") {
            let size = pool_size(pool, value)?;
            self.pools.insert(pool.to_owned(), size);
            return Ok(());
        }
        if let Some(name) = key
            .strip_prefix("tools.")
            .and_then(|k| k.strip_suffix(".path"))
        {
            // Which tools there are depends on the plugins, which a later
            // layer can add to: see `check_tools`.
            let dir = a.base.join(value);
            if !dir.is_dir() {
                bail!("{key}: `{}` is not a directory", dir.display());
            }
            self.tool_paths.insert(name.to_owned(), dir);
            return Ok(());
        }
        if key == "plugins.path" {
            self.plugin_dirs = std::env::split_paths(value)
                .filter(|d| !d.as_os_str().is_empty())
                .map(|d| a.base.join(d))
                .collect();
            for dir in &self.plugin_dirs {
                if !dir.is_dir() {
                    bail!("{key}: `{}` is not a directory", dir.display());
                }
            }
            return Ok(());
        }
        match key {
            "jobs.max" => self.jobs_max = Some(positive(key, value)? as usize),
            "resources.enforce" => self.enforce = Enforce::parse(value)?,
            "resources.cgroup" => {
                let dir = a.base.join(value);
                if !dir.is_dir() {
                    bail!("{key}: `{}` is not a directory", dir.display());
                }
                self.cgroup = Some(dir);
            }
            "resources.measure" => self.measure = Measure::parse(value)?,
            "control.socket" => {
                if !crate::sys::LOCAL_SOCKETS {
                    bail!("{key}: {} has no control socket", crate::sys::OS);
                }
                self.control_socket = Some(a.base.join(value))
            }
            "resources.min_samples" => {
                self.measurements.rules.min_samples = positive(key, value)? as usize
            }
            "resources.min_change" => {
                let pct = value
                    .strip_suffix('%')
                    .and_then(|n| n.trim().parse::<f64>().ok())
                    .filter(|n| (0.0..1000.0).contains(n))
                    .ok_or_else(|| anyhow!("{key}: `{value}` is not a percentage such as `20%`"))?;
                self.measurements.rules.min_change = pct / 100.0;
            }
            "measurements.dir" => {
                self.measurements.dir = match value {
                    "off" => None,
                    v => Some(a.base.join(v)),
                }
            }
            "measurements.max_age" => {
                self.measurements.max_age = match value {
                    "never" => None,
                    v => Some(humantime::parse_duration(v).map_err(|_| {
                        anyhow!("{key}: `{value}` is not a duration such as `365d`, or `never`")
                    })?),
                }
            }
            "resources.pin" => {
                self.pin = value
                    .parse()
                    .map_err(|_| anyhow!("{key}: `{value}` is not `true` or `false`"))?;
                if self.pin && !crate::sys::CAN_PIN {
                    bail!("{key}: {} cannot pin a process to CPUs", crate::sys::OS);
                }
            }
            "licences.wait" => self.licences.wait = LicenceWait::parse(value)?,
            "licences.retry" | "licences.retry_max" => {
                let d = humantime::parse_duration(value)
                    .ok()
                    .filter(|d| !d.is_zero())
                    .ok_or_else(|| anyhow!("{key}: `{value}` is not a duration such as `30s`"))?;
                match key {
                    "licences.retry" => self.licences.retry = d,
                    _ => self.licences.retry_max = d,
                }
            }
            "licences.timeout" => {
                self.licences.timeout = match value {
                    "never" => None,
                    v => Some(humantime::parse_duration(v).map_err(|_| {
                        anyhow!("{key}: `{value}` is not a duration such as `1h`, or `never`")
                    })?),
                }
            }
            "dirs.keep_failed" => {
                self.dirs.keep_failed = value
                    .parse()
                    .map_err(|_| anyhow!("{key}: `{value}` is not `true` or `false`"))?
            }
            "dirs.work_max_age" => {
                self.dirs.work_max_age = match value {
                    "never" => None,
                    v => Some(humantime::parse_duration(v).map_err(|_| {
                        anyhow!("{key}: `{value}` is not a duration such as `14d`, or `never`")
                    })?),
                }
            }
            _ => bail!(
                "there is no setting `{key}`: the settings are jobs.max, pools.NAME, resources.enforce, resources.cgroup, resources.pin, resources.measure, resources.min_samples, resources.min_change, measurements.dir, measurements.max_age, licences.wait, licences.retry, licences.retry_max, licences.timeout, dirs.keep_failed, dirs.work_max_age, tools.NAME.path, plugins.path, control.socket and gc.*"
            ),
        }
        Ok(())
    }

    /// Lower what is over a limit, and say so.
    fn cap(&mut self, limits: &Limits) {
        if let Some((max, file)) = &limits.jobs_max {
            let asked = self.jobs_max.unwrap_or(usize::MAX);
            if asked > *max {
                if self.jobs_max.is_some() {
                    self.warnings.push(format!(
                        "jobs.max {asked} is over the limit of {max} in {}; running with {max}",
                        file.display()
                    ));
                }
                self.jobs_max = Some(*max);
                self.origins.insert(
                    "jobs.max".to_owned(),
                    (max.to_string(), Origin::Limit(file.clone())),
                );
            }
        }
        for (pool, (max, file)) in &limits.pools {
            let asked = self.pools.get(pool).copied().flatten();
            if asked.is_none_or(|a| a > *max) {
                if self.pools.contains_key(pool) {
                    let asked = asked.map_or("unlimited".to_owned(), |a| step::amount(pool, a));
                    self.warnings.push(format!(
                        "pools.{pool} {asked} is over the limit of {} in {}; running with {}",
                        step::amount(pool, *max),
                        file.display(),
                        step::amount(pool, *max)
                    ));
                }
                self.pools.insert(pool.clone(), Some(*max));
                self.origins.insert(
                    format!("pools.{pool}"),
                    (step::amount(pool, *max), Origin::Limit(file.clone())),
                );
            }
        }
    }

    /// An error if a `tools.NAME.path` names no tool. Called once the
    /// plugins, which `plugins.path` adds to, are known.
    pub fn check_tools(&self) -> Result<()> {
        for name in self.tool_paths.keys() {
            if tools::capabilities(name).is_empty() {
                let (_, origin) = &self.origins[&format!("tools.{name}.path")];
                bail!(
                    "{}: tools.{name}.path: no tool is named `{name}`",
                    origin.label()
                );
            }
        }
        Ok(())
    }

    pub fn table(&self) -> Vec<(String, String, String)> {
        let g = gc::Settings::default();
        debug_assert_eq!(g.keep_age, Some(Duration::from_secs(30 * 24 * 3600)));
        let defaults: [(&str, String); 22] = [
            ("jobs.max", "one per CPU thread".to_owned()),
            ("resources.enforce", Enforce::Off.label().to_owned()),
            ("resources.cgroup", "doris's own".to_owned()),
            ("resources.pin", "false".to_owned()),
            ("resources.measure", Measure::Auto.label().to_owned()),
            ("resources.min_samples", "5".to_owned()),
            ("resources.min_change", "20%".to_owned()),
            (
                "measurements.dir",
                match cfg!(windows) {
                    true => r"%LOCALAPPDATA%\doris\measurements",
                    false => "~/.cache/doris/measurements",
                }
                .to_owned(),
            ),
            ("measurements.max_age", "365d".to_owned()),
            ("licences.wait", LicenceWait::default().label().to_owned()),
            ("licences.retry", "30s".to_owned()),
            ("licences.retry_max", "5m".to_owned()),
            ("licences.timeout", "1h".to_owned()),
            ("dirs.keep_failed", Dirs::default().keep_failed.to_string()),
            ("dirs.work_max_age", "14d".to_owned()),
            ("gc.keep_age", "30d".to_owned()),
            ("gc.keep_latest", "job-branch".to_owned()),
            ("gc.keep_branches", g.keep_branches.to_string()),
            ("gc.drop_missing_repo", g.drop_missing_repo.to_string()),
            ("gc.max_size", "none".to_owned()),
            ("gc.auto", "off".to_owned()),
            ("control.socket", "none".to_owned()),
        ];
        let mut rows: BTreeMap<String, (String, String)> = defaults
            .into_iter()
            .map(|(k, v)| (k.to_owned(), (v, Origin::Default.label())))
            .collect();
        for (key, (value, origin)) in &self.origins {
            rows.insert(key.clone(), (value.clone(), origin.label()));
        }
        rows.into_iter().map(|(k, (v, o))| (k, v, o)).collect()
    }
}

impl Limits {
    fn add(&mut self, key: &str, value: &str, file: &Path) -> Result<()> {
        if key == "jobs.max" {
            let max = positive(key, value)? as usize;
            if self.jobs_max.as_ref().is_none_or(|(m, _)| max < *m) {
                self.jobs_max = Some((max, file.to_owned()));
            }
        } else if let Some(pool) = key.strip_prefix("pools.") {
            let Some(size) = pool_size(pool, value)? else {
                bail!("limits.{key}: a limit can't be `unlimited`");
            };
            if self.pools.get(pool).is_none_or(|(m, _)| size < *m) {
                self.pools.insert(pool.to_owned(), (size, file.to_owned()));
            }
        } else {
            bail!("limits.{key}: only jobs.max and pools.NAME can be limited");
        }
        Ok(())
    }
}

fn positive(key: &str, value: &str) -> Result<u64> {
    match value.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => bail!("{key}: `{value}` is not a whole number of at least 1"),
    }
}

/// A pool's size: a size such as `64G` for `memory` and `disk`, a number
/// for the rest, or `None` for `unlimited`.
pub fn pool_size(pool: &str, value: &str) -> Result<Option<u64>> {
    if pool.is_empty() {
        bail!("`pools.` names no pool; a pool is set with `pools.NAME=N`");
    }
    Ok(match (value, pool) {
        ("unlimited", _) => None,
        (_, step::MEMORY | step::DISK) => Some(gc::parse_size(value).ok_or_else(|| {
            anyhow!("pools.{pool}: `{value}` is not a size such as `64G`, or `unlimited`")
        })?),
        _ => match value.parse::<u64>() {
            Ok(size) if size > 0 => Some(size),
            _ => {
                bail!("pools.{pool}: `{value}` is not a whole number of at least 1, or `unlimited`")
            }
        },
    })
}

/// A settings file as dotted keys and their values as text, and apart from
/// them, what it sets under `limits`.
type Flat = Vec<(String, String)>;

fn read_file(file: &Path) -> Result<(Flat, Flat)> {
    let value: serde_json::Value = config::parse(file)?;
    let serde_json::Value::Object(map) = value else {
        bail!("{}: settings are a table of keys", file.display());
    };
    let (mut values, mut limits) = (Vec::new(), Vec::new());
    for (key, value) in map {
        let into = if key == "limits" {
            &mut limits
        } else {
            &mut values
        };
        let prefix = if key == "limits" { String::new() } else { key };
        flatten(&prefix, &value, into).with_context(|| file.display().to_string())?;
    }
    Ok((values, limits))
}

fn flatten(prefix: &str, value: &serde_json::Value, out: &mut Flat) -> Result<()> {
    use serde_json::Value;
    let text = match value {
        Value::Object(map) => {
            for (k, v) in map {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(&key, v, out)?;
            }
            return Ok(());
        }
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => bail!("{prefix}: no value"),
        Value::Array(_) => bail!("{prefix}: no setting is a list"),
    };
    out.push((prefix.to_owned(), text));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("doris-settings-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn licences_wait_and_back_off_as_set() {
        let set = |pairs: &[&str]| {
            Settings::load(&Sources {
                set: pairs.iter().map(|p| p.to_string()).collect(),
                ..Sources::default()
            })
        };
        let s = set(&[]).unwrap();
        assert_eq!(s.licences, Licences::default());
        let s = set(&[
            "licences.wait=fail",
            "licences.retry=10s",
            "licences.retry_max=35s",
            "licences.timeout=never",
        ])
        .unwrap();
        assert_eq!(s.licences.wait, LicenceWait::Fail);
        assert_eq!(s.licences.timeout, None);
        let waits: Vec<u64> = (1..=4).map(|n| s.licences.backoff(n).as_secs()).collect();
        assert_eq!(waits, [10, 20, 35, 35]);
        let err = set(&["licences.wait=later"]).unwrap_err();
        assert!(format!("{err:#}").contains("not `doris`, `tool` or `fail`"));
        assert!(set(&["licences.retry=0s"]).is_err());
        let rows = Settings::default().table();
        assert!(
            rows.iter()
                .any(|(k, v, _)| k == "licences.wait" && v == "doris")
        );
    }

    #[test]
    fn later_layers_override_earlier_ones_key_by_key() {
        let dir = temp("layers");
        let tools = dir.join("bin");
        fs::create_dir_all(&tools).unwrap();
        let system = dir.join("system.hjson");
        fs::write(
            &system,
            "{\n  pools: { xcelium: 4, memory: \"200G\" }\n  gc: { keep_age: \"7d\" }\n}\n",
        )
        .unwrap();
        let user = dir.join("user.toml");
        fs::write(
            &user,
            "[pools]\nxcelium = 2\n[dirs]\nkeep_failed = false\n[tools.verilator]\npath = \"bin\"\n",
        )
        .unwrap();
        let s = Settings::load(&Sources {
            files: vec![(Layer::System, system.clone()), (Layer::User, user.clone())],
            jobs: Some(3),
            set: vec!["gc.auto=size".into(), "dirs.work_max_age=never".into()],
        })
        .unwrap();
        assert_eq!(s.pools["xcelium"], Some(2));
        assert_eq!(s.pools["memory"], Some(200 << 30));
        assert_eq!(s.gc.keep_age, Some(Duration::from_secs(7 * 24 * 3600)));
        assert_eq!(s.gc.auto, gc::Auto::Size);
        assert!(!s.dirs.keep_failed);
        assert_eq!(s.dirs.work_max_age, None);
        assert_eq!(s.jobs_max, Some(3));
        // A relative path is relative to the file that gives it.
        assert_eq!(s.tool_paths["verilator"], tools);
        assert_eq!(s.origins["pools.xcelium"].1, Origin::File(user));
        assert_eq!(s.origins["pools.memory"].1, Origin::File(system));
        assert_eq!(s.origins["gc.auto"].1, Origin::Flag("--set"));
        s.check_tools().unwrap();
    }

    #[test]
    fn plugin_directories_are_a_path_list_relative_to_their_file() {
        let dir = temp("plugins");
        for d in ["site", "mine"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let file = dir.join("settings.toml");
        // A path list, separated as `PATH` is: with `;` on Windows.
        let list = std::env::join_paths(["site", "mine"]).unwrap();
        let toml = format!("[plugins]\npath = \"{}\"\n", list.to_string_lossy());
        fs::write(&file, toml).unwrap();
        let s = Settings::load(&Sources {
            files: vec![(Layer::User, file.clone())],
            ..Sources::default()
        })
        .unwrap();
        assert_eq!(s.plugin_dirs, [dir.join("site"), dir.join("mine")]);
        let missing = Settings::load(&Sources {
            files: vec![(Layer::User, file)],
            set: vec!["plugins.path=nowhere".into()],
            ..Sources::default()
        });
        assert!(format!("{:#}", missing.err().unwrap()).contains("plugins.path: `"));
        // A tool's directory must be for a tool some plugin provides.
        let s = Settings::load(&Sources {
            set: vec![format!("tools.vcs.path={}", dir.display())],
            ..Sources::default()
        })
        .unwrap();
        assert_eq!(
            s.check_tools().unwrap_err().to_string(),
            "--set: tools.vcs.path: no tool is named `vcs`"
        );
    }

    #[test]
    fn a_limit_caps_later_layers_with_a_warning() {
        let dir = temp("limits");
        let system = dir.join("settings.hjson");
        fs::write(
            &system,
            "{\n  limits: { jobs: { max: 16 }, pools: { dc: 4 } }\n}\n",
        )
        .unwrap();
        let s = Settings::load(&Sources {
            files: vec![(Layer::System, system.clone())],
            jobs: Some(32),
            set: vec!["pools.dc=2".into()],
        })
        .unwrap();
        assert_eq!(s.jobs_max, Some(16));
        assert_eq!(s.pools["dc"], Some(2));
        assert_eq!(s.warnings.len(), 1);
        assert_eq!(s.origins["jobs.max"].1, Origin::Limit(system.clone()));
        // An unset key is capped too, but quietly.
        let s = Settings::load(&Sources {
            files: vec![(Layer::System, system.clone())],
            ..Sources::default()
        })
        .unwrap();
        assert_eq!(s.jobs_max, Some(16));
        assert_eq!(s.pools["dc"], Some(4));
        assert!(s.warnings.is_empty());
        // The user file can limit too, alone or under the system file. The
        // lower limit holds, whichever file sets it.
        let user = dir.join("user.json");
        fs::write(
            &user,
            r#"{"limits": {"jobs": {"max": 2}, "pools": {"dc": 8}}}"#,
        )
        .unwrap();
        let s = Settings::load(&Sources {
            files: vec![(Layer::User, user.clone())],
            jobs: Some(4),
            ..Sources::default()
        })
        .unwrap();
        assert_eq!(s.jobs_max, Some(2));
        assert_eq!(s.origins["jobs.max"].1, Origin::Limit(user.clone()));
        let s = Settings::load(&Sources {
            files: vec![(Layer::System, system.clone()), (Layer::User, user.clone())],
            ..Sources::default()
        })
        .unwrap();
        assert_eq!(s.jobs_max, Some(2));
        assert_eq!(s.pools["dc"], Some(4));
        assert_eq!(s.origins["pools.dc"].1, Origin::Limit(system.clone()));
        // The checkout's file and `--settings FILE` can't limit.
        for layer in [Layer::Checkout, Layer::Flag] {
            let err = Settings::load(&Sources {
                files: vec![(Layer::System, system.clone()), (layer, user.clone())],
                ..Sources::default()
            })
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("only the system and user settings files"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn unknown_keys_and_bad_values_name_where_they_came_from() {
        let dir = temp("errors");
        let file = dir.join("settings.json");
        fs::write(&file, r#"{"dirs": {"work_max_age": "soon"}}"#).unwrap();
        let err = Settings::load(&Sources {
            files: vec![(Layer::User, file.clone())],
            ..Sources::default()
        })
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains(&file.display().to_string()), "{err}");
        assert!(err.contains("not a duration"), "{err}");
        let err = Settings::load(&Sources {
            set: vec!["jobs.most=3".into()],
            ..Sources::default()
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("--set: there is no setting `jobs.most`"));
    }

    #[test]
    fn two_files_at_one_layer_is_an_error() {
        let dir = temp("two");
        assert_eq!(find(&dir).unwrap(), None);
        fs::write(dir.join("settings.toml"), "").unwrap();
        assert_eq!(find(&dir).unwrap(), Some(dir.join("settings.toml")));
        fs::write(dir.join("settings.json"), "{}").unwrap();
        assert!(find(&dir).is_err());
    }
}
