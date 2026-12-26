// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! TestRIG: QuickCheckVEngine compares a DUT simulation against a reference
//! model over RVFI-DII. See the book's "TestRIG" chapter.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{RoleTools, ToolOptions, de_duration, resolve_path};
use crate::exec::StepReport;
use crate::flows::{self, Bindings, Role, StepResult, step_results};
use crate::repo::{Design, Repo};
use crate::step::{
    Arg, Artefact, ExitCodes, Invocation, Outcome, Pattern, Precheck, Progress, STDOUT, Service,
    Stage, Step, Threads,
};
use crate::tools::{
    self, Capability, Coverage, CoverageReport, CoverageReporter, CoverageScope, Isa, ModelBuild,
    ModelServe, SimBuild, SimRun, SimRunPlan, Simulator, ToolEnv, program, sources,
};
use crate::tree;

pub mod report;

/// Run the selected functional reporter on one simulator database.
pub(super) fn coverage_step(
    name: &str,
    dir: PathBuf,
    run: PathBuf,
    database: &Artefact,
    reporter: &dyn CoverageReporter,
    merge: Option<&[Artefact]>,
) -> Result<Step> {
    let report = reporter.report(&CoverageReport {
        dir: dir.clone(),
        database: run,
        merge: merge.map(|others| others.iter().map(|a| a.path.clone()).collect()),
    })?;
    let mut step = Step::with_action(name, dir, report.action).reads(database);
    // A run with a failing test still collected coverage, and the
    // report of it is what shows which tests are missing.
    step.run_after_fail = merge.is_none();
    for file in merge.unwrap_or_default() {
        step = step.reads(file);
    }
    for (name, path) in report.outputs {
        step = step.output(&name, path);
    }
    for (what, value) in &report.params {
        step = step.param(what, value);
    }
    step.judge = report.judge;
    Ok(step)
}

pub const RESULT_SCHEMA: &str = "dv/testrig-result/1";

pub const SCHEMA: &str = "dv/testrig/1";

/// A TestRIG config file, conventionally `testrig.hjson`. It belongs to the
/// design whose `design.hjson` is nearest above it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestrigConfig {
    /// Checked by `config::load` before the rest is parsed.
    #[allow(dead_code)]
    pub schema: String,
    /// ISA string passed to QuickCheckVEngine, such as `rv64icxcheri`.
    pub arch: String,
    #[serde(default)]
    pub support_misaligned: bool,
    #[serde(default)]
    pub tests: Tests,
    /// Directory of saved traces for replay mode.
    pub replay: Option<PathBuf>,
    /// Wall-clock limit for the run step, such as `"2h"`.
    #[serde(default, deserialize_with = "de_duration")]
    pub timeout: Option<Duration>,
    pub reference: Reference,
    pub engine: Engine,
    pub dut: Dut,
    /// The tool for each role: `dut`, the simulators, a name or a list of
    /// names with a job each; `reference`, the reference model; and
    /// `coverage`, the coverage reporter, which is the simulator's own if
    /// it is left out. A role left out has the project file's
    /// `tool.testrig`.
    #[serde(default)]
    pub tool: RoleTools,
    /// Options for a tool, by its name, then the step it is used in. Read
    /// only by the jobs the tool is bound in.
    #[serde(default)]
    pub tools: ToolOptions,
    /// What steps hold from the resource pools, by step name: `threads`,
    /// `memory` and `disk`.
    #[serde(default)]
    pub resources: crate::config::Resources,
    /// Labels for the design's TestRIG jobs, added to the design file's.
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tests {
    #[serde(default = "default_count")]
    pub count: u32,
    /// Regex of QuickCheckVEngine test names to include.
    pub include: Option<String>,
    /// Regex of QuickCheckVEngine test names to exclude.
    pub exclude: Option<String>,
    /// Maximum test length in instructions.
    pub length: Option<u32>,
    /// Seed for generating tests. With none, every run picks a new one, and
    /// so generates different tests.
    pub seed: Option<u32>,
}

fn default_count() -> u32 {
    100
}

