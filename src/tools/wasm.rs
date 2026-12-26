// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! A tool that a plugin provides, as the capability traits the flows use.
//!
//! The plugin builds plans from requests, and this turns what it returns
//! into doris's own types: an invocation, or a step that calls back into
//! the plugin when it runs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};

use super::{
    Capability, CoverageDb, CoverageReport, CoverageReportPlan, CoverageReporter, CoverageScope,
    CrossingChecker, CrossingJudge, CrossingMessage, CrossingPlan, CrossingReport, CrossingRequest,
    CrossingRule, Isa, Level, LintJudge, LintMessage, LintPlan, LintRequest, Linter, ModelBuild,
    ModelBuildPlan, ModelServe, ReferenceModel, Severity, SimBuild, SimBuildPlan, SimFeatures,
    SimRun, SimRunPlan, Simulator, Sources, SourcesFlatten, SourcesFlattenPlan, SourcesSetup,
    SourcesSetupPlan, Tool, ToolEnv, ToolVersion, program, sources::FilelistFormat,
};
use crate::plugin::{
    Plugin, Scope, coverage_reporter as cov, crossing_checker as xc, linter as lint,
    reference_model as model, simulator as sim, sources as src, tool, types,
};
use crate::step::{
    Action, Arg, ExitCodes, HostEnv, Invocation, Judge, Judging, Outcome, Precheck, Stage, Step,
    Threads,
};

/// A plugin's tool with one capability, and the options a flow config
/// gives it.
#[derive(Clone)]
pub struct PluginTool {
    plugin: Arc<Plugin>,
    /// The tool's `tools.<name>` table, as JSON.
    options: String,
    capability: Capability,
    key_env: Vec<String>,
}

impl PluginTool {
    /// The tool of `plugin` as `capability`, with `options`.
    pub fn new(plugin: Arc<Plugin>, options: String, capability: Capability) -> Result<Self> {
        let wanted = match capability {
            Capability::Simulator => tool::Capability::Simulator,
            Capability::ReferenceModel => tool::Capability::ReferenceModel,
            Capability::CoverageReporter => tool::Capability::CoverageReporter,
            Capability::Linter => tool::Capability::Linter,
            Capability::Sources => tool::Capability::Sources,
            Capability::CdcChecker => tool::Capability::CdcChecker,
            Capability::RdcChecker => tool::Capability::RdcChecker,
        };
        // A table the plugin doesn't take is an error before anything is
        // planned with it.
        let (checked, key_env) = plugin.call(None, |c| {
            let (t, store) = c.tool()?;
            let checked = t.call_check_options(&mut *store, &options)?;
            Ok((checked, t.call_key_env(store, &options, wanted)?))
        })?;
        checked.map_err(|e| anyhow!("tools.{}: {e}", plugin.name))?;
        Ok(PluginTool {
            plugin,
            options,
            capability,
            key_env,
        })
    }

    /// Run the plugin's callback `call` in the step's directory `dir`.
    fn run(&self, call: &str, dir: &Path) -> Result<()> {
        let done = self.plugin.call(Some(Scope::of_step(dir)), |c| {
            let (t, store) = c.tool()?;
            t.call_run(store, &self.options, &call.to_owned(), &text(dir))
        })?;
        done.map_err(|e| anyhow!("plugin `{}`: {e}", self.plugin.name))
    }

    /// A step that runs the plugin's callback `call`. The plugin is not
    /// part of doris, so what it is and what it was asked are its params.
    fn callback_step(&self, name: &str, dir: PathBuf, call: String) -> Step {
        let action = self.callback(call.clone());
        Step::with_action(name, dir, action)
            .param("plugin", &self.plugin.hash)
            .param("call", &call)
    }

    fn callback(&self, call: String) -> Action {
        let tool = self.clone();
        Action::InProcess(Box::new(move |dir| tool.run(&call, dir)))
    }

    /// A judge that asks the plugin, which reads what it needs from the
    /// step's directory.
    fn judge(&self, call: String) -> Judge {
        let tool = self.clone();
        Arc::new(move |j: &Judging| {
            let judging = tool::Judging {
                code: j.code,
                dir: text(j.dir),
            };
            tool.plugin
                .call(Some(Scope::of_step(j.dir)), |c| {
                    let (t, store) = c.tool()?;
                    t.call_judge(store, &tool.options, &call, &judging)
                })
                .map_or_else(|e| Outcome::StepError(format!("{e:#}")), outcome)
        })
    }

    fn invocation(&self, inv: types::Invocation) -> Invocation {
        let mut out = Invocation::new(inv.program)
            .args(inv.args.into_iter().map(arg))
            .threads(match inv.threads {
                types::Threads::Count(n) => Threads::Count(n),
                types::Threads::All => Threads::All,
            });
        for v in inv.env {
            out = out.env(&v.name, arg(v.value));
        }
        if let Some(cwd) = inv.cwd {
            out = out.cwd(cwd);
        }
        for s in inv.stage {
            out = out.stage(match s {
                types::Stage::Mkdir(d) => Stage::Mkdir(d.into()),
                types::Stage::Symlink(l) => Stage::Symlink {
                    target: l.target.into(),
                    link: l.link.into(),
                },
                types::Stage::CopyTree(t) => Stage::CopyTree {
                    from: t.from.into(),
                    to: t.to.into(),
                },
            });
        }
        out = out.needs(inv.needs);
        for e in inv.host_env {
            out = out.host_env(match e {
                types::HostEnv::PrependDirs(p) => HostEnv::PrependDirs {
                    var: p.var,
                    dirs: p.dirs.into_iter().map(PathBuf::from).collect(),
                },
                types::HostEnv::PrependOutput(p) => HostEnv::PrependOutput {
                    var: p.var,
                    command: p.command,
                },
            });
        }
        for t in inv.tools {
            out = match t {
                types::ToolUse::Tool => out.tool(self.clone()),
                types::ToolUse::Program(p) => out.tool(program(&p.name, &p.version_args)),
            };
        }
        for r in inv.resources {
            out = out.resource(&r.pool, r.amount);
        }
        for p in inv.prechecks {
            out = out.precheck(match p {
                types::Precheck::Program(p) => Precheck::Program(p.into()),
                types::Precheck::Version(v) => Precheck::Version {
                    tool: v.tool,
                    at_least: v.at_least,
                },
                types::Precheck::Env(v) => Precheck::Env(v),
                types::Precheck::File(f) => Precheck::File(f.into()),
                types::Precheck::Command(c) => Precheck::Command(c),
            });
        }
        out
    }

    /// What the plugin returned, or its error, named.
    fn planned<T>(&self, r: Result<Result<T, String>>) -> Result<T> {
        r?.map_err(|e| anyhow!("{} `{}`: {e}", self.capability.label(), self.plugin.name))
    }
}

/// A path as the interface has it: text, with `/` between its parts on
/// every OS. Plugins are WebAssembly, whose paths are Unix paths: one with
/// `\` in it would be a single name to them. Windows reads `C:/x/y` as
/// `C:\x\y`.
fn text(p: &Path) -> String {
    String::from_utf8_lossy(&crate::sys::path_bytes(p)).into_owned()
}

