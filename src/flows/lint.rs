// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Lint: a linter checks a design's RTL, as FuseSoC's `lint` target of its
//! core describes it. See the book's "Lint" chapter.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{RoleTools, ToolOptions, de_duration, resolve_path};
use crate::exec::StepReport;
use crate::flows::{self, Bindings, Role, StepResult, step_results};
use crate::repo::{Design, Repo, Scope};
use crate::step::{Judging, Outcome, ParseFn, Step};
use crate::tools::{
    self, Capability, LintMessage, LintRequest, Linter, Severity, ToolEnv, lint_counts, sources,
};
use crate::tops;

pub mod report;

pub const SCHEMA: &str = "dv/lint/1";

pub const RESULT_SCHEMA: &str = "dv/lint-result/1";

/// A lint config file, conventionally `lint.hjson`. It belongs to the design
/// whose `design.hjson` is nearest above it, and lints that design's `core`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintConfig {
    /// Checked by `config::load` before the rest is parsed.
    #[allow(dead_code)]
    pub schema: String,
    /// The tool for each role: `linter`, a name or a list of names. Each
    /// linter lints the design in a job of its own. A role left out has the
    /// project file's `tool.lint`.
    #[serde(default)]
    pub tool: RoleTools,
    /// Options for a tool, by its name, then the step it is used in.
    #[serde(default)]
    pub tools: ToolOptions,
    /// The target of the design's core that describes a lint build: its
    /// filesets, with the waiver files of the linter, its top module and the
    /// linter's options.
    #[serde(default = "default_target")]
    pub target: String,
    /// Cores to prefer where a virtual core has several providers, such as
    /// `lowrisc:prim_generic:all`: FuseSoC's `--mapping`.
    #[serde(default)]
    pub mappings: Vec<String>,
    /// Wall-clock limit for the lint step, such as `"30m"`.
    #[serde(default, deserialize_with = "de_duration")]
    pub timeout: Option<Duration>,
    /// What steps hold from the resource pools, by step name: `threads`,
    /// `memory` and `disk`.
    #[serde(default)]
    pub resources: crate::config::Resources,
    /// Labels for the design's lint jobs, added to the design file's.
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_target() -> String {
    "lint".to_owned()
}

/// The flow's name, on the command line and in the project file's `tool`.
pub const NAME: &str = "lint";

const LINTER: &str = "linter";

/// Lint has one role: the linter.
pub const ROLES: &[Role] = &[Role {
    name: LINTER,
    capability: Capability::Linter,
    optional: false,
}];

impl LintConfig {
    /// Checks the types can't express: that a linter is bound, each once,
    /// and is known, given the project file's `tool.lint`. Run at load
    /// time, so mistakes are found by `doris validate` rather than when a
    /// job is planned.
    pub fn validate(&self, defaults: Option<&RoleTools>) -> Result<()> {
        flows::bound(NAME, ROLES, &self.tool, defaults)?;
        crate::config::check_tags(&self.tags)?;
        self.tools.check(NAME, &[Capability::Linter])
    }

    /// The linters the config itself binds, in order.
    #[cfg(test)]
    pub fn linters(&self) -> Vec<String> {
        let bound = flows::bound(NAME, ROLES, &self.tool, None).unwrap();
        bound.into_iter().flat_map(|(_, tools)| tools).collect()
    }
}

/// The lint flow, for one design in one context: a top whose mappings the
/// design is resolved with, or `None` for the design on its own.
pub struct Lint<'a> {
    context: Option<&'a Design>,
    /// The design's RTL core.
    core: &'a str,
}

const LINT_STEP: &str = "lint";

pub struct Job {
    id: String,
    design: String,
    /// The lint config file.
    config: PathBuf,
    /// The top a shared design is linted in the context of, if any.
    context: Option<String>,
    work: PathBuf,
    steps: Vec<Step>,
    /// The step the job was cut short at with `--until`, if it was.
    until: Option<String>,
    linter: Arc<dyn Linter>,
    attrs: crate::select::Attrs,
}

