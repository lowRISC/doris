// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The step cache: a step whose key is already stored is not run again.
//!
//! This is the first cut of the design's cache (see the book's "Cache key"
//! chapter). Every leaf step is cached on its own. An entry holds the step's
//! verdict, a copy of each declared output, and the keys of the entries it
//! was built from, which garbage collection follows (see `gc`). Still to
//! come: content-addressed blobs, the file index that avoids re-hashing
//! unchanged inputs, and cache units.
//!
//! Keys hold nothing tied to one machine or checkout. Paths are written
//! relative to the step's own directory, the job's directory or the repo
//! root, so the same step gives the same key wherever the repo is checked
//! out, and two jobs with an identical step share its entry.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::gc::LiveRoot;
use crate::step::{Action, Arg, Invocation, Outcome, Step};
use crate::tools::{Tool, ToolEnv};
use crate::tree::{self, Hasher};

/// A named output and the hash of its content.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputHash {
    pub name: String,
    pub hash: String,
}

/// The outputs of a step that another step depends on.
pub struct Upstream<'a> {
    pub step: &'a str,
    pub outputs: &'a [OutputHash],
}

/// A stored result. Only passed and failed steps are stored.
#[derive(Serialize, Deserialize)]
pub struct Entry {
    schema: String,
    pub step: String,
    passed: bool,
    /// The failure message, with paths made neutral as in keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    pub outputs: Vec<OutputHash>,
    /// Whether the entry was stored by a run with `--debug`, and so has the
    /// step's debug outputs too.
    #[serde(default)]
    pub debug: bool,
    /// The debug outputs it has. They are no part of a downstream key, so
    /// a debug run and a plain one agree on every key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub debug_outputs: Vec<OutputHash>,
    /// The keys of the entries of the steps this one depended on when it
    /// ran. Garbage collection keeps them for as long as it keeps this one.
    #[serde(default)]
    pub upstream: Vec<String>,
}

const ENTRY_SCHEMA: &str = "doris/cache-entry/1";

/// What every step's key starts with. A step's key hashes what it runs,
/// with the tools' versions and the plugins' hashes, but not doris's own
/// part in its result: how a key is made, how a verdict is reached from a
/// step's rules, and what a flow does around a plugin's results, such as
/// lint's reading of a linter's messages. A change to any of those that
/// changes a result must bump this by hand, so entries stored before it
/// are not used. A new doris that changes none of them keeps the cache.
pub const KEY_PROTOCOL: &str = "doris-step/2";

/// Which steps a run takes from the cache.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Rerun {
    /// Every step whose entry is there.
    #[default]
    Nothing,
    /// Nothing is taken from it: every step runs.
    All,
    /// All but the steps with these names, which run.
    Steps(BTreeSet<String>),
}

impl Rerun {
    fn runs(&self, step: &str) -> bool {
        match self {
            Rerun::Nothing => false,
            Rerun::All => true,
            Rerun::Steps(names) => names.contains(step),
        }
    }
}

pub struct Cache {
    dir: PathBuf,
    root: PathBuf,
    /// The steps that run even if they are cached, and replace their
    /// entries.
    pub rerun: Rerun,
    /// Whether what runs is stored. Without, a step that runs is hashed
    /// for the keys downstream, and nothing is written.
    pub store: bool,
    /// Keep debug outputs: store them with each entry, and run a step whose
    /// entry was stored without them.
    pub debug: bool,
    /// The GC root of the run in progress, which every entry the run uses
    /// or stores is added to.
    pub live: Option<LiveRoot>,
    /// The host, for the versions of tools. Each is asked for once.
    tools: ToolEnv,
    /// Source hashes already worked out, by path. Many jobs share an input
    /// such as the cores root, and a source is taken not to change while a
    /// run is in progress.
    sources: Mutex<HashMap<PathBuf, Arc<Mutex<Option<String>>>>>,
}

/// The paths a step's key is written relative to.
struct Places<'a> {
    step: &'a Path,
    job: Option<&'a Path>,
    root: &'a Path,
}

