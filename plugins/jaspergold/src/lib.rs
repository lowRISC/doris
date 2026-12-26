// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! JasperGold as a formal prover: one `jg` batch run, `prove`, that proves
//! every assertion and cover of the design and writes one line per property
//! to `results.txt`, then `DONE`. A counterexample of an assertion is saved
//! as a VCD in the waves directory.
//!
//! The Tcl script is generated here. Only checked identifiers and a checked
//! path are put in it, so nothing in a request can change what it does.

use std::collections::BTreeSet;

use doris_plugin::{ExitCodes, Invocation, Outcome, check_identifier, flexnet_no_licence, options};
use serde::Deserialize;

wit_bindgen::generate!({
    world: "doris:plugin/formal-prover-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::formal_prover::{
    self, FormalPlan, FormalRequest, Observation, PropertyStatus, ProverStep,
};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, Licensing, VersionFrom};

/// The `tools.jaspergold` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The design's reset signal, as JasperGold's `reset` command takes it.
    /// None for a design proved without one: `reset -none`.
    #[serde(default)]
    pub reset: Option<String>,
}

const NAME: &str = "jaspergold";
const PROGRAM: &str = "jg";
/// The licence pool every `jg` command holds one of.
const POOL: &str = "jaspergold";
/// The script, which doris writes to `../script/` of each command.
const FILE: &str = "job.tcl";
const STEP: &str = "prove";
/// What the script writes, in the command's directory.
const REPORT: &str = "results.txt";
/// The script ends with `exit`, so a run that got through it exits with 0.
const COMPLETE_ON: &[i32] = &[0];
/// The last line of a report the script finished writing.
const DONE: &str = "DONE";
/// What JasperGold names a property of the top module by, before its name.
const EMBEDDED: &str = "<embedded>::";

/// What the script does after proving: it writes each assertion and cover
/// with its status, and saves the counterexample of each failed assertion
/// as `waves/cex-<n>.vcd`, where `n` counts every property written before it. So
/// `n` is the index of the property's line in the report.
const RESULTS: &str = r#"file mkdir waves
set out [open results.txt w]
set n 0
foreach prop [get_property_list -include {type {assert cover}}] {
    set info [get_property_info $prop]
    if {[dict get $info status] eq "cex"} {
        visualize -violation -property $prop
        visualize -save -vcd waves/cex-$n.vcd
    }
    incr n
    puts $out "[dict get $info type] $prop [dict get $info status]"
}
puts $out DONE
close $out
exit
"#;

struct Jasper;

/// The options from their JSON, checked.
fn load(opts: &str) -> Result<Options, String> {
    let o: Options = options(opts)?;
    if let Some(reset) = &o.reset {
        check_identifier("reset", reset)?;
    }
    Ok(o)
}

/// An error unless `s` is a relative path that is the same word in Tcl and
/// on a command line: no character Tcl substitutes or splits on, no empty
/// or `.` component, and no leading `-`.
fn source_path(s: &str) -> Result<(), String> {
    let ok = !s.is_empty()
        && !s.starts_with('/')
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
        && s.split('/').all(|p| !p.is_empty() && p != ".");
    if ok {
        Ok(())
    } else {
        Err(format!("source `{s}` is not a plain relative path"))
    }
}

/// An error unless everything the plugin takes from `request` is safe to
/// put in the script, and each property is asked for once.
fn check_request(request: &FormalRequest) -> Result<(), String> {
    source_path(&request.source)?;
    check_identifier("top", &request.top)?;
    check_identifier("clock", &request.clock)?;
    let mut names = BTreeSet::new();
    for name in request.assertions.iter().chain(&request.covers) {
        check_identifier("property", name)?;
        if !names.insert(name.as_str()) {
            return Err(format!("property `{name}` is requested twice"));
        }
    }
    Ok(())
}

/// The Tcl script of the `prove` step.
fn script(source: &str, top: &str, clock: &str, reset: Option<&str>) -> String {
    let reset = reset.unwrap_or("-none");
    format!(
        "analyze -sv12 {source}\n\
         elaborate -top {top}\n\
         clock {clock}\n\
         reset {reset}\n\
         prove -all\n\
         report -summary\n\
         {RESULTS}"
    )
}