fn arg(a: types::Arg) -> Arg {
    match a {
        types::Arg::Lit(s) => Arg::Lit(OsString::from(s)),
        types::Arg::Port(p) => Arg::Port(p),
        types::Arg::Threads(p) => Arg::Threads(p),
    }
}

fn wit_arg(a: &Arg) -> types::Arg {
    match a {
        Arg::Lit(s) => types::Arg::Lit(s.to_string_lossy().into_owned()),
        Arg::Port(p) => types::Arg::Port(p.clone()),
        Arg::Threads(p) => types::Arg::Threads(p.clone()),
    }
}

fn exit_codes(c: types::ExitCodes) -> ExitCodes {
    match c {
        types::ExitCodes::Only(codes) => ExitCodes::Only(codes),
        types::ExitCodes::Any => ExitCodes::Any,
    }
}

fn outcome(o: types::Outcome) -> Outcome {
    match o {
        types::Outcome::Passed => Outcome::Passed,
        types::Outcome::Failed(m) => Outcome::Failed(m),
        types::Outcome::StepError(m) => Outcome::StepError(m),
        types::Outcome::SetupError(m) => Outcome::SetupError(m),
        types::Outcome::Skipped => Outcome::Skipped,
    }
}

fn lint_message(m: types::LintMessage) -> LintMessage {
    LintMessage {
        severity: match m.severity {
            types::Severity::Error => Severity::Error,
            types::Severity::Warning => Severity::Warning,
        },
        rule: m.rule,
        file: m.file.map(PathBuf::from),
        line: m.line,
        column: m.column,
        text: m.text,
    }
}

fn wit_lint_message(m: &LintMessage) -> types::LintMessage {
    types::LintMessage {
        severity: match m.severity {
            Severity::Error => types::Severity::Error,
            Severity::Warning => types::Severity::Warning,
        },
        rule: m.rule.clone(),
        file: m.file.as_deref().map(text),
        line: m.line,
        column: m.column,
        text: m.text.clone(),
    }
}

fn isa(isa: &Isa) -> model::Isa {
    model::Isa {
        xlen: isa.xlen,
        compressed: isa.compressed,
        cheri: isa.cheri,
    }
}

impl Tool for PluginTool {
    fn name(&self) -> &str {
        &self.plugin.name
    }

    fn probe(&self, env: &ToolEnv) -> Result<ToolVersion> {
        let from = self.plugin.call(None, |c| {
            let (t, store) = c.tool()?;
            t.call_probe(store, &self.options)
        })?;
        match from {
            tool::VersionFrom::Command(command) => {
                let words: Vec<&str> = command.iter().map(String::as_str).collect();
                env.output(&words).map(ToolVersion)
            }
            tool::VersionFrom::Version(v) => Ok(ToolVersion(v)),
        }
    }

    fn key_env(&self) -> &[String] {
        &self.key_env
    }

    fn plugin(&self) -> Option<&str> {
        Some(&self.plugin.hash)
    }

    fn licensing(&self) -> Option<&crate::tools::Licensing> {
        self.plugin.licensing.as_ref()
    }
}

impl Linter for PluginTool {
    fn backend(&self) -> FilelistFormat {
        self.plugin
            .call(None, |c| {
                let (l, store) = c.linter()?;
                l.call_backend(store, &self.options)
            })
            .map_or(FilelistFormat::Target, format)
    }

    fn lint(&self, req: &LintRequest) -> Result<LintPlan> {
        let request = lint::LintRequest {
            dir: text(&req.dir),
            filelist: text(&req.filelist),
            flag_file: text(&req.flag_file),
            top: req.top.clone(),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (l, store) = c.linter()?;
            l.call_lint(store, &self.options, &request)
        }))?;
        let tool = self.clone();
        let judge: LintJudge = Arc::new(move |messages, code, log| {
            let messages: Vec<types::LintMessage> = messages.iter().map(wit_lint_message).collect();
            tool.plugin
                .call(None, |c| {
                    let (l, store) = c.linter()?;
                    l.call_judge(store, &tool.options, &messages, code, &text(log))
                })
                .map_or_else(|e| Outcome::StepError(format!("{e:#}")), outcome)
        });
        Ok(LintPlan {
            invocation: self.invocation(plan.invocation),
            complete_on: exit_codes(plan.complete_on),
            judge,
        })
    }

    fn logs(&self) -> Vec<String> {
        self.plugin
            .call(None, |c| {
                let (l, store) = c.linter()?;
                l.call_logs(store, &self.options)
            })
            .unwrap_or_default()
    }

    fn parse(&self, log: &str) -> Result<Vec<LintMessage>> {
        let messages = self.plugin.call(None, |c| {
            let (l, store) = c.linter()?;
            l.call_parse(store, &self.options, log)
        })?;
        Ok(messages.into_iter().map(lint_message).collect())
    }
}

impl Simulator for PluginTool {
    fn features(&self) -> SimFeatures {
        let features = self.plugin.call(None, |c| {
            let (s, store) = c.simulator()?;
            s.call_features(store, &self.options)
        });
        features.map_or(SimFeatures::default(), |f| SimFeatures {
            coverage: f.coverage,
            code_coverage: f.code_coverage,
            waves: f.waves,
            dpi: f.dpi,
            uvm: f.uvm,
        })
    }

    fn coverage_format(&self) -> String {
        self.plugin
            .call(None, |c| {
                let (s, store) = c.simulator()?;
                s.call_coverage_format(store, &self.options)
            })
            .unwrap_or_default()
    }

    fn build(&self, req: &SimBuild) -> Result<SimBuildPlan> {
        let request = sim::BuildRequest {
            cocotb_root: req.cocotb_root.as_deref().map(text),
            dir: text(&req.dir),
            prepare_dir: text(&req.prepare_dir),
            filelist: text(&req.filelist),
            top: req.top.clone(),
            defines: req.defines.clone(),
            parameters: req
                .parameters
                .iter()
                .map(|(name, value)| sim::Parameter {
                    name: name.clone(),
                    value: value.clone(),
                })
                .collect(),
            dpi: req.dpi.iter().map(|p| text(p)).collect(),
            uvm: req.uvm,
            coverage: req.coverage.as_ref().map(|c| sim::Coverage {
                functional: c.functional,
                code: c.code,
                scopes: c.scopes.clone(),
            }),
            waves: req.waves,
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (s, store) = c.simulator()?;
            s.call_build(store, &self.options, &request)
        }))?;
        let prepare = plan.prepare.map(|p| {
            let mut step = self.callback_step(&p.name, req.prepare_dir.clone(), p.call);
            for o in p.outputs {
                step = step.output(&o.name, o.path);
            }
            step
        });
        Ok(SimBuildPlan {
            prepare,
            invocation: self.invocation(plan.invocation),
            snapshot: plan.snapshot.into(),
            log: plan.log.map(PathBuf::from),
        })
    }

    fn run(&self, req: &SimRun) -> Result<SimRunPlan> {
        let request = sim::RunRequest {
            dir: text(&req.dir),
            build_dir: text(&req.build_dir),
            uvm_test: req.uvm_test.clone(),
            seed: req.seed,
            coverage: req.coverage,
            waves: req.waves,
            env: req
                .env
                .iter()
                .map(|(name, value)| types::EnvVar {
                    name: name.clone(),
                    value: wit_arg(value),
                })
                .collect(),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (s, store) = c.simulator()?;
            s.call_run(store, &self.options, &request)
        }))?;
        Ok(SimRunPlan {
            invocation: self.invocation(plan.invocation),
            log: plan.log.map(PathBuf::from),
            coverage: plan.coverage.map(|db| CoverageDb {
                dir: db.dir.into(),
                run: db.run.into(),
            }),
            waves: plan.waves.map(PathBuf::from),
        })
    }
}