impl Default for Tests {
    fn default() -> Self {
        Tests {
            count: default_count(),
            include: None,
            exclude: None,
            length: None,
            seed: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    /// The model's source tree.
    pub source: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    /// The QuickCheckVEngine source tree.
    pub source: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dut {
    /// FuseSoC core of the testbench.
    pub core: String,
    pub top: String,
    #[serde(default)]
    pub defines: Vec<String>,
    /// Values for parameters of the top module, by name.
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
    /// C and C++ sources of DPI code that the core does not name.
    #[serde(default)]
    pub dpi: Vec<PathBuf>,
    #[serde(default)]
    pub uvm: bool,
    /// UVM test to run.
    pub test: Option<String>,
    pub coverage: Option<Coverage>,
    /// Record the waves of the run.
    #[serde(default)]
    pub waves: bool,
}

/// Both TestRIG and standalone jobs use the same source manager, simulator
/// preparation and build. Each consumer reads the single compiled snapshot.
pub(super) fn compile(
    repo: &Repo,
    id: &str,
    work: &Path,
    dut: &Dut,
    options: &ToolOptions,
    sim: &dyn Simulator,
    cocotb_root: Option<&Path>,
) -> Result<(Vec<Step>, Artefact)> {
    let dir = |step: &str| work.join(step);
    // filelist: the source manager's flat filelist for the core's target,
    // then flatten: with paths relative to the flatten step.
    let source_manager = tools::source_manager(sources::SOURCE_MANAGER, options)?;
    let source_steps = sources::steps(
        source_manager.as_ref(),
        &sources::Setup {
            core: &dut.core,
            target: "default",
            format: sources::FilelistFormat::Target,
            mappings: &[],
            top: None,
        },
        work,
        &repo.cores_root,
    )?;
    // The filelist only names the sources. They are the filelist step's
    // output, so what builds from the list reads both.
    let sources = source_steps.sources();
    let filelist = source_steps.filelist();

    // build: compile and elaborate the testbench, after the step the
    // simulator has to prepare its sources, if it has one.
    let build_request = SimBuild {
        cocotb_root: cocotb_root.map(Path::to_owned),
        dir: dir("build"),
        prepare_dir: dir("instrument"),
        filelist: filelist.path.clone(),
        top: dut.top.clone(),
        defines: dut.defines.clone(),
        parameters: dut.parameters.clone().into_iter().collect(),
        dpi: dut.dpi.clone(),
        uvm: dut.uvm,
        coverage: dut.coverage.clone(),
        waves: dut.waves,
    };
    // What the config asks of the simulator, it must be able to do.
    tools::check_features(id, sim, &build_request)?;
    let build = sim.build(&build_request)?;
    let mut build_step = Step::exec("build", dir("build"), build.invocation)
        .reads(&sources)
        .reads(&filelist)
        .output("snapshot", &build.snapshot);
    if let Some(root) = cocotb_root {
        build_step = build_step
            .input("harness", root.join("share/lib/verilator/verilator.cpp"))
            .input("vpi", root.join("libs/libcocotbvpi_verilator.so"));
    }
    // The simulator's build log is only of use for looking into the build.
    if let Some(log) = &build.log {
        build_step = build_step.debug_output("log", log);
    }
    for (i, source) in dut.dpi.iter().enumerate() {
        build_step = build_step.input(&format!("dpi.{i}"), source);
    }
    // The step a simulator has to prepare its sources reads what the
    // filelist names, and the build reads the filelist it writes.
    let prepare_step = build.prepare.map(|step| {
        let step = step.reads(&sources).reads(&filelist);
        if let Some(prepared) = step.outputs.iter().find(|o| o.name == "filelist") {
            build_step.reads.push(step.artefact(&prepared.name));
        }
        build_step.deps.push(step.name.clone());
        step
    });
    let snapshot = build_step.artefact("snapshot");
    let mut steps = vec![source_steps.setup, source_steps.flatten];
    steps.extend(prepare_step);
    steps.push(build_step);
    Ok((steps, snapshot))
}

/// The flow's name, on the command line and in the project file's `tool`.
pub const NAME: &str = "testrig";

const DUT: &str = "dut";
const REFERENCE: &str = "reference";
const COVERAGE: &str = "coverage";

/// TestRIG's roles. The simulator is the main one. The coverage reporter
/// is only used by a job that collects coverage, and is the simulator's
/// own unless one is bound.
pub const ROLES: &[Role] = &[
    Role {
        name: DUT,
        capability: Capability::Simulator,
        optional: false,
    },
    Role {
        name: REFERENCE,
        capability: Capability::ReferenceModel,
        optional: false,
    },
    Role {
        name: COVERAGE,
        capability: Capability::CoverageReporter,
        optional: true,
    },
];

impl Dut {
    fn collects_coverage(&self) -> bool {
        self.coverage.as_ref().is_some_and(|c| c.functional)
    }
}

impl TestrigConfig {
    /// Checks the types can't express: that each role has a tool, given
    /// the project file's `tool.testrig`, that the tools are known and the
    /// ISA string parses. Run at load time, so mistakes are found by
    /// `doris validate` rather than when a job is planned.
    pub fn validate(&self, defaults: Option<&RoleTools>) -> Result<()> {
        flows::bound(NAME, ROLES, &self.tool, defaults)?;
        let capabilities: Vec<Capability> = ROLES.iter().map(|r| r.capability).collect();
        self.tools.check(NAME, &capabilities)?;
        crate::config::check_tags(&self.tags)?;
        if self.dut.coverage.as_ref().is_some_and(|c| c.code) {
            bail!("code coverage is only available in rtlsim");
        }
        Isa::parse(&self.arch)?;
        Ok(())
    }

    /// Make paths absolute, relative to the config file's directory.
    pub fn resolve(mut self, dir: &Path) -> Self {
        self.reference.source = resolve_path(dir, &self.reference.source);
        self.engine.source = resolve_path(dir, &self.engine.source);
        self.replay = self.replay.map(|r| resolve_path(dir, &r));
        for source in &mut self.dut.dpi {
            *source = resolve_path(dir, source);
        }
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Generate,
    Replay,
}

/// The seed generate mode's tests are made from, as asked for on the command
/// line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seed {
    Fixed(u32),
    /// Picked when the job is planned.
    Random,
}

impl std::str::FromStr for Seed {
    type Err = String;

    fn from_str(s: &str) -> Result<Seed, String> {
        if s == "random" {
            return Ok(Seed::Random);
        }
        s.parse()
            .map(Seed::Fixed)
            .map_err(|_| String::from("use one seed number. RTL simulation uses 1 through 2147483647. See --help for TestRIG choices"))
    }
}

impl Seed {
    fn pick(self) -> u32 {
        use std::hash::{BuildHasher, Hasher};
        match self {
            Seed::Fixed(n) => n,
            // The standard library's only source of randomness: the keys of
            // a new hasher. Truncated to the seed's width.
            Seed::Random => std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish() as u32,
        }
    }
}

pub struct Job {
    pub id: String,
    pub design: String,
    /// The TestRIG config file.
    pub config: PathBuf,
    pub work: PathBuf,
    pub steps: Vec<Step>,
    /// The step the job was cut short at with `--until`, if it was.
    pub until: Option<String>,
    mode: Mode,
    tests: u32,
    /// The seed the tests are generated from. `None` for a replay.
    pub seed: Option<u32>,
    tools: ToolNames,
    /// The coverage reporter, if the job collects coverage.
    reporter: Option<Arc<dyn CoverageReporter>>,
    attrs: crate::select::Attrs,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolNames {
    pub dut: String,
    pub reference: String,
    pub engine: String,
    /// The coverage reporter, if the job collects coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<String>,
}

const QCVENGINE: &str = "QCVEngine";
const PORT_REF: &str = "reference";
const PORT_DUT: &str = "dut";
const RUN_STEP: &str = "run";
pub(crate) const COVERAGE_STEP: &str = "coverage";

/// The simulator as the run step's `dut` service, with what it writes as its
/// outputs: its log, and the coverage and waves if they were asked for.
/// They are the step's outputs `dut.log`, `dut.coverage` and `dut.waves`.
/// It runs `sim`, as far as resources go, even where it runs only what the
/// simulator built.
fn dut_service(sim_run: &SimRunPlan, run_dir: &Path, sim: &str) -> Service {
    let mut svc = Service {
        // Long enough to wait in a licence queue.
        ready_timeout: Duration::from_secs(30 * 60),
        ..Service::new("dut", PORT_DUT, sim_run.invocation.clone().runs(sim))
    };
    // A simulator with no log of its own has the service's.
    let log = sim_run.log.clone().unwrap_or_else(|| svc.log(run_dir));
    svc = svc.output("log", log);
    if let Some(db) = &sim_run.coverage {
        svc = svc.output("coverage", &db.dir);
    }
    if let Some(waves) = &sim_run.waves {
        svc = svc.output("waves", waves);
    }
    svc
}

/// The TestRIG flow, as one run asks for it.
pub struct Testrig {
    mode: Mode,
    /// Tests per group, in generate mode.
    tests: u32,
    /// The seed the tests are generated from. `None` for a replay.
    seed: Option<u32>,
}

impl flows::Flow for Testrig {
    type Config = TestrigConfig;
    type Job = Job;

    fn name(&self) -> &'static str {
        NAME
    }

    fn roles(&self) -> &'static [Role] {
        ROLES
    }

    /// A job only has a coverage reporter if it collects coverage.
    fn uses(&self, role: &Role, cfg: &TestrigConfig) -> bool {
        role.name != COVERAGE || cfg.dut.collects_coverage()
    }

    fn plan(
        &self,
        repo: &Repo,
        design: &Design,
        cfg: &TestrigConfig,
        tools: &Bindings,
    ) -> Result<Job> {
        plan_job(repo, design, cfg, tools, self.mode, self.tests, self.seed)
    }
}

/// One job per simulator bound for the design's testrig config. `tests` and
/// `seed` replace the config file's `tests.count` and `tests.seed` for this
/// run. With no seed from either, one is picked, and every job has it: the
/// simulators are given the same tests. Filters choose from them.
pub fn plan(
    repo: &Repo,
    design: &Design,
    mode: Mode,
    tests: Option<u32>,
    seed: Option<Seed>,
) -> Result<Vec<Job>> {
    let cfg = design
        .testrig
        .as_ref()
        .map(|f| &f.config)
        .with_context(|| format!("design `{}` has no testrig config", design.name))?;
    let tests = tests.unwrap_or(cfg.tests.count);
    let seed = (mode == Mode::Generate).then(|| {
        seed.or(cfg.tests.seed.map(Seed::Fixed))
            .unwrap_or(Seed::Random)
            .pick()
    });
    let flow = Testrig { mode, tests, seed };
    flows::plan_jobs(&flow, repo, design, cfg, &cfg.tool)
}

fn plan_job(
    repo: &Repo,
    design: &Design,
    cfg: &TestrigConfig,
    bindings: &Bindings,
    mode: Mode,
    tests: u32,
    seed: Option<u32>,
) -> Result<Job> {
    let sim = tools::simulator(bindings.tool(DUT)?, &cfg.tools)?;
    let model = tools::reference_model(bindings.tool(REFERENCE)?, &cfg.tools)?;
    let isa = Isa::parse(&cfg.arch)?;
    // TestRIG builds its own testbench core, so it has no top context: a
    // top's own design is only named after its top.
    //
    // `DESIGN@SIMULATOR`: the job ID without the flow, and the name of the
    // job's directory, with a `.` for a `/`.
    let name = design.qualified();
    let id = format!("testrig/{name}@{}", bindings.label());
    let work = repo.work_dir().join("testrig").join(format!(
        "{}@{}",
        crate::tops::dir_name(&name),
        bindings.label()
    ));
    let dir = |step: &str| work.join(step);

    // The reporter that reads the simulator's databases, unless config
    // binds one. A bound one that can't read them is a mistake.
    let reporter = if cfg.dut.collects_coverage() {
        if !sim.features().coverage {
            bail!(
                "job `{id}` needs functional coverage from its simulator, and `{}` has none",
                sim.name()
            );
        }
        let reporter = match bindings.get(COVERAGE) {
            Some(name) => name.to_owned(),
            None => tools::default_reporter(&sim.coverage_format())?,
        };
        let reporter = tools::coverage_reporter(&reporter, &cfg.tools)?;
        tools::check_pairing(&id, sim.as_ref(), reporter.as_ref())?;
        Some(reporter)
    } else {
        None
    };

    // model: the reference model's RVFI-DII build.
    let mb = model.build(&ModelBuild {
        dir: dir("model"),
        source: cfg.reference.source.clone(),
        isa,
    })?;
    let model_step = Step::exec("model", dir("model"), mb.invocation)
        .input("source", &cfg.reference.source)
        .output("emulator", &mb.binary);

    // engine: QuickCheckVEngine, from its vendored source. cabal builds next
    // to the sources, so it works on a copy of them in the step's directory.
    let engine_src = dir("engine").join("src");
    let engine_bin = dir("engine").join("bin").join(QCVENGINE);
    let engine_step = Step::exec(
        "engine",
        dir("engine"),
        Invocation::new("cabal")
            .stage(Stage::CopyTree {
                from: cfg.engine.source.clone(),
                to: engine_src.clone(),
            })
            .args([
                "install",
                // Dependencies come from the dev shell's GHC. Never fetch them.
                "--offline",
                "--install-method=copy",
                "--overwrite-policy=always",
            ])
            .arg(format!(
                "--installdir={}",
                dir("engine").join("bin").display()
            ))
            // cabal builds with every thread unless it is told how many.
            .arg(Arg::threads("--jobs="))
            .threads(Threads::All)
            .needs(["ghc"])
            .tool(program("cabal", &["--numeric-version"]))
            .tool(program("ghc", &["--numeric-version"]))
            .cwd(&engine_src),
    )
    .input("source", &cfg.engine.source)
    .output("binary", &engine_bin);

    let (simulation, snapshot) =
        compile(repo, &id, &work, &cfg.dut, &cfg.tools, sim.as_ref(), None)?;
    let emulator = model_step.artefact("emulator");
    let engine = engine_step.artefact("binary");

    // run: QuickCheckVEngine as the command, the model and the simulator as
    // services on ports allocated when the step starts.
    let run_dir = dir(RUN_STEP);
    let serve_ref = model.serve(&ModelServe {
        dir: run_dir.join("reference"),
        binary: emulator.path.clone(),
        isa,
        misaligned: cfg.support_misaligned,
        port: Arg::port(PORT_REF),
    })?;
    let sim_run = sim.run(&SimRun {
        dir: run_dir.join("dut"),
        build_dir: dir("build"),
        uvm_test: cfg.dut.test.clone(),
        seed: None,
        coverage: cfg.dut.collects_coverage(),
        waves: cfg.dut.waves,
        env: vec![("RVFI_DII_PORT".to_owned(), Arg::port(PORT_DUT))],
    })?;

    let counterexamples = run_dir.join("counterexamples");
    let mut engine_run = Invocation::new(&engine.path)
        .stage(Stage::Mkdir(counterexamples.clone()))
        .arg("-a")
        .arg(Arg::port(PORT_REF))
        .arg("-b")
        .arg(Arg::port(PORT_DUT))
        .arg("-r")
        .arg(&cfg.arch)
        .args(["-v", "1"])
        // A save directory stops QCVEngine prompting on stdin for a file name.
        .arg("-s")
        .arg(&counterexamples)
        .arg("--statsFile")
        .arg(run_dir.join("stats.txt"));
    match mode {
        Mode::Generate => {
            engine_run = engine_run.arg("-n").arg(tests.to_string());
            if let Some(seed) = seed {
                // An argument, so the seed is part of the step's cache key.
                engine_run = engine_run.arg("--seed").arg(seed.to_string());
            }
            if let Some(re) = &cfg.tests.include {
                engine_run = engine_run.arg("-I").arg(re);
            }
            if let Some(re) = &cfg.tests.exclude {
                engine_run = engine_run.arg("-x").arg(re);
            }
        }
        Mode::Replay => {
            let Some(traces) = &cfg.replay else {
                bail!("design `{}` sets no testrig.replay directory", design.name);
            };
            engine_run = engine_run.arg("-d").arg(traces);
        }
    }
    if let Some(len) = cfg.tests.length {
        engine_run = engine_run.arg("-L").arg(len.to_string());
    }

    let mut run_step = Step::exec(RUN_STEP, run_dir.clone(), engine_run)
        .reads(&emulator)
        .reads(&engine)
        .reads(&snapshot)
        .service(Service::new(
            "reference",
            PORT_REF,
            serve_ref
                .runs(model.name())
                .stage(Stage::Mkdir(run_dir.join("reference"))),
        ))
        // The testbench runs until it is stopped: it keeps listening for
        // another connection after the engine disconnects. On SIGTERM the
        // simulator ends the simulation and writes its coverage, so what it
        // writes is declared on the service and checked once it stops.
        .service(dut_service(&sim_run, &run_dir, sim.name()))
        .output("stats", run_dir.join("stats.txt"))
        // The result file's test counts are read from the engine's output.
        .output("engine_log", run_dir.join("stdout.log"))
        // The reproducers, if any test failed.
        .output("counterexamples", &counterexamples);
    if mode == Mode::Replay {
        if let Some(traces) = &cfg.replay {
            // Checked before anything runs: a replay with no traces would
            // only be found out after the builds.
            run_step = run_step
                .input("traces", traces)
                .precheck(Precheck::File(traces.clone()));
        }
    }
    run_step.timeout = cfg.timeout;
    // While it runs, the groups or traces QCVEngine has got through, out of
    // how many it will run if that can be told.
    let (noun, total) = match mode {
        Mode::Generate => ("groups", engine_groups(&cfg.engine.source, &cfg.tests)),
        Mode::Replay => ("traces", cfg.replay.as_deref().and_then(count_traces)),
    };
    run_step = run_step.progress(Arc::new(move |dir: &Path| {
        let log = fs::read(dir.join("stdout.log")).ok()?;
        engine_progress(&String::from_utf8_lossy(&log), noun, total)
    }));
    // Any exit code completes, as long as the summary was written: QCVEngine
    // exits with its failure count, but a crash can exit 1 too.
    run_step.complete_on = ExitCodes::Any;
    run_step.pass_patterns = vec![Pattern::text(STDOUT, "Written coverage stats to")];
    // QuickCheckVEngine exits with the number of failing tests.
    run_step.fail_on_exit = Some(format!(
        "{{code}} failing test(s); counterexamples in {}",
        counterexamples.display()
    ));

    // What the coverage step reads, if the run collects coverage.
    let database = sim_run
        .coverage
        .as_ref()
        .map(|_| run_step.artefact("dut.coverage"));
    let mut steps = vec![model_step, engine_step];
    steps.extend(simulation);
    steps.push(run_step);

    // coverage: reports on what the run collected, with the reporter that
    // reads the simulator's database.
    if let (Some(db), Some(reporter), Some(database)) = (&sim_run.coverage, &reporter, &database) {
        steps.push(coverage_step(
            COVERAGE_STEP,
            dir(COVERAGE_STEP),
            db.run.clone(),
            database,
            reporter.as_ref(),
            None,
        )?);
    }

    // Composite steps become their children before anything names a step.
    let mut steps = crate::group::flatten(steps)?;
    // `instrument` is a step of some simulators' jobs only.
    flows::apply_resources(
        &mut steps,
        &cfg.resources,
        &["instrument", COVERAGE_STEP],
        &crate::tools::names()?,
    )?;

    // The tools by role as the job uses them: the coverage reporter is the
    // simulator's own where config binds none.
    let mut roles = vec![
        (DUT.to_owned(), sim.name().to_owned()),
        (REFERENCE.to_owned(), model.name().to_owned()),
    ];
    if let Some(r) = &reporter {
        roles.push((COVERAGE.to_owned(), r.name().to_owned()));
    }
    let attrs = flows::attrs(NAME, design, None, roles, &cfg.tags);

    Ok(Job {
        id,
        design: name,
        config: design
            .testrig
            .as_ref()
            .map(|f| f.file.clone())
            .unwrap_or_default(),
        work,
        steps,
        until: None,
        mode,
        tests,
        seed,
        tools: ToolNames {
            dut: sim.name().into(),
            reference: model.name().into(),
            engine: QCVENGINE.into(),
            coverage: reporter.as_ref().map(|r| r.name().to_owned()),
        },
        reporter,
        attrs,
    })
}

/// A job's result file. The reports are made from this, never from logs.
#[derive(Serialize, Deserialize)]
pub struct TestrigResult {
    pub schema: String,
    pub dut: String,
    pub tool: ToolNames,
    /// The version of each tool the job's steps use, by the tool's name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub versions: BTreeMap<String, String>,
    pub produced_by: String,
    /// The job's tags: the design file's, then the TestRIG config's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub timestamp: String,
    pub job: String,
    pub mode: Mode,
    /// Set when the job was stopped early with `--until`: the result covers
    /// only the steps up to this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_requested: Option<u32>,
    /// Generate mode: the seed the tests were made from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<u32>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What QCVEngine reported: a test group in generate mode, a trace in
    /// replay mode. Empty unless the run step completed.
    #[serde(default)]
    pub tests: Vec<TestGroup>,
    pub counterexamples: Vec<Counterexample>,
    /// What the coverage reporter summarised, by scope. Empty unless the
    /// coverage step passed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage: Vec<CoverageScope>,
    /// How often QCVEngine saw each instruction, most often first. Empty
    /// unless the run step completed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instructions: Vec<Instruction>,
    pub steps: Vec<StepResult>,
}

/// One row of QCVEngine's statistics: an instruction, and how many times it
/// was executed without a trap and with one.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instruction {
    pub name: String,
    pub notrap: u64,
    pub trap: u64,
}

/// The rows of QCVEngine's statistics file, a table drawn in text:
///
/// ```text
/// |      Insn      | notrap | trap |
/// +----------------+--------+------+
/// | lui            |  34868 |    0 |
/// ```
fn parse_stats(text: &str) -> Vec<Instruction> {
    text.lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line
                .trim()
                .strip_prefix('|')?
                .split('|')
                .map(str::trim)
                .collect();
            let [name, notrap, trap, ""] = cells[..] else {
                return None;
            };
            // The heading has no counts.
            Some(Instruction {
                name: name.to_owned(),
                notrap: notrap.parse().ok()?,
                trap: trap.parse().ok()?,
            })
        })
        .collect()
}

