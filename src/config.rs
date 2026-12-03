// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Config files: plain data checked against serde types.
//!
//! The parser is picked by extension. HJSON is what projects use for now;
//! TOML and JSON parse into the same types (see the book's "Configuration
//! model" chapter).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

use crate::tools;

pub const PROJECT_SCHEMA: &str = "dv/project/1";
pub const DESIGN_SCHEMA: &str = "dv/design/1";

/// Extensions a config file can have, in the order they are looked for.
pub const EXTENSIONS: &[&str] = &["hjson", "toml", "json"];

pub fn parse<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "hjson" => deser_hjson::from_str(&text).map_err(|e| anyhow!("{}: {e}", path.display())),
        "toml" => toml::from_str(&text).map_err(|e| anyhow!("{}: {e}", path.display())),
        "json" => serde_json::from_str(&text).with_context(|| path.display().to_string()),
        _ => bail!(
            "{}: unsupported config format `.{ext}`; expected one of {}",
            path.display(),
            EXTENSIONS.join(", ")
        ),
    }
}

/// The file's top-level `schema` key, if it has one. Files without a doris
/// schema are not doris config, whatever they are called.
pub fn schema_of(path: &Path) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Peek {
        schema: Option<String>,
    }
    Ok(parse::<Peek>(path)?.schema)
}

/// Load a config file and check its `schema`.
pub fn load<T: DeserializeOwned>(path: &Path, schema: &str) -> Result<T> {
    match schema_of(path)? {
        Some(s) if s == schema => parse(path),
        Some(s) => bail!("{}: schema is `{s}`, expected `{schema}`", path.display()),
        None => bail!(
            "{}: no `schema` key; expected `schema: {schema}`",
            path.display()
        ),
    }
}

/// One per repo, at its root.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectFile {
    /// Checked by `load` before the rest is parsed.
    #[allow(dead_code)]
    pub schema: String,
    /// The repo root, relative to the project file's directory, for a
    /// project file kept somewhere else. Read by `repo::locate` before the
    /// rest. By default the repo root is the project file's directory.
    #[allow(dead_code)]
    pub root: Option<PathBuf>,
    /// Glob patterns for design files and flow config files, relative to the
    /// repo root, such as `hw/ip/*/dv/testrig/testrig.hjson`. Each file's
    /// `schema` says what it is; the file names are conventions.
    pub configs: Vec<String>,
    /// FuseSoC cores roots, relative to the repo root.
    #[serde(default)]
    pub cores_root: Vec<PathBuf>,
    /// The tool for each role of each flow, where a flow config binds
    /// none: flow name, then role, such as `tool.lint.linter`.
    #[serde(default)]
    pub tool: std::collections::BTreeMap<String, RoleTools>,
    /// Named filter sets, by name, used on the command line as `@NAME`:
    /// `include` and `exclude` lists of `KEY=GLOB`.
    #[serde(default)]
    pub filters: std::collections::BTreeMap<String, crate::select::FilterSet>,
}

/// One per design, named `design.hjson`: facts about the design that every
/// flow shares. Flow config files at or below its directory belong to it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignFile {
    /// Checked by `load` before the rest is parsed.
    #[allow(dead_code)]
    pub schema: String,
    pub name: String,
    /// The design's RTL FuseSoC core.
    pub core: Option<String>,
    /// The design's RTL top module.
    pub top: Option<String>,
    /// `top` for a top, which other designs are run in the context of, or
    /// `shared` for a design below a top's directory that is not the top's
    /// own. Otherwise the scope comes from where the design file is.
    pub scope: Option<ScopeKey>,
    /// Cores to prefer where a virtual core has several providers, in every
    /// flow that resolves the design's `core`: FuseSoC's `--mapping`. A
    /// top's mappings also apply to each design run in its context.
    #[serde(default)]
    pub mappings: Vec<String>,
    /// Labels that `-i tag=GLOB` and `-x tag=GLOB` select on, for every job
    /// of the design. A flow config's are added for that flow's jobs.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// An error if a tag in a `tags` list can't be selected on: each is made of