impl CoverageReporter for PluginTool {
    fn reads(&self) -> String {
        self.plugin
            .call(None, |c| {
                let (r, store) = c.coverage_reporter()?;
                r.call_reads(store, &self.options)
            })
            .unwrap_or_default()
    }

    fn report(&self, req: &CoverageReport) -> Result<CoverageReportPlan> {
        let request = cov::ReportRequest {
            dir: text(&req.dir),
            database: text(&req.database),
            merge: req
                .merge
                .as_ref()
                .map(|paths| paths.iter().map(|p| text(p)).collect()),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (r, store) = c.coverage_reporter()?;
            r.call_report(store, &self.options, &request)
        }))?;
        let (action, params) = match plan.action {
            cov::ReportAction::Exec(inv) => (Action::Exec(self.invocation(inv)), vec![]),
            cov::ReportAction::Call(call) => (
                self.callback(call.clone()),
                vec![
                    ("plugin".to_owned(), self.plugin.hash.clone()),
                    ("call".to_owned(), call),
                ],
            ),
        };
        Ok(CoverageReportPlan {
            action,
            params,
            outputs: plan
                .outputs
                .into_iter()
                .map(|o| (o.name, PathBuf::from(o.path)))
                .collect(),
            judge: plan.judge.map(|call| self.judge(call)),
        })
    }

    fn summary(&self) -> String {
        self.plugin
            .call(None, |c| {
                let (r, store) = c.coverage_reporter()?;
                r.call_summary(store, &self.options)
            })
            .unwrap_or_default()
    }

    fn files(&self) -> Vec<(String, String)> {
        self.plugin
            .call(None, |c| {
                let (r, store) = c.coverage_reporter()?;
                r.call_files(store, &self.options)
            })
            .map(|files| files.into_iter().map(|f| (f.label, f.path)).collect())
            .unwrap_or_default()
    }

    fn parse(&self, summary: &str) -> Vec<CoverageScope> {
        self.plugin
            .call(None, |c| {
                let (r, store) = c.coverage_reporter()?;
                r.call_parse(store, &self.options, summary)
            })
            .map(|scopes| {
                scopes
                    .into_iter()
                    .map(|s| CoverageScope {
                        name: s.name,
                        average: s.average,
                        covered: s.covered,
                        total: s.total,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl ReferenceModel for PluginTool {
    fn build(&self, req: &ModelBuild) -> Result<ModelBuildPlan> {
        let request = model::BuildRequest {
            dir: text(&req.dir),
            source: text(&req.source),
            isa: isa(&req.isa),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (m, store) = c.reference_model()?;
            m.call_build(store, &self.options, &request)
        }))?;
        Ok(ModelBuildPlan {
            invocation: self.invocation(plan.invocation),
            binary: plan.binary.into(),
        })
    }

    fn serve(&self, req: &ModelServe) -> Result<Invocation> {
        let request = model::ServeRequest {
            dir: text(&req.dir),
            binary: text(&req.binary),
            isa: isa(&req.isa),
            misaligned: req.misaligned,
            port: wit_arg(&req.port),
        };
        let inv = self.planned(self.plugin.call(None, |c| {
            let (m, store) = c.reference_model()?;
            m.call_serve(store, &self.options, &request)
        }))?;
        Ok(self.invocation(inv))
    }
}

impl Sources for PluginTool {
    fn setup(&self, req: &SourcesSetup) -> Result<SourcesSetupPlan> {
        let request = src::SetupRequest {
            dir: text(&req.dir),
            core: req.core.clone(),
            target: req.target.clone(),
            format: wit_format(req.format),
            mappings: req.mappings.clone(),
            roots: req.roots.iter().map(|r| text(r)).collect(),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (s, store) = c.sources()?;
            s.call_setup(store, &self.options, &request)
        }))?;
        Ok(SourcesSetupPlan {
            invocation: self.invocation(plan.invocation),
            work: plan.work.into(),
            inputs: plan
                .inputs
                .into_iter()
                .map(|i| (i.name, PathBuf::from(i.path)))
                .collect(),
        })
    }

    fn flatten(&self, req: &SourcesFlatten) -> Result<SourcesFlattenPlan> {
        let request = src::FlattenRequest {
            dir: text(&req.dir),
            work: text(&req.work),
            format: wit_format(req.format),
            top: req.top.clone(),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (s, store) = c.sources()?;
            s.call_flatten(store, &self.options, &request)
        }))?;
        Ok(SourcesFlattenPlan {
            action: self.callback(plan.call.clone()),
            params: vec![
                ("plugin".to_owned(), self.plugin.hash.clone()),
                ("call".to_owned(), plan.call),
            ],
            outputs: plan
                .outputs
                .into_iter()
                .map(|o| (o.name, PathBuf::from(o.path)))
                .collect(),
        })
    }
}

fn crossing_level(l: xc::CrossingLevel) -> Level {
    match l {
        xc::CrossingLevel::Info => Level::Info,
        xc::CrossingLevel::Review => Level::Review,
        xc::CrossingLevel::Warning => Level::Warning,
        xc::CrossingLevel::Error => Level::Error,
    }
}

fn wit_crossing_level(l: Level) -> xc::CrossingLevel {
    match l {
        Level::Info => xc::CrossingLevel::Info,
        Level::Review => xc::CrossingLevel::Review,
        Level::Warning => xc::CrossingLevel::Warning,
        Level::Error => xc::CrossingLevel::Error,
    }
}

fn crossing_report(r: xc::CrossingReport) -> CrossingReport {
    CrossingReport {
        reported: r.reported,
        rules: r
            .rules
            .into_iter()
            .map(|r| CrossingRule {
                name: r.name,
                category: r.category,
                level: crossing_level(r.level),
                total: r.total,
                new: r.new,
                waived: r.waived,
            })
            .collect(),
        messages: r
            .messages
            .into_iter()
            .map(|m| CrossingMessage {
                category: m.category,
                level: crossing_level(m.level),
                rule: m.rule,
                text: m.text,
            })
            .collect(),
    }
}

