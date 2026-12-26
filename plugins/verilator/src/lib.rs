// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Verilator as a linter and as a simulator.

use std::path::Path;

use doris_plugin::lint::{Place, message, source_place, verdict};
use doris_plugin::{
    Arg, ExitCodes, FilelistFormat, Invocation, LintMessage, NamedPath, Outcome, Precheck,
    Severity, Stage, StepOptions, Threads, fs, join, options, path,
};
use serde::{Deserialize, Serialize};
use verilator_cov::{Files, WAVES_FILE, instrument, instrumented};

wit_bindgen::generate!({
    inline: "
        package doris:verilator;
        world verilator {
            include doris:plugin/linter-plugin@0.1.0;
            include doris:plugin/simulator-plugin@0.1.0;
        }
    ",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::linter::{self, LintPlan, LintRequest};
use exports::doris::plugin::simulator::{
    self, BuildPlan, BuildRequest, CoverageDb, PrepareStep, RunPlan, RunRequest, SimFeatures,
};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, VersionFrom};

/// The `tools.verilator` table of a flow config file, for Verilator as a
/// linter and as a simulator.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The program to run instead of `verilator`, for a shell that has the
    /// simulating Verilator under another name than the linting one.
    pub command: Option<String>,
    /// The lint step.
    #[serde(default)]
    pub lint: StepOptions,
    /// The build step: verilate and compile.
    #[serde(default)]
    pub build: StepOptions,
    /// The run step: arguments for the simulation binary.
    #[serde(default)]
    pub run: StepOptions,
}

impl Options {
    fn command(&self) -> &str {
        self.command.as_deref().unwrap_or("verilator")
    }
}

/// Verilator writes its messages to stderr.
const LOG: &str = "stderr.log";
/// The directory Verilator generates and compiles in, in the build step's.
const OBJ_DIR: &str = "obj_dir";
/// The simulation binary, in `OBJ_DIR`.
const BINARY: &str = "sim";
/// The step that writes the filelist the build uses.
const PREPARE_STEP: &str = "instrument";
/// The file a run writes its coverage to when it is stopped, in its
/// working directory. `verilator_cov::SUPPORT_CC` names it too.
const COVERAGE_DAT: &str = "coverage.dat";
/// The variable that names a UVM library Verilator can compile: the
/// directory with `src/uvm_pkg.sv` in it.
const UVM_HOME: &str = "UVM_HOME";
/// The plusarg that makes a simulation built with waves record them.
const WAVES_ARG: &str = "+doris_waves";

/// What the plugin does itself when a step runs.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    /// The prepare step: the filelist with doris's support source added
    /// and, for coverage, the covergroups written again as cover
    /// properties.
    Instrument {
        filelist: String,
        /// The scopes to rewrite the covergroups of, if coverage is wanted.
        coverage: Option<Vec<String>>,
        /// The top module, if waves are wanted.
        waves: Option<String>,
    },
}

/// The host's files, as `verilator_cov` reads and writes them.
struct Host;

impl Files for Host {
    fn read_to_string(&self, p: &Path) -> Result<String, String> {
        fs::read_to_string(&path(p))
    }

    fn write(&self, p: &Path, text: &str) -> Result<(), String> {
        fs::write(&path(p), text)
    }

    fn create_dir_all(&self, p: &Path) -> Result<(), String> {
        fs::create_dir_all(&path(p))
    }
}

struct Verilator;

impl tool::Guest for Verilator {
    fn describe() -> Info {
        Info {
            name: "verilator".into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(opts: String) -> VersionFrom {
        let opts: Options = options(&opts).unwrap_or_default();
        VersionFrom::Command(vec![opts.command().into(), "--version".into()])
    }

    /// Verilator has no UVM library of its own. The shell names one it can
    /// compile, and which one it is changes a build.
    fn key_env(_opts: String, capability: Capability) -> Vec<String> {
        match capability {
            Capability::Simulator => vec![UVM_HOME.into()],
            _ => vec![],
        }
    }

    fn run(_opts: String, call: String, dir: String) -> Result<(), String> {
        let call: Call = serde_json::from_str(&call).map_err(|e| e.to_string())?;
        match call {
            Call::Instrument {
                filelist,
                coverage,
                waves,
            } => instrument(
                &Host,
                Path::new(&dir),
                Path::new(&filelist),
                coverage.as_deref(),
                waves.as_deref(),
            ),
        }
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("verilator has no judge `{call}`"))
    }
}

impl linter::Guest for Verilator {
    fn backend(_opts: String) -> FilelistFormat {
        FilelistFormat::Verilator
    }

