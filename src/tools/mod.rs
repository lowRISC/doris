// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Tools and the capabilities they provide.
//!
//! A flow never names a tool. It names roles, each needing a capability,
//! and config binds a tool to each role. Every tool comes from a plugin
//! (see `crate::plugin`): the capability traits here are what the flows
//! call, and `wasm` implements them on a plugin.

pub mod sources;
mod wasm;

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::config::ToolOptions;
use crate::step::{Action, Arg, ExitCodes, Invocation, Judge, Outcome, Step};

/// Where each tool that is not on `PATH` is, from the `tools.NAME.path`
/// settings. Set once, before any step is planned or run.
static TOOL_PATHS: OnceLock<BTreeMap<String, PathBuf>> = OnceLock::new();

/// Say where the tools that are not on `PATH` are. Only the first call
/// counts: settings are read once per command.
pub fn set_tool_paths(paths: BTreeMap<String, PathBuf>) {
    let _ = TOOL_PATHS.set(paths);
}

/// The directories of the named tools that settings give one for, in the
/// order named.
pub fn tool_dirs<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<PathBuf> {
    match TOOL_PATHS.get() {
        Some(paths) => dirs_of(paths, names),
        None => Vec::new(),
    }
}

fn dirs_of<'a>(
    paths: &BTreeMap<String, PathBuf>,
    names: impl IntoIterator<Item = &'a str>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for name in names {
        if let Some(dir) = paths.get(name).filter(|d| !dirs.contains(d)) {
            dirs.push(dir.clone());
        }
    }
    dirs
}

/// `PATH` with `dirs` in front of `base`, or of the host's `PATH` if there
/// is no `base`. `None` if there are no `dirs`: the command sees `PATH` as
/// it is.
pub fn search_path(dirs: &[PathBuf], base: Option<&OsStr>) -> Option<OsString> {
    if dirs.is_empty() {
        return None;
    }
    let host = std::env::var_os("PATH").unwrap_or_default();
    let base = base.unwrap_or(&host);
    std::env::join_paths(dirs.iter().cloned().chain(std::env::split_paths(base))).ok()
}

/// Find a program the way `execvp` would, on `PATH` with `dirs` in front.
pub fn which_in(program: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    let names = crate::sys::executable_names(program);
    if program.components().count() > 1 {
        let found = names.iter().find(|p| is_executable(p));
        return Some(found.unwrap_or(&program.to_owned()).to_owned());
    }
    let path = search_path(dirs, None).or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&path)
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| is_executable(p))
}

pub fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| crate::sys::is_executable_meta(&m))
}

/// The host, as a tool's `probe` sees it: it can run a command and read a
/// variable. Planning never has one: the executor asks when a step's cache
/// key is worked out, so a plan is the same on every machine.
#[derive(Clone, Default)]
pub struct ToolEnv {
    /// What each command printed, or why it could not be asked, by the
    /// directories in front of `PATH` and the command. A command is run
    /// once: a tool does not change while doris runs.
    outputs: Arc<Mutex<OutputMap>>,
    /// The directories in front of `PATH` for the commands of the tool
    /// this view is for.
    dirs: Vec<PathBuf>,
}

type OutputMap = HashMap<(Vec<PathBuf>, Vec<String>), Result<String, String>>;

impl ToolEnv {
    pub fn host() -> ToolEnv {
        ToolEnv::default()
    }

    /// The host as one tool's probe sees it: with the tool's directory, if
    /// settings give it one, in front of `PATH`. Shares what was asked.
    pub fn for_tool(&self, name: &str) -> ToolEnv {
        ToolEnv {
            outputs: self.outputs.clone(),
            dirs: tool_dirs([name]),
        }
    }

    /// What `command` prints: its standard output, or its standard error if
    /// that is where it writes. An error if it can't be run or fails.
    pub fn output(&self, command: &[&str]) -> Result<String> {
        let words: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
        let key = (self.dirs.clone(), words);
        let mut outputs = self.outputs.lock().expect("no thread panics holding it");
        if let Some(known) = outputs.get(&key) {
            return known.clone().map_err(|e| anyhow!(e));
        }
        let ran = match command.split_first() {
            None => Err("no command".to_owned()),
            Some((program, args)) => {
                let found = which_in(Path::new(program), &self.dirs);
                let mut cmd = Command::new(found.unwrap_or_else(|| PathBuf::from(program)));
                if let Some(path) = search_path(&self.dirs, None) {
                    cmd.env("PATH", path);
                }
                cmd.args(args)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .map_err(|e| format!("`{}`: {e}", command.join(" ")))
                    .and_then(|o| {
                        if !o.status.success() {
                            return Err(format!("`{}`: {}", command.join(" "), o.status));
                        }
                        let text = if o.stdout.iter().all(u8::is_ascii_whitespace) {
                            o.stderr
                        } else {
                            o.stdout
                        };
                        Ok(String::from_utf8_lossy(&text).trim().to_owned())
                    })
            }
        };
        outputs.insert(key, ran.clone());
        ran.map_err(|e| anyhow!(e))
    }

