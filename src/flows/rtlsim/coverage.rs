// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Collect observations from the selected cases of a single snapshot.
//! No project thresholds or requirement decisions are made here.
use super::*;
use crate::step::{Action, Artefact};
use crate::tools::{Coverage, CoverageReporter, CoverageScope};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Counts {
    pub covered: u64,
    pub total: u64,
}

#[derive(Deserialize)]
struct Counters {
    cases: Vec<BTreeMap<String, Counts>>,
    merged: BTreeMap<String, Counts>,
}

pub(super) const STEP: &str = "coverage";
const SUMMARY: &str = "summary.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Summary {
    pub cases: Vec<Observation>,
    pub merged: Option<Metrics>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    pub case: Case,
    pub metrics: Metrics,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Metrics {
    pub functional: Vec<CoverageScope>,
    pub code: BTreeMap<String, Counts>,
}

pub(super) struct Input {
    pub case: Case,
    pub database: Artefact,
    pub summary: Option<Artefact>,
}

fn validate(scopes: &[CoverageScope], requested: &[String]) -> Result<()> {
    let mut names = BTreeSet::new();
    ensure!(!scopes.is_empty(), "no functional coverage bins reported");
    for s in scopes {
        ensure!(
            !s.name.is_empty()
                && names.insert(&s.name)
                && s.total > 0
                && s.covered <= s.total
                && (0.0..=100.0).contains(&s.average),
            "invalid coverage for scope {}",
            s.name
        );
    }
    for name in requested {
        ensure!(
            names.contains(name),
            "missing requested coverage scope {name}"
        );
    }
    Ok(())
}

pub(super) fn collect(
    work: &Path,
    inputs: Vec<Input>,
    request: &Coverage,
    reporter: Arc<dyn CoverageReporter>,
    merge: Option<&Step>,
    unsupported: Option<Artefact>,
) -> Step {
    let dir = work.join(STEP);
    let request = request.clone();
    let mut reads = Vec::new();
    for input in &inputs {
        reads.push(input.database.clone());
        reads.extend(input.summary.clone());
    }
    reads.extend(unsupported.clone());
    let merged_files = merge.map(|step| (step.artefact("summary"), step.artefact("code")));
    if let Some((summary, code)) = &merged_files {
        reads.extend([summary.clone(), code.clone()]);
    }
    let params = format!(
        "{request:?} {:?}",
        inputs.iter().map(|i| i.case.step()).collect::<Vec<_>>()
    );
    let action = Action::InProcess(Box::new(move |dir| {
        if let Some(file) = &unsupported {
            let text = fs::read_to_string(&file.path)?;
            ensure!(
                text.trim().is_empty(),
                "unsupported functional coverage: {text}"
            );
        }
        let metrics = |summary: Option<&Artefact>,
                       mut code: BTreeMap<String, Counts>|
         -> Result<Metrics> {
            let functional = if request.functional {
                let file = summary.context("missing functional report")?;
                let scopes = reporter.parse(&fs::read_to_string(&file.path)?);
                validate(&scopes, &request.scopes)?;
                scopes
            } else {
                vec![]
            };
            if request.code {
                ensure!(
                    !code.is_empty() && code.values().all(|v| v.total > 0 && v.covered <= v.total),
                    "missing or invalid code coverage points"
                );
            } else {
                code.clear();
            }
            Ok(Metrics { functional, code })
        };
        let (merged, counters) = if let Some((summary, code)) = &merged_files {
            let counters: Counters = serde_json::from_slice(&fs::read(&code.path)?)?;
            ensure!(
                counters.cases.len() == inputs.len(),
                "wrong number of case reports"
            );
            (
                Some(metrics(Some(summary), counters.merged)?),
                counters.cases,
            )
        } else {
            (None, (0..inputs.len()).map(|_| BTreeMap::new()).collect())
        };
        let mut cases = Vec::new();
        for (input, counts) in inputs.iter().zip(counters) {
            cases.push(Observation {
                case: input.case.clone(),
                metrics: metrics(input.summary.as_ref(), counts)
                    .with_context(|| input.case.step())?,
            });
        }
        if let Some(union) = &merged {
            check_union(&cases, union)?;
        }
        fs::write(
            dir.join(SUMMARY),
            serde_json::to_string_pretty(&Summary { cases, merged })?,
        )?;
        Ok(())
    }));
    let mut step = Step::with_action(STEP, dir.clone(), action)
        .param("coverage", params)
        .output("summary", dir.join(SUMMARY));
    for file in reads {
        step = step.reads(&file);
    }
    step
}