/// One line of QCVEngine's summary: a test group, or a replayed trace.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestGroup {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `passed`, `failed`, `skipped` (QCVEngine left the group out for the
    /// architecture) or `not finished` (no verdict was printed for it).
    pub outcome: String,
    /// Tests that passed. A group stops at its first failing test.
    pub passed: u32,
    /// Tests that ran.
    pub run: u32,
}

#[derive(Serialize, Deserialize)]
pub struct Counterexample {
    pub file: PathBuf,
    pub trace: String,
}
/// The first number in `text`.
fn first_number(text: &str) -> Option<u32> {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The number of test groups QCVEngine will go through in generate mode:
/// those in its source's `allTests` list whose names `tests.include` and
/// `tests.exclude` let through, as QCVEngine matches them. Each is run, or
/// skipped for the architecture, in that order. `None` if the list can't be
/// read, as from a QCVEngine laid out differently, or a regex is one this
/// crate reads differently.
fn engine_groups(source: &Path, tests: &Tests) -> Option<usize> {
    let main = fs::read_to_string(source.join("src/QuickCheckVEngine/Main.hs")).ok()?;
    let names = all_tests(&main)?;
    let regex = |re: &Option<String>| re.as_deref().map(regex::Regex::new).transpose().ok();
    let (include, exclude) = (regex(&tests.include)?, regex(&tests.exclude)?);
    let picked = names.iter().filter(|name| {
        include.as_ref().is_none_or(|re| re.is_match(name))
            && !exclude.as_ref().is_some_and(|re| re.is_match(name))
    });
    Some(picked.count())
}

/// The test group names in QCVEngine's `allTests` list, in order: the
/// first string of each entry, one entry to a line.
fn all_tests(main: &str) -> Option<Vec<String>> {
    let mut lines = main.lines().skip_while(|l| !l.starts_with("allTests = ["));
    lines.next()?;
    let mut names = Vec::new();
    for line in lines {
        let line = line.trim_start();
        if line.starts_with(']') {
            return (!names.is_empty()).then_some(names);
        }
        let Some(entry) = line
            .strip_prefix(',')
            .unwrap_or(line)
            .trim_start()
            .strip_prefix("(\"")
        else {
            continue;
        };
        names.push(entry.split('"').next()?.to_owned());
    }
    // A list with no end is not one that was understood.
    None
}

/// The traces QCVEngine replays from `dir`: the `.S` files under it.
fn count_traces(dir: &Path) -> Option<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            count += count_traces(&path)?;
        } else if path.extension().is_some_and(|e| e == "S") {
            count += 1;
        }
    }
    Some(count)
}

