// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! CDC and RDC: a checker reads a design's RTL, as FuseSoC's `syn` target
//! of its core describes it, and its constraints, and checks each clock
//! domain crossing, or reset domain crossing, against its rules. The two
//! flows are one module: they differ in the checker, and RDC's reset
//! scenarios. See the book's "CDC and RDC" chapter.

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
use crate::repo::{Design, Repo, Scope};
use crate::step::{Invocation, Judging, Outcome, ParseFn, Stage, Step};
use crate::tools::{
    self, Capability, Crossing, CrossingChecker, CrossingMessage, CrossingReport, CrossingRequest,
    CrossingRule, Level, ToolEnv, sources,
};
use crate::tops;

pub mod report;

pub const CDC_SCHEMA: &str = "dv/cdc/1";
pub const RDC_SCHEMA: &str = "dv/rdc/1";
pub const CDC_RESULT_SCHEMA: &str = "dv/cdc-result/1";
pub const RDC_RESULT_SCHEMA: &str = "dv/rdc-result/1";

impl Crossing {
    /// The schema of the flow's config files.
    pub fn schema(self) -> &'static str {
        match self {
            Crossing::Cdc => CDC_SCHEMA,
            Crossing::Rdc => RDC_SCHEMA,
        }
    }

    /// The schema of its jobs' result files.
    pub fn result_schema(self) -> &'static str {
        match self {
            Crossing::Cdc => CDC_RESULT_SCHEMA,
            Crossing::Rdc => RDC_RESULT_SCHEMA,
        }
    }

    /// The flow whose result files have `schema`, if one has.
    pub fn of_result_schema(schema: &str) -> Option<Crossing> {
        [Crossing::Cdc, Crossing::Rdc]
            .into_iter()
            .find(|k| k.result_schema() == schema)
    }

    /// The flow's roles: the checker.
    pub fn roles(self) -> &'static [Role] {
        match self {
            Crossing::Cdc => CDC_ROLES,
            Crossing::Rdc => RDC_ROLES,
        }
    }

    /// How a heading names the flow.
    pub fn title(self) -> &'static str {
        match self {
            Crossing::Cdc => "CDC",
            Crossing::Rdc => "RDC",
        }
    }
}

const CHECKER: &str = "checker";

pub const CDC_ROLES: &[Role] = &[Role {
    name: CHECKER,
    capability: Capability::CdcChecker,
    optional: false,
}];

pub const RDC_ROLES: &[Role] = &[Role {
    name: CHECKER,
    capability: Capability::RdcChecker,
    optional: false,
}];