pub(super) fn read(work: &Path, reports: &[StepReport]) -> Result<Option<Summary>> {
    if !reports
        .iter()
        .any(|r| r.name == STEP && matches!(r.outcome, Outcome::Passed))
    {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&fs::read(
        work.join(STEP).join(SUMMARY),
    )?)?))
}

/// A union must contain each case's hits and cannot contain more hits
/// than all cases combined. These bounds coincide for a single case.
/// Exact overlap is available only in the native databases.
fn check_union(cases: &[Observation], merged: &Metrics) -> Result<()> {
    for obs in cases {
        ensure!(
            obs.metrics.code.len() == merged.code.len()
                && obs.metrics.functional.len() == merged.functional.len(),
            "coverage inventories differ"
        );
    }
    for (name, union) in &merged.code {
        let mut sum = 0u64;
        for obs in cases {
            let c = obs
                .metrics
                .code
                .get(name)
                .with_context(|| format!("missing code metric {name}"))?;
            ensure!(
                c.total == union.total && c.covered <= union.covered,
                "inconsistent merged code coverage for {name}"
            );
            sum = sum.saturating_add(c.covered);
        }
        ensure!(union.covered <= sum, "extra merged code hits for {name}");
    }
    for union in &merged.functional {
        let name = &union.name;
        let mut sum = 0u32;
        for obs in cases {
            let c = obs
                .metrics
                .functional
                .iter()
                .find(|c| &c.name == name)
                .with_context(|| format!("missing functional scope {name}"))?;
            // The reporter averages coverpoints. Adding hits cannot lower
            // this value, and identical hit sets must have the same value.
            ensure!(
                c.total == union.total
                    && c.covered <= union.covered
                    && c.average <= union.average
                    && (c.covered != union.covered || c.average == union.average),
                "inconsistent merged functional coverage for {name}"
            );
            sum = sum.saturating_add(c.covered);
        }
        ensure!(
            union.covered <= sum,
            "extra merged functional hits for {name}"
        );
    }
    Ok(())
}

