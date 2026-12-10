// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! FuseSoC as a source manager.
//!
//! `fusesoc run --setup` copies the sources into its work root and writes
//! the files of one EDA tool there, with paths relative to that directory.
//! Which files depends on the file list the tool reads: see
//! [`FilelistFormat`]. The flatten step rewrites them as one argument file
//! with paths relative to its own directory, so later steps can use it
//! from theirs.

mod flatten;

use std::path::Path;

use doris_plugin::{FilelistFormat, Invocation, NamedPath, Outcome, fs, join, options, path};
use serde::{Deserialize, Serialize};

use flatten::Files;

wit_bindgen::generate!({
    world: "doris:plugin/sources-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::sources::{self, FlattenPlan, FlattenRequest, SetupPlan, SetupRequest};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, VersionFrom};

/// The `tools.fusesoc` table of a flow config file. FuseSoC takes no
/// options yet.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {}

const PROGRAM: &str = "fusesoc";

/// What the flatten step writes: the file list, the flag file of a linter
/// that has one, and AscentLint's run script.
const FILELIST: &str = "filelist.f";
const VERIBLE_FLAGS: &str = "verible.flags";
const ASCENTLINT_FLAGS: &str = "ascentlint.flags";
const ASCENTLINT_SCRIPT: &str = "ascentlint.tcl";

/// The flatten step, as the callback `flatten` plans and `tool.run` runs.
#[derive(Debug, Serialize, Deserialize)]
struct Flatten {
    /// The setup's work root.
    work: String,
    format: Format,
    top: Option<String>,
}

/// [`FilelistFormat`], in a callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Target,
    Verilator,
    Verible,
    Slang,
    Ascentlint,
}

impl From<FilelistFormat> for Format {
    fn from(f: FilelistFormat) -> Format {
        match f {
            FilelistFormat::Target => Format::Target,
            FilelistFormat::Verilator => Format::Verilator,
            FilelistFormat::Verible => Format::Verible,
            FilelistFormat::Slang => Format::Slang,
            FilelistFormat::Ascentlint => Format::Ascentlint,
        }
    }
}

impl Format {
    /// The value of `--tool`, if the backend is not left to the target.
    /// Edalize's Verible backend is called `veriblelint`.
    fn tool(self) -> Option<&'static str> {
        match self {
            Format::Target => None,
            Format::Verilator => Some("verilator"),
            Format::Verible => Some("veriblelint"),
            Format::Slang => Some("slang"),
            Format::Ascentlint => Some("ascentlint"),
        }
    }

    /// The flatten step's flag file, for a linter that reads its options
    /// from one.
    fn flags(self) -> Option<&'static str> {
        match self {
            Format::Verible => Some(VERIBLE_FLAGS),
            Format::Ascentlint => Some(ASCENTLINT_FLAGS),
            _ => None,
        }
    }

    /// The flatten step's run script, for a linter driven by one.
    fn script(self) -> Option<&'static str> {
        (self == Format::Ascentlint).then_some(ASCENTLINT_SCRIPT)
    }
}

/// The host's files, while a step runs.
struct Host;

impl Files for Host {
    fn read_to_string(&self, p: &Path) -> Result<String, String> {
        fs::read_to_string(&path(p))
    }

    fn write(&self, p: &Path, text: &str) -> Result<(), String> {
        fs::write(&path(p), text)
    }

    fn read_dir(&self, p: &Path) -> Result<Vec<String>, String> {
        fs::read_dir(&path(p))
    }

    fn exists(&self, p: &Path) -> bool {
        fs::exists(&path(p)).unwrap_or(false)
    }
}

struct Fusesoc;

impl tool::Guest for Fusesoc {
    fn describe() -> Info {
        Info {
            name: "fusesoc".into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec![PROGRAM.into(), "--version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, dir: String) -> Result<(), String> {
        let call: Flatten = serde_json::from_str(&call).map_err(|e| e.to_string())?;
        flatten::flatten(
            &Host,
            Path::new(&call.work),
            Path::new(&dir),
            call.format,
            call.top.as_deref(),
        )
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("fusesoc has no judge `{call}`"))
    }
}

impl sources::Guest for Fusesoc {
    /// `fusesoc run --setup`. Its work root is `<dir>/work`, which holds the
    /// files for the format and a copy of every source file.
    ///
    /// The step is keyed on everything under the cores roots, since any
    /// file there could be a core file or a source of the core. That is
    /// coarse, but the step is quick, and what follows is keyed on its
    /// output: if the sources the core uses didn't change, nothing
    /// downstream reruns.
    fn setup(opts: String, req: SetupRequest) -> Result<SetupPlan, String> {
        let _: Options = options(&opts)?;
        let work = join(&req.dir, "work");
        let mut inv = Invocation::new(PROGRAM).tool();
        for r in &req.roots {
            inv = inv.arg("--cores-root").arg(r);
        }
        inv = inv
            .args(["run", "--setup"])
            .arg(format!("--target={}", req.target));
        if let Some(tool) = Format::from(req.format).tool() {
            inv = inv.arg(format!("--tool={tool}"));
        }
        for m in &req.mappings {
            inv = inv.arg(format!("--mapping={m}"));
        }
        inv = inv.arg("--work-root").arg(&work).arg(&req.core);
        let inputs = req
            .roots
            .iter()
            .enumerate()
            .map(|(i, r)| NamedPath {
                name: format!("cores_root.{i}"),
                path: r.clone(),
            })
            .collect();
        Ok(SetupPlan {
            invocation: inv,
            work,
            inputs,
        })
    }

    /// Turn what the setup wrote into `filelist.f`, an argument file for
    /// the tool. For Verible, which reads no argument file, `filelist.f` is
    /// the files to lint, one per line, and its options go to
    /// `verible.flags` next to it. AscentLint runs a Tcl script, which goes
    /// to `ascentlint.tcl`, and is given it with its options in
    /// `ascentlint.flags`.
    fn flatten(opts: String, req: FlattenRequest) -> Result<FlattenPlan, String> {
        let _: Options = options(&opts)?;
        let format = Format::from(req.format);
        let call = Flatten {
            work: req.work,
            format,
            top: req.top,
        };
        let outputs = [
            ("filelist", Some(FILELIST)),
            ("flags", format.flags()),
            ("script", format.script()),
        ]
        .into_iter()
        .filter_map(|(name, file)| {
            Some(NamedPath {
                name: name.into(),
                path: join(&req.dir, file?),
            })
        })
        .collect();
        Ok(FlattenPlan {
            call: serde_json::to_string(&call).map_err(|e| e.to_string())?,
            outputs,
        })
    }
}

export!(Fusesoc);
