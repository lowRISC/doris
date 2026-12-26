// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Standalone testbenches with a finite, explicit matrix of tests and seeds.
use crate::config::{RoleTools, ToolOptions, de_duration};
use crate::exec::StepReport;
use crate::flows::{
    self, Bindings, Role, StepResult,
    testrig::{Dut, compile, coverage_step},
};
use crate::repo::{Design, Repo};
use crate::step::{Arg, ExitCodes, Outcome, Step};
use crate::tools::{self, Capability, SimRun, ToolEnv};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

mod cocotb;
mod coverage;
pub mod report;

pub const SCHEMA: &str = "dv/rtlsim/0";
pub const RESULT_SCHEMA: &str = "dv/rtlsim-result/0";
pub const NAME: &str = "rtlsim";
/// The seeds a case can have. Zero can select a random seed, and larger
/// values overflow the signed SystemVerilog integer of the bench protocol.
pub const SEEDS: std::ops::RangeInclusive<u32> = 1..=i32::MAX as u32;
const ROLE: &str = "simulator";
pub const ROLES: &[Role] = &[Role {
    name: ROLE,
    capability: Capability::Simulator,
    optional: false,
}];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtlSimConfig {
    #[serde(rename = "schema")]
    _schema: String,
    #[serde(default)]
    tool: RoleTools,
    #[serde(default)]
    tools: ToolOptions,
    dut: Dut,
    cocotb: Option<PathBuf>,
    #[serde(deserialize_with = "de_objects")]
    tests: Vec<Test>,
    #[serde(default, deserialize_with = "de_duration")]
    timeout: Option<Duration>,
    #[serde(default)]
    pub resources: crate::config::Resources,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// The literal `"none"` of a seedless test or case, never a number or null.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum NoSeed {
    #[serde(rename = "none")]
    None,
}

impl<'de> Deserialize<'de> for NoSeed {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_str(Literal("seed", "none"))
            .map(|()| NoSeed::None)
    }
}

/// Accepts only the exact string `.1`, naming the field `.0` in errors.
struct Literal(&'static str, &'static str);

impl<'de> serde::de::Visitor<'de> for Literal {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} as the string {}", self.0, self.1)
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        if v == self.1 {
            Ok(())
        } else {
            Err(E::custom(format!(
                "{} must be the string {}, not `{v}`",
                self.0, self.1
            )))
        }
    }
}

/// A value that must be an object, where derived structs also accept
/// positional arrays. Keys reach `T` unbuffered, so duplicates stay errors.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = T;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(ObjectVisitor(std::marker::PhantomData))
            .map(Object)
    }
}

/// A list of objects, never positional arrays.
fn de_objects<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Vec::<Object<T>>::deserialize(d)?
        .into_iter()
        .map(|o| o.0)
        .collect())
}

/// A test's seeds: `"none"`, or a list that `validate` checks.
#[derive(Debug, Deserialize)]
#[serde(
    untagged,
    expecting = "seeds must be the string none or a list of seeds"
)]
enum Seeds {
    Seedless(NoSeed),
    List(Vec<u32>),
}

/// One case's seed. A seedless case supplies no bench or native seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, expecting = "seed must be the string none or a number")]
pub enum Seed {
    Seedless(NoSeed),
    Fixed(u32),
}