/// A previous selection may have used the same job directory. Bind every
/// observation to this invocation's completed steps and exact case list.
pub(super) fn check_result(result: &RtlSimResult) -> Result<()> {
    ensure!(
        result.steps.iter().filter(|s| s.name == STEP).count() <= 1,
        "duplicate coverage steps in result"
    );
    let passed = |name: &str| {
        let mut steps = result.steps.iter().filter(|s| s.name == name);
        steps.next().is_some_and(|s| s.outcome == "passed") && steps.next().is_none()
    };
    ensure!(
        passed(STEP) == result.coverage.is_some(),
        "coverage outcome and report disagree"
    );
    let Some(summary) = &result.coverage else {
        return Ok(());
    };
    ensure!(
        result.tests.len() == summary.cases.len(),
        "coverage case count mismatch"
    );
    match result.tool.get(ROLE).map(String::as_str) {
        Some("verilator") => ensure!(
            passed("merge") && summary.merged.is_some(),
            "missing Verilator coverage merge"
        ),
        Some("xcelium") => ensure!(
            summary.merged.is_none()
                && !result.steps.iter().any(|s| s.name == "merge")
                && summary.cases.iter().all(|obs| obs.metrics.code.is_empty()),
            "unexpected code or merged coverage for Xcelium"
        ),
        _ => bail!("unsupported simulator for coverage"),
    }
    for (case, obs) in result.tests.iter().zip(&summary.cases) {
        ensure!(
            case.step() == obs.case.step()
                && case.checks == obs.case.checks
                && passed(&case.step()),
            "coverage case or outcome mismatch"
        );
        let report = format!("report-{}", case.step());
        ensure!(
            result.steps.iter().filter(|s| s.name == report).count() <= 1,
            "duplicate functional coverage report"
        );
        ensure!(
            obs.metrics.functional.is_empty() != passed(&report),
            "functional coverage and report outcome disagree"
        );
    }
    for m in summary
        .cases
        .iter()
        .map(|c| &c.metrics)
        .chain(&summary.merged)
    {
        ensure!(
            !m.code.is_empty() || !m.functional.is_empty(),
            "empty coverage evidence"
        );
        if !m.functional.is_empty() {
            validate(&m.functional, &[])?;
        }
        for c in m.code.values() {
            ensure!(c.total > 0 && c.covered <= c.total, "invalid code counter");
        }
    }
    if let Some(union) = &summary.merged {
        check_union(&summary.cases, union)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn saved_report() -> Value {
        let case = json!({"name":"capacity","seed":7,"checks":11});
        let metrics = json!({
            "functional":[{"name":"dut","average":50.0,"covered":1,"total":2}],
            "code":{"line":{"covered":1,"total":3}}
        });
        let steps: Vec<_> = [
            "run-capacity-7",
            "report-run-capacity-7",
            "merge",
            "coverage",
        ]
        .map(|name| json!({"name":name,"outcome":"passed","seconds":1.0,"cached":false}))
        .into();
        json!({
            "schema":RESULT_SCHEMA,"seed_policy":"per_case","dut":"fifo",
            "tool":{"simulator":"verilator"},"versions":{},"produced_by":"doris","tags":[],
            "timestamp":"2026-12-25T00:00:00Z","job":"rtlsim/fifo@verilator","outcome":"passed",
            "tests":[case],"steps":steps,
            "coverage":{"cases":[{"case":case,"metrics":metrics}],"merged":metrics}
        })
    }

    fn accepted(row: &Value) -> bool {
        parse_result(&serde_json::to_vec(row).unwrap()).is_ok()
    }

    // Expected acceptance with the corresponding evidence absent or present.
    const STEP_CASES: &[(&[&str], [bool; 2])] = &[
        (&[], [true, false]),
        (&["passed"], [false, true]),
        (&["failed"], [true, false]),
        (&["passed", "passed"], [false, false]),
        (&["failed", "passed"], [false, false]),
        (&["passed", "failed"], [false, false]),
        (&["failed", "failed"], [false, false]),
    ];

    #[test]
    fn coverage_step_must_be_unique_even_without_a_summary() {
        // Expected parser decisions for [summary absent, summary present].
        for &(outcomes, expected) in STEP_CASES {
            for (summary, accept) in expected.into_iter().enumerate() {
                let mut row = saved_report();
                if summary == 0 {
                    row.as_object_mut().unwrap().remove("coverage");
                }
                let steps = row["steps"].as_array_mut().unwrap();
                steps.retain(|step| step["name"] != STEP);
                for outcome in outcomes {
                    steps.push(json!({
                        "name": STEP, "outcome": outcome, "seconds": 1.0, "cached": false
                    }));
                }
                assert_eq!(accepted(&row), accept, "{outcomes:?} summary={summary}");
            }
        }
    }

    #[test]
    fn functional_report_is_unique_for_each_selected_seed() {
        for seed in [7, 19] {
            for &(outcomes, expected) in STEP_CASES {
                for (present, accept) in expected.into_iter().enumerate() {
                    let mut row = saved_report();
                    if present == 0 {
                        row["coverage"]["cases"][0]["metrics"]["functional"] = json!([]);
                        row["coverage"]["merged"]["functional"] = json!([]);
                    }
                    if seed == 19 {
                        let mut case = row["tests"][0].clone();
                        case["seed"] = json!(seed);
                        row["tests"].as_array_mut().unwrap().push(case.clone());
                        let metrics = row["coverage"]["merged"].clone();
                        row["coverage"]["cases"]
                            .as_array_mut()
                            .unwrap()
                            .push(json!({"case":case,"metrics":metrics}));
                        row["steps"].as_array_mut().unwrap().push(json!({
                            "name":"run-capacity-19","outcome":"passed","seconds":1.0,"cached":false
                        }));
                    }
                    let steps = row["steps"].as_array_mut().unwrap();
                    if seed == 7 || present == 0 {
                        steps.retain(|step| step["name"] != "report-run-capacity-7");
                    }
                    for outcome in outcomes {
                        steps.push(json!({
                            "name":format!("report-run-capacity-{seed}"),
                            "outcome":outcome,"seconds":1.0,"cached":false
                        }));
                    }
                    assert_eq!(
                        accepted(&row),
                        accept,
                        "{seed}: {outcomes:?} functional={present}"
                    );
                }
            }
        }
    }

    #[test]
    fn one_case_cannot_gain_hits_or_change_its_inventory() {
        let row = saved_report();
        assert!(accepted(&row));
        for (field, value) in [
            ("/code/line/covered", json!(2)),
            ("/code/line/total", json!(4)),
            ("/code", json!({})),
            ("/code", json!({"toggle":{"covered":1,"total":3}})),
            ("/functional/0/name", json!("other")),
            ("/functional/0/average", json!(75.0)),
            ("/functional/0/covered", json!(0)),
            ("/functional/0/covered", json!(2)),
            ("/functional/0/total", json!(3)),
        ] {
            let mut changed = row.clone();
            *changed["coverage"]["merged"].pointer_mut(field).unwrap() = value;
            assert!(!accepted(&changed), "{field}");
        }
    }

    #[test]
    fn merge_is_required_only_for_the_native_reporter() {
        let mut row = saved_report();
        row["steps"].as_array_mut().unwrap().remove(2);
        row["coverage"]["merged"] = Value::Null;
        assert!(!accepted(&row));
        row["tool"]["simulator"] = json!("xcelium");
        row["job"] = json!("rtlsim/fifo@xcelium");
        assert!(!accepted(&row));
        row["coverage"]["cases"][0]["metrics"]["code"] = json!({});
        assert!(accepted(&row));
    }

    #[test]
    fn multiple_cases_can_overlap_or_add_distinct_hits() {
        let row = saved_report();
        let mut summary: Summary = serde_json::from_value(row["coverage"].clone()).unwrap();
        let mut second = row["coverage"]["cases"][0].clone();
        second["case"]["seed"] = json!(19);
        summary.cases.push(serde_json::from_value(second).unwrap());
        let union = summary.merged.as_mut().unwrap();
        assert!(check_union(&summary.cases, union).is_ok());
        union.code.get_mut("line").unwrap().covered = 2;
        union.functional[0].covered = 2;
        union.functional[0].average = 100.0;
        assert!(check_union(&summary.cases, union).is_ok());
        for impossible in [0, 3] {
            union.code.get_mut("line").unwrap().covered = impossible;
            assert!(check_union(&summary.cases, union).is_err());
        }
    }

    #[test]
    fn zero_hits_are_observed_but_missing_or_impossible_bins_are_errors() {
        let mut row = CoverageScope {
            name: "dut".into(),
            average: 0.0,
            covered: 0,
            total: 1,
        };
        assert!(validate(&[], &[]).is_err());
        assert!(validate(&[row.clone()], &["missing".into()]).is_err());
        assert!(validate(&[row.clone()], &["dut".into()]).is_ok());
        row.covered = 2;
        assert!(validate(&[row], &[]).is_err());
    }
}