/// What a status JasperGold reports says about a property of `kind`.
fn status_of(kind: &str, name: &str, status: &str) -> Result<PropertyStatus, String> {
    if status.is_empty() || !status.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
        return Err(format!("malformed status `{status}` for {kind} `{name}`"));
    }
    Ok(match (kind, status) {
        ("assert", "proven") => PropertyStatus::Proven,
        ("assert", "cex") => PropertyStatus::Failed,
        ("cover", "covered") => PropertyStatus::Covered,
        ("cover", "unreachable") => PropertyStatus::Unreachable,
        ("assert", "covered" | "unreachable") | ("cover", "proven" | "cex") => {
            return Err(format!("{kind} `{name}` cannot be {status}"));
        }
        // Any other status, such as `undetermined`, decides nothing.
        _ => PropertyStatus::Undetermined,
    })
}

/// The observations in `text`, the report the script wrote for `request`.
fn results(request: &FormalRequest, text: &str) -> Result<Vec<Observation>, String> {
    let mut lines = text.lines();
    if lines.next_back() != Some(DONE) {
        return Err(format!(
            "incomplete JasperGold report: it does not end with {DONE}"
        ));
    }
    let prefix = format!("{EMBEDDED}{}.", request.top);
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for (n, line) in lines.enumerate() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [kind, path, status] = words.as_slice() else {
            return Err(format!(
                "malformed JasperGold result on line {}: `{line}`",
                n + 1
            ));
        };
        let name = path
            .strip_prefix(&prefix)
            .ok_or_else(|| format!("`{path}` is not a property of `{}`", request.top))?;
        let (expected, other) = match *kind {
            "assert" => (&request.assertions, &request.covers),
            "cover" => (&request.covers, &request.assertions),
            _ => return Err(format!("unknown property type `{kind}` of `{name}`")),
        };
        if !expected.iter().any(|e| e == name) {
            return Err(if other.iter().any(|e| e == name) {
                format!("`{name}` is reported as {kind} but was not requested as one")
            } else {
                format!("unexpected {kind} `{name}`")
            });
        }
        if !seen.insert(name) {
            return Err(format!("duplicate result for `{name}`"));
        }
        let status = status_of(kind, name, status)?;
        let trace = matches!(status, PropertyStatus::Failed).then(|| format!("waves/cex-{n}.vcd"));
        found.push(Observation {
            name: name.to_owned(),
            status,
            trace,
        });
    }
    Ok(found)
}