/// How far QCVEngine has got, from its output so far: `groups: 9 passed, 1
/// failed, 7 skipped; 17 of 42 (40%)`, with the share done if `total`, the
/// groups or traces it will go through, is known. `None` before the first
/// verdict when the total is not known. QCVEngine's heading for a group
/// reaches its log only with the verdict, so which group it is on can't be
/// told.
fn engine_progress(log: &str, noun: &str, total: Option<usize>) -> Option<Progress> {
    let mut tests = parse_engine_log(log);
    tests.retain(|t| t.outcome != "not finished");
    // In the same order whatever comes first, so the line reads the same
    // from one update to the next.
    let order = ["passed", "failed", "skipped"];
    let rank = |o: &str| order.iter().position(|k| *k == o).unwrap_or(order.len());
    tests.sort_by_key(|t| rank(&t.outcome));
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for t in &tests {
        match counts.last_mut() {
            Some((o, n)) if *o == t.outcome => *n += 1,
            _ => counts.push((&t.outcome, 1)),
        }
    }
    // A total the log has gone past was worked out wrong, so is not used.
    let total = total.filter(|&n| n > 0 && n >= tests.len());
    let said: Vec<String> = counts.iter().map(|(o, n)| format!("{n} {o}")).collect();
    let mut text = match (said.is_empty(), total) {
        (true, None) => return None,
        (true, Some(_)) => format!("{noun}:"),
        (false, _) => format!("{noun}: {}", said.join(", ")),
    };
    let done = total.map(|n| tests.len() as f64 / n as f64);
    if let (Some(n), Some(done)) = (total, done) {
        let sep = if said.is_empty() { " " } else { "; " };
        text.push_str(&format!(
            "{sep}{} of {n} ({}%)",
            tests.len(),
            (done * 100.0) as u32
        ));
    }
    Some(Progress { text, done })
}