    /// A variable of the host environment, if it is set to something.
    pub fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
}

/// A tool's version, as the tool reports it. A patched install that keeps
/// its version string has the patch level added by its tool module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolVersion(pub String);

/// What every tool provides.
pub trait Tool: Send + Sync {
    /// The name config binds it by, and results record.
    fn name(&self) -> &str;
    /// Find the tool and report its version, for cache keys and results.
    fn probe(&self, env: &ToolEnv) -> Result<ToolVersion>;
    /// Host variables that change the tool's results, and so are part of
    /// the cache key. The tool is given the whole host environment; only
    /// these are keyed.
    fn key_env(&self) -> &[String] {
        &[]
    }
    /// The hash of the plugin the tool comes from, which knows how to run
    /// it, and so is part of the cache key. `None` for a program doris
    /// runs itself.
    fn plugin(&self) -> Option<&str> {
        None
    }
    /// How the tool says it got no licence, if it needs one. Not keyed: it
    /// decides whether a step runs again, not what it makes.
    fn licensing(&self) -> Option<&Licensing> {
        None
    }
}

/// How a licensed tool says it could not get a licence, and how it waits for
/// one itself. See `licensing` in `wit/plugin.wit`.
#[derive(Clone, Debug)]
pub struct Licensing {
    /// Arguments that make the tool wait in the licence server's queue.
    pub queue_args: Vec<String>,
    /// Any of these in the tool's output means no licence was free.
    pub no_licence: Vec<regex::Regex>,
    /// Signals that an earlier denial on the command's stderr was resolved.
    pub licence_resumed: Vec<regex::Regex>,
    /// Logs, relative to the command's working directory, they are looked
    /// for in besides its standard output and error.
    pub logs: Vec<String>,
}

impl Licensing {
    /// Each pattern compiled, matched line by line.
    pub fn new(
        queue_args: Vec<String>,
        no_licence: &[String],
        licence_resumed: &[String],
        logs: Vec<String>,
    ) -> Result<Self> {
        let compile = |patterns: &[String]| {
            patterns
                .iter()
                .map(|p| {
                    regex::RegexBuilder::new(p)
                        .multi_line(true)
                        .build()
                        .map_err(|e| anyhow!("licensing pattern `{p}`: {e}"))
                })
                .collect::<Result<_>>()
        };
        Ok(Licensing {
            queue_args,
            no_licence: compile(no_licence)?,
            licence_resumed: compile(licence_resumed)?,
            logs,
        })
    }
}

/// A program a step runs that is no capability's tool, such as a compiler:
/// its name, and the arguments that make it print its version.
#[derive(Clone, Debug)]
pub struct Program {
    name: String,
    version_args: Vec<String>,
}

pub fn program<S: AsRef<str>>(name: &str, version_args: &[S]) -> Program {
    Program {
        name: name.to_owned(),
        version_args: version_args.iter().map(|a| a.as_ref().to_owned()).collect(),
    }
}

impl Tool for Program {
    fn name(&self) -> &str {
        &self.name
    }

    fn probe(&self, env: &ToolEnv) -> Result<ToolVersion> {
        let args: Vec<&str> = self.version_args.iter().map(String::as_str).collect();
        version_of(env, &self.name, &args)
    }
}

/// The version `program` prints when given `args`.
pub fn version_of(env: &ToolEnv, program: &str, args: &[&str]) -> Result<ToolVersion> {
    let mut command = vec![program];
    command.extend(args);
    env.output(&command).map(ToolVersion)
}

/// A kind of work tools do, behind tool-neutral requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    Simulator,
    ReferenceModel,
    CoverageReporter,
    Linter,
    /// A source manager, such as FuseSoC: what turns a core into a file
    /// list. See [`sources`].
    Sources,
    /// A checker of clock domain crossings, such as Meridian CDC.
    CdcChecker,
    /// A checker of reset domain crossings, such as Meridian RDC.
    RdcChecker,
}

/// Every tool a plugin provides, by the name config binds it by.
pub fn names() -> Result<Vec<String>> {
    Ok(crate::plugin::registry()?
        .plugins()
        .iter()
        .map(|p| p.name.clone())
        .collect())
}

impl Capability {
    /// What a message calls a tool with the capability.
    pub fn label(self) -> &'static str {
        match self {
            Capability::Simulator => "simulator",
            Capability::ReferenceModel => "reference model",
            Capability::CoverageReporter => "coverage reporter",
            Capability::Linter => "linter",
            Capability::Sources => "source manager",
            Capability::CdcChecker => "CDC checker",
            Capability::RdcChecker => "RDC checker",
        }
    }

    /// The tools with the capability, by the name config binds them by, in
    /// the order of their plugins.
    pub fn tools(self) -> Result<Vec<String>> {
        Ok(crate::plugin::registry()?
            .plugins()
            .iter()
            .filter(|p| p.capabilities().contains(&self))
            .map(|p| p.name.clone())
            .collect())
    }

    /// The plugin of the tool `name`, unless it is no tool with the
    /// capability.
    pub fn check(self, name: &str) -> Result<Arc<crate::plugin::Plugin>> {
        let registry = crate::plugin::registry()?;
        if let Some(plugin) = registry
            .get(name)
            .filter(|p| p.capabilities().contains(&self))
        {
            return Ok(plugin.clone());
        }
        bail!(
            "unknown {what} `{name}`; known {what}s: {}",
            self.tools()?.join(", "),
            what = self.label()
        )
    }
}

