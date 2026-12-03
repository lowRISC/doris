// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! A FuseSoC core index: which core depends on which, read from the `.core`
//! files under the project's `cores_root`, without running FuseSoC.
//!
//! The graph is an approximation, made for showing people how designs fit
//! together, not for building them:
//!
//! - Only the `default` target's filesets are followed, or every fileset if
//!   a core has no `default` target.
//! - Every `flag ? (...)` conditional is taken, whatever the flag.
//! - Version constraints are ignored: a dependency names a core by vendor,
//!   library and name, and the highest version wins.
//! - A virtual core resolves to its provider only when there is exactly one.
//!   FuseSoC mappings are not applied.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_yaml::Value;

/// A core's vendor, library and name: what a dependency matches on. A part
/// left out of a reference is empty.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Vln {
    vendor: String,
    library: String,
    name: String,
}

/// A parsed core reference, as `depend:` or `name:` gives it.
struct Vlnv {
    vln: Vln,
    version: String,
}

impl Vlnv {
    /// Parses `vendor:library:name[:version]`, or a bare `name`, after
    /// dropping any version relation such as `>=`.
    fn parse(s: &str) -> Vlnv {
        let s = s.trim().trim_start_matches(['>', '<', '=', '~', '^', '!']);
        let parts: Vec<&str> = s.split(':').collect();
        let part = |i: usize| parts.get(i).copied().unwrap_or("").to_owned();
        let (vendor, library, name, version) = match parts.len() {
            1 => (String::new(), String::new(), part(0), String::new()),
            2 => (String::new(), String::new(), part(0), part(1)),
            _ => (part(0), part(1), part(2), part(3)),
        };
        Vlnv {
            vln: Vln {
                vendor,
                library,
                name,
            },
            version,
        }
    }
}

pub struct Core {
    /// The name as the core file gives it.
    pub name: String,
    pub file: PathBuf,
    version: String,
    /// The references in its `depend:` lists, in order, without repeats.
    depends: Vec<String>,
    /// The virtual cores it provides.
    provides: Vec<Vln>,
}

/// Every core found under the cores roots.
pub struct Cores {
    cores: Vec<Core>,
    /// The highest version of each core.
    by_vln: BTreeMap<Vln, usize>,
    /// The cores providing each virtual core.
    providers: BTreeMap<Vln, Vec<usize>>,
}

/// What a reference resolves to.
pub enum Resolved<'a> {
    Core(&'a Core),
    /// A virtual core with no provider, or more than one.
    Virtual,
    NotFound,
}

impl Cores {
    /// Reads every `.core` file under `roots`. A directory holding a
    /// `FUSESOC_IGNORE` file is skipped, as FuseSoC skips it. A file that
    /// doesn't parse is left out, with a warning.
    pub fn load(roots: &[PathBuf]) -> (Cores, Vec<String>) {
        let mut files = Vec::new();
        for root in roots {
            find_core_files(root, &mut files);
        }
        files.sort();
        let mut warnings = Vec::new();
        let mut cores = Vec::new();
        for file in files {
            match read_core(&file) {
                Ok(Some(core)) => cores.push(core),
                Ok(None) => {}
                Err(e) => warnings.push(format!("{e:#}")),
            }
        }
        (Cores::new(cores), warnings)
    }

    /// An index of core files given as `(path, text)`.
    #[cfg(test)]
    pub fn from_texts(files: &[(&str, &str)]) -> Cores {
        let cores = files
            .iter()
            .map(|(path, text)| parse_core(text, Path::new(path)).unwrap().unwrap());
        Cores::new(cores.collect())
    }

    fn new(cores: Vec<Core>) -> Cores {
        let mut by_vln: BTreeMap<Vln, usize> = BTreeMap::new();
        let mut providers: BTreeMap<Vln, Vec<usize>> = BTreeMap::new();
        for (i, core) in cores.iter().enumerate() {
            let vlnv = Vlnv::parse(&core.name);
            let newer = by_vln
                .get(&vlnv.vln)
                .is_none_or(|&j| newer_version(&core.version, &cores[j].version));
            if newer {
                by_vln.insert(vlnv.vln, i);
            }
            for v in &core.provides {
                providers.entry(v.clone()).or_default().push(i);
            }
        }
        Cores {
            cores,
            by_vln,
            providers,
        }
    }

    /// The core a reference names. A reference that leaves out the vendor
    /// and library also matches a core by name alone, if only one has it.
    pub fn resolve(&self, reference: &str) -> Resolved<'_> {
        let vln = Vlnv::parse(reference).vln;
        if let Some(&i) = self.by_vln.get(&vln) {
            return Resolved::Core(&self.cores[i]);
        }
        if let Some(p) = self.providers.get(&vln) {
            return match p.as_slice() {
                [i] => Resolved::Core(&self.cores[*i]),
                _ => Resolved::Virtual,
            };
        }
        if vln.vendor.is_empty() && vln.library.is_empty() {
            let mut named = self.by_vln.iter().filter(|(v, _)| v.name == vln.name);
            if let (Some((_, &i)), None) = (named.next(), named.next()) {
                return Resolved::Core(&self.cores[i]);
            }
        }
        Resolved::NotFound
    }

    /// The references a core depends on, each with what it resolves to.
    pub fn deps<'a>(&'a self, core: &'a Core) -> impl Iterator<Item = (&'a str, Resolved<'a>)> {
        core.depends.iter().map(|r| (r.as_str(), self.resolve(r)))
    }
}