/// A CDC or RDC config file, conventionally `cdc.hjson` or `rdc.hjson`. It
/// belongs to the design whose `design.hjson` is nearest above it, and
/// checks that design's `core`, elaborated with its `top`. Paths are
/// relative to the file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossingConfig {
    /// Checked by `config::load` before the rest is parsed.
    #[allow(dead_code)]
    pub schema: String,
    /// The tool for each role: `checker`, a name or a list of names. Each
    /// checker checks the design in a job of its own. A role left out has
    /// the project file's `tool.cdc` or `tool.rdc`.
    #[serde(default)]
    pub tool: RoleTools,
    /// Options for a tool, by its name.
    #[serde(default)]
    pub tools: ToolOptions,
    /// The target of the design's core that describes the design as it is
    /// built: its filesets and top module.
    #[serde(default = "default_target")]
    pub target: String,
    /// Cores to prefer where a virtual core has several providers, such as
    /// `lowrisc:prim_generic:all`: FuseSoC's `--mapping`.
    #[serde(default)]
    pub mappings: Vec<String>,
    /// Values for parameters of the top module, by name.
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
    /// Macros defined when the design is read, such as `SYNTHESIS` or
    /// `NAME=VALUE`.
    #[serde(default)]
    pub defines: Vec<String>,
    /// Tcl variables set before anything is read, by name, which the files
    /// the checker reads may use, such as a constraint file's switches.
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    /// Timing constraints, SDC files, which say what the clocks are.
    #[serde(default)]
    pub constraints: Vec<PathBuf>,
    /// Lines of an environment file, read before `env_files`.
    #[serde(default)]
    pub env_lines: Vec<String>,
    /// Environment files: the design's intent beyond its constraints.
    #[serde(default)]
    pub env_files: Vec<PathBuf>,
    /// Scripts sourced once the design's intent is analysed.
    #[serde(default)]
    pub config_scripts: Vec<PathBuf>,
    /// Scripts that waive findings, sourced after the check.
    #[serde(default)]
    pub waivers: Vec<PathBuf>,
    /// Modules elaborated as black boxes.
    #[serde(default)]
    pub black_boxes: Vec<String>,
    /// Modules that synchronise a signal into a clock domain, such as a
    /// two-flop synchronizer.
    #[serde(default)]
    pub synchronizers: Vec<String>,
    /// Modules that synchronise a reset.
    #[serde(default)]
    pub reset_synchronizers: Vec<String>,
    /// RDC: the reset scenarios to check, in place of those the checker
    /// works out.
    #[serde(default)]
    pub reset_scenarios: Option<PathBuf>,
    /// RDC: write waves of each violation.
    #[serde(default)]
    pub waves: bool,
    /// The project's own run script, in place of the checker's.
    #[serde(default)]
    pub script: Option<PathBuf>,
    /// Other files the scripts read, such as those a waiver script sources:
    /// they are part of the check's key, so a change to one runs it again.
    #[serde(default)]
    pub reads: Vec<PathBuf>,
    /// The levels of finding that fail the design: of `error`, `warning`,
    /// `review` and `info`. Empty, the check reports and fails nothing.
    #[serde(default = "default_fail_on")]
    pub fail_on: Vec<Level>,
    /// Wall-clock limit for the check step, such as `"12h"`.
    #[serde(default, deserialize_with = "de_duration")]
    pub timeout: Option<Duration>,
    /// What steps hold from the resource pools, by step name.
    #[serde(default)]
    pub resources: crate::config::Resources,
    /// Labels for the design's jobs of the flow, added to the design file's.
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_target() -> String {
    "syn".to_owned()
}

/// Every finding but an info, as OpenTitan fails a design on.
fn default_fail_on() -> Vec<Level> {
    vec![Level::Error, Level::Warning, Level::Review]
}

impl CrossingConfig {
    /// Checks the types can't express, given the project file's
    /// `tool.<flow>`. Run at load time, so mistakes are found by `doris
    /// validate` rather than when a job is planned.
    pub fn validate(&self, kind: Crossing, defaults: Option<&RoleTools>) -> Result<()> {
        flows::bound(kind.name(), kind.roles(), &self.tool, defaults)?;
        crate::config::check_tags(&self.tags)?;
        if kind == Crossing::Cdc {
            if self.reset_scenarios.is_some() {
                bail!("reset_scenarios: a CDC check has no reset scenarios; they are RDC's");
            }
            if self.waves {
                bail!("waves: a CDC check writes no waves; RDC's does");
            }
        }
        self.tools.check(kind.name(), &[kind.capability()])
    }

    /// Make paths absolute, relative to the config file's directory.
    pub fn resolve(mut self, dir: &Path) -> Self {
        for list in [
            &mut self.constraints,
            &mut self.env_files,
            &mut self.config_scripts,
            &mut self.waivers,
            &mut self.reads,
        ] {
            for path in list.iter_mut() {
                *path = resolve_path(dir, path);
            }
        }
        self.reset_scenarios = self.reset_scenarios.map(|p| resolve_path(dir, &p));
        self.script = self.script.map(|p| resolve_path(dir, &p));
        self
    }

    /// The files the check reads, by the name its key has them under.
    fn inputs(&self) -> Vec<(String, &Path)> {
        let mut inputs = Vec::new();
        for (what, list) in [
            ("constraint", &self.constraints),
            ("env_file", &self.env_files),
            ("config_script", &self.config_scripts),
            ("waiver", &self.waivers),
            ("read", &self.reads),
        ] {
            for (i, path) in list.iter().enumerate() {
                inputs.push((format!("{what}.{i}"), path.as_path()));
            }
        }
        for (what, path) in [
            ("reset_scenarios", &self.reset_scenarios),
            ("script", &self.script),
        ] {
            if let Some(path) = path {
                inputs.push((what.to_owned(), path.as_path()));
            }
        }
        inputs
    }
}