/// One job per linter bound for the design's lint config, in each of
/// `contexts`: a top whose mappings the design is resolved with, or `None`
/// for the design on its own. Filters choose from them.
pub fn plan(repo: &Repo, design: &Design, contexts: &[Option<&Design>]) -> Result<Vec<Job>> {
    let cfg = design
        .lint
        .as_ref()
        .map(|f| &f.config)
        .with_context(|| format!("design `{}` has no lint config", design.name))?;
    let core = design.core.as_deref().with_context(|| {
        format!(
            "design `{}` has no `core` to lint; set it in {}",
            design.name,
            design.file.display()
        )
    })?;
    let mut jobs = Vec::new();
    for &context in contexts {
        let flow = Lint { context, core };
        jobs.extend(flows::plan_jobs(&flow, repo, design, cfg, &cfg.tool)?);
    }
    Ok(jobs)
}

impl flows::Flow for Lint<'_> {
    type Config = LintConfig;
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
        cfg: &LintConfig,
        tools: &Bindings,
    ) -> Result<Job> {
        let linter = tools::linter(tools.tool(LINTER)?, &cfg.tools)?;
        plan_job(repo, design, self.context, cfg, self.core, linter, tools)
    }
}

fn plan_job(
    repo: &Repo,
    design: &Design,
    context: Option<&Design>,
    cfg: &LintConfig,
    core: &str,
    linter: Arc<dyn Linter>,
    tools: &Bindings,
) -> Result<Job> {
    // `[TOP/]DESIGN@LINTER`: the job ID without the flow. The job's
    // directory has the same name, with a `.` for the `/`.
    let job_design = tops::job_design(context, design);
    let id = format!("lint/{job_design}@{}", tools.label());
    let name = format!("{}@{}", tops::dir_name(&job_design), tools.label());
    let work = repo.work_dir().join("lint").join(name);
    let dir = |step: &str| work.join(step);

    // filelist: the source manager's files for the linter, then flatten:
    // one argument file.
    let mappings = tops::mappings(context, design, &cfg.mappings);
    let source_manager = tools::source_manager(sources::SOURCE_MANAGER, &cfg.tools)?;
    let source_steps = sources::steps(
        source_manager.as_ref(),
        &sources::Setup {
            core,
            target: &cfg.target,
            format: linter.backend(),
            mappings: &mappings,
            top: design.top.clone(),
        },
        &work,
        &repo.cores_root,
    )?;
    // The filelist only names the sources. They are the filelist step's
    // output, so the lint step reads both.
    let sources = source_steps.sources();
    let filelist = source_steps.filelist();
    let flags = source_steps.flags();

    // lint: the linter, on the sources the filelist step copied.
    let lint_dir = dir(LINT_STEP);
    let lint = linter.lint(&LintRequest {
        dir: lint_dir.clone(),
        filelist: filelist.path.clone(),
        // Relative to the lint step's directory, as the paths in the list are.
        flag_file: flags
            .as_ref()
            .map(|f| crate::tree::relative_to(&f.path, &lint_dir))
            .unwrap_or_default(),
        top: design.top.clone(),
    })?;
    // Everything the flatten step wrote: the list, and the flag file and
    // script of a linter that has them.
    let mut lint_step = Step::exec(LINT_STEP, lint_dir.clone(), lint.invocation).reads(&sources);
    for flattened in source_steps.flattened() {
        lint_step = lint_step.reads(&flattened);
    }
    // The logs are outputs, for a person to read: a cached step has the
    // logs of the run that was stored.
    let logs = linter.logs();
    for log in &logs {
        lint_step = lint_step.output(log, lint_dir.join(log));
    }
    // The linter's messages are parsed from its logs once, when the step
    // completes, with files named from the job's directory. The judge
    // decides from them, and the result file is written from them.
    let parse: ParseFn = {
        let (linter, work, sources) = (linter.clone(), work.clone(), sources.path.clone());
        Arc::new(move |dir: &Path| {
            let parsed = Parsed {
                log: job_relative(&tools::lint_log(dir, &logs), dir, &work),
                messages: parse_messages(linter.as_ref(), &logs, dir, &sources, &work)?,
            };
            Ok(serde_json::to_value(parsed)?)
        })
    };
    lint_step = lint_step.parsed(MESSAGES, lint_dir.join(MESSAGES_FILE), parse);
    lint_step.timeout = cfg.timeout;
    lint_step.complete_on = lint.complete_on;
    let (judge, job_dir) = (lint.judge, work.clone());
    lint_step.judge = Some(Arc::new(move |j: &Judging| {
        let parsed: Parsed = match j.parsed.map(|p| serde_json::from_value(p.clone())) {
            Some(Ok(parsed)) => parsed,
            _ => return Outcome::StepError("the linter's messages were not parsed".into()),
        };
        judge(&parsed.messages, j.code, &job_dir.join(&parsed.log))
    }));

    // Composite steps become their children before anything names a step.
    let mut steps =
        crate::group::flatten(vec![source_steps.setup, source_steps.flatten, lint_step])?;
    flows::apply_resources(&mut steps, &cfg.resources, &[], &crate::tools::names()?)?;

    Ok(Job {
        id,
        design: design.qualified(),
        config: design
            .lint
            .as_ref()
            .map(|f| f.file.clone())
            .unwrap_or_default(),
        // A top's own design names its top already.
        context: context
            .filter(|_| design.scope == Scope::Shared)
            .map(|top| top.name.clone()),
        work,
        steps,
        until: None,
        linter,
        attrs: flows::attrs(NAME, design, context, tools.roles(), &cfg.tags),
    })
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolNames {
    pub linter: String,
}

/// A job's result file. The reports are made from this, never from logs.
#[derive(Serialize, Deserialize)]
pub struct LintResult {
    pub schema: String,
    pub dut: String,
    /// The top a shared design was linted in the context of: its mappings
    /// chose the cores the design's virtual cores resolved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub tool: ToolNames,
    /// The version of each tool the job's steps use, by the tool's name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub versions: BTreeMap<String, String>,
    pub produced_by: String,
    /// The job's tags: the design file's, then the lint config's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub timestamp: String,
    pub job: String,
    /// Set when the job was stopped early with `--until`: the result covers
    /// only the steps up to this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Whether the lint step completed, so that `messages` is everything
    /// the linter reported. If not, there is nothing to count.
    pub linted: bool,
    pub errors: usize,
    pub warnings: usize,
    /// What the linter reported, in the order it reported it. Waived
    /// messages are not here: the linter does not report them.
    pub messages: Vec<LintMessage>,
    pub steps: Vec<StepResult>,
}

impl LintResult {
    /// How many messages each rule has, most first. Messages with no rule
    /// are counted together under their severity.
    pub fn by_rule(&self) -> Vec<(Severity, Option<&str>, usize)> {
        let mut counts: Vec<(Severity, Option<&str>, usize)> = Vec::new();
        for m in &self.messages {
            let rule = m.rule.as_deref();
            match counts
                .iter_mut()
                .find(|(s, r, _)| *s == m.severity && *r == rule)
            {
                Some((_, _, n)) => *n += 1,
                None => counts.push((m.severity, rule, 1)),
            }
        }
        // Errors first, then by count. The sort is stable, so rules with
        // the same count stay in the order they were first reported.
        counts.sort_by_key(|(s, _, n)| (*s != Severity::Error, std::cmp::Reverse(*n)));
        counts
    }
}

/// The output of the lint step that holds what its parse function read
/// from the linter's logs, and its file in the step's directory.
const MESSAGES: &str = "messages";
const MESSAGES_FILE: &str = "messages.json";

/// What the lint step's parse function writes: the linter's messages, and
/// the log to point at, named from the job's directory.
#[derive(Serialize, Deserialize)]
struct Parsed {
    log: PathBuf,
    messages: Vec<LintMessage>,
}

/// What the linter reported in the logs in `lint_dir`.
///
/// The linter names files relative to the lint step's directory. They are
/// rewritten relative to the job's directory, `work`, where a report can
/// link to them, and which is the same in every checkout. A linter that
/// names a file by its name only, as AscentLint's report does, names the
/// source of that name in `sources`, the directory the filelist step copied
/// them to, if there is one; with none or several, the name is left as it is.
fn parse_messages(
    linter: &dyn Linter,
    logs: &[String],
    lint_dir: &Path,
    sources: &Path,
    work: &Path,
) -> Result<Vec<LintMessage>> {
    let log = tools::read_logs(lint_dir, logs);
    let mut messages = linter.parse(&log)?;
    let mut by_name = None;
    for m in &mut messages {
        if let Some(file) = &mut m.file {
            *file = job_file(file, lint_dir, sources, work, &mut by_name);
        }
    }
    Ok(messages)
}

/// `file`, as a linter running in `lint_dir` named it, relative to `work`.
/// `by_name` is every file in `sources` by its name, found the first time
/// a bare name needs it.
fn job_file(
    file: &Path,
    lint_dir: &Path,
    sources: &Path,
    work: &Path,
    by_name: &mut Option<HashMap<OsString, Vec<PathBuf>>>,
) -> PathBuf {
    if !is_bare_name(file) || lint_dir.join(file).exists() {
        return job_relative(file, lint_dir, work);
    }
    let by_name = by_name.get_or_insert_with(|| files_by_name(sources));
    match file
        .file_name()
        .and_then(|n| by_name.get(n))
        .map(Vec::as_slice)
    {
        Some([source]) => job_relative(source, lint_dir, work),
        _ => file.to_owned(),
    }
}

/// Whether `file` is a file's name and nothing else.
fn is_bare_name(file: &Path) -> bool {
    let mut parts = file.components();
    matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// Every file below `dir`, by its name.
fn files_by_name(dir: &Path) -> HashMap<OsString, Vec<PathBuf>> {
    let mut found: HashMap<OsString, Vec<PathBuf>> = HashMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(path),
                Ok(_) => found.entry(entry.file_name()).or_default().push(path),
                Err(_) => {}
            }
        }
    }
    found
}

