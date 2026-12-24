// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Native pilot drivers. Inputs are staged with fixed names. Only checked
//! identifiers are substituted in the scripts.
use super::Property;
use crate::step::{Invocation, Outcome};
use crate::tools::{Tool, ToolEnv, ToolVersion, program, version_of};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{fs, path::Path};

struct Jasper;
impl Tool for Jasper {
    fn name(&self) -> &str {
        "jaspergold"
    }
    fn probe(&self, env: &ToolEnv) -> Result<ToolVersion> {
        version_of(env, "jg", &["-version"])
    }
}

pub fn driver(
    name: &str,
    top: &str,
    clock: &str,
    jasper_reset: Option<&str>,
) -> Result<(&'static str, String, Invocation)> {
    match name {
        "sby" => Ok((
            "job.sby",
            format!(
                "[tasks]\nprove\ncover\n[options]\nprove: mode prove\ncover: mode cover\ndepth 6\n[engines]\nsmtbmc z3\n[script]\nread -formal -sv design.sv\nprep -top {top}\n[files]\n../setup/design.sv\n"
            ),
            Invocation::new("sby")
                .args(["--prefix", "work", "--live", "jsonl", "../setup/job.sby"])
                .tool(program("sby", &["--version"]))
                .tool(program("yosys", &["-V"]))
                .tool(program("z3", &["--version"]))
                .needs(["yosys", "yosys-smtbmc", "z3"]),
        )),
        "jaspergold" => Ok((
            "job.tcl",
            include_str!("job.tcl")
                .replace("@TOP@", top)
                .replace("@CLOCK@", clock)
                .replace("@RESET@", jasper_reset.unwrap_or("-none")),
            Invocation::new("jg")
                .args(["-batch", "-tcl", "../setup/job.tcl", "-proj", "project"])
                .tool(Jasper)
                .resource("jaspergold", 1),
        )),
        _ => bail!("unsupported prover {name}"),
    }
}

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

fn update(
    rows: &mut [Property],
    kind: &str,
    name: &str,
    result: &str,
    trace: Option<String>,
) -> Result<()> {
    let row = rows
        .iter_mut()
        .find(|p| p.name == name && p.kind == kind)
        .with_context(|| format!("unexpected {kind} {name}"))?;
    ensure!(row.outcome == "unchecked", "duplicate result for {name}");
    row.outcome = result.into();
    row.trace = trace;
    Ok(())
}

fn sby(rows: &mut [Property], top: &str, text: &str) -> Result<()> {
    for line in text.lines() {
        let Some((prefix, json)) = line.split_once("] jsonl: ") else {
            continue;
        };
        if !prefix.starts_with("SBY ") {
            continue;
        }
        let event: Event = serde_json::from_str(json)?;
        let full = event
            .name
            .strip_prefix(top)
            .and_then(|s| s.strip_prefix('.'))
            .context("property from the wrong top")?;
        ensure!(
            event.task_name == event.mode && prefix.ends_with(&format!("[work_{}", event.mode)),
            "unexpected SBY task"
        );
        // Live messages include intermediate bounds and several trace formats.
        // Only a final prove-task PASS establishes an assertion.
        let vcd = event.trace.filter(|t| t.ends_with(".vcd"));
        match (
            event.mode.as_str(),
            event.kind.as_str(),
            event.status.as_str(),
        ) {
            ("prove", "ASSERT", "PASS") if event.engine == "task_status" => {
                update(rows, "assert", full, "proven", None)?
            }
            // Induction can fail from an unreachable state. SMTBMC also
            // emits that trace when a base-case counterexample wins the race.
            // Only the base case has a concrete depth.
            ("prove", "ASSERT", "FAIL")
                if event.depth.is_some()
                    && vcd.as_deref().is_some_and(|t| !t.ends_with("_induct.vcd")) =>
            {
                update(rows, "assert", full, "failed", vcd)?
            }
            ("cover", "COVER", "PASS") if vcd.is_some() => {
                update(rows, "cover", full, "covered", vcd)?
            }
            (_, _, "UNKNOWN")
            | ("cover", "COVER", "PASS" | "FAIL")
            | ("prove", "ASSERT", "FAIL") => continue,
            _ => bail!("unrecognised SBY result for {full}"),
        }
    }
    Ok(())
}

fn jasper(rows: &mut [Property], top: &str, text: &str) -> Result<()> {
    let mut lines = text.lines();
    ensure!(
        lines.next_back() == Some("DONE"),
        "incomplete JasperGold report"
    );
    for (i, line) in lines.enumerate() {
        let words: Vec<_> = line.split_whitespace().collect();
        let [kind, path, status] = words.as_slice() else {
            bail!("invalid JasperGold result")
        };
        let name = path
            .strip_prefix(&format!("<embedded>::{top}."))
            .context("unexpected property path")?;
        let result = match (*kind, *status) {
            ("assert", "proven") => "proven",
            ("assert", "cex") => "failed",
            ("cover", "covered") => "covered",
            ("cover", "unreachable") => "unreachable",
            _ => "undetermined",
        };
        let trace = (result == "failed").then(|| format!("cex-{i}.vcd"));
        update(rows, kind, name, result, trace)?;
    }
    Ok(())
}