impl tool::Guest for Jasper {
    fn describe() -> Info {
        Info {
            name: NAME.into(),
            licence_pools: vec![POOL.into()],
            licensing: Some(Licensing {
                queue_args: vec![],
                no_licence: flexnet_no_licence(),
                logs: vec![],
            }),
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        load(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec![PROGRAM.into(), "-version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("{NAME} has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("{NAME} has no judge `{call}`"))
    }
}

impl formal_prover::Guest for Jasper {
    fn plan(opts: String, request: FormalRequest) -> Result<FormalPlan, String> {
        let options = load(&opts)?;
        check_request(&request)?;
        let script = script(
            &request.source,
            &request.top,
            &request.clock,
            options.reset.as_deref(),
        );
        let command = Invocation::new(PROGRAM)
            .args(["-batch", "-tcl"])
            .arg(format!("../script/{FILE}"))
            .args(["-proj", "project"])
            .tool()
            .resource(POOL, 1);
        Ok(FormalPlan {
            file: FILE.into(),
            script,
            steps: vec![ProverStep {
                name: STEP.into(),
                command,
                complete_on: ExitCodes::Only(COMPLETE_ON.to_vec()),
                trace_dir: "waves".into(),
                reports: vec![REPORT.into()],
            }],
        })
    }

    fn parse(
        opts: String,
        request: FormalRequest,
        step: String,
        code: i32,
        reports: Vec<String>,
    ) -> Result<Vec<Observation>, String> {
        load(&opts)?;
        check_request(&request)?;
        if step != STEP {
            return Err(format!("{NAME} has no step `{step}`"));
        }
        if !COMPLETE_ON.contains(&code) {
            return Err(format!("{STEP} exited {code}, which does not complete it"));
        }
        let [text] = reports.as_slice() else {
            return Err(format!(
                "{STEP} reads 1 report, but was given {}",
                reports.len()
            ));
        };
        results(&request, text)
    }
}

export!(Jasper);

#[cfg(test)]
mod tests {
    use super::*;
    use doris_plugin::Arg;
    use formal_prover::Guest as _;
    use tool::Guest as _;

    fn request() -> FormalRequest {
        FormalRequest {
            source: "../script/design.sv".into(),
            top: "fifo".into(),
            clock: "clk".into(),
            assertions: vec!["ordering".into()],
            covers: vec!["exchange".into()],
        }
    }

    const PASSING: &str =
        "assert <embedded>::fifo.ordering proven\ncover <embedded>::fifo.exchange covered\nDONE\n";

    #[test]
    fn options_take_an_optional_simple_reset() {
        assert!(Jasper::check_options("{}".into()).is_ok());
        assert!(Jasper::check_options(r#"{"reset":"rst_ni"}"#.into()).is_ok());
        for bad in [
            r#"{"reset":"!rst_ni"}"#,
            r#"{"reset":"rst; exit"}"#,
            r#"{"reset":""}"#,
            r#"{"reset":"[exec rm]"}"#,
            r#"{"rst":"rst"}"#,
            r#"{"reset":1}"#,
        ] {
            assert!(Jasper::check_options(bad.into()).is_err(), "{bad}");
        }
    }

    #[test]
    fn plan_generates_the_script_and_one_prove_step() {
        for (opts, line) in [("{}", "reset -none"), (r#"{"reset":"rst"}"#, "reset rst")] {
            let plan = Jasper::plan(opts.into(), request()).unwrap();
            assert_eq!(plan.file, FILE);
            let lines: Vec<&str> = plan.script.lines().collect();
            assert_eq!(
                &lines[..6],
                &[
                    "analyze -sv12 ../script/design.sv",
                    "elaborate -top fifo",
                    "clock clk",
                    line,
                    "prove -all",
                    "report -summary",
                ]
            );
            assert!(plan.script.contains(&format!("open {REPORT} w")));
            assert!(
                plan.script
                    .contains("visualize -save -vcd waves/cex-$n.vcd")
            );
            assert!(plan.script.contains("foreach prop [get_property_list"));
            assert!(lines.contains(&"puts $out DONE"));
            assert_eq!(lines.last(), Some(&"exit"));

            let [step] = plan.steps.as_slice() else {
                panic!("one step expected")
            };
            assert_eq!(step.name, STEP);
            assert!(matches!(&step.complete_on,ExitCodes::Only(codes) if codes == &[0]));
            assert_eq!(step.reports, vec![REPORT.to_owned()]);
            assert_eq!(step.command.program, PROGRAM);
            let args: Vec<Arg> = ["-batch", "-tcl", "../script/job.tcl", "-proj", "project"]
                .into_iter()
                .map(Arg::from)
                .collect();
            assert_eq!(step.command.args, args);
            assert_eq!(step.command.resources.len(), 1);
            assert_eq!(step.command.resources[0].pool, POOL);
            assert_eq!(step.command.resources[0].amount, 1);
        }
    }

    #[test]
    fn plan_rejects_what_could_change_the_script() {
        let cases: [fn(&mut FormalRequest); 8] = [
            |r| r.top = "fifo; exit".into(),
            |r| r.top = "".into(),
            |r| r.clock = "[clk]".into(),
            |r| r.source = "../script/$design.sv".into(),
            |r| r.source = "/abs/design.sv".into(),
            |r| r.source = "../script design.sv".into(),
            |r| r.covers.push("ordering".into()),
            |r| r.assertions.push("a.b".into()),
        ];
        for change in cases {
            let mut r = request();
            change(&mut r);
            assert!(Jasper::plan("{}".into(), r).is_err());
        }
        assert!(Jasper::plan(r#"{"reset":"rst ni"}"#.into(), request()).is_err());
    }

    #[test]
    fn results_report_every_property() {
        let found = results(&request(), PASSING).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "ordering");
        assert!(matches!(found[0].status, PropertyStatus::Proven));
        assert_eq!(found[0].trace, None);
        assert_eq!(found[1].name, "exchange");
        assert!(matches!(found[1].status, PropertyStatus::Covered));

        assert!(results(&request(), "DONE").unwrap().is_empty());
        assert_eq!(
            results(&request(), &PASSING.replace('\n', "\r\n"))
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn a_counterexample_names_the_trace_of_its_line() {
        let text = "cover <embedded>::fifo.exchange unreachable\n\
                    assert <embedded>::fifo.ordering cex\nDONE\n";
        let found = results(&request(), text).unwrap();
        assert!(matches!(found[0].status, PropertyStatus::Unreachable));
        assert_eq!(found[0].trace, None);
        assert!(matches!(found[1].status, PropertyStatus::Failed));
        assert_eq!(found[1].trace.as_deref(), Some("waves/cex-1.vcd"));
    }

    #[test]
    fn other_statuses_are_undetermined() {
        for status in ["undetermined", "unknown"] {
            let found = results(&request(), &PASSING.replace("proven", status)).unwrap();
            assert!(matches!(found[0].status, PropertyStatus::Undetermined));
            assert_eq!(found[0].trace, None);
        }
    }

    #[test]
    fn results_reject_malformed_or_inconsistent_reports() {
        for bad in [
            PASSING.replace("DONE", ""),
            PASSING.replace("DONE\n", ""),
            format!("{PASSING}\n"),
            PASSING.replace("DONE", "DONE\nDONE"),
            PASSING.replace("fifo.", "other."),
            PASSING.replace("<embedded>::", ""),
            PASSING.replace("exchange", "push_full"),
            PASSING.replace(
                "cover <embedded>::fifo.exchange",
                "assert <embedded>::fifo.exchange",
            ),
            PASSING.replace(
                "assert <embedded>::fifo.ordering",
                "cover <embedded>::fifo.ordering",
            ),
            PASSING.replace("assert ", "assume "),
            PASSING.replace("proven", "covered"),
            PASSING.replace("proven", "unreachable"),
            PASSING.replace("covered", "proven"),
            PASSING.replace("covered", "cex"),
            PASSING.replace("proven", "PROVEN"),
            PASSING.replace(" proven", " proven extra"),
            PASSING.replace(" proven", ""),
            format!("assert <embedded>::fifo.ordering cex\n{PASSING}"),
            format!("\n{PASSING}"),
        ] {
            assert!(results(&request(), &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parse_checks_step_code_and_reports() {
        let ok = Jasper::parse("{}".into(), request(), STEP.into(), 0, vec![PASSING.into()]);
        assert_eq!(ok.map(|o| o.len()), Ok(2));
        assert!(
            Jasper::parse(
                "{}".into(),
                request(),
                "cover".into(),
                0,
                vec![PASSING.into()]
            )
            .is_err()
        );
        assert!(
            Jasper::parse("{}".into(), request(), STEP.into(), 1, vec![PASSING.into()]).is_err()
        );
        assert!(Jasper::parse("{}".into(), request(), STEP.into(), 0, vec![]).is_err());
        assert!(
            Jasper::parse(
                "{}".into(),
                request(),
                STEP.into(),
                0,
                vec![PASSING.into(), PASSING.into()]
            )
            .is_err()
        );
        let mut other = request();
        other.top = "other".into();
        assert!(Jasper::parse("{}".into(), other, STEP.into(), 0, vec![PASSING.into()]).is_err());
        assert!(
            Jasper::parse(
                r#"{"x":1}"#.into(),
                request(),
                STEP.into(),
                0,
                vec![PASSING.into()]
            )
            .is_err()
        );
    }

    #[test]
    fn describes_a_flexnet_licensed_tool() {
        let info = Jasper::describe();
        assert_eq!(info.name, NAME);
        assert_eq!(info.licence_pools, vec![POOL.to_owned()]);
        let licensing = info.licensing.expect("a licensed tool");
        assert_eq!(licensing.no_licence, flexnet_no_licence());
        assert!(licensing.queue_args.is_empty());
        assert!(matches!(
            Jasper::probe("{}".into()),
            VersionFrom::Command(c) if c == ["jg", "-version"]
        ));
        assert!(Jasper::run("{}".into(), "x".into(), ".".into()).is_err());
    }
}
