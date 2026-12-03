// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Tops and their contexts: which top each design is run in the context of.
//!
//! A shared design often can't be resolved on its own: its core depends on
//! virtual cores, such as a `top_pkg`, that each top provides differently.
//! So a flow that resolves a design's core plans it once for every top that
//! uses it, with that top's FuseSoC mappings. See the book's "Tops and
//! contexts" section.
//!
//! Which tops use a shared design is read from the core files, with
//! [`Cores`]: the design's core is reachable from the top's. That index is
//! an approximation. It follows a virtual core only when a single core
//! provides it, so a design that a top reaches only through a virtual core
//! with several providers is not found to be used by it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::cores::{Core, Cores, Resolved};
use crate::repo::{Design, Repo, Scope};

/// Each top of a project, with the cores its core reaches.
pub struct Contexts<'a> {
    repo: &'a Repo,
    index: Option<Cores>,
    /// The file of every core each top's core depends on, itself included.
    reach: Vec<(&'a Design, BTreeSet<PathBuf>)>,
    /// What reading the core files warned of.
    pub warnings: Vec<String>,
}

impl<'a> Contexts<'a> {
    /// Reads the core files, if the project has a top. A top with no core,
    /// or with one that isn't under the cores roots, is an error: what it
    /// uses can't be known.
    pub fn new(repo: &'a Repo) -> Result<Contexts<'a>> {
        let tops: Vec<&Design> = repo.designs.iter().filter(|d| d.is_top()).collect();
        if tops.is_empty() {
            return Ok(Contexts {
                repo,
                index: None,
                reach: Vec::new(),
                warnings: Vec::new(),
            });
        }
        let (index, warnings) = Cores::load(&repo.cores_root);
        let mut reach = Vec::new();
        for top in tops {
            let Some(name) = &top.core else {
                bail!(
                    "top `{}` has no `core`, so the designs it uses can't be found; set it in {}",
                    top.name,
                    top.file.display()
                );
            };
            let Resolved::Core(core) = index.resolve(name) else {
                bail!(
                    "top `{}`: no core `{name}` under the cores roots, so the designs it uses can't be found",
                    top.name
                );
            };
            reach.push((top, reachable(&index, core)));
        }
        Ok(Contexts {
            repo,
            index: Some(index),
            reach,
            warnings,
        })
    }

    /// The contexts a design is run in: `None` for on its own.
    ///
    /// - A top is run on its own.
    /// - A top's own design is run in that top's context.
    /// - A shared design is run once in the context of each top that uses
    ///   it, or on its own if none does.
    pub fn of(&self, design: &Design) -> Vec<Option<&'a Design>> {
        match &design.scope {
            Scope::Top => vec![None],
            Scope::TopIp(top) => {
                let top = self
                    .repo
                    .designs
                    .iter()
                    .find(|d| d.is_top() && &d.name == top);
                vec![top]
            }
            Scope::Shared => {
                let file = self.core_file(design);
                let tops: Vec<Option<&Design>> = self
                    .reach
                    .iter()
                    .filter(|(_, reach)| file.is_some_and(|f| reach.contains(f)))
                    .map(|(top, _)| Some(*top))
                    .collect();
                if tops.is_empty() { vec![None] } else { tops }
            }
        }
    }

    /// The file of the design's core, if it names one that was found.
    fn core_file(&self, design: &Design) -> Option<&Path> {
        match self.index.as_ref()?.resolve(design.core.as_deref()?) {
            Resolved::Core(core) => Some(&core.file),
            _ => None,
        }
    }
}

/// The file of every core `start` depends on, directly or not, and its own.
fn reachable(index: &Cores, start: &Core) -> BTreeSet<PathBuf> {
    let mut seen = BTreeSet::from([start.file.clone()]);
    let mut stack = vec![start];
    while let Some(core) = stack.pop() {
        for (_, resolved) in index.deps(core) {
            if let Resolved::Core(dep) = resolved {
                if seen.insert(dep.file.clone()) {
                    stack.push(dep);
                }
            }
        }
    }
    seen
}

/// A context's mappings, then the design's, then a flow config's, each once
/// and in that order: what FuseSoC is given as `--mapping`.
pub fn mappings(context: Option<&Design>, design: &Design, flow: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let all = context
        .iter()
        .flat_map(|top| &top.mappings)
        .chain(&design.mappings)
        .chain(flow);
    for m in all {
        if !out.contains(m) {
            out.push(m.clone());
        }
    }
    out
}

/// A job's design as its ID names it: `TOP/NAME` in a top's context, and
/// the plain name on its own.
pub fn job_design(context: Option<&Design>, design: &Design) -> String {
    match context {
        Some(top) => format!("{}/{}", top.name, design.name),
        None => design.qualified(),
    }
}

