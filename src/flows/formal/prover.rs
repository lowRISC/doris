// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Tool-independent scheduling, property reconciliation and verdicts.
use super::{Property, identifier};
use crate::{
    step::{Action, Outcome, Precheck, Step},
    tools::{FormalPlan, FormalProver, FormalRequest, Observation, PropertyStatus},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

struct Pending {
    name: String,
    dir: PathBuf,
    reports: Vec<String>,
    trace_dir: String,
    code: Arc<OnceLock<i32>>,
}

fn relative(name: &str) -> bool {
    !name.is_empty()
        && Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

pub(super) fn steps(
    provider: Arc<dyn FormalProver>,
    request: FormalRequest,
    plan: FormalPlan,
    work: &Path,
    source: &Path,
    timeout: Duration,
    expected: Vec<Property>,
) -> Result<Vec<Step>> {
    ensure!(!plan.steps.is_empty(), "empty prover plan");
    let file = plan.file;
    ensure!(
        relative(&file) && Path::new(&file).parent() == Some(Path::new("")) && file != "design.sv",
        "invalid script name"
    );
    let dir = work.join("script");
    let path = dir.join(&file);
    let source = source.to_owned();
    let input = source.clone();
    let script = plan.script;
    let text = script.clone();
    let mut setup = Step::with_action(
        "script",
        dir.clone(),
        Action::InProcess(Box::new(move |dir| {
            fs::copy(&input, dir.join("design.sv"))?;
            fs::write(dir.join(&file), &text)?;
            Ok(())
        })),
    )
    .param("script", script)
    .input("source", &source)
    .precheck(Precheck::File(source))
    .output("design", dir.join("design.sv"))
    .output("script", path);
    setup.volatile = true;

    let mut steps = vec![setup];
    let mut pending = Vec::new();
    let mut names = BTreeSet::from(["script".to_owned(), "results".to_owned()]);
    for task in plan.steps {
        let name = task.name;
        ensure!(
            identifier(&name) && names.insert(name.clone()),
            "invalid or repeated prover step {name}"
        );
        ensure!(
            task.command.tool_name() == Some(provider.name()),
            "invalid prover command {name}"
        );
        ensure!(
            relative(&task.trace_dir)
                && !task.reports.is_empty()
                && task.reports.iter().all(|p| relative(p)),
            "invalid prover outputs"
        );
        let dir = work.join(&name);
        let mut step = Step::exec(&name, dir.clone(), task.command)
            .reads(&steps[0].artefact("design"))
            .reads(&steps[0].artefact("script"))
            .output("witnesses", dir.join(&task.trace_dir));
        for (i, report) in task.reports.iter().enumerate() {
            step = step.output(&format!("report{i}"), dir.join(report));
        }
        step.volatile = true;
        step.timeout = Some(timeout);
        step.complete_on = task.complete_on;
        // A completed command can report a counterexample. Let all siblings
        // finish and leave the property verdict to the unlicensed join.
        let code = Arc::new(OnceLock::new());
        let completed = code.clone();
        step.judge = Some(Arc::new(move |j| {
            if completed.set(j.code).is_err() {
                return Outcome::StepError("repeated prover completion".into());
            }
            Outcome::Passed
        }));
        pending.push(Pending {
            name,
            dir,
            reports: task.reports,
            trace_dir: task.trace_dir,
            code,
        });
        steps.push(step);
    }
    let dir = work.join("results");
    let mut results = Step::with_action(
        "results",
        dir.clone(),
        Action::InProcess(Box::new(|dir| {
            fs::create_dir(dir.join("traces"))?;
            Ok(())
        })),
    )
    .output("traces", dir.join("traces"))
    .parsed(
        "properties",
        dir.join("properties.json"),
        Arc::new(move |dir| {
            let mut rows = expected.clone();
            for task in &pending {
                let reports = task
                    .reports
                    .iter()
                    .map(|p| fs::read_to_string(regular(&task.dir, p)?).map_err(Into::into))
                    .collect::<Result<Vec<_>>>()?;
                let code = *task.code.get().context("missing prover completion")?;
                let observations = provider.parse(&request, &task.name, code, &reports)?;
                for obs in observations {
                    merge(&mut rows, obs, task, dir)?;
                }
            }
            Ok(serde_json::to_value(rows)?)
        }),
    );
    for cmd in &steps[1..] {
        for output in &cmd.outputs {
            results = results.reads(&cmd.artefact(&output.name));
        }
    }
    results.volatile = true;
    results.judge = Some(Arc::new(|j| {
        let Some(rows) = j
            .parsed
            .and_then(|v| serde_json::from_value::<Vec<Property>>(v.clone()).ok())
        else {
            return Outcome::StepError("missing property results".into());
        };
        judge(&rows)
    }));
    steps.push(results);
    Ok(steps)
}

fn regular(dir: &Path, name: &str) -> Result<PathBuf> {
    ensure!(relative(name), "invalid evidence path {name}");
    let path = dir.join(name);
    ensure!(
        path.canonicalize()?.starts_with(dir.canonicalize()?) && path.symlink_metadata()?.is_file(),
        "invalid evidence file {name}"
    );
    Ok(path)
}

fn merge(rows: &mut [Property], obs: Observation, task: &Pending, dir: &Path) -> Result<()> {
    let row = rows
        .iter_mut()
        .find(|p| p.name == obs.name)
        .with_context(|| format!("unexpected property {}", obs.name))?;
    ensure!(
        row.outcome == "unchecked",
        "duplicate result for {}",
        obs.name
    );
    row.outcome = match (row.kind.as_str(), obs.status) {
        ("assert", PropertyStatus::Proven) => "proven",
        ("assert", PropertyStatus::Failed) => "failed",
        ("cover", PropertyStatus::Covered) => "covered",
        ("cover", PropertyStatus::Unreachable) => "unreachable",
        (_, PropertyStatus::Undetermined) => "undetermined",
        _ => bail!("wrong result kind for {}", obs.name),
    }
    .into();
    ensure!(
        row.outcome != "failed" || obs.trace.is_some(),
        "missing counterexample for {}",
        row.name
    );
    if let Some(trace) = obs.trace {
        ensure!(
            Path::new(&trace).starts_with(&task.trace_dir),
            "trace outside declared output"
        );
        let path = regular(&task.dir, &trace)?;
        let saved = format!("traces/{}.vcd", row.name);
        ensure!(
            fs::copy(path, dir.join(&saved))? > 0,
            "empty trace for {}",
            row.name
        );
        row.trace = Some(saved);
    }
    Ok(())
}

fn judge(rows: &[Property]) -> Outcome {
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
    Outcome::Passed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_consistent_inventory_can_pass() {
        let pending = Pending {
            name: "proof".into(),
            dir: PathBuf::new(),
            reports: vec![],
            trace_dir: "waves".into(),
            code: Arc::new(OnceLock::new()),
        };
        let mut rows = [("assert", "a"), ("cover", "c")].map(|(kind, name)| Property {
            name: name.into(),
            kind: kind.into(),
            outcome: "unchecked".into(),
            trace: None,
        });
        let observe = |rows: &mut [Property], name: &str, status| {
            merge(
                rows,
                Observation {
                    name: name.into(),
                    status,
                    trace: None,
                },
                &pending,
                Path::new(""),
            )
        };
        use PropertyStatus::{Covered, Failed, Proven};
        assert!(observe(&mut rows.clone(), "missing", Proven).is_err());
        assert!(observe(&mut rows.clone(), "a", Covered).is_err());
        assert!(observe(&mut rows.clone(), "a", Failed).is_err());
        observe(&mut rows, "a", Proven).unwrap();
        assert!(matches!(judge(&rows), Outcome::Failed(_)));
        assert!(observe(&mut rows, "a", Proven).is_err());
        observe(&mut rows, "c", Covered).unwrap();
        assert!(matches!(judge(&rows), Outcome::Passed));
    }

    #[test]
    fn evidence_must_be_relative_to_the_command() {
        for name in ["", "/file", "../design.sv", "work/../../log"] {
            assert!(!relative(name));
        }
        assert!(relative("work/engine/trace.vcd"));
    }
}