impl Places<'_> {
    /// `text` with machine-specific path prefixes replaced by tokens.
    fn neutral(&self, text: &str) -> String {
        let mut out = replace_path(text, self.step, "<step>");
        if let Some(job) = self.job {
            out = replace_path(&out, job, "<job>");
        }
        replace_path(&out, self.root, "<root>")
    }

    /// The reverse of `neutral`.
    fn local(&self, text: &str) -> String {
        let mut out = text.replace("<step>", &self.step.display().to_string());
        if let Some(job) = self.job {
            out = out.replace("<job>", &job.display().to_string());
        }
        out.replace("<root>", &self.root.display().to_string())
    }
}

/// Replace `path` in `text` wherever it is a whole path prefix: followed by
/// `/` or by something that can't continue a file name.
fn replace_path(text: &str, path: &Path, token: &str) -> String {
    let path = path.display().to_string();
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(&path) {
        let after = &rest[i + path.len()..];
        let whole = after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || "-_.".contains(c)));
        out.push_str(&rest[..i]);
        out.push_str(if whole { token } else { &path });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The per-user cache directory: `$XDG_CACHE_HOME/doris`, or otherwise
/// `~/.cache/doris` on Linux and macOS and `%LOCALAPPDATA%\doris` on Windows.
pub fn default_dir() -> Result<PathBuf> {
    let base = crate::sys::cache_home().with_context(|| match cfg!(windows) {
        true => "neither XDG_CACHE_HOME nor LOCALAPPDATA is set",
        false => "neither XDG_CACHE_HOME nor HOME is set",
    })?;
    Ok(base.join("doris"))
}

/// Where the cache in `dir` keeps the entry under `key`.
pub fn entry_dir(dir: &Path, key: &str) -> PathBuf {
    let shard = key.get(..2).unwrap_or(key);
    dir.join("entries").join(shard).join(key)
}

/// The entry stored in an entry directory, if it is a complete one.
pub fn read_entry(entry_dir: &Path) -> Option<Entry> {
    let text = fs::read_to_string(entry_dir.join("entry.json")).ok()?;
    let entry: Entry = serde_json::from_str(&text).ok()?;
    (entry.schema == ENTRY_SCHEMA).then_some(entry)
}

impl Cache {
    /// The per-user cache.
    pub fn open(root: &Path, rerun: bool) -> Result<Cache> {
        Ok(Cache::at(default_dir()?, root, rerun))
    }

    pub fn at(dir: PathBuf, root: &Path, rerun: bool) -> Cache {
        Cache {
            dir,
            root: root.to_owned(),
            rerun: match rerun {
                true => Rerun::All,
                false => Rerun::Nothing,
            },
            store: true,
            debug: false,
            live: None,
            tools: ToolEnv::host(),
            sources: Mutex::new(HashMap::new()),
        }
    }