/// What QCVEngine's output says about each test group or replayed trace.
///
/// Generate mode prints `<group> -- <description>:` and then QuickCheck's
/// verdict, or `Warning: skipping <group> ...`. Only the first verdict after
/// a group's heading is its own: after a failure QCVEngine replays the
/// shrunk test, which prints another. Replay mode prints `Reading trace from
/// <file>` and then `Failure.` or `No Failure.`.
fn parse_engine_log(log: &str) -> Vec<TestGroup> {
    let mut tests: Vec<TestGroup> = Vec::new();
    // Whether the last entry is still waiting for its verdict.
    let mut open = false;
    let group = |name: &str, description: Option<&str>, outcome: &str| TestGroup {
        name: name.to_owned(),
        description: description.map(str::to_owned),
        outcome: outcome.to_owned(),
        passed: 0,
        run: 0,
    };
    for line in log.lines() {
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("Warning: skipping ") {
            let name = rest.split(' ').next().unwrap_or(rest);
            tests.push(group(name, None, "skipped"));
            open = false;
        } else if let Some(file) = line.strip_prefix("Reading trace from ") {
            let name = Path::new(file)
                .file_name()
                .map_or(file.into(), |n| n.to_string_lossy());
            tests.push(group(&name, None, "not finished"));
            open = true;
        } else if let Some((name, description)) = line
            .strip_suffix(':')
            .and_then(|l| l.split_once(" -- "))
            .filter(|(name, _)| !name.contains(' '))
        {
            tests.push(group(name, Some(description), "not finished"));
            open = true;
        } else if open {
            let Some(last) = tests.last_mut() else {
                continue;
            };
            let (outcome, passed, run) = if line == "No Failure." {
                ("passed", 1, 1)
            } else if line == "Failure." {
                ("failed", 0, 1)
            } else if last.description.is_none() {
                // A trace's verdict is the line QCVEngine prints, not
                // QuickCheck's.
                continue;
            } else if let Some(rest) = line.strip_prefix("+++ OK, passed ") {
                let n = first_number(rest).unwrap_or(0);
                ("passed", n, n)
            } else if let Some(rest) = line.strip_prefix("*** Failed!") {
                // "(after N tests ...)": the Nth test is the one that failed.
                let n = rest
                    .split_once("(after ")
                    .and_then(|(_, r)| first_number(r))
                    .unwrap_or(1);
                ("failed", n.saturating_sub(1), n)
            } else {
                continue;
            };
            last.outcome = outcome.to_owned();
            last.passed = passed;
            last.run = run;
            open = false;
        }
    }
    tests
}