/// Whether version `a` is newer than `b`, comparing dot-separated numbers
/// where they are numbers.
fn newer_version(a: &str, b: &str) -> bool {
    let key = |v: &str| -> Vec<(u64, String)> {
        v.split(['.', '-'])
            .map(|p| (p.parse().unwrap_or(0), p.to_owned()))
            .collect()
    };
    key(a) > key(b)
}

fn find_core_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if dir.join("FUSESOC_IGNORE").exists() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        // Follow symlinks to files, but not to directories, so a link
        // back up the tree can't loop.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && !hidden {
            find_core_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "core") && path.is_file() {
            out.push(path);
        }
    }
}

/// Reads one core file. `None` if it has no name, such as a file that is
/// not a CAPI2 core.
fn read_core(file: &Path) -> Result<Option<Core>> {
    let text = fs::read_to_string(file).with_context(|| format!("{}", file.display()))?;
    parse_core(&text, file).with_context(|| format!("{}", file.display()))
}

fn parse_core(text: &str, file: &Path) -> Result<Option<Core>> {
    let mut doc: Value = serde_yaml::from_str(text)?;
    doc.apply_merge()?;
    let Some(name) = doc.get("name").and_then(Value::as_str) else {
        return Ok(None);
    };
    let filesets = doc.get("filesets").and_then(Value::as_mapping);
    let target = doc.get("targets").and_then(|t| t.get("default"));
    // The default target's filesets, or every fileset.
    let used: Vec<String> = match target {
        Some(t) => ["filesets", "filesets_append"]
            .iter()
            .filter_map(|k| t.get(k).and_then(Value::as_sequence))
            .flatten()
            .filter_map(Value::as_str)
            .flat_map(unconditional)
            .collect(),
        None => filesets
            .into_iter()
            .flat_map(|m| m.keys())
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    };
    let mut depends: Vec<String> = Vec::new();
    for fs_name in &used {
        let list = filesets
            .and_then(|m| m.get(fs_name.as_str()))
            .and_then(|f| f.get("depend"))
            .and_then(Value::as_sequence);
        for d in list.into_iter().flatten().filter_map(Value::as_str) {
            for r in unconditional(d) {
                if !depends.contains(&r) {
                    depends.push(r);
                }
            }
        }
    }
    let provides = doc
        .get("virtual")
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|v| Vlnv::parse(v).vln)
        .collect();
    Ok(Some(Core {
        name: name.to_owned(),
        file: file.to_owned(),
        version: Vlnv::parse(name).version,
        depends,
        provides,
    }))
}

/// The names in an entry such as `tool_x ? (a b)`, taking the condition as
/// true; or the entry itself, if it has no condition.
fn unconditional(entry: &str) -> Vec<String> {
    let inner = match entry.split_once('?') {
        Some((_, rest)) => rest.trim().trim_start_matches('(').trim_end_matches(')'),
        None => entry,
    };
    inner.split_whitespace().map(str::to_owned).collect()
}

/// The design cores a core depends on: the search stops at each core
/// `is_design` picks, and passes through every other core.
pub fn design_deps<'a>(
    cores: &'a Cores,
    start: &'a Core,
    is_design: impl Fn(&Core) -> bool,
) -> Vec<&'a Core> {
    let mut found = Vec::new();
    let mut seen: BTreeSet<&Path> = BTreeSet::from([start.file.as_path()]);
    let mut stack: Vec<&Core> = vec![start];
    while let Some(core) = stack.pop() {
        for (_, resolved) in cores.deps(core) {
            let Resolved::Core(dep) = resolved else {
                continue;
            };
            if !seen.insert(&dep.file) {
                continue;
            }
            if is_design(dep) {
                found.push(dep);
            } else {
                stack.push(dep);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core(text: &str) -> Core {
        parse_core(text, Path::new("x.core")).unwrap().unwrap()
    }

    #[test]
    fn follows_the_default_target_and_takes_every_condition() {
        let c = core(
            "CAPI=2:\nname: \"lowrisc:ip:uart:0.1\"\n\
             filesets:\n  rtl:\n    depend:\n      - lowrisc:prim:all\n      - \">=lowrisc:ip:tlul\"\n\
             \x20 waiver:\n    depend:\n      - lowrisc:lint:common\n\
             \x20 dv:\n    depend:\n      - lowrisc:dv:uvm\n\
             targets:\n  default: &d\n    filesets:\n      - rtl\n      - tool_verilator ? (waiver)\n\
             \x20 lint:\n    <<: *d\n",
        );
        assert_eq!(
            c.depends,
            [
                "lowrisc:prim:all",
                ">=lowrisc:ip:tlul",
                "lowrisc:lint:common"
            ]
        );
        assert_eq!(c.version, "0.1");
    }

    #[test]
    fn resolves_by_name_version_and_virtual() {
        let cores = Cores::new(vec![
            core("name: a:b:c:0.1\n"),
            core("name: a:b:c:0.10\n"),
            core("name: x:y:only\n"),
            core("name: p:q:gen\nvirtual:\n  - v:v:one\n  - v:v:two\n"),
            core("name: p:q:xil\nvirtual:\n  - v:v:two\n"),
        ]);
        let name = |r| match cores.resolve(r) {
            Resolved::Core(c) => c.name.clone(),
            Resolved::Virtual => "virtual".to_owned(),
            Resolved::NotFound => "-".to_owned(),
        };
        assert_eq!(name("a:b:c"), "a:b:c:0.10");
        assert_eq!(name(">=a:b:c:0.1"), "a:b:c:0.10");
        assert_eq!(name("only"), "x:y:only");
        assert_eq!(name("v:v:one"), "p:q:gen");
        assert_eq!(name("v:v:two"), "virtual");
        assert_eq!(name("a:b:nope"), "-");
    }
}