/// Coverage wanted from a simulator.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    #[serde(default)]
    pub code: bool,
    #[serde(default)]
    pub functional: bool,
    /// Scopes (modules) to collect coverage in. Empty means the tool default.
    #[serde(default)]
    pub scopes: Vec<String>,
}

/// Something a simulator can do that not every simulator can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimFeature {
    CodeCoverage,
    Coverage,
    Waves,
    Dpi,
    Uvm,
}

impl SimFeature {
    pub fn label(self) -> &'static str {
        match self {
            SimFeature::Coverage => "functional coverage",
            SimFeature::CodeCoverage => "code coverage",
            SimFeature::Waves => "waves",
            SimFeature::Dpi => "DPI",
            SimFeature::Uvm => "UVM",
        }
    }
}

/// What a simulator supports. A flow checks it when it plans, so a job that
/// asks for more fails before anything runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimFeatures {
    pub code_coverage: bool,
    pub coverage: bool,
    pub waves: bool,
    pub dpi: bool,
    pub uvm: bool,
}

impl SimFeatures {
    pub fn has(&self, feature: SimFeature) -> bool {
        match feature {
            SimFeature::Coverage => self.coverage,
            SimFeature::CodeCoverage => self.code_coverage,
            SimFeature::Waves => self.waves,
            SimFeature::Dpi => self.dpi,
            SimFeature::Uvm => self.uvm,
        }
    }
}

/// Compile and elaborate a filelist into a snapshot. Tool-neutral.
pub struct SimBuild {
    pub cocotb_root: Option<PathBuf>,
    pub dir: PathBuf,
    /// The directory of the step `SimBuildPlan::prepare` gives, if the
    /// simulator has one.
    pub prepare_dir: PathBuf,
    pub filelist: PathBuf,
    pub top: String,
    pub defines: Vec<String>,
    /// Values for parameters of the top module, by name.
    pub parameters: Vec<(String, String)>,
    /// C and C++ sources of DPI code that the filelist does not name.
    pub dpi: Vec<PathBuf>,
    pub uvm: bool,
    pub coverage: Option<Coverage>,
    /// Build so that a run can record waves.
    pub waves: bool,
}

impl SimBuild {
    /// The features the request needs of a simulator.
    pub fn needs(&self) -> Vec<SimFeature> {
        let wanted = [
            (
                self.coverage.as_ref().is_some_and(|c| c.functional),
                SimFeature::Coverage,
            ),
            (
                self.coverage.as_ref().is_some_and(|c| c.code),
                SimFeature::CodeCoverage,
            ),
            (self.waves, SimFeature::Waves),
            (!self.dpi.is_empty(), SimFeature::Dpi),
            (self.uvm, SimFeature::Uvm),
        ];
        wanted
            .into_iter()
            .filter_map(|(wanted, f)| wanted.then_some(f))
            .collect()
    }
}

/// An error naming `job` and the first feature `req` needs that `sim` does
/// not have.
pub fn check_features(job: &str, sim: &dyn Simulator, req: &SimBuild) -> Result<()> {
    let features = sim.features();
    match req.needs().into_iter().find(|f| !features.has(*f)) {
        None => Ok(()),
        Some(missing) => bail!(
            "job `{job}` needs {} from its simulator, and `{}` has none",
            missing.label(),
            sim.name()
        ),
    }
}

pub struct SimBuildPlan {
    /// A step to run before the build, in `SimBuild::prepare_dir`, for a
    /// simulator that builds from sources doris writes. It needs the
    /// filelist, and the build needs it.
    pub prepare: Option<Step>,
    pub invocation: Invocation,
    /// What a later run needs from the build directory.
    pub snapshot: PathBuf,
    /// The simulator's own log of the build, if it writes one: a debug
    /// output of the step.
    pub log: Option<PathBuf>,
}

/// Run a snapshot from a build. Tool-neutral.
pub struct SimRun {
    pub dir: PathBuf,
    pub build_dir: PathBuf,
    pub uvm_test: Option<String>,
    /// Native RNG seed when the caller owns seed selection.
    pub seed: Option<u32>,
    pub coverage: bool,
    /// Record waves. The build must have been asked for them too.
    pub waves: bool,
    pub env: Vec<(String, Arg)>,
}

/// The coverage a simulator run collected.
pub struct CoverageDb {
    /// The whole database, which the run writes.
    pub dir: PathBuf,
    /// This run's data in it, which a coverage reporter loads.
    pub run: PathBuf,
}

pub struct SimRunPlan {
    pub invocation: Invocation,
    /// The simulator's own log file. `None` if it only writes to standard
    /// output, which the step keeps.
    pub log: Option<PathBuf>,
    /// The coverage database the run writes, if coverage was asked for.
    pub coverage: Option<CoverageDb>,
    /// The waves the run writes, if they were asked for.
    pub waves: Option<PathBuf>,
}