    fn places<'a>(&'a self, step: &'a Step) -> Places<'a> {
        Places {
            step: &step.dir,
            job: step.dir.parent(),
            root: &self.root,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn entry_dir(&self, key: &str) -> PathBuf {
        entry_dir(&self.dir, key)
    }

    /// Add the entry under `key` to the run's GC root, as one `job` used or
    /// stored. Without it the run still works; a collection during or after
    /// it may just delete the entry.
    pub fn used(&self, job: &str, key: &str) {
        if let Some(live) = &self.live {
            if let Err(e) = live.used(job, key) {
                eprintln!("warning: cache entry {key} not added to the run's GC root: {e:#}");
            }
        }
    }

    /// The content hash of a source, worked out once per run. Steps asking
    /// for the same path at the same time wait for the one hash rather than
    /// each doing it; different paths are hashed in parallel. A failure is
    /// not remembered.
    fn source(&self, path: &Path) -> Result<String> {
        let slot = self
            .sources
            .lock()
            .expect("no thread panics holding it")
            .entry(path.to_owned())
            .or_default()
            .clone();
        let mut hash = slot.lock().expect("no thread panics holding it");
        if let Some(h) = &*hash {
            return Ok(h.clone());
        }
        let h = tree::hash_source(path)?;
        *hash = Some(h.clone());
        Ok(h)
    }

    /// A tool's version. A probe that fails gives `unknown`, which is a key
    /// like any other; a missing tool is reported by the prechecks, not
    /// here.
    fn version(&self, tool: &dyn Tool) -> String {
        tool.probe(&self.tools.for_tool(tool.name()))
            .map_or_else(|_| "unknown".to_owned(), |v| v.0)
    }

    fn feed_invocation(&self, h: &mut Hasher, inv: &Invocation, at: &Places) {
        let arg = |a: &Arg| match a {
            Arg::Lit(s) => at.neutral(&s.to_string_lossy()),
            // The port number is picked when the step starts. Only which
            // port it is counts.
            Arg::Port(name) => format!("<port:{name}>"),
            // How many threads a tool is given never changes what it makes.
            Arg::Threads(prefix) => format!("{prefix}<threads>"),
        };
        h.field("program");
        h.field(at.neutral(&inv.program.to_string_lossy()));
        let args: Vec<_> = inv.args_without_queue().collect();
        h.field(args.len().to_string());
        for a in args {
            h.field(arg(a));
        }
        h.field(inv.env.len().to_string());
        for (k, v) in &inv.env {
            h.field(k);
            h.field(arg(v));
        }
        h.field("cwd");
        h.field(match &inv.cwd {
            Some(d) => at.neutral(&d.to_string_lossy()),
            None => "<step>".to_owned(),
        });
        h.field(at.neutral(&format!("{:?}", inv.stage)));
        h.field(format!("{:?}", inv.needs));
        // What is asked of the host is keyed. What the host answers is not.
        h.field(format!("{:?}", inv.host_env));
        h.field(inv.tools.len().to_string());
        for tool in &inv.tools {
            let tool = tool.0.as_ref();
            h.field(tool.name());
            h.field(self.version(tool));
            // The plugin that knows how to run the tool, if it is one's.
            if let Some(plugin) = tool.plugin() {
                h.field("plugin");
                h.field(plugin);
            }
            // The host variables the tool says change its results.
            h.field(tool.key_env().len().to_string());
            for var in tool.key_env() {
                h.field(var);
                h.field(self.tools.var(var).unwrap_or_else(|| "<unset>".to_owned()));
            }
        }
    }

    /// The step's cache key: a hash of everything that can change its
    /// result. `upstream` holds the outputs of each step it depends on.
    pub fn key(&self, step: &Step, upstream: &[Upstream]) -> Result<String> {
        self.key_in(step, upstream, step.dir.parent())
    }

    /// The key of `step`, a step of the job whose directory is `job`.
    fn key_in(&self, step: &Step, upstream: &[Upstream], job: Option<&Path>) -> Result<String> {
        let at = Places {
            step: &step.dir,
            job,
            root: &self.root,
        };
        let mut h = Hasher::new(KEY_PROTOCOL);
        h.field(&step.name);
        match &step.action {
            Action::Exec(inv) => {
                h.field("exec");
                self.feed_invocation(&mut h, inv, &at);
            }
            // A plugin's callback: the plugin's hash and what it was asked
            // are in the step's `params`.
            Action::InProcess(_) => h.field("in-process"),
            // A unit's key holds everything that makes up each child, and
            // which children each runs after. What the children hand each
            // other is made from that, so it need not be hashed.
            Action::Unit(children) | Action::Group(children) => {
                h.field(match &step.action {
                    Action::Unit(_) => "unit",
                    _ => "group",
                });
                h.field(children.len().to_string());
                for child in children {
                    h.field(self.key_in(child, &[], job)?);
                    h.field(child.deps.join(" "));
                }
            }
        }
        h.field(step.services.len().to_string());
        for svc in &step.services {
            h.field(&svc.name);
            h.field(svc.ports.join(" "));
            h.field(format!("{:?}", svc.stop));
            h.field(at.neutral(&format!("{:?}", svc.ready)));
            self.feed_invocation(&mut h, &svc.invocation, &at);
        }
        h.field(format!("{:?}", step.complete_on));
        h.field(format!("{:?}", step.pass_patterns));
        h.field(format!("{:?}", step.fail_patterns));
        h.field(
            step.fail_on_exit
                .as_deref()
                .map(|m| at.neutral(m))
                .unwrap_or_default(),
        );
        h.field(if step.judge.is_some() { "judge" } else { "" });
        // What the parse function writes to. The function is a plugin's
        // with doris's around it: see `KEY_PROTOCOL`.
        h.field(step.parse.as_ref().map_or("", |p| p.output.as_str()));

        h.field(step.params.len().to_string());
        for param in &step.params {
            h.field(at.neutral(param));
        }
        h.field(step.inputs.len().to_string());
        for input in &step.inputs {
            h.field(&input.name);
            h.field(
                self.source(&input.path)
                    .with_context(|| format!("input `{}`", input.name))?,
            );
        }
        let mut upstream: Vec<&Upstream> = upstream.iter().collect();
        upstream.sort_by_key(|u| u.step);
        h.field(upstream.len().to_string());
        for u in upstream {
            h.field(u.step);
            h.field(u.outputs.len().to_string());
            for o in u.outputs {
                h.field(&o.name);
                h.field(&o.hash);
            }
        }
        h.field(step.outputs.len().to_string());
        for o in &step.outputs {
            h.field(&o.name);
            h.field(at.neutral(&o.path.to_string_lossy()));
        }
        Ok(h.finish())
    }

    /// The entry stored under `key`, if there is a complete one.
    pub fn lookup(&self, key: &str) -> Option<Entry> {
        read_entry(&self.entry_dir(key))
    }

    /// The entry stored under `key`, if this run can take the step from
    /// it: not if the run reruns the step, named `step`, and not in a debug
    /// run if the entry has no debug outputs.
    pub fn usable(&self, key: &str, step: &str) -> Option<Entry> {
        if self.rerun.runs(step) {
            return None;
        }
        self.lookup(key).filter(|entry| entry.debug || !self.debug)
    }

    /// The verdict an entry stores, as it reads for `step`.
    pub fn outcome(&self, entry: &Entry, step: &Step) -> Outcome {
        if entry.passed {
            return Outcome::Passed;
        }
        let at = self.places(step);
        Outcome::Failed(at.local(entry.message.as_deref().unwrap_or("failed")))
    }

    /// Put an entry's outputs in place for `step`. An output that is already
    /// there with the stored content is left alone. Otherwise the step's
    /// directory is emptied first, so nothing stale sits next to them.
    pub fn restore(&self, key: &str, entry: &Entry, step: &Step) -> Result<()> {
        let stored = self.entry_dir(key).join("out");
        let mut todo = Vec::new();
        let mut wanted = 0;
        for (i, out) in step.outputs.iter().enumerate() {
            let stored_outputs = entry.outputs.iter().chain(&entry.debug_outputs);
            let want = match stored_outputs.into_iter().find(|o| o.name == out.name) {
                Some(want) => want,
                // Only a debug run stores debug outputs.
                None if out.debug => continue,
                None => bail!("the cache entry has no output `{}`", out.name),
            };
            wanted += 1;
            let present = fs::symlink_metadata(&out.path).is_ok()
                && tree::hash_path(&out.path).is_ok_and(|h| h == want.hash);
            if !present {
                todo.push((stored.join(i.to_string()), &out.path));
            }
        }
        if todo.is_empty() {
            return Ok(());
        }
        if todo.len() == wanted {
            tree::remove(&step.dir)?;
        }
        fs::create_dir_all(&step.dir)?;
        for (from, to) in todo {
            tree::remove(to)?;
            tree::copy_path(&from, to)?;
        }
        Ok(())
    }

    /// Store a passed or failed step: its verdict and a copy of each output.
    /// `upstream` holds the keys of the entries of the steps it depends on.
    /// An entry already under `key` is replaced, unless another run stores
    /// one under it at the same moment: then the first to land is kept.
    pub fn store(
        &self,
        key: &str,
        step: &Step,
        outcome: &Outcome,
        upstream: &[String],
    ) -> Result<Entry> {
        let (passed, message) = match outcome {
            Outcome::Passed => (true, None),
            Outcome::Failed(m) => (false, Some(self.places(step).neutral(m))),
            other => bail!("a {} outcome is never cached", other.label()),
        };
        let tmp = self
            .dir
            .join("tmp")
            .join(format!("{key}.{}", std::process::id()));
        if self.store {
            tree::remove(&tmp)?;
        }
        let mut outputs = Vec::new();
        let mut debug_outputs = Vec::new();
        for (i, out) in step.outputs.iter().enumerate() {
            if out.debug && !self.debug {
                continue;
            }
            if self.store {
                tree::copy_path(&out.path, &tmp.join("out").join(i.to_string()))?;
            }
            let hash = OutputHash {
                name: out.name.clone(),
                hash: tree::hash_path(&out.path)?,
            };
            match out.debug {
                true => debug_outputs.push(hash),
                false => outputs.push(hash),
            }
        }
        let entry = Entry {
            schema: ENTRY_SCHEMA.to_owned(),
            step: step.name.clone(),
            passed,
            message,
            outputs,
            debug: self.debug,
            debug_outputs,
            upstream: upstream.to_vec(),
        };
        // Not stored, the hashes are all that is wanted.
        if !self.store {
            return Ok(entry);
        }
        fs::create_dir_all(&tmp)?;
        fs::write(
            tmp.join("entry.json"),
            serde_json::to_string_pretty(&entry)? + "\n",
        )?;
        let dir = self.entry_dir(key);
        fs::create_dir_all(dir.parent().expect("an entry directory has a parent"))?;
        // Another run may be reading the entry this replaces, or storing the
        // same key. The old entry is renamed away before it is deleted, so a
        // reader finds it whole or not at all, and fails rather than taking
        // half of it. If another run's entry lands first, it is kept: a key
        // is the same inputs, and this run's copy is dropped.
        let old = tmp.with_extension(format!("{}.old", std::process::id()));
        match fs::rename(&dir, &old) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("replacing {}", dir.display())),
        }
        let placed = fs::rename(&tmp, &dir);
        let _ = tree::remove(&old);
        match placed {
            Ok(()) => {}
            Err(_) if dir.join("entry.json").is_file() => {
                let _ = tree::remove(&tmp);
            }
            Err(e) => return Err(e).with_context(|| format!("writing {}", dir.display())),
        }
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("doris-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn replaces_whole_path_prefixes_only() {
        let r = |text: &str| replace_path(text, Path::new("/repo"), "<root>");
        assert_eq!(r("/repo"), "<root>");
        assert_eq!(r("--dir=/repo/a:/repo"), "--dir=<root>/a:<root>");
        assert_eq!(
            r("/repository/a /repo-2 /repo.d"),
            "/repository/a /repo-2 /repo.d"
        );
    }

    /// A step that writes `text` to `out.txt`, as checkout `root`'s job `job`.
    fn step(root: &Path, job: &str, text: &str) -> Step {
        let dir = root.join("scratch").join(job).join("gen");
        let out = dir.join("out.txt");
        Step::exec(
            "gen",
            dir.clone(),
            Invocation::new("sh")
                .arg("-c")
                .arg(format!("echo {text} > {}", out.display())),
        )
        .output("out", out)
    }

    #[test]
    fn keys_ignore_where_the_repo_and_job_are() {
        let d = tmp("keys");
        let cache = |root: &Path| Cache::at(d.join("cache"), root, false);
        let (a, b) = (d.join("a"), d.join("b"));
        let key = cache(&a).key(&step(&a, "j1", "x"), &[]).unwrap();
        assert_eq!(key, cache(&b).key(&step(&b, "j2", "x"), &[]).unwrap());
        assert_ne!(key, cache(&a).key(&step(&a, "j1", "y"), &[]).unwrap());
        // Upstream outputs are part of the key.
        let up = [OutputHash {
            name: "o".into(),
            hash: "1".into(),
        }];
        let upstream = [Upstream {
            step: "dep",
            outputs: &up,
        }];
        assert_ne!(key, cache(&a).key(&step(&a, "j1", "x"), &upstream).unwrap());
        // So is the message a failing exit code gives, which may name a
        // path in the step's directory.
        let failing = |root: &Path, job: &str, message: &str| {
            let mut s = step(root, job, "x");
            s.fail_on_exit = Some(format!("{message}; see {}", s.dir.display()));
            cache(root).key(&s, &[]).unwrap()
        };
        let failed = failing(&a, "j1", "{code} failed");
        assert_ne!(key, failed);
        assert_eq!(failed, failing(&b, "j2", "{code} failed"));
        assert_ne!(failed, failing(&a, "j1", "{code} failing"));
        fs::remove_dir_all(d).unwrap();
    }

    /// A tool whose version is what `echo` is told to print.
    /// A third, if set, is the hash of the plugin it comes from.
    #[cfg(unix)]
    struct Echo(&'static str, Vec<String>, Option<&'static str>);

    #[cfg(unix)]
    impl Echo {
        fn new(version: &'static str, key_env: &[&str]) -> Echo {
            Echo(
                version,
                key_env.iter().map(|v| (*v).to_owned()).collect(),
                None,
            )
        }
    }

    #[cfg(unix)]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }

        fn probe(&self, env: &ToolEnv) -> Result<crate::tools::ToolVersion> {
            crate::tools::version_of(env, "echo", &[self.0])
        }

        fn key_env(&self) -> &[String] {
            &self.1
        }

        fn plugin(&self) -> Option<&str> {
            self.2
        }
    }