/// The directory name for a `job_design` name: job directories are not
/// nested, so the `/` becomes a `.`.
pub fn dir_name(job_design: &str) -> String {
    job_design.replace('/', ".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn core(name: &str, depend: &[&str], more: &str) -> String {
        let deps: String = depend.iter().map(|d| format!("      - {d}\n")).collect();
        format!("CAPI=2:\nname: {name}\nfilesets:\n  rtl:\n    depend:\n{deps}{more}")
    }

    fn design(name: &str, core: &str, more: &str) -> String {
        format!("{{\n  schema: dv/design/1\n  name: {name}\n  core: {core}\n{more}}}\n")
    }

    #[test]
    fn a_shared_design_is_run_in_each_top_that_uses_it() {
        let root = std::env::temp_dir().join(format!("doris-tops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        put(
            &root,
            "project.hjson",
            "{\n  schema: dv/project/1\n  configs: [\n    \"hw/**/design.hjson\"\n  ]\n  cores_root: [\n    hw\n  ]\n}\n",
        );
        let top = "  scope: top\n  mappings: [\n    m:top:map\n    m:all:generic\n  ]\n";
        // Top `a` uses uart through a core that is not a design; `b` does not.
        put(&root, "hw/top_a/design.hjson", &design("a", "t:a:top", top));
        put(
            &root,
            "hw/top_a/a.core",
            &core("t:a:top", &["t:a:gpio", "x:lib:periph"], ""),
        );
        put(
            &root,
            "hw/top_a/ip/gpio/design.hjson",
            &design("gpio", "t:a:gpio", ""),
        );
        put(
            &root,
            "hw/top_a/ip/gpio/gpio.core",
            &core("t:a:gpio", &["x:ip:tlul"], ""),
        );
        put(&root, "hw/top_b/design.hjson", &design("b", "t:b:top", top));
        put(
            &root,
            "hw/top_b/b.core",
            &core("t:b:top", &["x:ip:tlul"], ""),
        );
        put(
            &root,
            "hw/ip/periph.core",
            &core("x:lib:periph", &["x:ip:uart"], ""),
        );
        put(
            &root,
            "hw/ip/uart/design.hjson",
            &design("uart", "x:ip:uart", ""),
        );
        put(
            &root,
            "hw/ip/uart/uart.core",
            &core("x:ip:uart", &["x:ip:tlul"], ""),
        );
        let own = "  mappings: [\n    m:all:generic\n    m:tlul:own\n  ]\n";
        put(
            &root,
            "hw/ip/tlul/design.hjson",
            &design("tlul", "x:ip:tlul", own),
        );
        put(&root, "hw/ip/tlul/tlul.core", &core("x:ip:tlul", &[], ""));
        put(
            &root,
            "hw/ip/spare/design.hjson",
            &design("spare", "x:ip:spare", ""),
        );
        put(
            &root,
            "hw/ip/spare/spare.core",
            &core("x:ip:spare", &[], ""),
        );

        let (repo, diag) = Repo::discover(&root, None).unwrap();
        assert!(diag.errors.is_empty(), "{:?}", diag.errors);
        let repo = repo.unwrap();
        let contexts = Contexts::new(&repo).unwrap();
        let of = |name: &str| -> Vec<String> {
            let d = repo.designs.iter().find(|d| d.qualified() == name).unwrap();
            let jobs = contexts.of(d).into_iter().map(|c| job_design(c, d));
            jobs.collect()
        };
        assert_eq!(of("a"), ["a"]);
        assert_eq!(of("a/gpio"), ["a/gpio"]);
        assert_eq!(of("uart"), ["a/uart"]);
        assert_eq!(of("tlul"), ["a/tlul", "b/tlul"]);
        // Used by no top: on its own.
        assert_eq!(of("spare"), ["spare"]);
        assert_eq!(dir_name("a/uart"), "a.uart");

        // The top's mappings, the design's, then the flow config's.
        let design = |name: &str| repo.designs.iter().find(|d| d.name == name).unwrap();
        let flow = ["m:flow:x".to_owned(), "m:top:map".to_owned()];
        assert_eq!(
            mappings(Some(design("a")), design("tlul"), &flow),
            ["m:top:map", "m:all:generic", "m:tlul:own", "m:flow:x"]
        );
        assert_eq!(
            mappings(None, design("a"), &[]),
            ["m:top:map", "m:all:generic"]
        );

        // A top whose core can't be found has no context to give.
        fs::remove_file(root.join("hw/top_b/b.core")).unwrap();
        let err = Contexts::new(&repo).err().unwrap().to_string();
        assert!(err.contains("top `b`: no core `t:b:top`"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }
}