pub trait Simulator: Tool {
    /// What the simulator supports.
    fn features(&self) -> SimFeatures;
    /// The format of the coverage databases its runs write.
    /// The format of the coverage databases its runs write, such as
    /// `Cadence`. A reporter reads one format, its own vendor's, so it only
    /// pairs with the simulators that write it.
    fn coverage_format(&self) -> String;
    /// Filelist to snapshot.
    fn build(&self, req: &SimBuild) -> Result<SimBuildPlan>;
    /// Snapshot to log, coverage and waves.
    fn run(&self, req: &SimRun) -> Result<SimRunPlan>;
}

/// Report on the coverage one simulator run collected. Tool-neutral.
pub struct CoverageReport {
    pub dir: PathBuf,
    /// The run's data, from `CoverageDb::run`.
    pub database: PathBuf,
    /// Additional databases from the same build for a merged report.
    pub merge: Option<Vec<PathBuf>>,
}

pub struct CoverageReportPlan {
    /// A reporting tool to run, or the plugin reading the database itself.
    pub action: Action,
    /// What the step is keyed by beyond its action, such as the plugin
    /// that reads the database.
    pub params: Vec<(String, String)>,
    /// The reports written, by name. They are the step's outputs.
    pub outputs: Vec<(String, PathBuf)>,
    /// Decides the step's outcome, for a reporter whose exit code doesn't.
    pub judge: Option<Judge>,
}

/// The coverage of one scope a reporter summarises, such as a module with
/// covergroups.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoverageScope {
    pub name: String,
    /// The average of the scope's covergroups, in percent, as the reporter
    /// works it out.
    pub average: f64,
    /// Bins covered.
    pub covered: u32,
    /// Bins in all.
    pub total: u32,
}

pub trait CoverageReporter: Tool {
    /// The format of the databases it reads.
    fn reads(&self) -> String;
    fn report(&self, req: &CoverageReport) -> Result<CoverageReportPlan>;
    /// The report in the step's directory that `parse` reads. It is one of
    /// the step's outputs, so a cached step still has it.
    fn summary(&self) -> String;
    /// The reports worth a link from the job's page: what the link says and
    /// the file, relative to the step's directory.
    fn files(&self) -> Vec<(String, String)>;
    /// The coverage of each scope, from the content of the summary.
    fn parse(&self, summary: &str) -> Vec<CoverageScope>;
}

/// An error naming `job` unless `reporter` reads the databases `sim`
/// writes.
pub fn check_pairing(
    job: &str,
    sim: &dyn Simulator,
    reporter: &dyn CoverageReporter,
) -> Result<()> {
    let (written, read) = (sim.coverage_format(), reporter.reads());
    if written == read {
        return Ok(());
    }
    bail!(
        "job `{job}` pairs simulator `{}` with coverage reporter `{}`: `{}` writes {} coverage \
         databases, and `{}` only reads {} ones",
        sim.name(),
        reporter.name(),
        sim.name(),
        written,
        reporter.name(),
        read
    )
}
/// The parts of a RISC-V ISA string a reference model cares about.
#[derive(Clone, Copy, Debug)]
pub struct Isa {
    pub xlen: u32,
    pub compressed: bool,
    pub cheri: bool,
}

impl Isa {
    /// Parse an ISA string the way TestRIG does, such as `rv64icxcheri`.
    pub fn parse(arch: &str) -> Result<Isa> {
        let lower = arch.to_ascii_lowercase();
        let mut parts = lower.split(['_', 'z', 'x']).filter(|p| !p.is_empty());
        let base = parts.next().unwrap_or_default();
        let xlen = match base.get(..4) {
            Some("rv32") => 32,
            Some("rv64") => 64,
            _ => bail!("ISA string `{arch}` must start with rv32 or rv64"),
        };
        let std_ext = &base[4..];
        Ok(Isa {
            xlen,
            compressed: std_ext.contains('c'),
            cheri: parts.any(|p| p == "cheri"),
        })
    }
}

pub struct ModelBuild {
    pub dir: PathBuf,
    pub source: PathBuf,
    pub isa: Isa,
}

pub struct ModelBuildPlan {
    pub invocation: Invocation,
    pub binary: PathBuf,
}

/// Serve RVFI-DII on a port.
pub struct ModelServe {
    pub dir: PathBuf,
    pub binary: PathBuf,
    pub isa: Isa,
    pub misaligned: bool,
    pub port: Arg,
}

pub trait ReferenceModel: Tool {
    fn build(&self, req: &ModelBuild) -> Result<ModelBuildPlan>;
    fn serve(&self, req: &ModelServe) -> Result<Invocation>;
}

/// Lint the sources a flattened FuseSoC filelist names. Tool-neutral.
pub struct LintRequest {
    pub dir: PathBuf,
    pub filelist: PathBuf,
    /// The flag file the flatten step writes for the `verible` and
    /// `ascentlint` formats, relative to the lint step's directory. Empty
    /// for any other.
    pub flag_file: PathBuf,
    /// The design's top module, if its design file names one. Otherwise the
    /// top is the one the core's target gives.
    pub top: Option<String>,
}