impl std::fmt::Display for Seed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Seed::Seedless(_) => f.write_str("none"),
            Seed::Fixed(n) => write!(f, "{n}"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Test {
    name: String,
    seeds: Seeds,
    checks: u32,
}

impl Test {
    /// The test's cases: one if seedless, else one per seed, with `seed`
    /// in place of the configured list.
    fn cases(&self, seed: Option<u32>) -> Vec<Case> {
        let seeds = match (&self.seeds, seed) {
            (Seeds::Seedless(none), _) => vec![Seed::Seedless(*none)],
            (Seeds::List(_), Some(n)) => vec![Seed::Fixed(n)],
            (Seeds::List(list), None) => list.iter().map(|&n| Seed::Fixed(n)).collect(),
        };
        seeds
            .into_iter()
            .map(|seed| Case {
                name: self.name.clone(),
                seed,
                checks: self.checks,
            })
            .collect()
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Case {
    name: String,
    seed: Seed,
    checks: u32,
}

impl Case {
    fn step(&self) -> String {
        match self.seed {
            Seed::Seedless(_) => format!("run-{}", self.name),
            Seed::Fixed(n) => format!("run-{}-{n}", self.name),
        }
    }
    fn marker(&self) -> String {
        format!("DORIS PASS {} {} {}", self.name, self.seed, self.checks)
    }
    /// The seed the case passes to both the bench and the simulator, if any.
    fn requested(&self) -> Option<u32> {
        match self.seed {
            Seed::Fixed(n) => Some(n),
            Seed::Seedless(_) => None,
        }
    }
}

impl RtlSimConfig {
    pub fn validate(&self, defaults: Option<&RoleTools>) -> Result<()> {
        flows::bound(NAME, ROLES, &self.tool, defaults)?;
        crate::config::check_tags(&self.tags)?;
        self.tools.check(NAME, &[Capability::Simulator])?;
        ensure!(
            !self.dut.core.trim().is_empty() && !self.dut.top.trim().is_empty(),
            "rtlsim needs both a core and a top"
        );
        ensure!(
            self.dut.test.is_none() && self.dut.dpi.is_empty(),
            "{SCHEMA} does not support external DPI or dut.test"
        );
        if self.cocotb.is_some() {
            ensure!(
                !self.dut.uvm && !self.dut.waves,
                "cocotb does not support UVM or waves"
            );
            ensure!(
                self.tests.iter().all(|t| matches!(t.seeds, Seeds::List(_))),
                "cocotb requires explicit seeds"
            );
        }
        if let Some(c) = &self.dut.coverage {
            ensure!(c.functional || c.code, "coverage needs functional or code");
            ensure!(
                c.functional || c.scopes.is_empty(),
                "scopes require functional coverage"
            );
            let mut scopes = BTreeSet::new();
            for name in &c.scopes {
                ensure!(
                    !name.trim().is_empty() && scopes.insert(name),
                    "invalid or duplicate coverage scope"
                );
            }
        }
        ensure!(!self.tests.is_empty(), "rtlsim needs at least one test");
        let mut names = BTreeSet::new();
        for test in &self.tests {
            ensure!(
                valid_test_name(&test.name),
                "test names need ASCII letters, digits or underscores"
            );
            ensure!(names.insert(&test.name), "duplicate test {}", test.name);
            ensure!(test.checks > 0, "{} needs checks and seeds", test.name);
            let list: &[u32] = match &test.seeds {
                Seeds::Seedless(_) => &[],
                Seeds::List(list) => list,
            };
            ensure!(
                matches!(test.seeds, Seeds::Seedless(_)) || !list.is_empty(),
                "{} needs checks and seeds",
                test.name
            );
            let mut seeds = BTreeSet::new();
            for seed in list {
                ensure!(SEEDS.contains(seed), "seed {seed} outside 1..=2147483647");
                ensure!(
                    seeds.insert(seed),
                    "duplicate seed {seed} for {}",
                    test.name
                );
            }
        }
        // Free-form run arguments could supply a seed that the plan cannot
        // see, so a configuration with a seedless test takes none.
        let seedless = self
            .tests
            .iter()
            .find(|t| matches!(t.seeds, Seeds::Seedless(_)));
        if let Some(test) = seedless {
            for tool in self.tools.named() {
                let options: serde_json::Value = serde_json::from_str(&self.tools.json(tool))?;
                // Positional forms would carry arguments outside run.args.
                let object = options.as_object();
                let run = object.and_then(|o| o.get("run"));
                let args = run.and_then(|r| r.get("args"));
                ensure!(
                    object.is_some()
                        && run.is_none_or(serde_json::Value::is_object)
                        && args.is_none_or(|a| a.as_array().is_some_and(Vec::is_empty)),
                    "test {} is seedless, so {tool} options must be an object with run absent or an object and run.args absent or empty, as free-form run arguments could supply a seed",
                    test.name
                );
            }
        }
        Ok(())
    }
}

/// The cases a run covers: every configured case, or only one test's, with
/// one seed in place of each numeric test's configured seeds. A seedless
/// test keeps its one case.
#[derive(Clone, Default)]
pub struct Pick {
    pub test: Option<String>,
    pub seed: Option<u32>,
}

struct RtlSim {
    pick: Pick,
}

pub struct Job {
    id: String,
    dut: String,
    simulator: String,
    config: PathBuf,
    work: PathBuf,
    steps: Vec<Step>,
    tests: Vec<Case>,
    until: Option<String>,
    attrs: crate::select::Attrs,
}

/// The design's jobs, one per simulator, with the cases `pick` leaves.
pub fn plan(repo: &Repo, design: &Design, pick: &Pick) -> Result<Vec<Job>> {
    let cfg = &design
        .rtlsim
        .as_ref()
        .context("no simulation config")?
        .config;
    if let Some(test) = &pick.test {
        let names: Vec<&str> = cfg.tests.iter().map(|t| t.name.as_str()).collect();
        ensure!(
            names.contains(&test.as_str()),
            "--test {test}: design `{}` has no rtlsim test of that name; its tests are {}",
            design.qualified(),
            names.join(", ")
        );
    }
    let flow = RtlSim { pick: pick.clone() };
    flows::plan_jobs(&flow, repo, design, cfg, &cfg.tool)
}

/// An error if `--seed` changes none of the chosen cases because every test
/// of every chosen job is seedless. Check the whole selection at once.
pub fn check_override(seed: u32, jobs: &[Job]) -> Result<()> {
    let cases = || {
        jobs.iter()
            .flat_map(|j| j.tests.iter().map(move |c| (j, c)))
    };
    if cases().all(|(_, c)| c.requested().is_none()) {
        let seedless: BTreeSet<String> = cases()
            .map(|(j, c)| format!("test {} of design `{}`", c.name, j.dut))
            .collect();
        bail!(
            "--seed {seed} would change no case: every selected rtlsim test is seedless ({})",
            seedless.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(())
}

fn zero_severity(line: &str) -> Option<&str> {
    let (name, count) = line.split_once(':')?;
    (matches!(name.trim(), "UVM_ERROR" | "UVM_FATAL") && count.trim() == "0").then(|| name.trim())
}

// The UVM catcher reports these separately from the required severity totals.
fn zero_catcher(line: &str) -> bool {
    let Some((label, count)) = line.split_once(':') else {
        return false;
    };
    let words: Vec<&str> = label.split_whitespace().collect();
    matches!(
        words.as_slice(),
        [
            "Number",
            "of",
            "caught" | "demoted",
            "UVM_ERROR" | "UVM_FATAL",
            "reports"
        ]
    ) && count.trim() == "0"
}

fn uvm_clean(stdout: &str) -> bool {
    ["UVM_ERROR", "UVM_FATAL"].into_iter().all(|name| {
        stdout
            .lines()
            .filter(|line| zero_severity(line) == Some(name))
            .count()
            == 1
    })
}

/// One exact completion record is required even if the simulator exits zero.
/// Scan both streams to the end so a later failure cannot be masked.
fn verdict(stdout: &str, stderr: &str, expected: &str) -> Outcome {
    let mut count = 0;
    for (primary, text) in [(true, stdout), (false, stderr)] {
        for line in text.lines() {
            if primary && line == expected {
                count += 1;
            } else if line.contains("DORIS ")
                || line.contains("%Error")
                || line.contains("%Fatal")
                || line.trim_start().starts_with("Error-")
                || line.trim_start().starts_with("Fatal-")
                || line.trim_start().starts_with("Error:")
                || line.trim_start().starts_with("Fatal:")
                || line.contains("*E,")
                || line.contains("*F,")
                || ((line.contains("UVM_ERROR") || line.contains("UVM_FATAL"))
                    && zero_severity(line).is_none()
                    && !zero_catcher(line))
            {
                return Outcome::Failed(format!("DORIS simulation diagnostic: {line}"));
            }
        }
    }
    if count == 1 {
        Outcome::Passed
    } else {
        Outcome::Failed(format!("expected exactly one '{expected}', got {count}"))
    }
}

fn judge(code: i32, stdout: &str, stderr: &str, expected: &str) -> Outcome {
    // Some simulators print a generic fatal line before the bench's
    // diagnostic and can even return zero. Keep the specific failed check.
    if let Some(line) = stdout
        .lines()
        .chain(stderr.lines())
        .find(|line| line.contains("DORIS FAIL "))
    {
        return Outcome::Failed(line.into());
    }
    if code != 0 {
        return Outcome::StepError(format!("simulator exited with code {code}"));
    }
    verdict(stdout, stderr, expected)
}

impl flows::Flow for RtlSim {
    type Config = RtlSimConfig;
    type Job = Job;
    fn name(&self) -> &'static str {
        NAME
    }
    fn roles(&self) -> &'static [Role] {
        ROLES
    }
    fn plan(
        &self,
        repo: &Repo,
        design: &Design,
        cfg: &RtlSimConfig,
        bindings: &Bindings,
    ) -> Result<Job> {
        let simulator = bindings.tool(ROLE)?;
        let tool = tools::simulator(simulator, &cfg.tools)?;
        let dut = design.qualified();
        let id = format!("{NAME}/{dut}@{}", bindings.label());
        let work = repo.work_dir().join(NAME).join(format!(
            "{}@{}",
            crate::tops::dir_name(&dut),
            bindings.label()
        ));
        let config = design
            .rtlsim
            .as_ref()
            .context("missing simulation config")?
            .file
            .clone();
        let bench = cfg
            .cocotb
            .as_deref()
            .map(|source| cocotb::Bench::new(source, &config, simulator))
            .transpose()?;
        let (mut steps, snapshot) = compile(
            repo,
            &id,
            &work,
            &cfg.dut,
            &cfg.tools,
            tool.as_ref(),
            bench.as_ref().map(|b| b.root.as_path()),
        )?;
        let request = cfg.dut.coverage.as_ref();
        let native = tool.coverage_format() == "Verilator";
        let reporter = if request.is_some() {
            let name = tools::default_reporter(&tool.coverage_format())?;
            let r = tools::coverage_reporter(&name, &cfg.tools)?;
            tools::check_pairing(&id, tool.as_ref(), r.as_ref())?;
            Some(r)
        } else {
            None
        };
        let mut inputs = Vec::new();
        let mut tests = Vec::new();
        // Every configured case: resources may name one the pick leaves out.
        let mut configured = vec!["instrument".to_owned()];
        for test in &cfg.tests {
            for case in test.cases(None) {
                configured.push(case.step());
                if request.is_some_and(|c| c.functional) {
                    configured.push(format!("report-{}", case.step()));
                }
            }
            if self.pick.test.as_ref().is_some_and(|t| *t != test.name) {
                continue;
            }
            for case in test.cases(self.pick.seed) {
                let name = case.step();
                let dir = work.join(&name);
                let run = tool.run(&SimRun {
                    dir: dir.clone(),
                    build_dir: work.join("build"),
                    uvm_test: cfg.dut.uvm.then(|| case.name.clone()),
                    seed: case.requested(),
                    coverage: request.is_some(),
                    waves: cfg.dut.waves,
                    env: vec![],
                })?;
                // These two plusargs belong to the testbench protocol.
                // A second value would make stimulus selection ambiguous.
                ensure!(
                    !run.invocation.args.iter().any(|arg| matches!(arg,
                    Arg::Lit(v) if v.to_string_lossy().starts_with("+doris_"))),
                    "run arguments beginning with +doris_ are reserved"
                );
                let uvm = cfg.dut.uvm;
                let selectors: Vec<_> = run
                    .invocation
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        Arg::Lit(v) => v.to_str()?.strip_prefix("+UVM_TESTNAME="),
                        _ => None,
                    })
                    .collect();
                ensure!(
                    if uvm {
                        selectors == [case.name.as_str()]
                    } else {
                        selectors.is_empty()
                    },
                    "UVM test selection belongs to the case"
                );
                let mut invocation = run.invocation.arg(format!("+doris_test={}", case.name));
                if let Some(seed) = case.requested() {
                    invocation = invocation.arg(format!("+doris_seed={seed}"));
                }
                if let Some(b) = &bench {
                    invocation = b.wrap(invocation, &case, &cfg.dut.top)?;
                }
                let expected = case.marker();
                let mut step = Step::exec(&name, dir.clone(), invocation)
                    .reads(&snapshot)
                    .param("completion", &expected)
                    // Cached steps include the verdict. Separate UVM checks and their diagnostic rules.
                    .param(
                        "verdict",
                        if uvm {
                            "uvm-catcher-v1"
                        } else {
                            "plain-catcher-v1"
                        },
                    )
                    .output("console", dir.join("stdout.log"))
                    .output("diagnostics", dir.join("stderr.log"));
                if let Some(path) = run.log {
                    step = step.output("simulator", path);
                }
                if let Some(path) = run.waves {
                    step = step.output("waves", path);
                }
                if let Some(b) = &bench {
                    step = b.outputs(step);
                }
                step.timeout = cfg.timeout;
                step.complete_on = ExitCodes::Any;
                step.judge = Some(Arc::new(move |j| {
                    let read = |file: &str| fs::read_to_string(j.dir.join(file));
                    match (read("stdout.log"), read("stderr.log")) {
                        (Ok(out), Ok(err)) => {
                            let outcome = judge(j.code, &out, &err, &expected);
                            if uvm && matches!(outcome, Outcome::Passed) && !uvm_clean(&out) {
                                Outcome::Failed("missing or ambiguous UVM severity summary".into())
                            } else {
                                outcome
                            }
                        }
                        _ => Outcome::StepError("simulation logs unavailable".into()),
                    }
                }));
                if request.is_some() {
                    let db = run
                        .coverage
                        .context("simulator did not declare coverage output")?;
                    step = step.output("coverage", db.dir);
                    let database = step.artefact("coverage");
                    let report = if let Some(r) = reporter
                        .as_ref()
                        .filter(|_| cfg.dut.coverage.as_ref().is_some_and(|c| c.functional))
                    {
                        let label = format!("report-{name}");
                        Some(coverage_step(
                            &label,
                            work.join(&label),
                            db.run,
                            &database,
                            r.as_ref(),
                            None,
                        )?)
                    } else {
                        None
                    };
                    inputs.push(coverage::Input {
                        case: case.clone(),
                        database,
                        summary: report.as_ref().map(|r| r.artefact("summary")),
                    });
                    steps.push(step);
                    steps.extend(report);
                } else {
                    steps.push(step);
                }
                tests.push(case);
            }
        }
        if let Some(c) = request {
            let unsupported = if native && c.functional {
                Some(
                    steps
                        .iter()
                        .find(|s| s.name == "instrument")
                        .context("missing coverage instrumentation")?
                        .artefact("unsupported"),
                )
            } else {
                None
            };
            let reporter = reporter.context("missing coverage reporter")?;
            let merge = if native {
                let dbs: Vec<_> = inputs.iter().map(|i| i.database.clone()).collect();
                let (first, rest) = dbs.split_first().context("no databases selected")?;
                Some(coverage_step(
                    "merge",
                    work.join("merge"),
                    first.path.clone(),
                    first,
                    reporter.as_ref(),
                    Some(rest),
                )?)
            } else {
                None
            };
            let collect =
                coverage::collect(&work, inputs, c, reporter, merge.as_ref(), unsupported);
            steps.extend(merge);
            steps.push(collect);
        }
        let known: Vec<&str> = configured.iter().map(String::as_str).collect();
        let mut steps = crate::group::flatten(steps)?;
        flows::apply_resources(&mut steps, &cfg.resources, &known, &tools::names()?)?;
        Ok(Job {
            id,
            dut,
            simulator: simulator.into(),
            work,
            tests,
            steps,
            until: None,
            config,
            attrs: flows::attrs(NAME, design, None, bindings.roles(), &cfg.tags),
        })
    }
}

/// How each case requested its seeds. A numeric case passed its seed to both
/// the bench and the simulator, and a seedless case passed one to neither.
#[derive(Serialize)]
pub enum SeedPolicy {
    #[serde(rename = "per_case")]
    PerCase,
}

impl<'de> Deserialize<'de> for SeedPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_str(Literal("seed_policy", "per_case"))
            .map(|()| SeedPolicy::PerCase)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtlSimResult {
    pub schema: String,
    pub seed_policy: SeedPolicy,
    pub dut: String,
    tool: BTreeMap<String, String>,
    versions: BTreeMap<String, String>,
    produced_by: String,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    timestamp: String,
    pub job: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(deserialize_with = "de_objects")]
    tests: Vec<Case>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coverage: Option<coverage::Summary>,
    pub steps: Vec<StepResult>,
}