/// letters, digits, `_`, `-` and `.`, so a glob or a filter can't be read
/// in it.
pub fn check_tags(tags: &[String]) -> Result<()> {
    for tag in tags {
        let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        if tag.is_empty() || !tag.chars().all(ok) {
            bail!("tag `{tag}`: a tag is made of letters, digits, `_`, `-` and `.`");
        }
    }
    Ok(())
}

/// The `scope` key of a design file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKey {
    Top,
    Shared,
}

/// One role's tools in a `tool` table: a name, or a list of names.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Names {
    One(String),
    Many(Vec<String>),
}

impl Names {
    pub fn list(&self) -> Vec<&str> {
        match self {
            Names::One(name) => vec![name],
            Names::Many(names) => names.iter().map(String::as_str).collect(),
        }
    }
}

/// A `tool` table: the tools bound to each role of a flow, by role name.
/// Several tools for a role give a job each.
pub type RoleTools = std::collections::BTreeMap<String, Names>;

/// A flow config's `tools`: options a tool-neutral request can't express,
/// by tool name. A tool's table is read only by the jobs that tool is
/// bound in, and only its plugin knows what is in it: `check` asks it.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct ToolOptions(std::collections::BTreeMap<String, serde_json::Value>);

impl ToolOptions {
    /// The tools the table has options for.
    pub fn named(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }

    /// The table of the tool `name`, as JSON, for its plugin: `{}` if it
    /// has none.
    pub fn json(&self, name: &str) -> String {
        self.0
            .get(name)
            .map_or_else(|| "{}".to_owned(), |v| v.to_string())
    }

    /// An error if the table has options for a tool that can fill none of
    /// a flow's roles, which need `capabilities`, since nothing would read
    /// them, or options the tool's plugin does not take.
    pub fn check(&self, flow: &str, capabilities: &[tools::Capability]) -> Result<()> {
        for name in self.named() {
            let has = tools::capabilities(name);
            if has.is_empty() {
                bail!("tools.{name}: no tool is named `{name}`");
            }
            if !has.iter().any(|c| capabilities.contains(c)) {
                bail!("tools.{name}: `{name}` can fill no role of the {flow} flow");
            }
            tools::check_options(name, self).with_context(|| format!("tools.{name}"))?;
        }
        Ok(())
    }
}

/// What one step of a flow holds from the resource pools while it runs, where
/// the tool can't know: how much a step needs depends on the design. Under
/// the step's name in a flow config's `resources`, or under `STEP@TOOL` for one
/// tool alone. A service of the step has its own, under `STEP.SERVICE` and
/// `STEP.SERVICE@TOOL`, and the step holds the sum.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepResources {
    /// CPU threads for the step's command, in place of what its tool asks
    /// for. A tool that takes a thread count is told this one.
    pub threads: Option<u32>,
    /// Memory, as a size such as `"16G"`.
    #[serde(default, deserialize_with = "de_size")]
    pub memory: Option<u64>,
    /// Disk space in the scratch directory, as a size such as `"50G"`.
    #[serde(default, deserialize_with = "de_size")]
    pub disk: Option<u64>,
}

/// A flow config's `resources`: step name to what the step holds.
pub type Resources = std::collections::BTreeMap<String, StepResources>;

/// Deserialise an optional size such as `"16G"`, in bytes.
pub fn de_size<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let s: Option<String> = Option::deserialize(d)?;
    s.map(|s| {
        crate::gc::parse_size(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("`{s}` is not a size such as `16G`")))
    })
    .transpose()
}

/// Deserialise an optional human-readable duration such as `"2h 30m"`.
pub fn de_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    let s: Option<String> = Option::deserialize(d)?;
    s.map(|s| humantime::parse_duration(&s).map_err(serde::de::Error::custom))
        .transpose()
}

/// Join `rel` onto `base` and remove `.` and `..` components lexically, so
/// paths in messages and command lines read cleanly. Symlinks are not
/// resolved.
pub fn resolve_path(base: &Path, rel: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in base.join(rel).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}