pub struct LintPlan {
    pub invocation: Invocation,
    /// The exit codes of a linter that ran to the end. Linters exit non-zero
    /// when they find something.
    pub complete_on: ExitCodes,
    /// Decides the step's outcome from the messages parsed from the
    /// linter's logs, its exit code and the log to point at.
    pub judge: LintJudge,
}

/// A linter's verdict from what it reported: a judge on parsed results.
pub type LintJudge = Arc<dyn Fn(&[LintMessage], i32, &Path) -> Outcome + Send + Sync>;

/// The log of a lint step in `dir` to point at: the first of `logs` with
/// something in it, or the first.
pub fn lint_log(dir: &Path, logs: &[String]) -> PathBuf {
    logs.iter()
        .map(|l| dir.join(l))
        .find(|l| std::fs::metadata(l).is_ok_and(|m| m.len() > 0))
        .unwrap_or_else(|| dir.join(logs.first().map_or("stdout.log", String::as_str)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

/// One thing a linter reported, whichever linter it was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintMessage {
    pub severity: Severity,
    /// The linter's name for the check, such as Verilator's `WIDTHEXPAND`.
    /// `None` for a message that belongs to no rule, such as a syntax error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// The source file, as the linter named it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    pub text: String,
}

/// Errors and warnings in `messages`.
pub fn lint_counts(messages: &[LintMessage]) -> (usize, usize) {
    let errors = messages
        .iter()
        .filter(|m| m.severity == Severity::Error)
        .count();
    (errors, messages.len() - errors)
}

/// The content of the log files `logs` of a lint step in `dir`, one after
/// the other. A log that is missing reads as empty.
pub fn read_logs(dir: &Path, logs: &[String]) -> String {
    let mut text = String::new();
    for name in logs {
        let bytes = std::fs::read(dir.join(name)).unwrap_or_default();
        text.push_str(&String::from_utf8_lossy(&bytes));
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

pub trait Linter: Tool {
    /// The file list the linter reads.
    fn backend(&self) -> sources::FilelistFormat;
    fn lint(&self, req: &LintRequest) -> Result<LintPlan>;
    /// The log files in the lint step's directory that `parse` reads. They
    /// are the step's outputs, so a cached step still has them.
    fn logs(&self) -> Vec<String>;
    /// What the linter reported, from the content of its logs.
    fn parse(&self, log: &str) -> Result<Vec<LintMessage>>;
}

/// What a source manager's setup step is asked for.
pub struct SourcesSetup {
    pub dir: PathBuf,
    pub core: String,
    /// The core's target, such as `default` or `lint`.
    pub target: String,
    pub format: sources::FilelistFormat,
    /// Cores to prefer where a virtual core has several providers.
    pub mappings: Vec<String>,
    /// The project's cores roots.
    pub roots: Vec<PathBuf>,
}

pub struct SourcesSetupPlan {
    pub invocation: Invocation,
    /// What the setup writes, which the flatten step reads.
    pub work: PathBuf,
    /// What the step's key holds the content of, by name.
    pub inputs: Vec<(String, PathBuf)>,
}

/// What a source manager's flatten step is asked for.
pub struct SourcesFlatten {
    pub dir: PathBuf,
    /// The setup's work.
    pub work: PathBuf,
    pub format: sources::FilelistFormat,
    /// Replaces the top module of the core's target.
    pub top: Option<String>,
}

pub struct SourcesFlattenPlan {
    /// The plugin's callback.
    pub action: Action,
    /// What the step is keyed by beyond its action: the plugin, and what it
    /// was asked.
    pub params: Vec<(String, String)>,
    /// What it writes, by name: `filelist`, `flags` for Verible and
    /// AscentLint, and `script` for AscentLint.
    pub outputs: Vec<(String, PathBuf)>,
}

/// A source manager: what turns a design's core into a file list. The
/// flows build its steps with [`sources::steps`].
pub trait Sources: Tool {
    fn setup(&self, req: &SourcesSetup) -> Result<SourcesSetupPlan>;
    fn flatten(&self, req: &SourcesFlatten) -> Result<SourcesFlattenPlan>;
}

/// Which crossings a checker checks: clock domains, or reset domains.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Crossing {
    Cdc,
    Rdc,
}

impl Crossing {
    /// The flow's name.
    pub fn name(self) -> &'static str {
        match self {
            Crossing::Cdc => "cdc",
            Crossing::Rdc => "rdc",
        }
    }

    /// The capability a checker of this kind has.
    pub fn capability(self) -> Capability {
        match self {
            Crossing::Cdc => Capability::CdcChecker,
            Crossing::Rdc => Capability::RdcChecker,
        }
    }
}

/// How serious a crossing checker's finding is. A review is one a person
/// must look at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Review,
    Warning,
    Error,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Review => "review",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

/// A violation in a crossing checker's report, or an error or warning in
/// its log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossingMessage {
    /// What it is about, such as `cdc`, `sdc` or `setup`, or `flow` for the
    /// run itself.
    pub category: String,
    pub level: Level,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    pub text: String,
}

/// A rule of a crossing checker's summary, with its counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossingRule {
    pub name: String,
    pub category: String,
    pub level: Level,
    pub total: u64,
    /// Those no waiver matched.
    pub new: u64,
    pub waived: u64,
}