/// One flow, for one design in one context: a top whose mappings the
/// design is resolved with, or `None` for the design on its own.
struct Flow<'a> {
    kind: Crossing,
    context: Option<&'a Design>,
    core: &'a str,
    top: &'a str,
}

pub struct Job {
    id: String,
    kind: Crossing,
    design: String,
    /// The flow config file.
    config: PathBuf,
    /// The top a shared design is checked in the context of, if any.
    context: Option<String>,
    work: PathBuf,
    steps: Vec<Step>,
    /// The step the job was cut short at with `--until`, if it was.
    until: Option<String>,
    checker: Arc<dyn CrossingChecker>,
    fail_on: Vec<Level>,
    attrs: crate::select::Attrs,
}

/// The config of `design` for the flow `kind`, if it has one.
pub fn config_of(
    design: &Design,
    kind: Crossing,
) -> Option<&crate::repo::FlowConfig<CrossingConfig>> {
    match kind {
        Crossing::Cdc => design.cdc.as_ref(),
        Crossing::Rdc => design.rdc.as_ref(),
    }
}

/// One job per checker bound for the design's config of the flow `kind`,
/// in each of `contexts`. Filters choose from them.
pub fn plan(
    repo: &Repo,
    design: &Design,
    kind: Crossing,
    contexts: &[Option<&Design>],
) -> Result<Vec<Job>> {
    let cfg = config_of(design, kind)
        .map(|f| &f.config)
        .with_context(|| format!("design `{}` has no {} config", design.name, kind.name()))?;
    let core = design.core.as_deref().with_context(|| {
        format!(
            "design `{}` has no `core` to check; set it in {}",
            design.name,
            design.file.display()
        )
    })?;
    let top = design.top.as_deref().with_context(|| {
        format!(
            "design `{}` has no `top`, which a {} check elaborates by name; set it in {}",
            design.name,
            kind.title(),
            design.file.display()
        )
    })?;
    let mut jobs = Vec::new();
    for &context in contexts {
        let flow = Flow {
            kind,
            context,
            core,
            top,
        };
        jobs.extend(flows::plan_jobs(&flow, repo, design, cfg, &cfg.tool)?);
    }
    Ok(jobs)
}

impl flows::Flow for Flow<'_> {
    type Config = CrossingConfig;
    type Job = Job;

    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn roles(&self) -> &'static [Role] {
        self.kind.roles()
    }

    fn plan(
        &self,
        repo: &Repo,
        design: &Design,
        cfg: &CrossingConfig,
        tools: &Bindings,
    ) -> Result<Job> {
        let checker = tools::crossing_checker(self.kind, tools.tool(CHECKER)?, &cfg.tools)?;
        plan_job(repo, design, self, cfg, checker, tools)
    }
}

/// The output of the check step that holds what its parse function read,
/// and its file in the step's directory.
const FINDINGS: &str = "findings";
const FINDINGS_FILE: &str = "findings.json";

/// What the check step's parse function writes: what the checker found,
/// and the log to point at, named from the job's directory.
#[derive(Serialize, Deserialize)]
struct Parsed {
    log: PathBuf,
    report: CrossingReport,
}