/// The schema of a result in any shape, to name a stale one.
#[derive(Deserialize)]
struct Header {
    schema: String,
}

/// The identity of a current result, checked before its other fields.
#[derive(Deserialize)]
struct Identity {
    dut: String,
    job: String,
    tool: BTreeMap<String, String>,
}

/// A result in the current schema, with the job ID of its design and simulator.
pub(super) fn parse_result(json: &[u8]) -> Result<RtlSimResult> {
    let Object(header): Object<Header> = serde_json::from_slice(json)?;
    ensure!(
        header.schema == RESULT_SCHEMA,
        "unknown RTL simulation result schema `{}`",
        header.schema
    );
    let Object(id): Object<Identity> = serde_json::from_slice(json)?;
    let simulator = id.tool.get(ROLE).context("missing simulator")?;
    ensure!(
        id.job == format!("{NAME}/{}@{simulator}", id.dut),
        "job ID does not match the RTL simulation result"
    );
    let Object(result): Object<RtlSimResult> = serde_json::from_slice(json)?;
    check_cases(&result.tests)?;
    coverage::check_result(&result)?;
    Ok(result)
}

/// Whether `name` is a nonempty run of ASCII letters, digits or underscores.
fn valid_test_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// An error unless each test's cases form one contiguous group with one
/// count, holding a single seedless case or distinct numeric seeds.
fn check_cases(cases: &[Case]) -> Result<()> {
    let mut names = BTreeSet::new();
    let mut seeds = BTreeSet::new();
    let mut prev: Option<&Case> = None;
    for case in cases {
        ensure!(
            valid_test_name(&case.name),
            "invalid test name `{}`",
            case.name
        );
        if let Seed::Fixed(n) = case.seed {
            ensure!(
                SEEDS.contains(&n),
                "seed {n} of test {} outside 1..=2147483647",
                case.name
            );
        }
        ensure!(case.checks > 0, "test {} needs checks", case.name);
        if let Some(p) = prev.filter(|p| p.name == case.name) {
            ensure!(
                p.checks == case.checks
                    && p.requested().is_some()
                    && case.requested().is_some()
                    && seeds.insert(case.requested()),
                "test {} needs one check count and distinct seeds, or one seedless case",
                case.name
            );
        } else {
            ensure!(
                names.insert(&case.name),
                "cases of test {} are not one contiguous group",
                case.name
            );
            seeds.clear();
            seeds.insert(case.requested());
        }
        prev = Some(case);
    }
    Ok(())
}