impl Job {
    /// What the linter reported, if the lint step completed in this job, or
    /// `None` if it did not: the messages its parse function wrote. They
    /// are an output of the step, so a cached step has those of the run
    /// that was stored.
    fn messages(&self, reports: &[StepReport]) -> Option<Vec<LintMessage>> {
        let completed = reports.iter().any(|r| {
            r.name == LINT_STEP && matches!(r.outcome, Outcome::Passed | Outcome::Failed(_))
        });
        if !completed {
            return None;
        }
        let file = self.work.join(LINT_STEP).join(MESSAGES_FILE);
        let parsed: Parsed = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        Some(parsed.messages)
    }
}

/// `file`, as a linter running in `step_dir` named it, relative to
/// `job_dir`. A file outside the job's directory is left as it was named.
fn job_relative(file: &Path, step_dir: &Path, job_dir: &Path) -> PathBuf {
    resolve_path(step_dir, file)
        .strip_prefix(job_dir)
        .map(Path::to_owned)
        .unwrap_or_else(|_| file.to_owned())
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

    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        tools: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)> {
        let worst = flows::worst(reports);
        let messages = self.messages(reports);
        let linted = messages.is_some();
        let messages = messages.unwrap_or_default();
        let (errors, warnings) = lint_counts(&messages);
        let result = LintResult {
            schema: RESULT_SCHEMA.to_owned(),
            dut: self.design.clone(),
            context: self.context.clone(),
            tool: ToolNames {
                linter: self.linter.name().to_owned(),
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
            linted,
            errors,
            warnings,
            messages,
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
    fn files_are_named_from_the_job_directory() {
        let job = Path::new("/w/lint/aes");
        let rel = |f: &str| job_relative(Path::new(f), &job.join("lint"), job);
        assert_eq!(
            rel("../filelist/work/src/aes_0/rtl/aes.sv"),
            Path::new("filelist/work/src/aes_0/rtl/aes.sv")
        );
        // Outside the job's directory: as the linter named it.
        assert_eq!(rel("/opt/lib/prim.sv"), Path::new("/opt/lib/prim.sv"));
        assert_eq!(rel("../../../x.sv"), Path::new("../../../x.sv"));
    }

    #[test]
    fn a_bare_name_is_the_one_source_of_that_name() {
        let job = std::env::temp_dir().join(format!("doris-lint-names-{}", std::process::id()));
        let sources = job.join("filelist/work");
        let lint = job.join("lint");
        for f in [
            "src/a_0/rtl/a.sv",
            "src/b_0/rtl/pkg.sv",
            "src/c_0/rtl/pkg.sv",
        ] {
            let f = sources.join(f);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, "").unwrap();
        }
        fs::create_dir_all(&lint).unwrap();
        fs::write(lint.join("here.sv"), "").unwrap();
        let mut by_name = None;
        let mut named = |f: &str| job_file(Path::new(f), &lint, &sources, &job, &mut by_name);
        assert_eq!(named("a.sv"), Path::new("filelist/work/src/a_0/rtl/a.sv"));
        // Two sources of the name, or none: left as the linter named it.
        assert_eq!(named("pkg.sv"), Path::new("pkg.sv"));
        assert_eq!(named("gone.sv"), Path::new("gone.sv"));
        // A file in the lint step's directory is that file.
        assert_eq!(named("here.sv"), Path::new("lint/here.sv"));
        assert_eq!(
            named("../filelist/work/src/c_0/rtl/pkg.sv"),
            Path::new("filelist/work/src/c_0/rtl/pkg.sv")
        );
        fs::remove_dir_all(&job).unwrap();
    }
}