    fn lint(opts: String, req: LintRequest) -> Result<LintPlan, String> {
        let opts: Options = options(&opts)?;
        let mut inv = Invocation::new(opts.command())
            .tool()
            .arg("--lint-only")
            .arg("-f")
            .arg(&req.filelist)
            // Nothing is generated when linting, but Verilator is still told
            // to keep to the step's directory.
            .arg("--Mdir")
            .arg(join(&req.dir, OBJ_DIR))
            .cwd(&req.dir);
        if let Some(top) = &req.top {
            // After the filelist, so the design file's top wins over the
            // core target's.
            inv = inv.args(["--top-module", top.as_str()]);
        }
        inv = inv.args(&opts.lint.args);
        Ok(LintPlan {
            invocation: inv,
            // Verilator exits 1 for any error, and for warnings unless they
            // are made non-fatal.
            complete_on: ExitCodes::Only(vec![0, 1]),
        })
    }

    fn logs(_opts: String) -> Vec<String> {
        vec![LOG.into()]
    }

    fn parse(_opts: String, log: String) -> Vec<LintMessage> {
        parse(&log)
    }

    fn judge(_opts: String, messages: Vec<LintMessage>, code: i32, log: String) -> Outcome {
        // A crash inside Verilator says nothing about the design.
        if let Some(m) = messages.iter().find(|m| m.text.contains("Internal Error")) {
            return Outcome::StepError(format!("{}; see {log}", m.text));
        }
        verdict(&messages, code, &log)
    }
}

impl simulator::Guest for Verilator {
    fn features(_opts: String) -> SimFeatures {
        SimFeatures {
            code_coverage: true,
            coverage: true,
            waves: true,
            dpi: true,
            uvm: true,
        }
    }

    fn coverage_format(_opts: String) -> String {
        "Verilator".into()
    }