    #[test]
    #[cfg(unix)] // Runs `sh`, `echo`, `true` and `false`, which Windows does not have.
    fn a_tools_version_and_its_key_env_are_keyed() {
        let d = tmp("tools");
        let cache = Cache::at(d.join("cache"), &d, false);
        let with = |tool: Echo| {
            let mut s = step(&d, "j", "x");
            if let Action::Exec(inv) = &mut s.action {
                *inv = inv.clone().tool(tool);
            }
            cache.key(&s, &[]).unwrap()
        };
        let key = with(Echo::new("1.0", &[]));
        assert_eq!(key, with(Echo::new("1.0", &[])));
        // A new version is a miss, and so is a tool that says a host
        // variable changes its results.
        assert_ne!(key, with(Echo::new("1.1", &[])));
        assert_ne!(key, with(Echo::new("1.0", &["DORIS_TEST_NOT_SET"])));
        assert_ne!(
            with(Echo::new("1.0", &["PATH"])),
            with(Echo::new("1.0", &["DORIS_TEST_NOT_SET"]))
        );
        // So is the same tool from another plugin.
        let from = |hash| with(Echo("1.0", vec![], Some(hash)));
        assert_ne!(key, from("aa"));
        assert_ne!(from("aa"), from("bb"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn stores_and_restores_outputs() {
        let d = tmp("store");
        let root = d.join("repo");
        let cache = Cache::at(d.join("cache"), &root, false);
        let s = step(&root, "j", "x");
        let out = &s.outputs[0].path;
        fs::create_dir_all(&s.dir).unwrap();
        fs::write(out, "x\n").unwrap();
        let key = cache.key(&s, &[]).unwrap();
        assert!(cache.lookup(&key).is_none());
        let failed = Outcome::Failed(format!("see {}", s.dir.join("log").display()));
        cache.store(&key, &s, &failed, &["up".into()]).unwrap();

        // Another checkout hits the same entry, and gets its own paths back.
        let root2 = d.join("elsewhere");
        let cache2 = Cache::at(d.join("cache"), &root2, false);
        let s2 = step(&root2, "j", "x");
        let key2 = cache2.key(&s2, &[]).unwrap();
        assert_eq!(key, key2);
        let entry = cache2.lookup(&key2).unwrap();
        assert_eq!(entry.upstream, ["up"]);
        cache2.restore(&key2, &entry, &s2).unwrap();
        assert_eq!(fs::read_to_string(&s2.outputs[0].path).unwrap(), "x\n");
        assert_eq!(
            cache2.outcome(&entry, &s2),
            Outcome::Failed(format!("see {}", s2.dir.join("log").display()))
        );

        // An output that was changed since is put back.
        fs::write(out, "tampered\n").unwrap();
        cache.restore(&key, &entry, &s).unwrap();
        assert_eq!(fs::read_to_string(out).unwrap(), "x\n");
        fs::remove_dir_all(d).unwrap();
    }
}
