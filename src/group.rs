// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Composite steps: child steps grouped under one name.
//!
//! A composite step has no command of its own. Its children are steps like
//! any other, each cached by itself, and the group is flattened when a job
//! is planned, so the scheduler, the cache and the result file only ever see
//! leaves. A cache unit is the other kind of step with children: it is kept
//! whole, and its children are cached only as part of it.
//!
//! Flattening a composite step `P`:
//!
//! - each child `C` becomes a step named `P/C`, and a nested composite's
//!   children `P/C/D`;
//! - a child runs after what `P` runs after, and has `P`'s prechecks;
//! - an artefact `P` exports, `C.OUT`, is read from `P/C`'s `OUT`, and a
//!   step that only runs after `P` runs after every child.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use crate::step::{Action, Artefact, Step};

/// What flattening a level of steps made of its composite steps: the
/// leaves each became, and where each of its exports is written.
#[derive(Default)]
struct Groups {
    /// Each composite step's leaves, by the composite's name.
    leaves: BTreeMap<String, Vec<String>>,
    /// Each export `(COMPOSITE, CHILD.OUT)`, as the leaf and output that
    /// write it.
    exports: BTreeMap<(String, String), (String, String)>,
}

/// Replace every composite step in `steps`, and in the children of cache
/// units, with its children, named from it.
pub fn flatten(steps: Vec<Step>) -> Result<Vec<Step>> {
    Ok(flatten_level(steps)?.0)
}

fn flatten_level(steps: Vec<Step>) -> Result<(Vec<Step>, Groups)> {
    let mut out: Vec<Step> = Vec::new();
    let mut groups = Groups::default();
    for mut step in steps {
        if step.name.contains('/') {
            bail!(
                "step `{}`: a `/` in a step's name is for the children of a composite step",
                step.name
            );
        }
        match std::mem::replace(&mut step.action, Action::Group(Vec::new())) {
            Action::Group(children) => {
                let (leaves, exports) = flatten_group(step, children)?;
                let name = leaves.0;
                groups.leaves.insert(
                    name.clone(),
                    leaves.1.iter().map(|s| s.name.clone()).collect(),
                );
                for (export, at) in exports {
                    groups.exports.insert((name.clone(), export), at);
                }
                out.extend(leaves.1);
            }
            Action::Unit(children) => {
                // A unit keeps its children, with any composite among them
                // flattened inside it.
                step.action = Action::Unit(flatten(children)?);
                out.push(step);
            }
            action => {
                step.action = action;
                out.push(step);
            }
        }
    }
    // Steps that read an export of a composite step, or run after one, are
    // pointed at its children.
    for step in &mut out {
        rewire(step, &groups);
        if let Action::Unit(children) = &mut step.action {
            for child in children {
                rewire(child, &groups);
            }
        }
    }
    Ok((out, groups))
}

/// The leaves a composite step `parent` becomes, under its name, and where
/// each of its exports is written.
#[allow(clippy::type_complexity)]
fn flatten_group(
    parent: Step,
    children: Vec<Step>,
) -> Result<((String, Vec<Step>), Vec<(String, (String, String))>)> {
    let name = parent.name.clone();
    let bad = |what: &str| -> Result<()> { bail!("composite step `{name}`: {what}") };
    if children.is_empty() {
        bad("it has no children")?;
    }
    if !parent.services.is_empty()
        || !parent.pass_patterns.is_empty()
        || !parent.fail_patterns.is_empty()
        || parent.judge.is_some()
        || parent.parse.is_some()
    {
        bad("it has no command, so it has no services and no verdict of its own; its children do")?;
    }
    if !parent.inputs.is_empty() || !parent.params.is_empty() || !parent.holds.is_empty() {
        bad("its inputs, parameters and resources are its children's")?;
    }
    if parent.timeout.is_some() || parent.volatile || parent.run_after_fail {
        bad("a timeout, `volatile` and `run_after_fail` are for its children")?;
    }
    for child in &children {
        if !child.dir.starts_with(&parent.dir) || child.dir == parent.dir {
            bad(&format!(
                "child `{}` has a directory that is not in the composite step's",
                child.name
            ))?;
        }
    }
    // The children, with any composite among them flattened first: the
    // names here are relative to `parent`.
    let (children, inner) = flatten_level(children)?;
    let local: BTreeSet<String> = children.iter().map(|c| c.name.clone()).collect();
    let qualify = |n: &str| format!("{name}/{n}");
    let mut leaves = Vec::new();
    for mut child in children {
        child.name = qualify(&child.name);
        for d in &mut child.deps {
            if local.contains(d.as_str()) {
                *d = qualify(d);
            }
        }
        for a in &mut child.reads {
            if local.contains(a.step.as_str()) {
                a.step = qualify(&a.step);
            }
        }
        // What the composite step runs after and reads, each child does.
        for d in &parent.deps {
            if !child.deps.contains(d) {
                child.deps.push(d.clone());
            }
        }
        child.reads.extend(parent.reads.iter().cloned());
        child.prechecks.extend(parent.prechecks.iter().cloned());
        leaves.push(child);
    }
    // Each export `CHILD.OUT` of the parent, as the leaf that writes it. A
    // child that is itself a composite step exports from one of its own.
    let mut exports = Vec::new();
    for out in &parent.outputs {
        let Some((child, output)) = out.name.split_once('.') else {
            bad(&format!(
                "output `{}` is not an export `CHILD.OUTPUT`; a composite step has no outputs of its own",
                out.name
            ))?;
            unreachable!()
        };
        let at = match inner.exports.get(&(child.to_owned(), output.to_owned())) {
            Some((leaf, out)) => (qualify(leaf), out.clone()),
            None => (qualify(child), output.to_owned()),
        };
        let writes = leaves
            .iter()
            .any(|l| l.name == at.0 && l.outputs.iter().any(|o| o.name == at.1));
        if !writes {
            bad(&format!("it exports `{}`, which no child writes", out.name))?;
        }
        exports.push((out.name.clone(), at));
    }
    Ok(((name, leaves), exports))
}