impl Job {
    /// The counterexamples this run found, kept where no later run deletes
    /// them. The run step's directory is emptied whenever the step runs, so
    /// they are copied to `counterexamples/<id>/` in the job's directory. The
    /// id is the run step's cache key, so the same failure is kept once, and
    /// the time of the run if the step has no key.
    ///
    /// Empty unless the run step completed in this run: traces left by an
    /// earlier run are not this run's results.
    fn keep_counterexamples(
        &self,
        reports: &[StepReport],
        timestamp: &str,
    ) -> Result<Vec<Counterexample>> {
        let Some(run) = reports.iter().find(|r| r.name == RUN_STEP) else {
            return Ok(Vec::new());
        };
        if !matches!(run.outcome, Outcome::Passed | Outcome::Failed(_)) {
            return Ok(Vec::new());
        }
        let found = self.work.join(RUN_STEP).join("counterexamples");
        let mut names: Vec<_> = match fs::read_dir(&found) {
            Ok(entries) => entries
                .filter_map(|e| e.ok().map(|e| e.file_name()))
                .collect(),
            Err(_) => Vec::new(),
        };
        if names.is_empty() {
            return Ok(Vec::new());
        }
        names.sort();
        let id = match &run.key {
            Some(key) => key[..16].to_owned(),
            None => timestamp.replace(['-', ':'], ""),
        };
        let kept = self.work.join("counterexamples").join(id);
        tree::remove(&kept)?;
        tree::copy_path(&found, &kept)?;
        Ok(names
            .into_iter()
            .map(|name| {
                let file = kept.join(name);
                let trace = fs::read_to_string(&file).unwrap_or_default();
                Counterexample { file, trace }
            })
            .collect())
    }

    /// QCVEngine's summary, if the run step completed in this job. Its log
    /// is an output of the step, so a cached step has the log of the run
    /// that was stored.
    fn tests(&self, reports: &[StepReport]) -> Vec<TestGroup> {
        let completed = reports.iter().any(|r| {
            r.name == RUN_STEP && matches!(r.outcome, Outcome::Passed | Outcome::Failed(_))
        });
        if !completed {
            return Vec::new();
        }
        let log = self.work.join(RUN_STEP).join("stdout.log");
        parse_engine_log(&String::from_utf8_lossy(&fs::read(log).unwrap_or_default()))
    }

    /// QCVEngine's instruction statistics, if the run step completed in
    /// this job. The file is an output of the step, so a cached step has it.
    fn instructions(&self, reports: &[StepReport]) -> Vec<Instruction> {
        let completed = reports.iter().any(|r| {
            r.name == RUN_STEP && matches!(r.outcome, Outcome::Passed | Outcome::Failed(_))
        });
        if !completed {
            return Vec::new();
        }
        let stats = self.work.join(RUN_STEP).join("stats.txt");
        parse_stats(&String::from_utf8_lossy(
            &fs::read(stats).unwrap_or_default(),
        ))
    }

    /// The coverage summary, if the coverage step passed in this job. The
    /// summary is an output of the step, so a cached step has it.
    fn coverage(&self, reports: &[StepReport]) -> Vec<CoverageScope> {
        let passed = reports
            .iter()
            .any(|r| r.name == COVERAGE_STEP && r.outcome == Outcome::Passed);
        let Some(reporter) = self.reporter.as_ref().filter(|_| passed) else {
            return Vec::new();
        };
        let summary = self.work.join(COVERAGE_STEP).join(reporter.summary());
        reporter.parse(&String::from_utf8_lossy(
            &fs::read(summary).unwrap_or_default(),
        ))
    }
}

impl flows::Job for Job {
    fn id(&self) -> &str {
        &self.id
    }

    fn attrs(&self) -> &crate::select::Attrs {
        &self.attrs
    }

    fn work_dir(&self) -> &std::path::Path {
        &self.work
    }

    fn design(&self) -> &str {
        &self.design
    }

    fn config(&self) -> &std::path::Path {
        &self.config
    }