fn wit_crossing_report(r: &CrossingReport) -> xc::CrossingReport {
    xc::CrossingReport {
        reported: r.reported,
        rules: r
            .rules
            .iter()
            .map(|r| xc::CrossingRule {
                name: r.name.clone(),
                category: r.category.clone(),
                level: wit_crossing_level(r.level),
                total: r.total,
                new: r.new,
                waived: r.waived,
            })
            .collect(),
        messages: r
            .messages
            .iter()
            .map(|m| xc::CrossingMessage {
                category: m.category.clone(),
                level: wit_crossing_level(m.level),
                rule: m.rule.clone(),
                text: m.text.clone(),
            })
            .collect(),
    }
}

impl CrossingChecker for PluginTool {
    fn check(&self, req: &CrossingRequest) -> Result<CrossingPlan> {
        let texts = |paths: &[PathBuf]| paths.iter().map(|p| text(p)).collect::<Vec<_>>();
        let pairs = |pairs: &[(String, String)]| pairs.to_vec();
        let request = xc::CrossingRequest {
            dir: text(&req.dir),
            script_dir: text(&req.script_dir),
            filelist: text(&req.filelist),
            top: req.top.clone(),
            defines: req.defines.clone(),
            parameters: pairs(&req.parameters)
                .into_iter()
                .map(|(name, value)| xc::CrossingParameter { name, value })
                .collect(),
            variables: pairs(&req.variables)
                .into_iter()
                .map(|(name, value)| xc::TclVariable { name, value })
                .collect(),
            constraints: texts(&req.constraints),
            env_files: texts(&req.env_files),
            env_lines: req.env_lines.clone(),
            config_scripts: texts(&req.config_scripts),
            waivers: texts(&req.waivers),
            black_boxes: req.black_boxes.clone(),
            synchronizers: req.synchronizers.clone(),
            reset_synchronizers: req.reset_synchronizers.clone(),
            reset_scenarios: req.reset_scenarios.as_deref().map(text),
            waves: req.waves,
            script: req.script.as_deref().map(text),
        };
        let plan = self.planned(self.plugin.call(None, |c| {
            let (x, store) = c.crossing_checker()?;
            x.call_check(store, &self.options, &request)
        }))?;
        // The request names the script step's directory from the check
        // step's, as the script names it; the step itself is where it is.
        let script_dir = crate::config::resolve_path(&req.dir, &req.script_dir);
        let script = plan.script.map(|s| {
            self.callback_step("script", script_dir.clone(), s.call)
                .output("script", script_dir.join(s.file))
        });
        Ok(CrossingPlan {
            script,
            invocation: self.invocation(plan.invocation),
            complete_on: exit_codes(plan.complete_on),
            report: plan.report.into(),
            summary: plan.summary.map(PathBuf::from),
            logs: plan.logs,
            outputs: plan
                .outputs
                .into_iter()
                .map(|o| (o.name, PathBuf::from(o.path)))
                .collect(),
            mkdirs: plan.mkdirs.into_iter().map(PathBuf::from).collect(),
        })
    }

    fn parse(
        &self,
        report: Option<&str>,
        summary: Option<&str>,
        log: &str,
    ) -> Result<CrossingReport> {
        let parsed = self.plugin.call(None, |c| {
            let (x, store) = c.crossing_checker()?;
            x.call_parse(store, &self.options, report, summary, log)
        })?;
        parsed
            .map(crossing_report)
            .map_err(|e| anyhow!("{} `{}`: {e}", self.capability.label(), self.plugin.name))
    }

    fn judge(&self, fail_on: &[Level]) -> CrossingJudge {
        let tool = self.clone();
        let fail_on: Vec<xc::CrossingLevel> =
            fail_on.iter().copied().map(wit_crossing_level).collect();
        Arc::new(move |report, code, log| {
            let report = wit_crossing_report(report);
            tool.plugin
                .call(None, |c| {
                    let (x, store) = c.crossing_checker()?;
                    x.call_judge(store, &tool.options, &report, code, &text(log), &fail_on)
                })
                .map_or_else(|e| Outcome::StepError(format!("{e:#}")), outcome)
        })
    }
}

fn format(f: types::FilelistFormat) -> FilelistFormat {
    match f {
        types::FilelistFormat::Target => FilelistFormat::Target,
        types::FilelistFormat::Verilator => FilelistFormat::Verilator,
        types::FilelistFormat::Verible => FilelistFormat::Verible,
        types::FilelistFormat::Slang => FilelistFormat::Slang,
        types::FilelistFormat::Ascentlint => FilelistFormat::Ascentlint,
    }
}

fn wit_format(f: FilelistFormat) -> types::FilelistFormat {
    match f {
        FilelistFormat::Target => types::FilelistFormat::Target,
        FilelistFormat::Verilator => types::FilelistFormat::Verilator,
        FilelistFormat::Verible => types::FilelistFormat::Verible,
        FilelistFormat::Slang => types::FilelistFormat::Slang,
        FilelistFormat::Ascentlint => types::FilelistFormat::Ascentlint,
    }
}

