// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! SymbiYosys as a formal prover: `sby`, driving Yosys and SMTBMC with Z3.
//!
//! One script declares two tasks, `prove` and `cover`. Each runs as its own
//! step, in parallel, selecting only that task, so each step has one work
//! directory, `work_<task>`. Results are read from the live JSONL events SBY
//! prints to standard output, and checked against the task's `status` file
//! and the exit code.

use std::path::{Component, Path};

use doris_plugin::{ExitCodes, Invocation, Outcome, check_identifier, join, options};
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
use exports::doris::plugin::tool::{self, Capability, Info, Judging, VersionFrom};

/// The optional cover bound in the tools.sby table.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    cover_depth: std::num::NonZeroU32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cover_depth: std::num::NonZeroU32::new(DEPTH).unwrap(),
        }
    }
}

impl Options {
    fn parse(json: &str) -> Result<Self, String> {
        // Serde also accepts positional arrays for a struct. Tool settings
        // must be a table so a depth can only be set by its name.
        if !json.trim_start().starts_with('{') {
            return Err("expected a table of SBY options".into());
        }
        options(json)
    }

    /// Keep the original script when both tasks use the default bound.
    fn depth_lines(&self) -> String {
        let cover = self.cover_depth.get();
        if cover == DEPTH {
            format!("depth {DEPTH}")
        } else {
            format!("prove: depth {DEPTH}\ncover: depth {cover}")
        }
    }
}

const PROGRAM: &str = "sby";

/// Where the host writes the plan's script, relative to each command.
const SCRIPT_DIR: &str = "../script";

/// The script's file name in `SCRIPT_DIR`.
const FILE: &str = "job.sby";

/// The work directory prefix: a task's directory is `work_<task>`.
const PREFIX: &str = "work";

/// Standard output of a step's command, where the live events are.
const LOG: &str = "stdout.log";

/// The proof base case and the default cover search depth.
const DEPTH: u32 = 6;

/// What SBY exits with for a single task, by the task's status.
const PASS: i32 = 0;
const FAIL: i32 = 2;
const UNKNOWN: i32 = 4;

/// The tasks of the script, each one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    Prove,
    Cover,
}

impl Task {
    const ALL: [Task; 2] = [Task::Prove, Task::Cover];

    fn from_step(step: &str) -> Result<Task, String> {
        Task::ALL
            .into_iter()
            .find(|t| t.name() == step)
            .ok_or_else(|| format!("sby has no step `{step}`"))
    }

    fn name(self) -> &'static str {
        match self {
            Task::Prove => "prove",
            Task::Cover => "cover",
        }
    }

    /// The property kind SBY reports in this task.
    fn kind(self) -> &'static str {
        match self {
            Task::Prove => "ASSERT",
            Task::Cover => "COVER",
        }
    }

    /// What establishes one of this task's properties.
    fn success(self) -> PropertyStatus {
        match self {
            Task::Prove => PropertyStatus::Proven,
            Task::Cover => PropertyStatus::Covered,
        }
    }

    fn properties(self, request: &FormalRequest) -> &[String] {
        match self {
            Task::Prove => &request.assertions,
            Task::Cover => &request.covers,
        }
    }

    fn workdir(self) -> String {
        format!("{PREFIX}_{}", self.name())
    }

    fn status_report(self) -> String {
        format!("{}/status", self.workdir())
    }
}

/// The file name of the staged design, after checking the source path can
/// be put on a line of the script's `[files]` as it is.
fn design_name(source: &str) -> Result<&str, String> {
    if source.is_empty() || source.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("design source `{source}` is not a plain path"));
    }
    Path::new(source)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| {
            n.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        })
        .ok_or_else(|| format!("design source `{source}` has no plain file name"))
}

/// The script. `[files]` names the source as each command sees it, which is
/// the same path relative to the script's own directory, since steps sit
/// beside it.
fn script(top: &str, source: &str, design: &str, opts: &Options) -> String {
    let depths = opts.depth_lines();
    let tasks = Task::ALL.map(Task::name).join("\n");
    let modes = Task::ALL
        .map(|t| format!("{0}: mode {0}", t.name()))
        .join("\n");
    format!(
        "[tasks]\n{tasks}\n\n\
         [options]\n{modes}\n{depths}\n\n\
         [engines]\nsmtbmc z3\n\n\
         [script]\nread -formal -sv {design}\nprep -top {top}\n\n\
         [files]\n{source}\n"
    )
}