/// What a crossing checker found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossingReport {
    /// Whether it wrote its report. If not, `rules` is empty and
    /// `messages` is what its log says.
    pub reported: bool,
    pub rules: Vec<CrossingRule>,
    pub messages: Vec<CrossingMessage>,
}

/// Check the crossings of the design a flattened filelist names.
/// Tool-neutral. Paths are relative to the check step's directory, `dir`,
/// which is absolute, as the paths in the filelist are.
#[derive(Clone, Debug, Default)]
pub struct CrossingRequest {
    pub dir: PathBuf,
    /// The directory of the step that writes the run script.
    pub script_dir: PathBuf,
    pub filelist: PathBuf,
    pub top: String,
    pub defines: Vec<String>,
    pub parameters: Vec<(String, String)>,
    /// Tcl variables the run script sets first.
    pub variables: Vec<(String, String)>,
    pub constraints: Vec<PathBuf>,
    pub env_files: Vec<PathBuf>,
    pub env_lines: Vec<String>,
    pub config_scripts: Vec<PathBuf>,
    pub waivers: Vec<PathBuf>,
    pub black_boxes: Vec<String>,
    pub synchronizers: Vec<String>,
    pub reset_synchronizers: Vec<String>,
    pub reset_scenarios: Option<PathBuf>,
    pub waves: bool,
    /// The project's own run script.
    pub script: Option<PathBuf>,
}

/// A crossing checker's verdict from what it found, its exit code and the
/// log to point at.
pub type CrossingJudge = Arc<dyn Fn(&CrossingReport, i32, &Path) -> Outcome + Send + Sync>;

pub struct CrossingPlan {
    /// The step that writes the run script, in the request's `script_dir`,
    /// with its output `script`. None for the project's own script.
    pub script: Option<Step>,
    pub invocation: Invocation,
    pub complete_on: ExitCodes,
    /// The report the parse reads the findings from, relative to the step's
    /// directory.
    pub report: PathBuf,
    /// The report the parse reads each rule's counts from, if not `report`.
    pub summary: Option<PathBuf>,
    /// The logs the parse reads the first of that has something in it.
    pub logs: Vec<String>,
    /// What a person wants of the step, by name, relative to its directory.
    pub outputs: Vec<(String, PathBuf)>,
    /// Directories made before the command starts, relative to the step's
    /// directory.
    pub mkdirs: Vec<PathBuf>,
}

pub trait CrossingChecker: Tool {
    fn check(&self, req: &CrossingRequest) -> Result<CrossingPlan>;
    /// What it found, from its report and summary, if it wrote them, and
    /// its log.
    fn parse(
        &self,
        report: Option<&str>,
        summary: Option<&str>,
        log: &str,
    ) -> Result<CrossingReport>;
    /// A judge of what it found that fails on a finding of a level in
    /// `fail_on`.
    fn judge(&self, fail_on: &[Level]) -> CrossingJudge;
}

/// The crossing checker `name` of the kind `kind`, with the options a flow
/// config's `tools` gives it.
pub fn crossing_checker(
    kind: Crossing,
    name: &str,
    opts: &ToolOptions,
) -> Result<Arc<dyn CrossingChecker>> {
    Ok(Arc::new(tool(kind.capability(), name, opts)?))
}

/// The source manager `name`, with the options a flow config's `tools`
/// gives it.
pub fn source_manager(name: &str, opts: &ToolOptions) -> Result<Arc<dyn Sources>> {
    Ok(Arc::new(tool(Capability::Sources, name, opts)?))
}

/// The plugin of the tool `name` as `capability`, with the options a flow
/// config's `tools` gives it.
fn tool(capability: Capability, name: &str, opts: &ToolOptions) -> Result<wasm::PluginTool> {
    let plugin = capability.check(name)?;
    wasm::PluginTool::new(plugin, opts.json(name), capability)
}

/// The linter `name`, with the options a flow config's `tools` gives it.
pub fn linter(name: &str, opts: &ToolOptions) -> Result<Arc<dyn Linter>> {
    Ok(Arc::new(tool(Capability::Linter, name, opts)?))
}

/// The resource pools of the commercial tools, which their plugins name:
/// each command of one holds one of its pool, a licence.
pub fn licence_pools() -> Result<Vec<String>> {
    let mut pools: Vec<String> = Vec::new();
    for plugin in crate::plugin::registry()?.plugins() {
        for pool in &plugin.licence_pools {
            if !pools.contains(pool) {
                pools.push(pool.clone());
            }
        }
    }
    Ok(pools)
}

/// The most commands of one commercial tool that run at once unless its
/// pool is given a size: one per CPU thread, and no more than 16, to go
/// easy on a site's licences.
pub fn licence_pool_size(cpus: u64) -> u64 {
    cpus.clamp(1, 16)
}

