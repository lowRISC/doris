// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Compatibility layers: a doris project made from another tool's config
//! files, for a repo that has none of its own.
//!
//! A layer reads the other tool's files and writes an ordinary doris
//! project, with a design file and flow config files, below the repo's
//! `scratch/doris-compat/`. doris then loads that project as it would any
//! other, given with `--project`. Nothing else in doris knows about a
//! layer: removing one is removing its module and its [`Format`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

mod dvsim;

/// The formats a project can be made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// OpenTitan's dvsim lint configs: each top's batch of lint jobs.
    Dvsim,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Dvsim => "dvsim",
        }
    }
}

/// Make the project for the repo `start` is in from its `format` configs,
/// and return its project file.
pub fn project(format: Format, start: &Path) -> Result<PathBuf> {
    let made = match format {
        Format::Dvsim => dvsim::project(start),
    }
    .with_context(|| format!("making a doris project from {} configs", format.name()))?;
    let dir = made.root.join(OUT_DIR).join(format.name());
    write_tree(&dir, &made.files)?;
    Ok(dir.join(PROJECT_FILE))
}

/// Where a layer's project is written, relative to the repo root.
const OUT_DIR: &str = "scratch/doris-compat";

/// The project file's name in the layer's directory.
const PROJECT_FILE: &str = "project.hjson";

/// What a layer made: the repo root, and each file of the project, by its
/// path relative to the layer's directory, with its text.
struct Made {
    root: PathBuf,
    files: BTreeMap<PathBuf, String>,
}

/// The repo root of a layer's project, from its project file: the layer's
/// directory is `OUT_DIR/<format>` below it.
fn root_from_project() -> String {
    let depth = Path::new(OUT_DIR).components().count() + 1;
    vec![".."; depth].join("/")
}

/// The project's config file patterns, relative to the repo root.
fn config_patterns(format: Format) -> Vec<String> {
    let dir = format!("{OUT_DIR}/{}", format.name());
    vec![
        format!("{dir}/**/design.hjson"),
        format!("{dir}/**/lint.hjson"),
        format!("{dir}/**/cdc.hjson"),
        format!("{dir}/**/rdc.hjson"),
    ]
}

/// Write `files` below `dir`, each only if its text changed, so a file a
/// run is reading is not rewritten under it, and remove any other file
/// there: one left from a design that is gone.
fn write_tree(dir: &Path, files: &BTreeMap<PathBuf, String>) -> Result<()> {
    for (rel, text) in files {
        let path = dir.join(rel);
        if fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        crate::tree::write_atomic(&path, text)?;
    }
    remove_others(dir, dir, files)?;
    Ok(())
}

/// Remove the files below `here` that are not in `keep`, and the
/// directories that leaves empty.
fn remove_others(dir: &Path, here: &Path, keep: &BTreeMap<PathBuf, String>) -> Result<()> {
    let Ok(entries) = fs::read_dir(here) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_others(dir, &path, keep)?;
            let _ = fs::remove_dir(&path);
        } else if !path
            .strip_prefix(dir)
            .is_ok_and(|rel| keep.contains_key(rel))
        {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(())
}

/// A config file's text: a comment, then the value as JSON, which HJSON
/// reads as it is.
fn config_text(comment: &str, value: &serde_json::Value) -> String {
    let comment: String = comment.lines().map(|l| format!("// {l}\n")).collect();
    let json = serde_json::to_string_pretty(value).expect("a JSON value serialises");
    format!("{comment}{json}\n")
}