impl flows::Job for Job {
    fn id(&self) -> &str {
        &self.id
    }
    fn attrs(&self) -> &crate::select::Attrs {
        &self.attrs
    }
    fn work_dir(&self) -> &Path {
        &self.work
    }
    fn design(&self) -> &str {
        &self.dut
    }
    fn config(&self) -> &Path {
        &self.config
    }
    fn steps(&self) -> &[Step] {
        &self.steps
    }
    fn stop_after(&mut self, step: &str) -> Result<()> {
        flows::prune(&mut self.steps, step)?;
        self.until = Some(step.into());
        Ok(())
    }
    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        tools: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)> {
        let worst = flows::worst(reports);
        let result = RtlSimResult {
            schema: RESULT_SCHEMA.into(),
            seed_policy: SeedPolicy::PerCase,
            dut: self.dut.clone(),
            job: self.id.clone(),
            tool: BTreeMap::from([(ROLE.into(), self.simulator.clone())]),
            versions: flows::tool_versions(&self.steps, tools),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            tags: self.attrs.tags.clone(),
            revision: flows::git_revision(&repo.root),
            timestamp: flows::timestamp(),
            until: self.until.clone(),
            outcome: worst.label().into(),
            message: worst.message().map(str::to_owned),
            tests: self.tests.clone(),
            coverage: coverage::read(&self.work, reports)?,
            steps: flows::step_results(reports),
        };
        coverage::check_result(&result)?;
        fs::create_dir_all(&self.work)?;
        let path = self.work.join("result.json");
        crate::tree::write_atomic(&path, serde_json::to_string_pretty(&result)? + "\n")?;
        Ok((worst, path))
    }
}