/// The simulator `name`, with the options a flow config's `tools` gives it.
pub fn simulator(name: &str, opts: &ToolOptions) -> Result<Arc<dyn Simulator>> {
    Ok(Arc::new(tool(Capability::Simulator, name, opts)?))
}

/// The coverage reporter `name`, with the options a flow config's `tools`
/// gives it.
pub fn coverage_reporter(name: &str, opts: &ToolOptions) -> Result<Arc<dyn CoverageReporter>> {
    Ok(Arc::new(tool(Capability::CoverageReporter, name, opts)?))
}

/// The name of the reporter a job uses when config binds none: the first
/// whose plugin reads the databases its simulator writes, in the order of
/// the plugins. None reads them is an error.
pub fn default_reporter(format: &str) -> Result<String> {
    for name in Capability::CoverageReporter.tools()? {
        let reporter = coverage_reporter(&name, &ToolOptions::default())?;
        if reporter.reads() == format {
            return Ok(name);
        }
    }
    bail!("no coverage reporter reads {format} coverage databases")
}

/// The reference model `name`, with the options a flow config's `tools`
/// gives it.
pub fn reference_model(name: &str, opts: &ToolOptions) -> Result<Arc<dyn ReferenceModel>> {
    Ok(Arc::new(tool(Capability::ReferenceModel, name, opts)?))
}

/// The capabilities the tool `name` provides: none if no plugin is for a
/// tool of that name.
pub fn capabilities(name: &str) -> Vec<Capability> {
    crate::plugin::registry()
        .ok()
        .and_then(|r| r.get(name))
        .map(|p| p.capabilities())
        .unwrap_or_default()
}

