// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The Sail RISC-V model, built with its RVFI-DII interface, as a reference
//! model.

use doris_plugin::{CopyTree, Invocation, Outcome, Stage, StepOptions, join, options};
use serde::Deserialize;

wit_bindgen::generate!({
    world: "doris:plugin/reference-model-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::reference_model::{self, BuildPlan, BuildRequest, Isa, ServeRequest};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, VersionFrom};

/// The `tools.sail` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The model step: arguments for `make`.
    #[serde(default)]
    pub model: StepOptions,
    /// The run step: arguments for the emulator.
    #[serde(default)]
    pub run: StepOptions,
}

fn emulator_name(isa: &Isa) -> String {
    let prefix = if isa.cheri { "cheri_" } else { "" };
    format!("{prefix}riscv_rvfi_RV{}", isa.xlen)
}

struct Sail;

impl tool::Guest for Sail {
    fn describe() -> Info {
        Info {
            name: "sail".into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    /// The Sail compiler's version: the model itself is a source tree, and
    /// is keyed by its content.
    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec!["sail".into(), "--version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("sail has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("sail has no judge `{call}`"))
    }
}

impl reference_model::Guest for Sail {
    fn build(opts: String, req: BuildRequest) -> Result<BuildPlan, String> {
        let opts: Options = options(&opts)?;
        if !req.isa.cheri {
            return Err("only the CHERI Sail model (sail-cheri-riscv) is supported so far".into());
        }
        // The Sail Makefile builds next to its sources, so it is given a copy
        // of them in the step's directory. The repo's tree is left alone, and
        // two builds of it can't collide.
        let src = join(&req.dir, "src");
        let invocation = Invocation::new("make")
            .stage(Stage::CopyTree(CopyTree {
                from: req.source.clone(),
                to: src.clone(),
            }))
            .arg("-C")
            .arg(&src)
            .arg(format!("ARCH=RV{}", req.isa.xlen))
            .arg("rvfi")
            .args(&opts.model.args)
            // The Makefile runs the Sail compiler, which runs z3 to check
            // types, then gcc on the generated C.
            .needs(["sail", "z3", "gcc"])
            .tool()
            .program("gcc", &["-dumpfullversion"])
            .cwd(&req.dir);
        Ok(BuildPlan {
            invocation,
            binary: join(&join(&src, "c_emulator"), emulator_name(&req.isa)),
        })
    }

    fn serve(opts: String, req: ServeRequest) -> Result<Invocation, String> {
        let opts: Options = options(&opts)?;
        let mut inv = Invocation::new(&req.binary).cwd(&req.dir);
        if !req.isa.compressed {
            inv = inv.arg("-C");
        }
        if req.misaligned {
            inv = inv.arg("-m");
        }
        Ok(inv.args(&opts.run.args).arg("-r").arg(req.port).arg("-i"))
    }
}

export!(Sail);