    fn build(opts: String, req: BuildRequest) -> Result<BuildPlan, String> {
        let opts: Options = options(&opts)?;
        let functional = req.coverage.as_ref().is_some_and(|c| c.functional);
        // instrument: the filelist with doris's support source added and,
        // for coverage, the covergroups written again as cover properties.
        let out = instrumented(Path::new(&req.prepare_dir));
        let call = Call::Instrument {
            filelist: req.filelist.clone(),
            coverage: functional.then(|| {
                req.coverage
                    .as_ref()
                    .map(|c| c.scopes.clone())
                    .unwrap_or_default()
            }),
            waves: req.waves.then(|| req.top.clone()),
        };
        let output = |name: &str, p: &Path| NamedPath {
            name: name.into(),
            path: path(p),
        };
        let prepare = PrepareStep {
            name: PREPARE_STEP.into(),
            call: serde_json::to_string(&call).map_err(|e| e.to_string())?,
            outputs: vec![
                output("filelist", &out.filelist),
                output("sources", &out.sources),
                output("support", &out.support),
                output("unsupported", &out.unsupported),
            ],
        };

        let inv = Invocation::new(opts.command()).tool();
        let inv = if let Some(root) = &req.cocotb_root {
            // cocotb 1.9 provides its own main and VPI event loop.
            let libs = join(root, "libs");
            inv.args([
                "--cc",
                "--exe",
                "--build",
                "--vpi",
                "--public-flat-rw",
                "--prefix",
                "Vtop",
                "-DCOCOTB_SIM=1",
                "--timescale",
                "1ns/1ps",
                "-LDFLAGS",
            ])
            .arg(format!("-Wl,-rpath,{libs} -L{libs} -lcocotbvpi_verilator"))
            .arg(join(root, "share/lib/verilator/verilator.cpp"))
        } else {
            inv.arg("--binary")
        };
        let mut inv = inv
            .arg("--timing")
            // Compile with every thread the step is given.
            .arg("-j")
            .arg(Arg::threads(""))
            .threads(Threads::All)
            .args(["--Mdir", OBJ_DIR, "-o", BINARY]);
        if req.uvm {
            // Verilator has no UVM library of its own. The shell names one
            // it can compile, and Verilator itself puts the variable's
            // value in: a plan is the same whatever it is, and whether or
            // not it is set. Which library it is does change the build, so
            // the variable is in `key_env`.
            inv = inv
                .precheck(Precheck::Env(UVM_HOME.to_owned()))
                // The library's DPI code is for other simulators.
                .arg("+define+UVM_NO_DPI")
                .arg(format!("+incdir+${UVM_HOME}/src"))
                .arg(format!("${UVM_HOME}/src/uvm_pkg.sv"));
        }
        if req.coverage.as_ref().is_some_and(|c| c.code) {
            inv = inv.args([
                "--coverage-line",
                "--coverage-branch",
                "--coverage-toggle",
                "--coverage-fsm",
            ]);
        }
        if functional {
            inv = inv
                .arg("--coverage-user")
                // The covergroups Verilator skips are covered by the cover
                // properties `instrument` made of them.
                .arg("-Wno-COVERIGN");
        }
        if req.waves {
            // The waves source `instrument` adds starts the dump.
            inv = inv.arg("--trace-fst");
        }
        for d in &req.defines {
            inv = inv.arg(format!("+define+{d}"));
        }
        for p in &req.parameters {
            inv = inv.arg(format!("-G{}={}", p.name, p.value));
        }
        inv = inv
            .args(&opts.build.args)
            .arg("-f")
            .arg(path(&out.filelist))
            // Verilator compiles C and C++ sources it is given into the
            // binary.
            .args(&req.dpi)
            .args(["--top-module", req.top.as_str()])
            // Verilator compiles what it generates with make and a C++
            // compiler.
            .needs(["make"])
            .cwd(&req.dir);
        Ok(BuildPlan {
            prepare: Some(prepare),
            invocation: inv,
            snapshot: join(&join(&req.dir, OBJ_DIR), BINARY),
            log: None,
        })
    }