/// The tools' behaviour, through their plugins: what each plans, judges and
/// reads, as the flows see it.
#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::{Coverage, Crossing, coverage_reporter, linter, reference_model, simulator};
    use super::*;
    use crate::config::ToolOptions;

    /// A flow config's `tools` table, from JSON.
    fn opts(json: &str) -> ToolOptions {
        serde_json::from_str(json).unwrap()
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("doris-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_request() -> SimBuild {
        SimBuild {
            cocotb_root: None,
            dir: "/w/build".into(),
            prepare_dir: "/w/instrument".into(),
            filelist: "/w/flatten/filelist.f".into(),
            top: "tb".into(),
            defines: vec![],
            parameters: vec![],
            dpi: vec![],
            uvm: false,
            coverage: None,
            waves: false,
        }
    }

    fn run_request() -> SimRun {
        SimRun {
            dir: "/w/run/dut".into(),
            build_dir: "/w/build".into(),
            uvm_test: None,
            seed: None,
            coverage: false,
            waves: false,
            env: vec![],
        }
    }

    fn lint_request() -> LintRequest {
        LintRequest {
            dir: "/w/lint".into(),
            filelist: "/w/flatten/filelist.f".into(),
            flag_file: "../flatten/verible.flags".into(),
            top: Some("aes".into()),
        }
    }

    #[test]
    fn simulator_seed_is_optional_and_tool_specific() {
        for (tool, flag, conflict) in [
            ("verilator", "+verilator+seed+19", "+verilator+seed+13"),
            ("xcelium", "-svseed 19", "-svseed"),
            ("vcs", "+ntb_random_seed=19", "+ntb_random_seed_automatic"),
        ] {
            let sim = simulator(tool, &ToolOptions::default()).unwrap();
            let mut request = run_request();
            assert!(
                !sim.run(&request)
                    .unwrap()
                    .invocation
                    .to_string()
                    .contains("seed")
            );
            request.seed = Some(19);
            let text = sim.run(&request).unwrap().invocation.to_string();
            assert_eq!(text.matches(flag).count(), 1, "{text}");
            let config = serde_json::json!({(tool): {"run": {"args": [conflict]}}});
            let other = simulator(tool, &opts(&config.to_string())).unwrap();
            assert!(other.run(&request).is_err(), "{tool}");
        }
    }

    #[test]
    fn vcs_keeps_the_snapshot_and_its_companion_files_together() {
        let sim = simulator("vcs", &ToolOptions::default()).unwrap();
        assert_eq!(
            sim.features(),
            SimFeatures {
                uvm: true,
                ..Default::default()
            }
        );
        let mut cfg = build_request();
        cfg.defines.push("EXAMPLE".into());
        cfg.parameters.push(("WIDTH".into(), "8".into()));
        let build = sim.build(&cfg).unwrap();
        assert_eq!(build.snapshot, Path::new("/w/build/snapshot"));
        let text = build.invocation.to_string();
        assert!(
            text.contains("+define+EXAMPLE") && text.contains("-pvalue+tb.WIDTH=8"),
            "{text}"
        );
        assert_eq!(build.invocation.resources, [("vcs".to_owned(), 1)]);
        let run = sim.run(&run_request()).unwrap();
        assert!(
            run.invocation
                .to_string()
                .contains("/w/build/snapshot/simv")
        );
        assert_eq!(run.invocation.resources, build.invocation.resources);
        assert!(!text.contains("-ntb_opts"));
        assert!(!run.invocation.to_string().contains("+UVM_TESTNAME"));
    }

    #[test]
    fn vcs_selects_the_uvm_case_and_keeps_the_native_seed() {
        let sim = simulator("vcs", &ToolOptions::default()).unwrap();
        let build = sim
            .build(&SimBuild {
                uvm: true,
                ..build_request()
            })
            .unwrap();
        assert!(build.invocation.to_string().contains("-ntb_opts uvm-1.2"));
        let req = SimRun {
            uvm_test: Some("timer".into()),
            seed: Some(7),
            ..run_request()
        };
        let text = sim.run(&req).unwrap().invocation.to_string();
        assert_eq!(text.matches("+UVM_TESTNAME=timer").count(), 1);
        assert_eq!(text.matches("+ntb_random_seed=7").count(), 1);
        for arg in ["+UVM_TESTNAME=other", "+ntb_random_seed=19"] {
            let options = opts(&format!(r#"{{"vcs":{{"run":{{"args":["{arg}"]}}}}}}"#));
            assert!(simulator("vcs", &options).unwrap().run(&req).is_err());
        }
    }

    #[test]
    fn vcs_queues_for_a_licence_only_through_its_licensing() {
        let sim = simulator("vcs", &ToolOptions::default()).unwrap();
        let build = sim.build(&build_request()).unwrap().invocation;
        let run = sim.run(&run_request()).unwrap().invocation;
        let human = "Licensed number of users already reached.";
        let code = "FlexNet Licensing error:-4,132";
        let feature = "Feature: VCSRuntime_Net";
        let said = [human, code];
        let down = "FlexNet Licensing error:-15,10. System Error: 111";
        for inv in [&build, &run] {
            let queue: Vec<&str> = inv.queue_args().map(String::as_str).collect();
            assert_eq!(queue, ["+vcs+lic+wait"]);
            let text = inv.to_string();
            assert!(!text.contains("+vcs+lic+wait"), "{text}");
            let mut licences = inv.tools.iter().filter_map(|t| t.0.licensing());
            let licensing = licences.next().unwrap();
            assert!(licences.next().is_none());
            assert!(!licensing.no_licence.is_empty());
            let resumed = |line| licensing.licence_resumed.iter().any(|re| re.is_match(line));
            assert!(resumed(" Resuming simulation "));
            assert!(!resumed("not Resuming simulation"));
            assert!(!resumed("Resuming simulation failed"));
            assert!(!resumed(human));
            assert!(
                licensing
                    .no_licence
                    .iter()
                    .all(|re| !re.as_str().is_empty())
            );
            let matched = |line: &str| licensing.no_licence.iter().any(|re| re.is_match(line));
            assert!(matched(human), "{human}");
            assert!(matched(code), "{code}");
            assert!(!matched(down), "{down}");
            assert!(!matched(feature), "{feature}");
            for re in &licensing.no_licence {
                assert!(said.into_iter().any(|line| re.is_match(line)), "{re}");
            }
        }
    }

    #[test]
    fn verilator_builds_and_runs_a_uvm_testbench_with_coverage() {
        let sim = simulator(
            "verilator",
            &opts(
                r#"{"verilator": {"command": "verilator_sim", "build": {"args": ["-Wno-fatal"]},
                 "run": {"args": ["+UVM_VERBOSITY=UVM_LOW"]}}}"#,
            ),
        )
        .unwrap();
        assert_eq!(sim.key_env(), ["UVM_HOME"]);
        assert!(sim.plugin().is_some());
        let build = sim
            .build(&SimBuild {
                defines: vec!["XSIM".into()],
                uvm: true,
                coverage: Some(Coverage {
                    code: false,
                    functional: true,
                    scopes: vec![],
                }),
                ..build_request()
            })
            .unwrap();
        assert_eq!(
            build.invocation.to_string(),
            "verilator_sim --binary --timing -j <threads> --Mdir obj_dir -o sim +define+UVM_NO_DPI \
             '+incdir+$UVM_HOME/src' '$UVM_HOME/src/uvm_pkg.sv' --coverage-user -Wno-COVERIGN \
             +define+XSIM -Wno-fatal -f /w/instrument/filelist.f --top-module tb"
        );
        assert_eq!(build.invocation.threads, Threads::All);
        assert_eq!(
            build.invocation.prechecks,
            [Precheck::Env("UVM_HOME".into())]
        );
        assert_eq!(build.invocation.tools.len(), 1);
        assert_eq!(build.snapshot, Path::new("/w/build/obj_dir/sim"));
        let prepare = build.prepare.unwrap();
        assert_eq!(prepare.name, "instrument");
        assert_eq!(prepare.dir, Path::new("/w/instrument"));
        let outputs: Vec<&str> = prepare.outputs.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(outputs, ["filelist", "sources", "support", "unsupported"]);
        // The plugin and what it was asked are what the step is keyed by.
        assert_eq!(prepare.params.len(), 2);

        let run = sim
            .run(&SimRun {
                uvm_test: Some("my_test".into()),
                coverage: true,
                env: vec![("RVFI_DII_PORT".into(), Arg::port("dut"))],
                ..run_request()
            })
            .unwrap();
        assert_eq!(
            run.invocation.to_string(),
            "RVFI_DII_PORT=<port:dut> /w/build/obj_dir/sim +UVM_TESTNAME=my_test \
             +UVM_VERBOSITY=UVM_LOW"
        );
        assert_eq!(run.log, None);
        assert_eq!(
            run.coverage.unwrap().run,
            Path::new("/w/run/dut/coverage.dat")
        );
    }

    #[test]
    fn verilator_builds_a_plain_testbench_with_the_default_command() {
        let sim = simulator("verilator", &ToolOptions::default()).unwrap();
        let build = sim
            .build(&SimBuild {
                parameters: vec![("Depth".into(), "4".into())],
                dpi: vec!["/r/dv/model.cc".into()],
                waves: true,
                ..build_request()
            })
            .unwrap();
        assert_eq!(
            build.invocation.to_string(),
            "verilator --binary --timing -j <threads> --Mdir obj_dir -o sim --trace-fst -GDepth=4 \
             -f /w/instrument/filelist.f /r/dv/model.cc --top-module tb"
        );
        let run = sim
            .run(&SimRun {
                waves: true,
                ..run_request()
            })
            .unwrap();
        assert_eq!(
            run.invocation.to_string(),
            "/w/build/obj_dir/sim +doris_waves"
        );
        assert_eq!(
            run.waves.as_deref(),
            Some(Path::new("/w/run/dut/waves.fst"))
        );
    }

    #[test]
    fn verilators_instrument_step_rewrites_the_filelist_in_its_job() {
        let job = tmp("instrument");
        let src = job.join("filelist/work/src");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(job.join("flatten")).unwrap();
        fs::write(
            src.join("cov.sv"),
            "module m(input clk);\n  covergroup cg @(posedge clk);\n    \
             cp: coverpoint x { bins A = {1}; }\n  endgroup\nendmodule\n",
        )
        .unwrap();
        let list = "../filelist/work/src/cov.sv\n";
        fs::write(job.join("flatten/filelist.f"), list).unwrap();
        let sim = simulator("verilator", &ToolOptions::default()).unwrap();
        let build = sim
            .build(&SimBuild {
                prepare_dir: job.join("instrument"),
                filelist: job.join("flatten/filelist.f"),
                coverage: Some(Coverage {
                    code: false,
                    functional: true,
                    scopes: vec![],
                }),
                ..build_request()
            })
            .unwrap();
        let prepare = build.prepare.unwrap();
        fs::create_dir_all(&prepare.dir).unwrap();
        let Action::InProcess(f) = &prepare.action else {
            panic!("the prepare step is the plugin's");
        };
        f(&prepare.dir).unwrap();
        assert_eq!(
            fs::read_to_string(job.join("instrument/filelist.f")).unwrap(),
            "../instrument/src/0-cov.sv\n+incdir+../filelist/work/src\n\
             ../instrument/doris_support.cc\n"
        );
        let rewritten = fs::read_to_string(job.join("instrument/src/0-cov.sv")).unwrap();
        assert!(rewritten.contains("doris_cov__m__cg__cp__A: cover property"));

        // It can read only in its job, and write only in its step.
        let outside = sim
            .build(&SimBuild {
                prepare_dir: job.join("instrument"),
                filelist: "/etc/hostname".into(),
                ..build_request()
            })
            .unwrap()
            .prepare
            .unwrap();
        let Action::InProcess(f) = &outside.action else {
            panic!("the prepare step is the plugin's");
        };
        let err = format!("{:#}", f(&outside.dir).unwrap_err());
        assert!(err.contains("a plugin can only read files in"), "{err}");
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn a_linter_has_its_own_arguments() {
        let linter = linter(
            "verilator",
            &opts(r#"{"verilator": {"lint": {"args": ["-Wno-style"]}, "build": {"args": ["-Wno-fatal"]}}}"#),
        )
        .unwrap();
        assert_eq!(linter.backend(), FilelistFormat::Verilator);
        assert_eq!(linter.logs(), ["stderr.log"]);
        let lint = linter.lint(&lint_request()).unwrap();
        assert_eq!(
            lint.invocation.to_string(),
            "verilator --lint-only -f /w/flatten/filelist.f --Mdir /w/lint/obj_dir \
             --top-module aes -Wno-style"
        );
        // The linter's key is not split by the simulator's UVM library.
        assert!(linter.key_env().is_empty());
    }

    #[test]
    fn verilators_judge_makes_an_internal_error_a_step_error() {
        let linter = linter("verilator", &ToolOptions::default()).unwrap();
        let judge = linter.lint(&lint_request()).unwrap().judge;
        let log = Path::new("lint/stderr.log");
        let parse = |text: &str| linter.parse(text).unwrap();
        assert_eq!(judge(&parse(""), 0, log), Outcome::Passed);
        assert!(matches!(judge(&parse(""), 1, log), Outcome::StepError(_)));
        // Warnings made non-fatal still fail the design.
        let warned = judge(&parse("%Warning-UNUSED: a.sv:1:2: Signal unused\n"), 0, log);
        assert_eq!(
            warned,
            Outcome::Failed("0 lint errors, 1 lint warning; see lint/stderr.log".into())
        );
        let crashed = parse("%Error: Internal Error: a.sv:1:2: ../V3Ast.cpp:9: oops\n");
        assert!(matches!(judge(&crashed, 1, log), Outcome::StepError(_)));
        let message = &parse("%Error-PINNOTFOUND: rtl/a.sv:20:6: Pin not found: 'x'\n")[0];
        assert_eq!(message.file.as_deref(), Some(Path::new("rtl/a.sv")));
        assert_eq!((message.line, message.column), (Some(20), Some(6)));
        assert_eq!(message.rule.as_deref(), Some("PINNOTFOUND"));
    }

    #[test]
    fn ascentlint_runs_its_script_with_the_flag_files_options() {
        let ascentlint = linter(
            "ascentlint",
            &opts(r#"{"ascentlint": {"lint": {"args": ["-wait_license"]}}}"#),
        )
        .unwrap();
        assert_eq!(ascentlint.backend(), FilelistFormat::Ascentlint);
        let lint = ascentlint
            .lint(&LintRequest {
                flag_file: "../flatten/ascentlint.flags".into(),
                ..lint_request()
            })
            .unwrap();
        assert_eq!(
            lint.invocation.to_string(),
            "xargs -a ../flatten/ascentlint.flags -d '\\n' ascentlint -log ascentlint.log \
             -wait_license"
        );
        assert_eq!(lint.invocation.needs, [PathBuf::from("ascentlint")]);
        assert_eq!(ascentlint.logs(), ["ascentlint.rpt", "ascentlint.log"]);
        let messages = ascentlint
            .parse("W  NOT_READ: ../filelist/work/a.sv:7 Signal 'spare' is not read from\n")
            .unwrap();
        let log = Path::new("lint/ascentlint.rpt");
        assert_eq!(
            (lint.judge)(&messages, 123, log),
            Outcome::Failed("0 lint errors, 1 lint warning; see lint/ascentlint.rpt".into())
        );
    }

    #[test]
    fn slang_and_verible_lint_from_the_flatten_steps_files() {
        let slang = linter(
            "slang",
            &opts(r#"{"slang": {"lint": {"args": ["-Wextra"]}}}"#),
        )
        .unwrap();
        let lint = slang.lint(&lint_request()).unwrap();
        assert_eq!(
            lint.invocation.to_string(),
            "slang -f /w/flatten/filelist.f -Wextra"
        );
        assert!(matches!(lint.complete_on, ExitCodes::Any));
        assert_eq!(slang.logs(), ["stderr.log", "stdout.log"]);
        // A bad option: slang exits 1 and reports nothing about the design.
        let log = Path::new("lint/stderr.log");
        assert!(matches!((lint.judge)(&[], 1, log), Outcome::StepError(_)));

        let verible = linter("verible", &ToolOptions::default()).unwrap();
        assert_eq!(verible.backend(), FilelistFormat::Verible);
        let lint = verible.lint(&lint_request()).unwrap();
        assert_eq!(
            lint.invocation.to_string(),
            "xargs -a /w/flatten/filelist.f -d '\\n' verible-verilog-lint \
             --flagfile=../flatten/verible.flags"
        );
        assert_eq!(
            lint.invocation.needs,
            [PathBuf::from("verible-verilog-lint")]
        );
        let messages = verible
            .parse(
                "a.sv:2:12: syntax error at token \";\"\na.sv:1:1: Tabs [Style: tabs] [no-tabs]\n",
            )
            .unwrap();
        assert_eq!(
            (lint.judge)(&messages, 123, log),
            Outcome::Failed("1 lint error, 1 lint warning; see lint/stderr.log".into())
        );
    }

    #[test]
    fn xcelium_holds_a_licence_and_has_its_own_arguments_in_each_step() {
        let sim = simulator(
            "xcelium",
            &opts(r#"{"xcelium": {"build": {"args": ["-nowarn", "DSEM2009"]}, "run": {"args": ["+verbose"]}}}"#),
        )
        .unwrap();
        assert_eq!(sim.coverage_format(), "Cadence");
        let build = sim.build(&build_request()).unwrap();
        let text = build.invocation.to_string();
        assert!(text.contains(" -nowarn DSEM2009 -f "), "{text}");
        assert!(!text.contains("+verbose"), "{text}");
        assert_eq!(build.invocation.resources, [("xcelium".to_owned(), 1)]);
        assert_eq!(build.log.as_deref(), Some(Path::new("/w/build/build.log")));
        let run = sim.run(&run_request()).unwrap();
        let text = run.invocation.to_string();
        assert!(text.ends_with("-input '@run; finish' +verbose"), "{text}");
        assert!(run.waves.is_none());
        assert!(matches!(
            &run.invocation.host_env[0],
            HostEnv::PrependOutput { var, .. } if var == "LD_PRELOAD"
        ));
    }

    #[test]
    fn xcelium_builds_with_parameters_dpi_sources_and_waves() {
        let sim = simulator("xcelium", &ToolOptions::default()).unwrap();
        let build = sim
            .build(&SimBuild {
                parameters: vec![("Depth".into(), "4".into())],
                dpi: vec!["/r/dv/model.cc".into()],
                waves: true,
                ..build_request()
            })
            .unwrap();
        assert_eq!(
            build.invocation.to_string(),
            "xrun -64bit -sv -elaborate -snapshot snapshot -l build.log -access +r \
             +define+XCELIUM -defparam tb.Depth=4 -f /w/flatten/filelist.f /r/dv/model.cc -top tb"
        );
        let run = sim
            .run(&SimRun {
                waves: true,
                coverage: true,
                uvm_test: Some("t".into()),
                ..run_request()
            })
            .unwrap();
        assert!(run.invocation.to_string().contains(
            "'@database -open waves -shm -default; probe -create -all -depth all; run; finish'"
        ));
        assert_eq!(
            run.waves.as_deref(),
            Some(Path::new("/w/run/dut/waves.shm"))
        );
        let db = run.coverage.unwrap();
        assert_eq!(db.run, Path::new("/w/run/dut/cov_work/scope/t"));
    }

    #[test]
    fn imc_reports_and_an_error_it_printed_is_a_step_error() {
        let imc = coverage_reporter("imc", &ToolOptions::default()).unwrap();
        assert_eq!(imc.reads(), "Cadence");
        assert_eq!(imc.summary(), "summary.txt");
        let dir = tmp("imc").join("coverage");
        fs::create_dir_all(&dir).unwrap();
        let plan = imc
            .report(&CoverageReport {
                merge: None,
                dir: dir.clone(),
                database: "/w/run/dut/cov_work/scope/test".into(),
            })
            .unwrap();
        let Action::Exec(inv) = &plan.action else {
            panic!("IMC is a command");
        };
        assert!(
            inv.to_string()
                .contains("load -run {/w/run/dut/cov_work/scope/test}")
        );
        assert!(plan.params.is_empty());
        let judge = plan.judge.unwrap();
        let judging = |code| Judging {
            code,
            dir: &dir,
            parsed: None,
        };
        fs::write(
            dir.join("stderr.log"),
            "Starting batch mode\n*W,REPDEP: This is a legacy report.\n",
        )
        .unwrap();
        assert_eq!(judge(&judging(0)), Outcome::Passed);
        fs::write(
            dir.join("stderr.log"),
            "Starting batch mode\n*E,DRNTFND: Directory '/x' not found.\n",
        )
        .unwrap();
        let Outcome::StepError(message) = judge(&judging(0)) else {
            panic!("an error line must not pass");
        };
        assert!(message.starts_with("*E,DRNTFND: Directory '/x' not found.; see "));
        let scopes = imc.parse("isa_coverage    89.18%    84.92% (107/126)\n");
        assert_eq!(
            scopes,
            [CoverageScope {
                name: "isa_coverage".into(),
                average: 89.18,
                covered: 107,
                total: 126,
            }]
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn dorises_reporter_reads_a_verilator_coverage_file() {
        let doris = coverage_reporter("doris", &ToolOptions::default()).unwrap();
        assert_eq!(doris.reads(), "Verilator");
        let job = tmp("doris-cov");
        let dat = job.join("run/dut/coverage.dat");
        fs::create_dir_all(dat.parent().unwrap()).unwrap();
        let point = |name: &str, count: u64| {
            let name = name.replace("__", "___05F");
            format!("C '\x01page\x02v_user/m\x01o\x02{name}' {count}\n")
        };
        fs::write(
            &dat,
            point("doris_cov__alu__cg__cp__ADD", 3) + &point("doris_cov__alu__cg__cp__SUB", 0),
        )
        .unwrap();
        let dir = job.join("coverage");
        fs::create_dir_all(&dir).unwrap();
        let plan = doris
            .report(&CoverageReport {
                merge: None,
                dir: dir.clone(),
                database: dat,
            })
            .unwrap();
        assert!(plan.judge.is_none());
        let params: Vec<&str> = plan.params.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(params, ["plugin", "call"]);
        let Action::InProcess(f) = &plan.action else {
            panic!("doris reads the database itself");
        };
        f(&dir).unwrap();
        let summary = fs::read_to_string(dir.join(doris.summary())).unwrap();
        assert_eq!(
            doris.parse(&summary),
            [CoverageScope {
                name: "alu".into(),
                average: 50.0,
                covered: 1,
                total: 2,
            }]
        );
        let page = fs::read_to_string(dir.join("html/index.html")).unwrap();
        assert!(page.starts_with("<!doctype html>"), "{page}");
        assert!(page.contains("<h2 id=\"alu\" class=\"mono\">alu</h2>"));
        let files: Vec<String> = doris.files().into_iter().map(|(_, f)| f).collect();
        assert_eq!(files, ["detail.txt", "summary.json", "html/index.html"]);
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn sail_builds_the_cheri_model_and_serves_it_on_a_port() {
        let sail =
            reference_model("sail", &opts(r#"{"sail": {"run": {"args": ["-v"]}}}"#)).unwrap();
        let rv64 = Isa::parse("rv64icxcheri").unwrap();
        let build = sail
            .build(&ModelBuild {
                dir: "/w/model".into(),
                source: "/r/sail".into(),
                isa: rv64,
            })
            .unwrap();
        assert_eq!(
            build.invocation.to_string(),
            "make -C /w/model/src ARCH=RV64 rvfi"
        );
        let tools: Vec<&str> = build.invocation.tools.iter().map(|t| t.0.name()).collect();
        assert_eq!(tools, ["sail", "gcc"]);
        assert_eq!(
            build.binary,
            Path::new("/w/model/src/c_emulator/cheri_riscv_rvfi_RV64")
        );
        let serve = sail
            .serve(&ModelServe {
                dir: "/w/run/reference".into(),
                binary: build.binary.clone(),
                isa: Isa::parse("rv64ixcheri").unwrap(),
                misaligned: true,
                port: Arg::port("ref"),
            })
            .unwrap();
        assert_eq!(
            serve.to_string(),
            "/w/model/src/c_emulator/cheri_riscv_rvfi_RV64 -C -m -v -r <port:ref> -i"
        );
        let plain = sail.build(&ModelBuild {
            dir: "/w/model".into(),
            source: "/r/sail".into(),
            isa: Isa::parse("rv64i").unwrap(),
        });
        assert!(format!("{:#}", plain.err().unwrap()).contains("only the CHERI Sail model"),);
    }

    #[test]
    fn meridian_writes_its_run_script_and_judges_its_report() {
        use super::super::crossing_checker;
        let opts = ToolOptions::default();
        let cdc = crossing_checker(Crossing::Cdc, "meridiancdc", &opts).unwrap();
        let job = tmp("meridian");
        let plan = cdc
            .check(&CrossingRequest {
                dir: job.join("cdc"),
                // From the check step's directory, as the flow names it.
                script_dir: "../script".into(),
                filelist: "../flatten/filelist.f".into(),
                top: "chip".into(),
                constraints: vec!["/r/chip.sdc".into()],
                synchronizers: vec!["prim_flop_2sync".into()],
                ..CrossingRequest::default()
            })
            .unwrap();
        assert_eq!(plan.invocation.tool_name(), Some("meridiancdc"));
        assert_eq!(plan.report, PathBuf::from("reports/cdc.new.rpt"));

        // The script step is the plugin's callback, which writes the script
        // in its own directory.
        let step = plan.script.unwrap();
        assert_eq!(step.outputs[0].path, job.join("script/run.tcl"));
        fs::create_dir_all(job.join("script")).unwrap();
        let Action::InProcess(write) = &step.action else {
            panic!("the script step is a callback")
        };
        write(&job.join("script")).unwrap();
        let script = fs::read_to_string(job.join("script/run.tcl")).unwrap();
        assert!(script.contains("set_user_cntl_synchronizer -name doris_sync_0 prim_flop_2sync"));
        assert!(
            script
                .contains("read_sdc -scenario sdc -output_env env_from_sdc.env [list /r/chip.sdc]")
        );
        assert!(script.contains("verify_cdc"));

        let report = "Summary of Policy: NEW\n GROUP MCDC_ANALYSIS_CHECKS\n GROUP ERROR\n  INSTANCE W_MASYNC 2 1 1\nRule Details of Policy: NEW\nW_MASYNC: a -> b\n";
        let found = cdc.parse(Some(report), None, "").unwrap();
        assert!(found.reported);
        assert_eq!(found.rules[0].waived, 1);
        assert_eq!(found.messages[0].level, Level::Error);
        assert_eq!(found.messages[0].category, "cdc");
        let log = Path::new("cdc/stdout.log");
        assert_eq!(
            cdc.judge(&[Level::Error])(&found, 0, log),
            Outcome::Failed("1 error; see cdc/stdout.log".into())
        );
        assert_eq!(cdc.judge(&[])(&found, 0, log), Outcome::Passed);
        assert!(cdc.parse(Some("not a report"), None, "").is_err());

        // Each kind's checker is only that kind's.
        assert!(crossing_checker(Crossing::Cdc, "meridianrdc", &opts).is_err());
        let rdc = crossing_checker(Crossing::Rdc, "meridianrdc", &opts).unwrap();
        let plan = rdc
            .check(&CrossingRequest {
                dir: job.join("rdc"),
                reset_scenarios: Some("/r/scenarios.tcl".into()),
                ..CrossingRequest::default()
            })
            .unwrap();
        assert_eq!(plan.invocation.program, PathBuf::from("mrdc"));
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn a_tools_options_are_checked_by_its_plugin() {
        let cfg = opts(r#"{"verilator": {"lint": {"args": ["-Wall"]}}}"#);
        cfg.check("lint", &[Capability::Linter]).unwrap();
        let typo = opts(r#"{"verilator": {"lnit": {"args": []}}}"#);
        let err = format!(
            "{:#}",
            typo.check("lint", &[Capability::Linter]).unwrap_err()
        );
        assert!(
            err.starts_with("tools.verilator: unknown field `lnit`"),
            "{err}"
        );
        let unknown = opts(r#"{"unknown_sim": {}}"#);
        assert_eq!(
            unknown
                .check("lint", &[Capability::Linter])
                .unwrap_err()
                .to_string(),
            "tools.unknown_sim: no tool is named `unknown_sim`"
        );
        let wrong_flow = opts(r#"{"xcelium": {}}"#);
        assert_eq!(
            wrong_flow
                .check("lint", &[Capability::Linter])
                .unwrap_err()
                .to_string(),
            "tools.xcelium: `xcelium` can fill no role of the lint flow"
        );
        // A bad table is also an error when a job is planned with it.
        let err = format!("{:#}", linter("verilator", &typo).err().unwrap());
        assert!(err.contains("unknown field `lnit`"), "{err}");
    }

    #[test]
    fn a_tools_version_comes_from_the_command_its_plugin_names() {
        let env = ToolEnv::host();
        let doris = coverage_reporter("doris", &ToolOptions::default()).unwrap();
        assert_eq!(
            doris.probe(&env).unwrap(),
            ToolVersion(env!("CARGO_PKG_VERSION").into())
        );
        // A command that is not there is a probe that fails.
        let verilator = simulator(
            "verilator",
            &opts(r#"{"verilator": {"command": "doris-no-such-program"}}"#),
        )
        .unwrap();
        assert!(verilator.probe(&env).is_err());
    }
}