fn plan_job(
    repo: &Repo,
    design: &Design,
    flow: &Flow,
    cfg: &CrossingConfig,
    checker: Arc<dyn CrossingChecker>,
    tools: &Bindings,
) -> Result<Job> {
    let kind = flow.kind;
    let job_design = tops::job_design(flow.context, design);
    let id = format!("{}/{job_design}@{}", kind.name(), tools.label());
    let name = format!("{}@{}", tops::dir_name(&job_design), tools.label());
    let work = repo.work_dir().join(kind.name()).join(name);

    // filelist and flatten: one flat filelist, as the core's target's tool
    // reads it.
    let mappings = tops::mappings(flow.context, design, &cfg.mappings);
    let source_manager = tools::source_manager(sources::SOURCE_MANAGER, &cfg.tools)?;
    let source_steps = sources::steps(
        source_manager.as_ref(),
        &sources::Setup {
            core: flow.core,
            target: &cfg.target,
            format: sources::FilelistFormat::Target,
            mappings: &mappings,
            top: Some(flow.top.to_owned()),
        },
        &work,
        &repo.cores_root,
    )?;
    let sources = source_steps.sources();
    let filelist = source_steps.filelist();

    let check_name = kind.name();
    let check_dir = work.join(check_name);
    // Paths are given relative to the check step's directory, where the
    // checker runs, as the filelist's are, so the run script and the
    // command are the same in every checkout, and so are their keys.
    let rel = |p: &Path| crate::tree::relative_to(p, &check_dir);
    let rels = |ps: &[PathBuf]| ps.iter().map(|p| rel(p)).collect::<Vec<_>>();
    let plan = checker.check(&CrossingRequest {
        dir: check_dir.clone(),
        script_dir: rel(&work.join("script")),
        filelist: rel(&filelist.path),
        top: flow.top.to_owned(),
        defines: cfg.defines.clone(),
        parameters: cfg.parameters.clone().into_iter().collect(),
        variables: cfg.variables.clone().into_iter().collect(),
        constraints: rels(&cfg.constraints),
        env_files: rels(&cfg.env_files),
        env_lines: cfg.env_lines.clone(),
        config_scripts: rels(&cfg.config_scripts),
        waivers: rels(&cfg.waivers),
        black_boxes: cfg.black_boxes.clone(),
        synchronizers: cfg.synchronizers.clone(),
        reset_synchronizers: cfg.reset_synchronizers.clone(),
        reset_scenarios: cfg.reset_scenarios.as_deref().map(rel),
        waves: cfg.waves,
        script: cfg.script.as_deref().map(rel),
    })?;

    let invocation = plan
        .mkdirs
        .iter()
        .fold(plan.invocation, |inv: Invocation, d| {
            inv.stage(Stage::Mkdir(check_dir.join(d)))
        });
    let mut check = Step::exec(check_name, check_dir.clone(), invocation).reads(&sources);
    for flattened in source_steps.flattened() {
        check = check.reads(&flattened);
    }
    if let Some(script) = &plan.script {
        check = check.reads(&script.artefact("script"));
    }
    for (name, path) in cfg.inputs() {
        check = check.input(&name, path);
    }
    for (name, path) in &plan.outputs {
        check = check.output(name, check_dir.join(path));
    }
    // What the checker found is parsed from its report and log once, when
    // the step completes. The judge decides from it, and the result file
    // is written from it.
    let parse: ParseFn = {
        let (checker, work) = (checker.clone(), work.clone());
        let (report, summary, logs) =
            (plan.report.clone(), plan.summary.clone(), plan.logs.clone());
        Arc::new(move |dir: &Path| {
            let log_file = tools::lint_log(dir, &logs);
            let log =
                String::from_utf8_lossy(&fs::read(&log_file).unwrap_or_default()).into_owned();
            let read = |file: &Path| {
                fs::read(dir.join(file))
                    .ok()
                    .map(|r| String::from_utf8_lossy(&r).into_owned())
            };
            let report = read(&report);
            let summary = summary.as_deref().and_then(read);
            let parsed = Parsed {
                log: log_file
                    .strip_prefix(&work)
                    .map(Path::to_owned)
                    .unwrap_or(log_file.clone()),
                report: checker.parse(report.as_deref(), summary.as_deref(), &log)?,
            };
            Ok(serde_json::to_value(parsed)?)
        })
    };
    check = check.parsed(FINDINGS, check_dir.join(FINDINGS_FILE), parse);
    check.timeout = cfg.timeout;
    check.complete_on = plan.complete_on;
    let (judge, job_dir) = (checker.judge(&cfg.fail_on), work.clone());
    check.judge = Some(Arc::new(move |j: &Judging| {
        let parsed: Parsed = match j.parsed.map(|p| serde_json::from_value(p.clone())) {
            Some(Ok(parsed)) => parsed,
            _ => return Outcome::StepError("what the checker found was not parsed".into()),
        };
        judge(&parsed.report, j.code, &job_dir.join(&parsed.log))
    }));

    let mut steps = vec![source_steps.setup, source_steps.flatten];
    steps.extend(plan.script);
    steps.push(check);
    let mut steps = crate::group::flatten(steps)?;
    flows::apply_resources(&mut steps, &cfg.resources, &[], &tools::names()?)?;

    Ok(Job {
        id,
        kind,
        design: design.qualified(),
        config: config_of(design, kind)
            .map(|f| f.file.clone())
            .unwrap_or_default(),
        context: flow
            .context
            .filter(|_| design.scope == Scope::Shared)
            .map(|top| top.name.clone()),
        work,
        steps,
        until: None,
        checker,
        fail_on: cfg.fail_on.clone(),
        attrs: flows::attrs(kind.name(), design, flow.context, tools.roles(), &cfg.tags),
    })
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolNames {
    pub checker: String,
}

/// How many findings of each level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub error: usize,
    pub warning: usize,
    pub review: usize,
    pub info: usize,
}