pub fn parse(backend: &str, top: &str, dir: &Path, expected: &[Property]) -> Result<Vec<Property>> {
    let mut rows = expected.to_vec();
    if backend == "sby" {
        sby(&mut rows, top, &fs::read_to_string(dir.join("stdout.log"))?)?;
        for name in ["work_prove", "work_cover"] {
            let status = fs::read_to_string(dir.join(name).join("status"))?;
            if !status.starts_with("PASS ") {
                ensure!(
                    status.starts_with("FAIL ") || status.starts_with("UNKNOWN "),
                    "SBY task error: {name}"
                );
                ensure!(
                    rows.iter()
                        .any(|r| r.outcome == "failed" || r.outcome == "unchecked"),
                    "inconsistent SBY completion"
                );
            }
        }
    } else {
        jasper(
            &mut rows,
            top,
            &fs::read_to_string(dir.join("results.txt"))?,
        )?;
    }
    fs::create_dir_all(dir.join("traces"))?;
    for row in &mut rows {
        if let Some(trace) = &row.trace {
            ensure!(
                Path::new(trace)
                    .components()
                    .all(|p| matches!(p, std::path::Component::Normal(_)))
                    && dir.join(trace).is_file()
                    && dir.join(trace).metadata()?.len() > 0,
                "missing trace for {}",
                row.name
            );
            let saved = format!("traces/{}.vcd", row.name);
            fs::copy(dir.join(trace), dir.join(&saved))?;
            row.trace = Some(saved);
        }
    }
    Ok(rows)
}

pub fn judge(rows: &[Property], code: i32) -> Outcome {
    if rows.is_empty() {
        return Outcome::StepError("empty property inventory".into());
    }
    if let Some(f) = rows.iter().find(|p| p.outcome == "failed") {
        return Outcome::Failed(format!("counterexample for {}", f.name));
    }
    if let Some(p) = rows.iter().find(|p| {
        !matches!(
            (p.kind.as_str(), p.outcome.as_str()),
            ("assert", "proven") | ("cover", "covered")
        )
    }) {
        return Outcome::Failed(format!("{} is {}", p.name, p.outcome));
    }
    if code != 0 {
        return Outcome::StepError(format!("prover exited {code}"));
    }
    Outcome::Passed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory() -> Vec<Property> {
        [("assert", "ordering"), ("cover", "exchange")]
            .into_iter()
            .map(|(kind, name)| Property {
                kind: kind.into(),
                name: name.into(),
                outcome: "unchecked".into(),
                trace: None,
            })
            .collect()
    }

    #[test]
    fn jasper_reset_is_optional() {
        for (reset, command) in [(None, "reset -none"), (Some("rst"), "reset rst")] {
            let (_, script, _) = driver("jaspergold", "fifo", "clk", reset).unwrap();
            assert!(script.lines().any(|line| line == command));
        }
    }

    #[test]
    fn require_complete_unambiguous_results() {
        let text = "assert <embedded>::fifo.ordering proven\ncover <embedded>::fifo.exchange covered\nDONE\n";
        let mut rows = inventory();
        jasper(&mut rows, "fifo", text).unwrap();
        assert!(matches!(judge(&rows, 0), Outcome::Passed));
        assert!(matches!(judge(&rows, 1), Outcome::StepError(_)));
        for bad in [
            text.replace("DONE", ""),
            text.replace("exchange", "push_full"),
            text.replace("fifo.", "other."),
            format!("assert <embedded>::fifo.ordering proven\n{text}"),
        ] {
            assert!(jasper(&mut inventory(), "fifo", &bad).is_err());
        }
        for bad in [
            text.replace("proven", "cex"),
            text.replace("covered", "unreachable"),
            text.replace("proven", "undetermined"),
            "DONE".to_owned(),
        ] {
            let mut rows = inventory();
            jasper(&mut rows, "fifo", &bad).unwrap();
            assert!(matches!(judge(&rows, 0), Outcome::Failed(_)));
        }
    }

    #[test]
    fn induction_failure_is_not_a_reachable_counterexample() {
        let induction = r#"SBY 12:00 [work_prove] jsonl: {"task_name":"prove","mode":"prove","kind":"ASSERT","name":"fifo.ordering","status":"FAIL","engine":"engine_0","trace":"trace_induct.vcd"}"#;
        let base = r#"SBY 12:00 [work_prove] jsonl: {"task_name":"prove","mode":"prove","kind":"ASSERT","name":"fifo.ordering","status":"FAIL","engine":"engine_0","trace":"trace.vcd","depth":1}"#;
        let mut rows = inventory();
        sby(&mut rows, "fifo", induction).unwrap();
        assert_eq!(rows[0].outcome, "unchecked");
        for text in [
            format!("{base}\n{induction}"),
            format!("{induction}\n{base}"),
        ] {
            let mut rows = inventory();
            sby(&mut rows, "fifo", &text).unwrap();
            assert_eq!(rows[0].outcome, "failed");
            assert_eq!(rows[0].trace.as_deref(), Some("trace.vcd"));
        }
    }

    #[test]
    fn only_final_proof_and_reached_cover_count() {
        let text = r#"SBY 12:00 [work_prove] jsonl: {"task_name":"prove","mode":"prove","kind":"ASSERT","name":"fifo.ordering","status":"PASS","engine":"task_status"}
SBY 12:00 [work_cover] jsonl: {"task_name":"cover","mode":"cover","kind":"COVER","name":"fifo.exchange","status":"PASS","engine":"engine_0","trace":"w.vcd"}"#;
        let mut rows = inventory();
        sby(&mut rows, "fifo", text).unwrap();
        assert!(matches!(judge(&rows, 0), Outcome::Passed));
        for bad in [
            text.replace("task_status", "engine_0"),
            text.replace("work_prove", "work_bmc"),
            text.replace("exchange", "push_full"),
            format!("{text}\n{text}"),
        ] {
            assert!(sby(&mut inventory(), "fifo", &bad).is_err());
        }
        for bad in [
            text.replace("w.vcd", "w.yw"),
            text.replace("PASS", "UNKNOWN"),
        ] {
            let mut rows = inventory();
            sby(&mut rows, "fifo", &bad).unwrap();
            assert!(matches!(judge(&rows, 0), Outcome::Failed(_)));
        }
    }
}