fn step(job: &str, task: Task) -> ProverStep {
    ProverStep {
        name: task.name().into(),
        command: Invocation::new(PROGRAM)
            .args(["--prefix", PREFIX, "--live", "jsonl"])
            .arg(job)
            .arg(task.name())
            .tool()
            .program("yosys", &["-V"])
            .program("z3", &["--version"])
            .needs(["yosys", "yosys-smtbmc", "z3"]),
        complete_on: ExitCodes::Only(vec![PASS, FAIL, UNKNOWN]),
        trace_dir: format!("{}/engine_0", task.workdir()),
        reports: vec![LOG.into(), task.status_report()],
    }
}

/// One live JSONL event. SBY adds fields over time; only these are read.
#[derive(Deserialize)]
struct Event {
    task_name: String,
    mode: String,
    kind: String,
    name: String,
    status: String,
    engine: String,
    depth: Option<u64>,
    trace: Option<String>,
}

/// A trace path that stays in the command's directory.
fn contained(trace: &str) -> bool {
    !trace.is_empty()
        && Path::new(trace)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// The results the live events of `task` establish.
fn events(task: Task, top: &str, log: &str) -> Result<Vec<Observation>, String> {
    let tag = format!("[{}", task.workdir());
    let mut found: Vec<Observation> = Vec::new();
    for (i, line) in log.lines().enumerate() {
        let at = i + 1;
        let Some((prefix, json)) = line.split_once("] jsonl: ") else {
            continue;
        };
        if !prefix.starts_with("SBY ") {
            continue;
        }
        let event: Event = serde_json::from_str(json)
            .map_err(|e| format!("{LOG}:{at}: malformed SBY event: {e}"))?;
        if !prefix.ends_with(&tag) || event.task_name != task.name() || event.mode != task.name() {
            return Err(format!(
                "{LOG}:{at}: event of SBY task `{}` in step `{}`",
                event.task_name,
                task.name()
            ));
        }
        if event.kind != task.kind() {
            return Err(format!(
                "{LOG}:{at}: {} property in SBY task `{}`",
                event.kind,
                task.name()
            ));
        }
        let name = event
            .name
            .strip_prefix(top)
            .and_then(|s| s.strip_prefix('.'))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{LOG}:{at}: property `{}` is not in `{top}`", event.name))?;
        // Live messages include intermediate bounds and several trace
        // formats. Only a final prove-task PASS establishes an assertion.
        let vcd = event.trace.filter(|t| t.ends_with(".vcd"));
        let result = match (task, event.status.as_str()) {
            (Task::Prove, "PASS") if event.engine == "task_status" => {
                Some((PropertyStatus::Proven, None))
            }
            // Induction can fail from an unreachable state. SMTBMC also
            // emits that trace when a base-case counterexample wins the
            // race. Only the base case has a concrete depth.
            (Task::Prove, "FAIL")
                if event.depth.is_some()
                    && vcd.as_deref().is_some_and(|t| !t.ends_with("_induct.vcd")) =>
            {
                Some((PropertyStatus::Failed, vcd))
            }
            (Task::Cover, "PASS") if vcd.is_some() => Some((PropertyStatus::Covered, vcd)),
            (_, "UNKNOWN") | (Task::Prove, "FAIL") | (Task::Cover, "PASS" | "FAIL") => None,
            (_, status) => {
                return Err(format!(
                    "{LOG}:{at}: unrecognised SBY result {status} for {name}"
                ));
            }
        };
        let Some((status, trace)) = result else {
            continue;
        };
        if let Some(t) = &trace {
            if !contained(t) {
                return Err(format!(
                    "{LOG}:{at}: trace `{t}` for {name} is outside the step"
                ));
            }
        }
        if found.iter().any(|o| o.name == name) {
            return Err(format!("{LOG}:{at}: duplicate result for {name}"));
        }
        found.push(Observation {
            name: name.into(),
            status,
            trace,
        });
    }
    Ok(found)
}

/// Check the task's status file agrees with the exit code and the events.
fn completion(
    task: Task,
    code: i32,
    status: &str,
    request: &FormalRequest,
    found: &[Observation],
) -> Result<(), String> {
    // SBY writes the status, return code and elapsed time on one line.
    let fields = status.split_whitespace().collect::<Vec<_>>();
    let [word, recorded, elapsed] = fields.as_slice() else {
        return Err(format!("malformed {}", task.status_report()));
    };
    if recorded.parse::<i32>() != Ok(code)
        || !elapsed
            .parse::<f64>()
            .is_ok_and(|v| v.is_finite() && v >= 0.0)
    {
        return Err(format!("invalid completion in {}", task.status_report()));
    }
    let word = *word;
    let expected = match word {
        "PASS" => PASS,
        "FAIL" => FAIL,
        "UNKNOWN" => UNKNOWN,
        other => return Err(format!("SBY task {} ended {other}", task.name())),
    };
    if code != expected {
        return Err(format!(
            "SBY task {} ended {word} but exited {code}",
            task.name()
        ));
    }
    let failed = found.iter().any(|o| o.status == PropertyStatus::Failed);
    let unsettled = task.properties(request).iter().any(|p| {
        !found
            .iter()
            .any(|o| o.name == *p && o.status == task.success())
    });
    let consistent = if word == "PASS" {
        !failed
    } else {
        failed || unsettled
    };
    if consistent {
        Ok(())
    } else {
        Err(format!(
            "SBY task {} ended {word}, inconsistent with its results",
            task.name()
        ))
    }
}

struct Sby;

impl tool::Guest for Sby {
    fn describe() -> Info {
        Info {
            name: "sby".into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        Options::parse(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec![PROGRAM.into(), "--version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("sby has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("sby has no judge `{call}`"))
    }
}

impl formal_prover::Guest for Sby {
    fn plan(opts: String, request: FormalRequest) -> Result<FormalPlan, String> {
        let opts = Options::parse(&opts)?;
        check_identifier("top", &request.top)?;
        let design = design_name(&request.source)?;
        let job = join(SCRIPT_DIR, FILE);
        Ok(FormalPlan {
            file: FILE.into(),
            script: script(&request.top, &request.source, design, &opts),
            steps: Task::ALL.iter().map(|&t| step(&job, t)).collect(),
        })
    }

    fn parse(
        opts: String,
        request: FormalRequest,
        step: String,
        code: i32,
        reports: Vec<String>,
    ) -> Result<Vec<Observation>, String> {
        Options::parse(&opts)?;
        let task = Task::from_step(&step)?;
        check_identifier("top", &request.top)?;
        let [log, status] = reports.as_slice() else {
            return Err(format!(
                "sby step `{step}` expects {LOG} and {}, got {} reports",
                task.status_report(),
                reports.len()
            ));
        };
        let found = events(task, &request.top, log)?;
        completion(task, code, status, &request, &found)?;
        Ok(found)
    }
}

export!(Sby);

#[cfg(test)]
mod tests {
    use super::*;
    use doris_plugin::{Arg, ToolUse};
    use formal_prover::Guest as _;

    const PROVE: &str = r#"SBY 12:00 [work_prove] jsonl: {"task_name":"prove","mode":"prove","kind":"ASSERT","name":"fifo.ordering","status":"PASS","engine":"task_status"}"#;
    const COVER: &str = r#"SBY 12:00 [work_cover] jsonl: {"task_name":"cover","mode":"cover","kind":"COVER","name":"fifo.exchange","status":"PASS","engine":"engine_0","trace":"work_cover/engine_0/trace0.vcd"}"#;
    const INDUCTION: &str = r#"SBY 12:00 [work_prove] jsonl: {"task_name":"prove","mode":"prove","kind":"ASSERT","name":"fifo.ordering","status":"FAIL","engine":"engine_0","trace":"work_prove/engine_0/trace_induct.vcd"}"#;
    const BASE: &str = r#"SBY 12:00 [work_prove] jsonl: {"task_name":"prove","mode":"prove","kind":"ASSERT","name":"fifo.ordering","status":"FAIL","engine":"engine_0","trace":"work_prove/engine_0/trace.vcd","depth":1}"#;

    fn request() -> FormalRequest {
        FormalRequest {
            source: "../script/design.sv".into(),
            top: "fifo".into(),
            clock: "clk".into(),
            assertions: vec!["ordering".into()],
            covers: vec!["exchange".into()],
        }
    }

    fn parse(step: &str, code: i32, log: &str, status: &str) -> Result<Vec<Observation>, String> {
        Sby::parse(
            "{}".into(),
            request(),
            step.into(),
            code,
            vec![log.into(), status.into()],
        )
    }

    #[test]
    fn plan_runs_each_task_in_its_own_step() {
        let plan = Sby::plan("{}".into(), request()).unwrap();
        assert_eq!(plan.file, "job.sby");
        for line in [
            "prove: mode prove",
            "cover: mode cover",
            "read -formal -sv design.sv",
            "prep -top fifo",
            "../script/design.sv",
        ] {
            assert!(plan.script.lines().any(|l| l == line), "missing `{line}`");
        }
        let names: Vec<_> = plan.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["prove", "cover"]);
        for step in &plan.steps {
            let args: Vec<&str> = step
                .command
                .args
                .iter()
                .map(|a| match a {
                    Arg::Lit(s) => s.as_str(),
                    _ => panic!("non-literal argument"),
                })
                .collect();
            assert_eq!(
                args,
                [
                    "--prefix",
                    "work",
                    "--live",
                    "jsonl",
                    "../script/job.sby",
                    step.name.as_str()
                ]
            );
            assert_eq!(
                step.reports,
                [
                    "stdout.log".to_owned(),
                    format!("work_{}/status", step.name)
                ]
            );
            assert!(matches!(&step.complete_on, ExitCodes::Only(codes) if codes == &[0, 2, 4]));
            assert!(matches!(
                step.command.tools.as_slice(),
                [ToolUse::Tool, ToolUse::Program(y), ToolUse::Program(z)]
                    if y.name == "yosys" && z.name == "z3"
            ));
        }
    }

    #[test]
    fn cover_depth_changes_only_the_cover_search() {
        let baseline = Sby::plan("{}".into(), request()).unwrap().script;
        assert!(baseline.contains("\ndepth 6\n\n[engines]"));
        for depth in [1, 6, 7, 12, u32::MAX] {
            let opts = format!(r#"{{"cover_depth":{depth}}}"#);
            <Sby as tool::Guest>::check_options(opts.clone()).unwrap();
            let plan = Sby::plan(opts, request()).unwrap();
            let expected = if depth == 6 {
                baseline.clone()
            } else {
                baseline.replace(
                    "\ndepth 6\n",
                    &format!("\nprove: depth 6\ncover: depth {depth}\n"),
                )
            };
            assert_eq!(plan.script, expected);
        }
    }

    #[test]
    fn cover_depth_rejects_invalid_values() {
        let reject = |opts: &str| {
            assert!(
                <Sby as tool::Guest>::check_options(opts.into()).is_err(),
                "{opts}"
            );
            assert!(Sby::plan(opts.into(), request()).is_err(), "{opts}");
            // A valid report would pass if parse skipped option validation.
            assert!(
                Sby::parse(
                    opts.into(),
                    request(),
                    "cover".into(),
                    0,
                    vec![COVER.into(), "PASS 0 1".into()],
                )
                .is_err(),
                "{opts}"
            );
        };
        for opts in ["[]", "[7]", "null", "7"] {
            reject(opts);
        }
        for value in [
            "0",
            "-1",
            "null",
            "false",
            "1.5",
            "6.0",
            r#""7""#,
            "4294967296",
            "[]",
            "{}",
        ] {
            let opts = format!(r#"{{"cover_depth":{value}}}"#);
            reject(&opts);
        }
        for opts in [
            r#"{"prove_depth":7}"#,
            r#"{"cover_depth":7,"extra":1}"#,
            r#"{"cover_depth":1,"cover_depth":7}"#,
        ] {
            reject(opts);
        }
    }

    #[test]
    fn plan_rejects_unsafe_inputs_and_options() {
        for (top, source) in [
            ("fi fo", "../script/design.sv"),
            ("1fifo", "../script/design.sv"),
            ("", "../script/design.sv"),
            ("fifo", "../script/de sign.sv"),
            ("fifo", "../script/design.sv\n[script]"),
            ("fifo", ".."),
            ("fifo", ""),
        ] {
            let mut r = request();
            r.top = top.into();
            r.source = source.into();
            assert!(Sby::plan("{}".into(), r).is_err(), "{top:?} {source:?}");
        }
        assert!(Sby::plan(r#"{"depth":6}"#.into(), request()).is_err());
        assert!(<Sby as tool::Guest>::check_options("{}".into()).is_ok());
        assert!(<Sby as tool::Guest>::check_options(r#"{"prove":{}}"#.into()).is_err());
    }

    #[test]
    fn induction_failure_is_not_a_reachable_counterexample() {
        assert!(
            parse("prove", 4, INDUCTION, "UNKNOWN 4 1")
                .unwrap()
                .is_empty()
        );
        for log in [
            format!("{BASE}\n{INDUCTION}"),
            format!("{INDUCTION}\n{BASE}"),
        ] {
            let found = parse("prove", 2, &log, "FAIL 2 1").unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].status, PropertyStatus::Failed);
            assert_eq!(
                found[0].trace.as_deref(),
                Some("work_prove/engine_0/trace.vcd")
            );
        }
    }

    #[test]
    fn only_final_proof_and_reached_cover_count() {
        let proven = parse("prove", 0, PROVE, "PASS 0 1").unwrap();
        assert_eq!(proven.len(), 1);
        assert_eq!(proven[0].name, "ordering");
        assert_eq!(proven[0].status, PropertyStatus::Proven);
        assert!(proven[0].trace.is_none());

        let covered = parse("cover", 0, COVER, "PASS 0 1").unwrap();
        assert_eq!(covered.len(), 1);
        assert_eq!(covered[0].status, PropertyStatus::Covered);
        assert_eq!(
            covered[0].trace.as_deref(),
            Some("work_cover/engine_0/trace0.vcd")
        );

        let lines = format!("SBY 12:00 [work_prove] engine_0: starting\n{PROVE}");
        assert_eq!(parse("prove", 0, &lines, "PASS 0 1").unwrap().len(), 1);

        assert!(
            parse("prove", 4, &PROVE.replace("PASS", "UNKNOWN"), "UNKNOWN 4 1")
                .unwrap()
                .is_empty()
        );
        assert!(
            parse("cover", 2, &COVER.replace(".vcd", ".yw"), "FAIL 2 1")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rejects_wrong_task_kind_top_and_malformed_events() {
        for bad in [
            PROVE.replace("task_status", "engine_0"),
            PROVE.replace("work_prove", "work_bmc"),
            PROVE.replace(r#""task_name":"prove""#, r#""task_name":"cover""#),
            PROVE.replace(r#""mode":"prove""#, r#""mode":"cover""#),
            PROVE.replace("ASSERT", "COVER"),
            PROVE.replace("fifo.", "other."),
            PROVE.replace("fifo.ordering", "fifo"),
            PROVE.replace("PASS", "DONE"),
            PROVE.replace('}', ""),
            format!("{PROVE}\n{PROVE}"),
            COVER.to_owned(),
        ] {
            assert!(parse("prove", 0, &bad, "PASS 0 1").is_err(), "{bad}");
        }
        for bad in [
            COVER.replace("work_cover/engine_0/", "../"),
            COVER.replace("work_cover/engine_0/", "/tmp/"),
            COVER.replace("COVER", "ASSERT"),
            PROVE.to_owned(),
        ] {
            assert!(parse("cover", 0, &bad, "PASS 0 1").is_err(), "{bad}");
        }
    }

    #[test]
    fn status_must_agree_with_exit_code_and_results() {
        assert!(parse("prove", 2, PROVE, "PASS 0 1").is_err());
        assert!(parse("prove", 2, PROVE, "FAIL 2 1").is_err());
        assert!(parse("prove", 0, BASE, "PASS 0 1").is_err());
        assert!(parse("prove", 16, "", "ERROR 16 1").is_err());
        assert!(parse("prove", 0, "", "").is_err());
        for bad in ["PASS", "PASS 2 1", "PASS 0 1\nFAIL 2 0", "PASS 0 NaN"] {
            assert!(parse("prove", 0, PROVE, bad).is_err());
        }
        assert!(parse("cover", 2, COVER, "FAIL 2 1").is_err());
        assert!(parse("bmc", 0, PROVE, "PASS 0 1").is_err());
        assert!(
            Sby::parse(
                "{}".into(),
                request(),
                "prove".into(),
                0,
                vec![PROVE.into()]
            )
            .is_err()
        );
        let mut wrong_top = request();
        wrong_top.top = "fifo.sub".into();
        assert!(
            Sby::parse(
                "{}".into(),
                wrong_top,
                "prove".into(),
                0,
                vec![PROVE.into(), "PASS 0 1".into()]
            )
            .is_err()
        );
    }
}