impl Counts {
    pub fn of(messages: &[CrossingMessage]) -> Counts {
        let mut c = Counts::default();
        for m in messages {
            match m.level {
                Level::Error => c.error += 1,
                Level::Warning => c.warning += 1,
                Level::Review => c.review += 1,
                Level::Info => c.info += 1,
            }
        }
        c
    }

    pub fn get(&self, level: Level) -> usize {
        match level {
            Level::Error => self.error,
            Level::Warning => self.warning,
            Level::Review => self.review,
            Level::Info => self.info,
        }
    }
}

/// A job's result file. The reports are made from this, never from logs.
#[derive(Serialize, Deserialize)]
pub struct CrossingResult {
    /// `dv/cdc-result/1` or `dv/rdc-result/1`: which flow it is of.
    pub schema: String,
    pub dut: String,
    /// The top a shared design was checked in the context of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub tool: ToolNames,
    /// The version of each tool the job's steps use, by the tool's name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub versions: BTreeMap<String, String>,
    pub produced_by: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub timestamp: String,
    pub job: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Whether the check step completed, so that what follows is
    /// everything the checker found. If not, there is nothing to count.
    pub checked: bool,
    /// Whether the checker wrote its report. If not, `messages` is only
    /// what its log says.
    pub reported: bool,
    /// The levels of finding that fail the design.
    pub fail_on: Vec<Level>,
    pub counts: Counts,
    /// The summary's rules, with what each counts, waived ones too.
    pub rules: Vec<CrossingRule>,
    /// What the log says, then the violations no waiver matched.
    pub messages: Vec<CrossingMessage>,
    pub steps: Vec<StepResult>,
}

impl CrossingResult {
    /// The flow it is of, from its schema.
    pub fn kind(&self) -> Crossing {
        Crossing::of_result_schema(&self.schema).unwrap_or(Crossing::Cdc)
    }
}

