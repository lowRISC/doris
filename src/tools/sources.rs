// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! A design's sources, as a file list, shared by every flow.
//!
//! A source manager's plugin, FuseSoC's today, plans two steps: `filelist`
//! runs the source manager, which copies the sources into its work
//! directory and writes the files a tool reads there; `flatten` turns them
//! into one file list with paths relative to its own directory, so later
//! steps can use it from theirs. Which files depends on the
//! [`FilelistFormat`] the tool reads.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::{Sources, SourcesFlatten, SourcesSetup};
use crate::step::{Artefact, Step};

/// The source manager the flows use.
pub const SOURCE_MANAGER: &str = "fusesoc";

/// The kind of file list a tool reads, which decides what the source
/// manager writes and how it is flattened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilelistFormat {
    /// What the tool the core's target names reads, which must be one flat
    /// filelist, as `vcs`'s is.
    Target,
    Verilator,
    Verible,
    Slang,
    Ascentlint,
}

/// What a job asks of the source manager.
pub struct Setup<'a> {
    pub core: &'a str,
    /// The core's target, such as `default` or `lint`.
    pub target: &'a str,
    pub format: FilelistFormat,
    /// Cores to prefer where a virtual core has several providers
    /// (`--mapping`), such as `lowrisc:prim_generic:all`.
    pub mappings: &'a [String],
    /// Replaces the top module of the core's target, for a tool that would
    /// otherwise take both as tops.
    pub top: Option<String>,
}

/// The two steps, in the job's directory `job`.
pub struct SourceSteps {
    /// `filelist`: the source manager. Its output `work` holds a copy of
    /// every source.
    pub setup: Step,
    /// `flatten`: the file list, `filelist`, for Verible and AscentLint
    /// their `flags`, and for AscentLint its `script`.
    pub flatten: Step,
}

impl SourceSteps {
    /// The sources the file list names.
    pub fn sources(&self) -> Artefact {
        self.setup.artefact("work")
    }

    pub fn filelist(&self) -> Artefact {
        self.flatten.artefact("filelist")
    }

    /// The flag file, if the format has one: Verible and AscentLint.
    pub fn flags(&self) -> Option<Artefact> {
        self.flatten
            .outputs
            .iter()
            .any(|o| o.name == "flags")
            .then(|| self.flatten.artefact("flags"))
    }

    /// Everything the flatten step writes, which the step that uses the
    /// file list reads, so its key covers them all.
    pub fn flattened(&self) -> Vec<Artefact> {
        self.flatten
            .outputs
            .iter()
            .map(|o| self.flatten.artefact(&o.name))
            .collect()
    }
}

/// The `filelist` and `flatten` steps of a job in `job`, as `sources` plans
/// them.
pub fn steps(
    sources: &dyn Sources,
    setup: &Setup,
    job: &Path,
    roots: &[PathBuf],
) -> Result<SourceSteps> {
    let setup_dir = job.join("filelist");
    let plan = sources.setup(&SourcesSetup {
        dir: setup_dir.clone(),
        core: setup.core.to_owned(),
        target: setup.target.to_owned(),
        format: setup.format,
        mappings: setup.mappings.to_vec(),
        roots: roots.to_vec(),
    })?;
    let mut setup_step =
        Step::exec("filelist", setup_dir, plan.invocation).output("work", &plan.work);
    for (name, path) in plan.inputs {
        setup_step = setup_step.input(&name, path);
    }

    let flatten_dir = job.join("flatten");
    let plan = sources.flatten(&SourcesFlatten {
        dir: flatten_dir.clone(),
        work: plan.work,
        format: setup.format,
        top: setup.top.clone(),
    })?;
    // Reading the setup's work is what puts this step after it.
    let mut flatten_step =
        Step::with_action("flatten", flatten_dir, plan.action).reads(&setup_step.artefact("work"));
    for (what, value) in &plan.params {
        flatten_step = flatten_step.param(what, value);
    }
    for (name, path) in plan.outputs {
        flatten_step = flatten_step.output(&name, path);
    }
    Ok(SourceSteps {
        setup: setup_step,
        flatten: flatten_step,
    })
}