/// An error if `opts` is not a table the tool `name` takes.
pub fn check_options(name: &str, opts: &ToolOptions) -> Result<()> {
    let plugin = crate::plugin::registry()?
        .get(name)
        .with_context(|| format!("no tool is named `{name}`"))?;
    let checked = plugin.call(None, |c| {
        let (t, store) = c.tool()?;
        t.call_check_options(store, &opts.json(name))
    })?;
    checked.map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tools_directory_is_only_in_front_of_path_for_that_tool() {
        let paths = BTreeMap::from([
            ("verilator".to_owned(), PathBuf::from("/opt/verilator/bin")),
            ("xcelium".to_owned(), PathBuf::from("/eda/xcelium/bin")),
        ]);
        assert_eq!(
            dirs_of(&paths, ["verilator"]),
            [PathBuf::from("/opt/verilator/bin")]
        );
        // A command that uses no tool with a directory sees PATH as it is.
        assert!(dirs_of(&paths, ["sail", "fusesoc"]).is_empty());
        assert_eq!(search_path(&[], None), None);
        let path = search_path(
            &dirs_of(&paths, ["xcelium"]),
            Some(&std::env::join_paths(["/usr/bin", "/bin"]).unwrap()),
        )
        .unwrap();
        assert_eq!(
            path,
            std::env::join_paths(["/eda/xcelium/bin", "/usr/bin", "/bin"]).unwrap()
        );
    }

    #[test]
    fn parses_isa() {
        let isa = Isa::parse("rv64icxcheri").unwrap();
        assert_eq!(isa.xlen, 64);
        assert!(isa.compressed);
        assert!(isa.cheri);
        let isa = Isa::parse("rv32i").unwrap();
        assert_eq!(isa.xlen, 32);
        assert!(!isa.compressed);
        assert!(!isa.cheri);
        assert!(Isa::parse("x86").is_err());
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    /// A simulator with no features, to ask too much of.
    struct Bare;

    impl Tool for Bare {
        fn name(&self) -> &str {
            "bare"
        }

        fn probe(&self, env: &ToolEnv) -> Result<ToolVersion> {
            version_of(env, "doris-no-such-program", &["--version"])
        }
    }

    impl Simulator for Bare {
        fn features(&self) -> SimFeatures {
            SimFeatures {
                dpi: true,
                ..SimFeatures::default()
            }
        }

        fn coverage_format(&self) -> String {
            "Verilator".into()
        }

        fn build(&self, _req: &SimBuild) -> Result<SimBuildPlan> {
            bail!("not built")
        }

        fn run(&self, _req: &SimRun) -> Result<SimRunPlan> {
            bail!("not run")
        }
    }

    fn request() -> SimBuild {
        SimBuild {
            cocotb_root: None,
            dir: "/w/build".into(),
            prepare_dir: "/w/instrument".into(),
            filelist: "/w/flatten/filelist.f".into(),
            top: "tb".into(),
            defines: vec![],
            parameters: vec![],
            dpi: vec!["/r/model.cc".into()],
            uvm: false,
            coverage: None,
            waves: false,
        }
    }

    #[test]
    fn a_missing_feature_names_the_job_and_the_feature() {
        check_features("testrig/core@bare", &Bare, &request()).unwrap();
        let coverage = SimBuild {
            coverage: Some(Coverage {
                code: false,
                functional: true,
                scopes: vec![],
            }),
            waves: true,
            ..request()
        };
        assert_eq!(
            coverage.needs(),
            [SimFeature::Coverage, SimFeature::Waves, SimFeature::Dpi]
        );
        assert_eq!(
            check_features("testrig/core@bare", &Bare, &coverage)
                .unwrap_err()
                .to_string(),
            "job `testrig/core@bare` needs functional coverage from its simulator, and `bare` \
             has none"
        );
        let uvm = SimBuild {
            uvm: true,
            ..request()
        };
        assert_eq!(
            check_features("testrig/core@bare", &Bare, &uvm)
                .unwrap_err()
                .to_string(),
            "job `testrig/core@bare` needs UVM from its simulator, and `bare` has none"
        );
        for name in Capability::Simulator.tools().unwrap() {
            let sim = simulator(&name, &ToolOptions::default()).unwrap();
            if name == "vcs" {
                check_features(
                    "j",
                    sim.as_ref(),
                    &SimBuild {
                        uvm: true,
                        dpi: vec![],
                        ..request()
                    },
                )
                .unwrap();
                // The default request includes DPI. Ask for each unsupported
                // feature by itself so an earlier diagnostic cannot mask it.
                for (feature, req) in [
                    (SimFeature::Dpi, request()),
                    (
                        SimFeature::Waves,
                        SimBuild {
                            waves: true,
                            dpi: vec![],
                            ..request()
                        },
                    ),
                    (
                        SimFeature::Coverage,
                        SimBuild {
                            coverage: coverage.coverage.clone(),
                            dpi: vec![],
                            ..request()
                        },
                    ),
                ] {
                    assert_eq!(req.needs(), [feature]);
                    assert_eq!(
                        check_features("j", sim.as_ref(), &req)
                            .unwrap_err()
                            .to_string(),
                        format!(
                            "job `j` needs {} from its simulator, and `vcs` has none",
                            feature.label()
                        )
                    );
                }
            } else {
                check_features("j", sim.as_ref(), &coverage).unwrap();
            }
        }
    }

    #[test]
    fn a_reporter_only_pairs_with_its_own_simulators() {
        let opts = ToolOptions::default();
        let xcelium = simulator("xcelium", &opts).unwrap();
        let verilator = simulator("verilator", &opts).unwrap();
        let imc = coverage_reporter("imc", &opts).unwrap();
        check_pairing("j", xcelium.as_ref(), imc.as_ref()).unwrap();
        assert_eq!(
            check_pairing("testrig/core@verilator", verilator.as_ref(), imc.as_ref())
                .unwrap_err()
                .to_string(),
            "job `testrig/core@verilator` pairs simulator `verilator` with coverage reporter \
             `imc`: `verilator` writes Verilator coverage databases, and `imc` only reads \
             Cadence ones"
        );
        // With none bound, a job has the reporter of its simulator.
        for name in Capability::Simulator.tools().unwrap() {
            let sim = simulator(&name, &opts).unwrap();
            if name == "vcs" {
                assert!(!sim.features().coverage);
                assert!(default_reporter(&sim.coverage_format()).is_err());
                continue;
            }
            let reporter =
                coverage_reporter(&default_reporter(&sim.coverage_format()).unwrap(), &opts)
                    .unwrap();
            check_pairing("j", sim.as_ref(), reporter.as_ref()).unwrap();
        }
    }

    #[test]
    fn a_tool_is_known_by_its_capability() {
        assert_eq!(
            capabilities("verilator"),
            [Capability::Simulator, Capability::Linter]
        );
        assert!(capabilities("unknown_sim").is_empty());
        assert_eq!(capabilities("vcs"), [Capability::Simulator]);
        assert_eq!(
            Capability::Linter
                .check("xcelium")
                .err()
                .unwrap()
                .to_string(),
            "unknown linter `xcelium`; known linters: verilator, verible, slang, ascentlint"
        );
    }

    #[test]
    #[cfg(unix)] // Runs `sh`, `echo`, `true` and `false`, which Windows does not have.
    fn a_probe_asks_the_host_once_and_fails_for_a_missing_tool() {
        let env = ToolEnv::host();
        assert!(Bare.probe(&env).is_err());
        assert!(Bare.key_env().is_empty());
        let echo = program("echo", &["1.2.3"]);
        assert_eq!(echo.probe(&env).unwrap(), ToolVersion("1.2.3".into()));
        assert_eq!(echo.name(), "echo");
        assert_eq!(env.outputs.lock().unwrap().len(), 2);
        echo.probe(&env).unwrap();
        assert_eq!(env.outputs.lock().unwrap().len(), 2);
    }
}

#[cfg(test)]
mod licence_tests {
    use super::*;

    #[test]
    fn a_licence_pool_is_the_cpu_threads_up_to_16() {
        assert_eq!(licence_pool_size(8), 8);
        assert_eq!(licence_pool_size(16), 16);
        assert_eq!(licence_pool_size(128), 16);
        assert_eq!(
            licence_pools().unwrap(),
            [
                "xcelium",
                "ascentlint",
                "meridiancdc",
                "meridianrdc",
                "imc",
                "vcs"
            ]
        );
    }
}