    fn steps(&self) -> &[Step] {
        &self.steps
    }

    fn stop_after(&mut self, step: &str) -> Result<()> {
        flows::prune(&mut self.steps, step)?;
        self.until = Some(step.to_owned());
        Ok(())
    }

    /// The seed is what reruns a generated run, so it is always shown.
    fn note(&self) -> Option<String> {
        self.seed.map(|s| format!("seed: {s}"))
    }

    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        tools: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)> {
        let worst = flows::worst(reports);
        let timestamp = flows::timestamp();
        let counterexamples = self.keep_counterexamples(reports, &timestamp)?;
        let result = TestrigResult {
            schema: RESULT_SCHEMA.to_owned(),
            dut: self.design.clone(),
            tool: self.tools.clone(),
            versions: flows::tool_versions(&self.steps, tools),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            tags: self.attrs.tags.clone(),
            revision: flows::git_revision(&repo.root),
            timestamp,
            job: self.id.clone(),
            mode: self.mode,
            until: self.until.clone(),
            tests_requested: (self.mode == Mode::Generate).then_some(self.tests),
            seed: self.seed,
            outcome: worst.label().to_owned(),
            message: worst.message().map(str::to_owned),
            tests: self.tests(reports),
            counterexamples,
            coverage: self.coverage(reports),
            instructions: self.instructions(reports),
            steps: step_results(reports),
        };
        fs::create_dir_all(&self.work)?;
        let path = self.work.join("result.json");
        crate::tree::write_atomic(&path, serde_json::to_string_pretty(&result)? + "\n")?;
        Ok((worst, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_are_read_from_the_table_qcvengine_draws() {
        let text = "+------+--------+------+\n|      Insn      | notrap | trap |\n+------+--------+------+\n\
                    | lui            |  34868 |    0 |\n+------+--------+------+\n\
                    | c.reserved     |      0 |    2 |\n+------+--------+------+\n";
        let row = |name: &str, notrap, trap| Instruction {
            name: name.to_owned(),
            notrap,
            trap,
        };
        assert_eq!(
            parse_stats(text),
            [row("lui", 34868, 0), row("c.reserved", 0, 2)]
        );
        assert!(parse_stats("no table\n").is_empty());
    }

    /// A config with `tool` as the lines of its `tool` table and `dut` as
    /// more lines of its `dut` table.
    fn config_with(tool: &str, dut: &str) -> TestrigConfig {
        let text = format!(
            "{{\n  schema: dv/testrig/1\n  arch: rv64ic\n  tool: {{\n{tool}  }}\n  reference: {{\n    \
             source: s\n  }}\n  engine: {{\n    source: e\n  }}\n  dut: {{\n{dut}    core: a::tb\n    \
             top: tb\n  }}\n}}\n"
        );
        deser_hjson::from_str(&text).unwrap()
    }

    fn config(tool: &str) -> TestrigConfig {
        config_with(tool, "")
    }

    fn simulators(cfg: &TestrigConfig, defaults: Option<&RoleTools>) -> Vec<String> {
        let bound = flows::bound(NAME, ROLES, &cfg.tool, defaults).unwrap();
        flows::all_bindings(&bound)
            .iter()
            .map(|b| b.label().to_owned())
            .collect()
    }

    #[test]
    fn names_one_simulator_or_several() {
        let one = config("    dut: xcelium\n    reference: sail\n");
        one.validate(None).unwrap();
        assert_eq!(simulators(&one, None), ["xcelium"]);

        let two =
            config("    dut: [\n      xcelium\n      verilator\n    ]\n    reference: sail\n");
        two.validate(None).unwrap();
        assert_eq!(simulators(&two, None), ["xcelium", "verilator"]);

        let message = |tool: &str| format!("{:#}", config(tool).validate(None).unwrap_err());
        assert_eq!(
            message("    reference: sail\n"),
            "no simulator for role `dut`: set `tool.dut`, such as `dut: xcelium`, or \
             `tool.testrig.dut` in the project file"
        );
        assert_eq!(
            message("    dut: [\n      verilator\n      verilator\n    ]\n    reference: sail\n"),
            "tool.dut: simulator `verilator` is named twice"
        );
        assert_eq!(
            message("    dut: unknown_sim\n    reference: sail\n"),
            "tool.dut: unknown simulator `unknown_sim`; known simulators: xcelium, verilator, vcs"
        );
        assert_eq!(
            message("    dut: xcelium\n    reference: sail\n    coverage: urg\n"),
            "tool.coverage: unknown coverage reporter `urg`; known coverage reporters: imc, doris"
        );
        assert_eq!(
            message("    dut: xcelium\n    reference: sail\n    linter: slang\n"),
            "tool.linter: the testrig flow has no role `linter`; its roles are: dut, reference, \
             coverage"
        );
    }

    #[test]
    fn the_project_file_binds_the_roles_a_config_leaves_out() {
        let defaults: RoleTools =
            serde_json::from_str(r#"{"dut": ["verilator", "xcelium"], "reference": "sail"}"#)
                .unwrap();
        let cfg = config("");
        cfg.validate(Some(&defaults)).unwrap();
        assert_eq!(simulators(&cfg, Some(&defaults)), ["verilator", "xcelium"]);
        // What the config binds wins, role by role.
        let cfg = config("    dut: xcelium\n");
        assert_eq!(simulators(&cfg, Some(&defaults)), ["xcelium"]);
        // A default is checked like any binding.
        let bad: RoleTools = serde_json::from_str(r#"{"dut": "unknown_sim"}"#).unwrap();
        assert_eq!(
            format!(
                "{:#}",
                flows::check_defaults(NAME, ROLES, &bad).unwrap_err()
            ),
            "the project file's tool.testrig.dut: unknown simulator `unknown_sim`; known simulators: \
             xcelium, verilator, vcs"
        );
        flows::check_defaults(NAME, ROLES, &defaults).unwrap();
    }

    #[test]
    fn several_tools_for_any_role_give_a_job_each() {
        // The main role's tool names the job. Another role's does too once
        // it has several.
        let cfg = config(
            "    dut: [\n      xcelium\n      verilator\n    ]\n    reference: sail\n    \
             coverage: [\n      imc\n      doris\n    ]\n",
        );
        assert_eq!(
            simulators(&cfg, None),
            [
                "xcelium+imc",
                "xcelium+doris",
                "verilator+imc",
                "verilator+doris"
            ]
        );
    }

    #[test]
    fn reads_parameters_dpi_sources_and_waves() {
        let cfg = config_with(
            "    dut: verilator\n    reference: sail\n",
            "    parameters: {\n      Depth: 4\n      Mode: \"fast\"\n    }\n    dpi: [\n      \
             model.cc\n    ]\n    waves: true\n",
        )
        .resolve(Path::new("/r/dv"));
        assert_eq!(cfg.dut.parameters["Depth"], "4");
        assert_eq!(cfg.dut.parameters["Mode"], "fast");
        assert_eq!(cfg.dut.dpi, [Path::new("/r/dv/model.cc")]);
        assert!(cfg.dut.waves);
    }

    fn group(
        name: &str,
        description: Option<&str>,
        outcome: &str,
        passed: u32,
        run: u32,
    ) -> TestGroup {
        TestGroup {
            name: name.into(),
            description: description.map(Into::into),
            outcome: outcome.into(),
            passed,
            run,
        }
    }

    #[test]
    fn says_how_far_the_engine_has_got() {
        let text = |log: &str, noun: &str, total| engine_progress(log, noun, total).map(|p| p.text);
        let log = "connecting to implementation-A ...\narith -- Arithmetic Verification:\n";
        assert_eq!(text(log, "groups", None), None);
        assert_eq!(
            text(log, "groups", Some(8)).as_deref(),
            Some("groups: 0 of 8 (0%)")
        );
        let log = "arith -- Arithmetic Verification:\n+++ OK, passed 10 tests.\n\
                   Warning: skipping tsc since architecture requirements not met\n\
                   mem -- Memory Verification:\n*** Failed! Falsified (after 3 tests):\n\
                   control -- Control Flow Verification:\n+++ OK, passed 10 tests.\n";
        assert_eq!(
            text(log, "groups", None).as_deref(),
            Some("groups: 2 passed, 1 failed, 1 skipped")
        );
        let progress = engine_progress(log, "groups", Some(8)).unwrap();
        assert_eq!(
            progress.text,
            "groups: 2 passed, 1 failed, 1 skipped; 4 of 8 (50%)"
        );
        assert_eq!(progress.done, Some(0.5));
        // A total the log has gone past is not believed.
        let progress = engine_progress(log, "groups", Some(3)).unwrap();
        assert_eq!(
            (progress.text.contains(" of "), progress.done),
            (false, None)
        );
        // A line still being written is not read as a verdict.
        let log = "Reading trace from /t/a.S\nNo Failure.\nReading trace from /t/b.S\nNo Fai";
        assert_eq!(
            text(log, "traces", Some(2)).as_deref(),
            Some("traces: 1 passed; 1 of 2 (50%)")
        );
    }

    #[test]
    fn counts_the_groups_qcvengine_will_go_through() {
        let main = r#"
allTests :: [(String, String, ArchDesc -> Bool, T.Template)]
allTests = [
             ("arith",      "Arithmetic Verification",  const True, T.repeatTillEnd gen_rv32_i_arithmetic)
           -- A comment between entries.
           , ("arith64",    "RV64 Arithmetic",          has_xlen_64, T.repeatTillEnd gen_rv64_i_arithmetic)
           , ("mem",        "Memory Verification",      const True, T.repeatTillEnd gen_rv32_i_memory)
           , ("unstructured", "Unstructured",           const True, T.repeatTillEnd gen_unstructured)
           ]
  where andPs = foldl (\k p x -> p x && k x) (const True)
"#;
        assert_eq!(
            all_tests(main).unwrap(),
            ["arith", "arith64", "mem", "unstructured"]
        );
        assert_eq!(all_tests("main = pure ()\n"), None);

        let root = std::env::temp_dir().join(format!("doris-qcv-{}", std::process::id()));
        let src = root.join("src/QuickCheckVEngine");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("Main.hs"), main).unwrap();
        let tests = |include: Option<&str>, exclude: Option<&str>| Tests {
            include: include.map(str::to_owned),
            exclude: exclude.map(str::to_owned),
            ..serde_json::from_str("{}").unwrap()
        };
        // Matched anywhere in the name, as QCVEngine's `=~` does.
        assert_eq!(engine_groups(&root, &tests(None, None)), Some(4));
        assert_eq!(
            engine_groups(&root, &tests(None, Some("unstructured"))),
            Some(3)
        );
        assert_eq!(engine_groups(&root, &tests(Some("arith"), None)), Some(2));
        assert_eq!(engine_groups(&root, &tests(Some("("), None)), None);
        assert_eq!(
            engine_groups(&root.join("missing"), &tests(None, None)),
            None
        );

        let traces = root.join("traces");
        fs::create_dir_all(traces.join("more")).unwrap();
        for file in ["a.S", "notes.txt", "more/b.S"] {
            fs::write(traces.join(file), "").unwrap();
        }
        assert_eq!(count_traces(&traces), Some(2));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_generated_groups_from_the_engine_log() {
        let log = "\
connected to implementation-B ...
arith -- Arithmetic Verification:
+++ OK, passed 10 tests.
Warning: skipping csc_data since architecture requirements not met
mem -- Memory Verification:
*** Failed! Falsified (after 4 tests and 12 shrinks):
Replaying shrunk failed test case:
+++ OK, passed 1 test.
Writing counterexample file to: run/counterexamples/failure-1.S
control -- Control Flow Verification:
";
        assert_eq!(
            parse_engine_log(log),
            [
                group("arith", Some("Arithmetic Verification"), "passed", 10, 10),
                group("csc_data", None, "skipped", 0, 0),
                group("mem", Some("Memory Verification"), "failed", 3, 4),
                group(
                    "control",
                    Some("Control Flow Verification"),
                    "not finished",
                    0,
                    0
                ),
            ]
        );
    }

    #[test]
    fn reads_replayed_traces_from_the_engine_log() {
        let log = "\
Reading trace from /repo/regressions/a.S
+++ OK, passed 1 test.
No Failure.
Reading trace from /repo/regressions/b.S
*** Failed! Falsified (after 1 test):
Failure.
";
        assert_eq!(
            parse_engine_log(log),
            [
                group("a.S", None, "passed", 1, 1),
                group("b.S", None, "failed", 0, 1),
            ]
        );
    }
}
