// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Working directories: what is left of a step's after it ends, and
//! removing what was kept.
//!
//! A step that passed leaves only its outputs: the rest of its directory is
//! scratch, and a later run takes the step from the cache anyway. A step
//! that failed, did not complete, or ran in a debug run keeps its whole
//! directory, so it can be looked into without running it again. A kept
//! directory has a marker file saying why, which is how `doris clean` and
//! the `dirs.work_max_age` setting find it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::step::Step;
use crate::tree;

/// The marker in a kept directory. Its content is the kind, as
/// [`Kind::label`] gives it.
pub const MARKER: &str = ".doris-kept";

/// Why a step's working directory was kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The step failed, and `dirs.keep_failed` is on.
    Failed,
    /// The step did not complete: a step error, a setup error or an
    /// interrupt. Nothing of it is cached.
    Interrupted,
    /// The step ran in a run with `--debug`.
    Debug,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Failed => "failed",
            Kind::Interrupted => "interrupted",
            Kind::Debug => "debug",
        }
    }

    fn parse(text: &str) -> Option<Kind> {
        [Kind::Failed, Kind::Interrupted, Kind::Debug]
            .into_iter()
            .find(|k| k.label() == text.trim())
    }
}

/// Which working directories a run cleans when a step ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clean {
    /// Those of steps that passed.
    pub passed: bool,
    /// Those of steps that failed.
    pub failed: bool,
}

impl Clean {
    /// A debug run: nothing is cleaned.
    pub const NOTHING: Clean = Clean {
        passed: false,
        failed: false,
    };
}

/// Delete everything in `dir` that is not one of `keep`, in one, or a
/// directory one is in.
fn prune(dir: &Path, keep: &[&Path]) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        if keep.iter().any(|k| path.starts_with(k)) {
            continue;
        }
        let holds_kept = keep.iter().any(|k| k.starts_with(&path));
        let is_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if holds_kept && is_dir {
            prune(&path, keep)?;
        } else {
            tree::remove(&path)?;
        }
    }
    Ok(())
}

/// Delete a step's working directory, except its outputs that are not
/// debug outputs. Other steps and the result file read only those.
pub fn outputs_only(step: &Step) -> Result<()> {
    let keep: Vec<&Path> = step
        .outputs
        .iter()
        .filter(|o| !o.debug)
        .map(|o| o.path.as_path())
        .collect();
    if fs::symlink_metadata(&step.dir).is_err() {
        return Ok(());
    }
    prune(&step.dir, &keep)
}

/// Mark a step's working directory as kept whole, and why.
pub fn mark(dir: &Path, kind: Kind) -> Result<()> {
    if fs::symlink_metadata(dir).is_err() {
        return Ok(());
    }
    let marker = dir.join(MARKER);
    fs::write(&marker, format!("{}\n", kind.label()))
        .with_context(|| format!("writing {}", marker.display()))
}

/// A working directory that was kept whole.
#[derive(Debug)]
pub struct Kept {
    pub dir: PathBuf,
    pub kind: Kind,
    /// How long ago it was kept.
    pub age: Duration,
}

/// The kept directories under `root`, a flow's or a job's directory or the
/// whole scratch directory, in the order of their paths. A kept directory
/// is not looked into for more.
pub fn kept(root: &Path) -> Vec<Kept> {
    // Deep enough for a step of a cache unit, below a job, below a flow.
    const DEPTH: usize = 5;
    fn walk(dir: &Path, depth: usize, found: &mut Vec<Kept>) {
        let marker = dir.join(MARKER);
        if let Some(kind) = fs::read_to_string(&marker)
            .ok()
            .and_then(|t| Kind::parse(&t))
        {
            let age = fs::metadata(&marker)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .unwrap_or_default();
            found.push(Kept {
                dir: dir.to_owned(),
                kind,
                age,
            });
            return;
        }
        if depth == 0 {
            return;
        }
        let mut dirs: Vec<PathBuf> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
            .collect();
        dirs.sort();
        for d in dirs {
            walk(&d, depth - 1, found);
        }
    }
    let mut found = Vec::new();
    walk(root, DEPTH, &mut found);
    found
}

/// Remove the kept directories under `root` that are older than `age`:
/// what `dirs.work_max_age` asks for. Those of a job another run holds are
/// left. Returns how many went.
pub fn remove_older_than(root: &Path, age: Duration) -> usize {
    kept(root)
        .iter()
        .filter(|k| k.age > age)
        .filter(|k| !crate::lock::in_use(&k.dir, root))
        .filter(|k| tree::remove(&k.dir).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::Invocation;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("doris-clean-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
    }

    #[test]
    fn a_passed_step_leaves_only_its_outputs() {
        let dir = tmp("outputs").join("build");
        for file in [
            "stdout.log",
            "obj_dir/sim",
            "obj_dir/sim.o",
            "reports/area.rpt",
            "reports/sub/timing.rpt",
            "netlist.v",
            "scratch/big.tmp",
        ] {
            put(&dir.join(file));
        }
        let step = Step::exec("build", dir.clone(), Invocation::new("tool"))
            .output("binary", dir.join("obj_dir/sim"))
            .output("reports", dir.join("reports"))
            .debug_output("netlist", dir.join("netlist.v"));
        outputs_only(&step).unwrap();
        let mut left: Vec<String> = Vec::new();
        fn list(dir: &Path, base: &Path, left: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    list(&p, base, left);
                } else {
                    left.push(p.strip_prefix(base).unwrap().display().to_string());
                }
            }
        }
        list(&dir, &dir, &mut left);
        left.sort();
        assert_eq!(
            left,
            ["obj_dir/sim", "reports/area.rpt", "reports/sub/timing.rpt"]
        );
        // A directory that is not there is nothing to clean.
        fs::remove_dir_all(&dir).unwrap();
        outputs_only(&step).unwrap();
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn kept_directories_are_found_by_their_markers() {
        let root = tmp("kept");
        let step = |path: &str| {
            let dir = root.join(path);
            put(&dir.join("stdout.log"));
            dir
        };
        mark(&step("lint/aes@slang/lint"), Kind::Failed).unwrap();
        mark(&step("testrig/core@xcelium/build"), Kind::Interrupted).unwrap();
        mark(&step("testrig/core@xcelium/model"), Kind::Debug).unwrap();
        // Not kept: no marker.
        step("testrig/core@xcelium/engine");
        let found = kept(&root);
        let names: Vec<(String, Kind)> = found
            .iter()
            .map(|k| {
                let rel = k.dir.strip_prefix(&root).unwrap();
                (rel.display().to_string(), k.kind)
            })
            .collect();
        assert_eq!(
            names,
            [
                ("lint/aes@slang/lint".to_owned(), Kind::Failed),
                ("testrig/core@xcelium/build".to_owned(), Kind::Interrupted),
                ("testrig/core@xcelium/model".to_owned(), Kind::Debug),
            ]
        );
        assert_eq!(kept(&root.join("lint")).len(), 1);
        // None is older than a day. All are older than no time at all.
        assert_eq!(remove_older_than(&root, Duration::from_secs(86400)), 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(remove_older_than(&root, Duration::ZERO), 3);
        assert!(kept(&root).is_empty());
        assert!(root.join("testrig/core@xcelium/engine/stdout.log").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