impl Job {
    /// What the checker found, if the check step completed in this job:
    /// what its parse function wrote, an output of the step, so a cached
    /// step has that of the run that was stored.
    fn findings(&self, reports: &[StepReport]) -> Option<CrossingReport> {
        let name = self.kind.name();
        let completed = reports
            .iter()
            .any(|r| r.name == name && matches!(r.outcome, Outcome::Passed | Outcome::Failed(_)));
        if !completed {
            return None;
        }
        let file = self.work.join(name).join(FINDINGS_FILE);
        let parsed: Parsed = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        Some(parsed.report)
    }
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
        &self.design
    }

    fn config(&self) -> &Path {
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

    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        tools: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)> {
        let worst = flows::worst(reports);
        let findings = self.findings(reports);
        let checked = findings.is_some();
        let findings = findings.unwrap_or_default();
        let result = CrossingResult {
            schema: self.kind.result_schema().to_owned(),
            dut: self.design.clone(),
            context: self.context.clone(),
            tool: ToolNames {
                checker: self.checker.name().to_owned(),
            },
            versions: flows::tool_versions(&self.steps, tools),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            tags: self.attrs.tags.clone(),
            revision: flows::git_revision(&repo.root),
            timestamp: flows::timestamp(),
            job: self.id.clone(),
            until: self.until.clone(),
            outcome: worst.label().to_owned(),
            message: worst.message().map(str::to_owned),
            checked,
            reported: findings.reported,
            fail_on: self.fail_on.clone(),
            counts: Counts::of(&findings.messages),
            rules: findings.rules,
            messages: findings.messages,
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
    use crate::flows::Job as _;
    use crate::step::{Action, Arg};

    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A repo with one top, `chip`, with the CDC and RDC configs given.
    fn repo(name: &str, cdc: &str, rdc: &str) -> (PathBuf, Repo) {
        let root = std::env::temp_dir().join(format!("doris-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        put(
            &root,
            "project.hjson",
            "{\n  schema: dv/project/1\n  configs: [\n    \"chip/**/*.hjson\"\n  ]\n}\n",
        );
        put(
            &root,
            "chip/design.hjson",
            "{\n  schema: dv/design/1\n  name: chip\n  core: lowrisc:systems:chip\n  top: chip_asic\n  scope: top\n  mappings: [\n    lowrisc:prim_generic:all\n  ]\n}\n",
        );
        put(&root, "chip/cdc/cdc.hjson", cdc);
        put(&root, "chip/rdc/rdc.hjson", rdc);
        put(&root, "chip/syn/chip.sdc", "create_clock clk\n");
        put(&root, "chip/cdc/waivers.tcl", "\n");
        put(&root, "chip/rdc/scenarios.tcl", "\n");
        put(&root, "chip/rdc/run-rdc.tcl", "\n");
        // As discovery sees it: the temp directory may be behind a symlink
        // (macOS) or a short name (Windows).
        let root = crate::sys::canonicalize(&root).unwrap();
        let (repo, diag) = Repo::discover(&root, None).unwrap();
        let errors: Vec<String> = diag.errors.iter().map(|e| format!("{e:#}")).collect();
        assert!(errors.is_empty(), "{errors:#?}");
        (root, repo.unwrap())
    }

    const CDC: &str = "{\n  schema: dv/cdc/1\n  tool: {\n    checker: meridiancdc\n  }\n  constraints: [\n    ../syn/chip.sdc\n  ]\n  waivers: [\n    waivers.tcl\n  ]\n  variables: {\n    IS_CDC_RUN: \"1\"\n  }\n  synchronizers: [\n    prim_flop_2sync\n  ]\n  timeout: \"12h\"\n  resources: {\n    cdc: {\n      memory: \"64G\"\n    }\n  }\n}\n";
    const RDC: &str = "{\n  schema: dv/rdc/1\n  tool: {\n    checker: meridianrdc\n  }\n  reset_scenarios: scenarios.tcl\n  script: run-rdc.tcl\n  tools: {\n    meridianrdc: {\n      report: REPORT/mrdc.new.rpt\n    }\n  }\n}\n";

    fn args(inv: &Invocation) -> Vec<String> {
        inv.args
            .iter()
            .map(|a| match a {
                Arg::Lit(s) => s.to_string_lossy().into_owned(),
                _ => "?".into(),
            })
            .collect()
    }

    #[test]
    fn a_cdc_job_writes_its_script_then_checks() {
        let (root, repo) = repo("cdc-plan", CDC, RDC);
        let design = &repo.designs[0];
        let jobs = plan(&repo, design, Crossing::Cdc, &[None]).unwrap();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(job.id(), "cdc/chip@meridiancdc");
        let names: Vec<&str> = job.steps().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["filelist", "flatten", "script", "cdc"]);

        let check = &job.steps()[3];
        let Action::Exec(inv) = &check.action else {
            panic!("the check runs a command")
        };
        assert_eq!(inv.program, PathBuf::from("mcdc"));
        // The script, by a path from the step's directory, where it runs.
        assert_eq!(args(inv), ["-i", "../script/run.tcl"]);
        assert_eq!(inv.tool_name(), Some("meridiancdc"));
        // It runs after the filelist, the flatten and the script steps, and
        // its key holds the files of the repo it reads.
        assert_eq!(check.deps, ["filelist", "flatten", "script"]);
        let inputs: Vec<(&str, &Path)> = check
            .inputs
            .iter()
            .map(|i| (i.name.as_str(), i.path.as_path()))
            .collect();
        assert_eq!(
            inputs,
            [
                ("constraint.0", root.join("chip/syn/chip.sdc").as_path()),
                ("waiver.0", root.join("chip/cdc/waivers.tcl").as_path()),
            ]
        );
        let outputs: Vec<&str> = check.outputs.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(outputs, ["reports", "log", "findings"]);
        assert_eq!(check.timeout, Some(Duration::from_secs(12 * 3600)));
        assert!(check.resources(16).contains_key(crate::step::MEMORY));
        assert!(inv.stage.iter().any(|s| matches!(s,
            Stage::Mkdir(d) if d == &job.work_dir().join("cdc/reports"))));

        // The script step is the plugin's callback, keyed by what it writes.
        let script_step = &job.steps()[2];
        assert_eq!(script_step.dir, job.work_dir().join("script"));
        assert!(matches!(script_step.action, Action::InProcess(_)));
        let call = script_step
            .params
            .iter()
            .find(|p| p.starts_with("call="))
            .unwrap();
        assert!(call.contains("prim_flop_2sync") && call.contains("IS_CDC_RUN"));

        // The core's syn target, with the top's mappings.
        let Action::Exec(setup) = &job.steps()[0].action else {
            panic!("the setup runs FuseSoC")
        };
        let setup = args(setup).join(" ");
        assert!(setup.contains("--target=syn"), "{setup}");
        assert!(setup.contains("lowrisc:prim_generic:all"), "{setup}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_rdc_job_with_its_own_script_has_no_script_step() {
        let (root, repo) = repo("rdc-plan", CDC, RDC);
        let jobs = plan(&repo, &repo.designs[0], Crossing::Rdc, &[None]).unwrap();
        let job = &jobs[0];
        assert_eq!(job.id(), "rdc/chip@meridianrdc");
        let names: Vec<&str> = job.steps().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["filelist", "flatten", "rdc"]);
        let Action::Exec(inv) = &job.steps()[2].action else {
            panic!("the check runs a command")
        };
        let script = crate::tree::relative_to(
            &root.join("chip/rdc/run-rdc.tcl"),
            &job.work_dir().join("rdc"),
        );
        assert_eq!(args(inv), ["-i", script.to_str().unwrap()]);
        assert!(script.starts_with(".."));
        let env: Vec<&str> = inv.env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(env.contains(&"RESET_SCENARIO_FILE") && env.contains(&"SV_FLIST"));
        let inputs: Vec<&str> = job.steps()[2]
            .inputs
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(inputs, ["reset_scenarios", "script"]);
        fs::remove_dir_all(root).unwrap();
    }

    fn result(
        repo: &Repo,
        job: &Job,
        findings: Option<&CrossingReport>,
        outcome: Outcome,
    ) -> CrossingResult {
        let dir = job.work.join(job.kind.name());
        fs::create_dir_all(&dir).unwrap();
        if let Some(report) = findings {
            let parsed = Parsed {
                log: PathBuf::from("rdc/stdout.log"),
                report: report.clone(),
            };
            fs::write(
                dir.join(FINDINGS_FILE),
                serde_json::to_vec(&parsed).unwrap(),
            )
            .unwrap();
        }
        let reports = [StepReport {
            name: job.kind.name().to_owned(),
            outcome,
            elapsed: Duration::from_secs(1),
            key: None,
            cached: false,
            timing: None,
            children: vec![],
        }];
        let (_, path) = job.write_result(repo, &reports, &ToolEnv::host()).unwrap();
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn a_result_counts_findings_by_level() {
        let (root, repo) = repo("rdc-result", CDC, RDC);
        let jobs = plan(&repo, &repo.designs[0], Crossing::Rdc, &[None]).unwrap();
        let message = |level: Level| CrossingMessage {
            category: "rdc".into(),
            level,
            rule: Some("E_RST_METASTABILITY".into()),
            text: "a -> b".into(),
        };
        let report = CrossingReport {
            reported: true,
            rules: vec![],
            messages: vec![
                message(Level::Error),
                message(Level::Review),
                message(Level::Review),
            ],
        };
        let r = result(
            &repo,
            &jobs[0],
            Some(&report),
            Outcome::Failed("found".into()),
        );
        assert_eq!(r.schema, RDC_RESULT_SCHEMA);
        assert_eq!(r.kind(), Crossing::Rdc);
        assert!(r.checked && r.reported);
        assert_eq!(
            r.counts,
            Counts {
                error: 1,
                warning: 0,
                review: 2,
                info: 0
            }
        );
        assert_eq!(r.tool.checker, "meridianrdc");

        // A check that did not complete has nothing to count, whatever an
        // earlier run left.
        let r = result(
            &repo,
            &jobs[0],
            None,
            Outcome::StepError("no licence".into()),
        );
        assert!(!r.checked);
        assert_eq!(r.counts, Counts::default());
        fs::remove_dir_all(root).unwrap();
    }
}