/// Point `step` at the leaves of the composite steps it reads from or runs
/// after.
fn rewire(step: &mut Step, groups: &Groups) {
    let mut deps: Vec<String> = Vec::new();
    let mut add = |d: String| {
        if !deps.contains(&d) {
            deps.push(d);
        }
    };
    for a in &mut step.reads {
        if let Some((leaf, out)) = groups.exports.get(&(a.step.clone(), a.name.clone())) {
            *a = Artefact {
                step: leaf.clone(),
                name: out.clone(),
                path: a.path.clone(),
            };
        }
    }
    for d in std::mem::take(&mut step.deps) {
        match groups.leaves.get(&d) {
            None => add(d),
            Some(leaves) => {
                // The children it reads from, or if it reads nothing of the
                // composite step, every child.
                let read: Vec<&String> = leaves
                    .iter()
                    .filter(|l| step.reads.iter().any(|a| &a.step == *l))
                    .collect();
                if read.is_empty() {
                    leaves.iter().cloned().for_each(&mut add);
                } else {
                    read.into_iter().cloned().for_each(&mut add);
                }
            }
        }
    }
    step.deps = deps;
}

/// The steps a name given on the command line stands for: the step of that
/// name, or every leaf of the composite step of that name.
pub fn named<'a>(steps: &'a [Step], name: &str) -> Vec<&'a Step> {
    let prefix = format!("{name}/");
    steps
        .iter()
        .filter(|s| s.name == name || s.name.starts_with(&prefix))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::Invocation;
    use std::path::Path;

    fn leaf(name: &str, dir: &Path) -> Step {
        let dir = dir.join(name);
        Step::exec(name, dir.clone(), Invocation::new("true")).output("out", dir.join("out"))
    }

    #[test]
    fn a_composite_step_becomes_its_children_named_from_it() {
        let w = Path::new("/w");
        let fetch = leaf("fetch", w);
        let a = leaf("a", &w.join("build"));
        let b = leaf("b", &w.join("build")).reads(&a.artefact("out"));
        // A nested composite step, which exports what its child writes.
        let c = leaf("c", &w.join("build/inner"));
        let inner = Step::group("inner", w.join("build/inner"), vec![c]).export(&Artefact {
            step: "c".into(),
            name: "out".into(),
            path: w.join("build/inner/c/out"),
        });
        let build = Step::group("build", w.join("build"), vec![a, b, inner])
            .reads(&fetch.artefact("out"))
            .export(&Artefact {
                step: "inner".into(),
                name: "c.out".into(),
                path: w.join("build/inner/c/out"),
            });
        let use_export = leaf("use", w).reads(&build.artefact("inner.c.out"));
        let after_all = leaf("last", w).after("build");
        let steps = flatten(vec![fetch, build, use_export, after_all]).unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "fetch",
                "build/a",
                "build/b",
                "build/inner/c",
                "use",
                "last"
            ]
        );
        let deps = |n: &str| steps.iter().find(|s| s.name == n).unwrap().deps.clone();
        assert_eq!(deps("build/a"), ["fetch"]);
        assert_eq!(deps("build/b"), ["build/a", "fetch"]);
        assert_eq!(deps("build/inner/c"), ["fetch"]);
        // A step that reads an export runs after the child that writes it.
        assert_eq!(deps("use"), ["build/inner/c"]);
        let read = &steps.iter().find(|s| s.name == "use").unwrap().reads[0];
        assert_eq!(
            (read.step.as_str(), read.name.as_str()),
            ("build/inner/c", "out")
        );
        // One that only runs after the composite step runs after every child.
        assert_eq!(deps("last"), ["build/a", "build/b", "build/inner/c"]);
        crate::exec::validate(&steps).unwrap();
        assert_eq!(named(&steps, "build").len(), 3);
        assert_eq!(named(&steps, "build/a").len(), 1);
    }

    #[test]
    fn a_composite_step_has_no_command_or_verdict_of_its_own() {
        let w = Path::new("/w");
        let mut g = Step::group("g", w.join("g"), vec![leaf("a", &w.join("g"))]);
        g.timeout = Some(std::time::Duration::from_secs(1));
        assert!(flatten(vec![g]).is_err());
        let outside = Step::group("g", w.join("g"), vec![leaf("a", w)]);
        assert!(flatten(vec![outside]).is_err());
        let export = Step::group("g", w.join("g"), vec![leaf("a", &w.join("g"))]).output("x", "/x");
        assert!(flatten(vec![export]).is_err());
        assert!(flatten(vec![leaf("a/b", w)]).is_err());
    }
}