    fn run(opts: String, req: RunRequest) -> Result<RunPlan, String> {
        let opts: Options = options(&opts)?;
        let mut inv = Invocation::new(join(&join(&req.build_dir, OBJ_DIR), BINARY))
            // The run's own directory, for what the testbench writes and
            // for its coverage.
            .stage(Stage::Mkdir(req.dir.clone()));
        if let Some(seed) = req.seed {
            if opts
                .run
                .args
                .iter()
                .any(|a| a.starts_with("+verilator+seed+"))
            {
                return Err("native seed conflicts with +verilator+seed+".into());
            }
            inv = inv.arg(format!("+verilator+seed+{seed}"));
        }
        if let Some(test) = &req.uvm_test {
            inv = inv.arg(format!("+UVM_TESTNAME={test}"));
        }
        if req.waves {
            inv = inv.arg(WAVES_ARG);
        }
        inv = inv.args(&opts.run.args).cwd(&req.dir);
        inv.env.extend(req.env);
        Ok(RunPlan {
            invocation: inv,
            log: None,
            coverage: req.coverage.then(|| {
                let dat = join(&req.dir, COVERAGE_DAT);
                CoverageDb {
                    dir: dat.clone(),
                    run: dat,
                }
            }),
            waves: req.waves.then(|| join(&req.dir, WAVES_FILE)),
        })
    }
}

export!(Verilator);

/// `FILE:LINE[:COLUMN]` at the start of a message, and the text after it.
fn location(rest: &str) -> Option<(Place, &str)> {
    let (place, text) = rest.split_once(": ")?;
    Some((source_place(place)?, text))
}

/// The messages in Verilator's output. Each starts a line with `%Error` or
/// `%Warning`, then `-RULE` if it belongs to one, then `: ` and the text,
/// which starts with `FILE:LINE:COLUMN: ` if it is about a place in the
/// source. The indented lines after it (the instance, the source line and
/// hints) are left in the log.
pub fn parse(log: &str) -> Vec<LintMessage> {
    let mut out = Vec::new();
    for line in log.lines() {
        let (severity, rest) = if let Some(r) = line.strip_prefix("%Error") {
            (Severity::Error, r)
        } else if let Some(r) = line.strip_prefix("%Warning") {
            (Severity::Warning, r)
        } else {
            continue;
        };
        let Some((rule, rest)) = rest.split_once(": ") else {
            continue;
        };
        let rule = match rule.strip_prefix('-') {
            Some(r) if !r.is_empty() => Some(r.to_owned()),
            None if rule.is_empty() => None,
            _ => continue,
        };
        // The closing count of what was already reported.
        if rule.is_none() && rest.starts_with("Exiting due to ") {
            continue;
        }
        let (place, text) = match location(rest) {
            Some((place, text)) => (Some(place), text),
            None => (None, rest),
        };
        out.push(message(severity, rule, place, text.trim()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(
        severity: Severity,
        rule: Option<&str>,
        place: Option<(&str, u32, Option<u32>)>,
        text: &str,
    ) -> LintMessage {
        message(
            severity,
            rule.map(Into::into),
            place.map(|(f, l, c)| (f.into(), l, c)),
            text,
        )
    }

    #[test]
    fn reads_messages_from_the_log() {
        let log = "\
%Warning-WIDTHEXPAND: ../filelist/work/src/a_0/rtl/a.sv:12:14: Operator ASSIGNW expects 8 bits on the Assign RHS, but Assign RHS's VARREF 'b' generates 4 bits.
                                                           : ... note: In instance 'a'
   12 |   assign c = b;
      |            ^
                      ... For warning description see https://verilator.org/warn/WIDTHEXPAND?v=5.040
                      ... Use \"/* verilator lint_off WIDTHEXPAND */\" and lint_on around source to disable this message.
%Error-PINNOTFOUND: ../filelist/work/src/a_0/rtl/a.sv:20:6: Pin not found: 'x'
%Error: ../filelist/work/src/a_0/rtl/a.sv:31:1: syntax error, unexpected endmodule
%Warning-DEPRECATED: Option --trace-fst-thread is deprecated
%Error: Cannot find file containing module: 'missing'
%Error: Exiting due to 3 error(s), 2 warning(s)
";
        let file = "../filelist/work/src/a_0/rtl/a.sv";
        assert_eq!(
            parse(log),
            [
                msg(
                    Severity::Warning,
                    Some("WIDTHEXPAND"),
                    Some((file, 12, Some(14))),
                    "Operator ASSIGNW expects 8 bits on the Assign RHS, but Assign RHS's VARREF 'b' generates 4 bits."
                ),
                msg(
                    Severity::Error,
                    Some("PINNOTFOUND"),
                    Some((file, 20, Some(6))),
                    "Pin not found: 'x'"
                ),
                msg(
                    Severity::Error,
                    None,
                    Some((file, 31, Some(1))),
                    "syntax error, unexpected endmodule"
                ),
                msg(
                    Severity::Warning,
                    Some("DEPRECATED"),
                    None,
                    "Option --trace-fst-thread is deprecated"
                ),
                msg(
                    Severity::Error,
                    None,
                    None,
                    "Cannot find file containing module: 'missing'"
                ),
            ]
        );
    }

    #[test]
    fn a_place_can_have_no_column() {
        assert_eq!(
            location("rtl/a.sv:7: Text: with a colon"),
            Some((("rtl/a.sv".into(), 7, None), "Text: with a colon"))
        );
        assert_eq!(location("Pin not found: 'x'"), None);
    }
}
