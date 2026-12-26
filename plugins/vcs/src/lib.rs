// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Synopsys VCS as a simulator.

use doris_plugin::{Invocation, Outcome, Stage, StepOptions, flexnet_no_licence, join, options};
use serde::Deserialize;

wit_bindgen::generate!({
    world: "doris:plugin/simulator-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::simulator::{
    self, BuildPlan, BuildRequest, RunPlan, RunRequest, SimFeatures,
};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, Licensing, VersionFrom};

const POOL: &str = "vcs";
const SNAPSHOT: &str = "snapshot";

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Options {
    build: StepOptions,
    run: StepOptions,
}

struct Vcs;

impl tool::Guest for Vcs {
    fn describe() -> Info {
        Info {
            name: "vcs".into(),
            licence_pools: vec![POOL.into()],
            // Both vcs and simv print FlexNet errors on their own output,
            // and both accept +vcs+lic+wait to queue for a licence.
            licensing: Some(Licensing {
                queue_args: vec!["+vcs+lic+wait".into()],
                no_licence: flexnet_no_licence(),
                licence_resumed: vec![r"^[ \t]*Resuming simulation[ \t]*$".into()],
                logs: vec![],
            }),
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        // The full -ID banner includes machine and licence information.
        // Keep only the compiler release for the cache and public reports.
        VersionFrom::Command(vec![
            "sh".into(),
            "-c".into(),
            r#"info=$(vcs -full64 -ID) || exit 1
printf '%s\n' "$info" | grep '^Compiler version = VCS '"#
                .into(),
        ])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec!["VCS_HOME".into()]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("vcs has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("vcs has no judge `{call}`"))
    }
}

impl simulator::Guest for Vcs {
    fn features(_opts: String) -> SimFeatures {
        SimFeatures {
            code_coverage: false,
            coverage: false,
            waves: false,
            dpi: false,
            uvm: true,
        }
    }

    fn coverage_format(_opts: String) -> String {
        String::new()
    }

    fn build(opts: String, req: BuildRequest) -> Result<BuildPlan, String> {
        let opts: Options = options(&opts)?;
        if req.coverage.is_some() || req.waves || !req.dpi.is_empty() {
            return Err(
                "vcs supports SystemVerilog and UVM 1.2 without coverage, waves or DPI".into(),
            );
        }
        // simv loads files beside the executable. Cache the whole directory.
        let snapshot = join(&req.dir, SNAPSHOT);
        let mut inv = Invocation::new("vcs")
            .tool()
            .resource(POOL, 1)
            .stage(Stage::Mkdir(snapshot.clone()))
            .args(["-full64", "-sverilog"])
            .needs(["make", "gcc", "g++"]);
        if req.uvm {
            inv = inv.args(["-ntb_opts", "uvm-1.2"]);
        }
        for define in &req.defines {
            inv = inv.arg(format!("+define+{define}"));
        }
        for param in &req.parameters {
            inv = inv.arg(format!(
                "-pvalue+{}.{}={}",
                req.top, param.name, param.value
            ));
        }
        let invocation = inv
            .args(&opts.build.args)
            .arg("-f")
            .arg(&req.filelist)
            .arg("-top")
            .arg(req.top)
            .args(["-o", "snapshot/simv"])
            .cwd(&req.dir);
        Ok(BuildPlan {
            prepare: None,
            invocation,
            snapshot,
            log: None,
        })
    }

    fn run(opts: String, req: RunRequest) -> Result<RunPlan, String> {
        let opts: Options = options(&opts)?;
        if req.coverage || req.waves {
            return Err("unsupported vcs run feature".into());
        }
        let binary = join(&join(&req.build_dir, SNAPSHOT), "simv");
        let mut inv = Invocation::new(binary)
            .tool()
            .resource(POOL, 1)
            .stage(Stage::Mkdir(req.dir.clone()))
            .arg("-no_save");
        if let Some(test) = req.uvm_test {
            if opts.run.args.iter().any(|a| a.starts_with("+UVM_TESTNAME")) {
                return Err("uvm test conflicts with +UVM_TESTNAME".into());
            }
            inv = inv.arg(format!("+UVM_TESTNAME={test}"));
        }
        if let Some(seed) = req.seed {
            if opts
                .run
                .args
                .iter()
                .any(|a| a.starts_with("+ntb_random_seed"))
            {
                return Err("native seed conflicts with +ntb_random_seed".into());
            }
            inv = inv.arg(format!("+ntb_random_seed={seed}"));
        }
        inv = inv.args(&opts.run.args).cwd(&req.dir);
        inv.env.extend(req.env);
        Ok(RunPlan {
            invocation: inv,
            log: None,
            coverage: None,
            waves: None,
        })
    }
}

export!(Vcs);