#[cfg(test)]
mod case_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_does_not_hide_a_diagnostic() {
        let pass = "DORIS PASS capacity 7 11";
        for msg in ["%Fatal: stop", "%Error: bad", "DORIS FAIL bad", "UVM_FATAL"] {
            assert!(
                matches!(verdict(pass, msg, pass), Outcome::Failed(_)),
                "{msg}"
            );
        }
    }

    #[test]
    fn catcher_statistics_cannot_replace_summaries_or_hide_errors() {
        let marker = "DORIS PASS probe 7 1";
        let good = format!("{marker}\nUVM_ERROR : 0\nUVM_FATAL : 0");
        for action in ["caught", "demoted"] {
            for severity in ["UVM_ERROR", "UVM_FATAL"] {
                let prefix = format!("Number of {action} {severity} reports");
                let stat = format!("{prefix}  :    0");
                let text = format!("{good}\n{stat}");
                assert!(uvm_clean(&text));
                assert!(matches!(verdict(&text, "", marker), Outcome::Passed));
                assert!(!uvm_clean(&good.replace(&format!("{severity} : 0"), &stat)));
                for bad in [
                    format!("{prefix}: 1"),
                    format!("{prefix}: 00"),
                    format!("{stat} bad"),
                    format!("prefix {stat}"),
                    format!("{stat}\n{severity} @ 1: 0"),
                ] {
                    assert!(
                        matches!(verdict(&text, &bad, marker), Outcome::Failed(_)),
                        "{bad}"
                    );
                }
            }
        }
    }

    #[test]
    fn uvm_requires_both_zero_counts_and_no_diagnostics() {
        let pass = "DORIS PASS test 7 11";
        let text = format!("{pass}\nUVM_ERROR : 0\nUVM_FATAL : 0");
        assert!(uvm_clean(&text));
        assert!(!uvm_clean("UVM_ERROR : 0"));
        assert!(matches!(verdict(&text, "", pass), Outcome::Passed));
        for bad in ["UVM_ERROR : 1", "UVM_FATAL : 0 bad", "UVM_ERROR @ 1: 0"] {
            assert!(matches!(verdict(&text, bad, pass), Outcome::Failed(_)));
        }
    }

    #[test]
    fn multi_line_fatals_keep_the_checkers_reason() {
        let reason = "DORIS FAIL C1.equality expected=8 observed=7";
        for code in [0, 1] {
            let text = format!("Fatal: failure at time 110\n{reason}");
            assert!(
                matches!(judge(code, &text, "", "DORIS PASS test 7 11"), Outcome::Failed(msg) if msg.contains(reason))
            );
        }
    }

    #[test]
    fn distinguish_checker_failures_from_abnormal_termination() {
        let pass = "DORIS PASS capacity 7 11";
        assert!(matches!(judge(1, pass, "", pass), Outcome::StepError(_)));
        assert!(matches!(
            judge(1, "", "tool failed", pass),
            Outcome::StepError(_)
        ));
        assert!(
            matches!(judge(1, "DORIS FAIL C1.equality", "", pass), Outcome::Failed(msg) if msg.contains("C1.equality"))
        );
    }
}
