// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Cadence Xcelium as a simulator.

use doris_plugin::{
    HostEnv, Invocation, Outcome, PrependDirs, PrependOutput, Stage, StepOptions, Symlink,
    flexnet_no_licence, join, options,
};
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
    self, BuildPlan, BuildRequest, CoverageDb, RunPlan, RunRequest, SimFeatures,
};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, Licensing, VersionFrom};

/// The resource pool an `xrun` holds one of: the site's Xcelium licences.
pub const POOL: &str = "xcelium";
const SNAPSHOT: &str = "snapshot";
const LIBDIR: &str = "xcelium.d";
const COV_WORK: &str = "cov_work";
/// Xcelium's default scope name: a run's coverage is written to
/// `COV_WORK/COV_SCOPE/<test>`.
const COV_SCOPE: &str = "scope";
/// The coverage test name of a run with no UVM test.
const COV_TEST: &str = "test";
/// The waves database of a run, which SimVision opens: a directory in the
/// run's own.
const WAVES: &str = "waves.shm";

/// The `tools.xcelium` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The build step: compile and elaborate.
    #[serde(default)]
    pub build: StepOptions,
    /// The run step.
    #[serde(default)]
    pub run: StepOptions,
}

fn xrun() -> Invocation {
    // Every `xrun` holds a licence for as long as it runs.
    Invocation::new("xrun").tool().resource(POOL, 1)
}

struct Xcelium;

impl tool::Guest for Xcelium {
    fn describe() -> Info {
        Info {
            name: "xcelium".into(),
            licence_pools: vec![POOL.into()],
            // `xrun` prints what it writes to its `-l` log as well.
            licensing: Some(Licensing {
                queue_args: vec!["-licqueue".into()],
                no_licence: flexnet_no_licence(),
                licence_resumed: vec![],
                logs: vec![],
            }),
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec!["xrun".into(), "-version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("xcelium has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("xcelium has no judge `{call}`"))
    }
}

impl simulator::Guest for Xcelium {
    fn features(_opts: String) -> SimFeatures {
        SimFeatures {
            code_coverage: false,
            coverage: true,
            waves: true,
            dpi: true,
            uvm: true,
        }
    }

    fn coverage_format(_opts: String) -> String {
        "Cadence".into()
    }

    fn build(opts: String, req: BuildRequest) -> Result<BuildPlan, String> {
        let opts: Options = options(&opts)?;
        let mut inv = xrun().args(["-64bit", "-sv", "-elaborate"]).args([
            "-snapshot",
            SNAPSHOT,
            "-l",
            "build.log",
        ]);
        if req.uvm {
            inv = inv.arg("-uvm");
        }
        if let Some(cov) = &req.coverage {
            if cov.functional {
                inv = inv.args(["-coverage", "functional"]);
            }
            for scope in &cov.scopes {
                inv = inv.args(["-covdut", scope.as_str()]);
            }
            inv = inv.args(["-covworkdir", COV_WORK, "-covoverwrite"]);
        }
        if req.waves {
            // Read access to every object, which probing them needs.
            inv = inv.args(["-access", "+r"]);
        }
        inv = inv.arg("+define+XCELIUM");
        for d in &req.defines {
            inv = inv.arg(format!("+define+{d}"));
        }
        for p in &req.parameters {
            inv = inv
                .arg("-defparam")
                .arg(format!("{}.{}={}", req.top, p.name, p.value));
        }
        inv = inv
            .args(&opts.build.args)
            .arg("-f")
            .arg(&req.filelist)
            // xrun compiles C and C++ sources it is given with the design.
            .args(&req.dpi)
            .args(["-top", req.top.as_str()])
            .cwd(&req.dir)
            // DPI code is compiled with the host toolchain, so it must link
            // against the host's system libraries. Which of these exist
            // depends on the machine, so they are looked for when the step
            // starts, not when it is planned.
            .host_env(HostEnv::PrependDirs(PrependDirs {
                var: "LD_LIBRARY_PATH".into(),
                dirs: vec!["/usr/lib64".into(), "/lib64".into()],
            }));
        Ok(BuildPlan {
            prepare: None,
            invocation: inv,
            snapshot: join(&req.dir, LIBDIR),
            log: Some(join(&req.dir, "build.log")),
        })
    }

    fn run(opts: String, req: RunRequest) -> Result<RunPlan, String> {
        let opts: Options = options(&opts)?;
        // `xrun -R` runs from the directory holding the library. Link the
        // build's library into the run's own directory, so logs and coverage
        // are written there rather than into the build.
        let mut inv = xrun()
            .stage(Stage::Symlink(Symlink {
                target: join(&req.build_dir, LIBDIR),
                link: join(&req.dir, LIBDIR),
            }))
            .args(["-64bit", "-R", "-snapshot", SNAPSHOT])
            .args(["-l", "run.log"]);
        if let Some(seed) = req.seed {
            if opts
                .run
                .args
                .iter()
                .any(|a| a.to_ascii_lowercase().starts_with("-svseed"))
            {
                return Err("native seed conflicts with -svseed".into());
            }
            inv = inv.arg("-svseed").arg(seed.to_string());
        }
        let test = req.uvm_test.as_deref().unwrap_or(COV_TEST);
        if req.coverage {
            inv = inv.args([
                "-coverage",
                "functional",
                "-covworkdir",
                COV_WORK,
                "-covoverwrite",
            ]);
            // Named, so the run's data is where `coverage-db.run` says.
            inv = inv.args(["-covtest", test]);
        }
        if let Some(t) = &req.uvm_test {
            inv = inv.arg(format!("+UVM_TESTNAME={t}"));
        }
        let script = if req.waves {
            // Every object below the top, to any depth, into `WAVES`.
            "@database -open waves -shm -default; probe -create -all -depth all; run; finish"
        } else {
            "@run; finish"
        };
        inv = inv
            .args(["-input", script])
            .args(&opts.run.args)
            .cwd(&req.dir)
            // Preload the host's libstdc++, so that DPI code built against
            // it doesn't pick up the older copy bundled with Xcelium. Where
            // it is depends on the machine, so gcc is asked when the step
            // starts.
            .needs(["gcc"])
            .host_env(HostEnv::PrependOutput(PrependOutput {
                var: "LD_PRELOAD".into(),
                command: vec!["gcc".into(), "-print-file-name=libstdc++.so.6".into()],
            }));
        inv.env.extend(req.env);
        let cov = join(&req.dir, COV_WORK);
        Ok(RunPlan {
            invocation: inv,
            log: Some(join(&req.dir, "run.log")),
            coverage: req.coverage.then(|| CoverageDb {
                run: join(&join(&cov, COV_SCOPE), test),
                dir: cov.clone(),
            }),
            waves: req.waves.then(|| join(&req.dir, WAVES)),
        })
    }
}

export!(Xcelium);
