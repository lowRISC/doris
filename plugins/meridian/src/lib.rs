// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Real Intent Meridian CDC and Meridian RDC, which check a design's clock
//! and reset domain crossings.
//!
//! The two are one plugin's code: they read a design the same way, and
//! write reports of one format. Each is its own tool, with its own
//! program, version and licences, so each is built as a plugin of its own:
//! `plugins/meridiancdc` and `plugins/meridianrdc` export [`Cdc`] and
//! [`Rdc`] with this crate's `export!`.
//!
//! A check is two steps. The first writes the run script, from the
//! request (see [`script`]); a project can give its own script instead.
//! The second runs Meridian on it, and its report and log are parsed (see
//! [`report`]).

pub mod report;
pub mod script;

use doris_plugin::{
    ExitCodes, Invocation, NamedPath, Outcome, StepOptions, Threads, flexnet_no_licence, options,
};
use serde::{Deserialize, Serialize};

wit_bindgen::generate!({
    world: "doris:plugin/crossing-checker-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
    pub_export_macro: true,
});

use exports::doris::plugin::crossing_checker::{
    self as checker, CrossingKind, CrossingLevel, CrossingMessage, CrossingPlan, CrossingReport,
    CrossingRequest, CrossingRule, ScriptStep,
};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, Licensing, VersionFrom};

use report::{Category, Level};
use script::Script;

/// Which of the two a tool is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Cdc,
    Rdc,
}

impl Kind {
    /// The flow's name, which its reports are named after.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Cdc => "cdc",
            Kind::Rdc => "rdc",
        }
    }

    /// The tool's name, which config binds it by: also its licence pool.
    pub fn tool(self) -> &'static str {
        match self {
            Kind::Cdc => "meridiancdc",
            Kind::Rdc => "meridianrdc",
        }
    }

    /// The program.
    pub fn program(self) -> &'static str {
        match self {
            Kind::Cdc => "mcdc",
            Kind::Rdc => "mrdc",
        }
    }

    /// The log the program writes in its working directory, beside what it
    /// prints.
    fn log(self) -> String {
        format!("{}.log", self.program())
    }

    /// The variable a project's own script reads its waiver file from, as
    /// OpenTitan's scripts do.
    fn waiver_variable(self) -> &'static str {
        match self {
            Kind::Cdc => "CDC_WAIVER_FILE",
            Kind::Rdc => "RDC_WAIVER_FILE",
        }
    }

    /// The line of `-version` that names the release, without the date and
    /// host of the banner, which would change every step's key on every
    /// run: such as `MeridianCDC 2022.A.P24.3 for RHEL7.0-64, Rev 215357, Built
    /// On 12/16/2025 At 01:58:14`.
    fn version_line(self) -> String {
        let name = match self {
            Kind::Cdc => "CDC",
            Kind::Rdc => "RDC",
        };
        format!(
            "{} -version 2>&1 | grep -m 1 -E '^[[:space:]]*Meridian ?{name} '",
            self.program()
        )
    }
}

/// The `tools.meridiancdc` or `tools.meridianrdc` table of a flow config.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The check step: extra arguments for the program.
    #[serde(default)]
    pub check: StepOptions,
    /// The report to parse, relative to the check step's directory, for a
    /// project's own script that writes it somewhere else than the
    /// plugin's does: `reports/cdc.new.rpt` or `reports/rdc.new.rpt`. It
    /// must be the report of the `NEW` policy, with `-compat`.
    #[serde(default)]
    pub report: Option<String>,
    /// The report of the `ALL` policy, with `-compat`, which has each rule's
    /// waived count, for a project's own script: `reports/cdc.all.rpt` or
    /// `reports/rdc.all.rpt` by default.
    #[serde(default)]
    pub summary: Option<String>,
    /// The numbers of the warnings in the log that are not findings, such
    /// as `25010`. OpenTitan's parser's list by default (see
    /// [`report::IGNORED_WARNINGS`]).
    #[serde(default)]
    pub ignored_warnings: Option<Vec<String>>,
}

impl Options {
    fn ignored(&self) -> Vec<&str> {
        match &self.ignored_warnings {
            Some(own) => own.iter().map(String::as_str).collect(),
            None => report::IGNORED_WARNINGS.to_vec(),
        }
    }
}

/// The run script's name, in the script step's directory.
const SCRIPT: &str = "run.tcl";

/// The log of the step's command.
const STDOUT: &str = "stdout.log";

/// The tool's `describe`.
fn describe(kind: Kind) -> Info {
    Info {
        name: kind.tool().into(),
        licence_pools: vec![kind.tool().into()],
        // Meridian has no way to wait for a licence itself.
        licensing: Some(Licensing {
            queue_args: vec![],
            no_licence: flexnet_no_licence(),
            licence_resumed: vec![],
            logs: vec![kind.log()],
        }),
    }
}

/// The plan of a check: the script step, unless the project has its own
/// script, and the command.
pub fn check(kind: Kind, opts: &Options, req: CrossingRequest) -> Result<CrossingPlan, String> {
    let program = kind.program();
    let mut inv = Invocation::new(program)
        .tool()
        .resource(kind.tool(), 1)
        .threads(Threads::Count(1))
        .cwd(req.dir.clone());
    let script = match &req.script {
        None => {
            if req.reset_scenarios.is_some() && kind == Kind::Cdc {
                return Err("a CDC check has no reset scenarios".into());
            }
            let script = Script {
                kind,
                filelist: req.filelist.clone(),
                top: req.top.clone(),
                defines: req.defines.clone(),
                parameters: req
                    .parameters
                    .iter()
                    .map(|p| (p.name.clone(), p.value.clone()))
                    .collect(),
                variables: req
                    .variables
                    .iter()
                    .map(|v| (v.name.clone(), v.value.clone()))
                    .collect(),
                constraints: req.constraints.clone(),
                env_files: req.env_files.clone(),
                env_lines: req.env_lines.clone(),
                config_scripts: req.config_scripts.clone(),
                waivers: req.waivers.clone(),
                black_boxes: req.black_boxes.clone(),
                synchronizers: req.synchronizers.clone(),
                reset_synchronizers: req.reset_synchronizers.clone(),
                reset_scenarios: req.reset_scenarios.clone(),
                waves: req.waves,
            };
            let call = serde_json::to_string(&script).map_err(|e| e.to_string())?;
            inv = inv.args(["-i", &doris_plugin::join(&req.script_dir, SCRIPT)]);
            Some(ScriptStep {
                call,
                file: SCRIPT.into(),
            })
        }
        Some(own) => {
            inv = own_script_env(kind, inv, &req)?.args(["-i", own]);
            None
        }
    };
    let report = opts
        .report
        .clone()
        .unwrap_or_else(|| Script::report(kind, "NEW"));
    Ok(CrossingPlan {
        script,
        invocation: inv.args(&opts.check.args),
        // Meridian's exit codes are not documented to say what it found,
        // so its report decides.
        complete_on: ExitCodes::Any,
        report,
        summary: Some(
            opts.summary
                .clone()
                .unwrap_or_else(|| Script::report(kind, "ALL")),
        ),
        logs: vec![kind.log(), STDOUT.into()],
        outputs: vec![
            NamedPath {
                name: "reports".into(),
                path: script::REPORTS.into(),
            },
            NamedPath {
                name: "log".into(),
                path: STDOUT.into(),
            },
        ],
        mkdirs: vec![script::REPORTS.into()],
    })
}

/// The variables OpenTitan's run scripts read, for a project's own script:
/// a list is the words of one value, and a file of a kind those scripts
/// take one of can only be one.
fn own_script_env(
    kind: Kind,
    inv: Invocation,
    req: &CrossingRequest,
) -> Result<Invocation, String> {
    let one = |what: &str, files: &[String]| -> Result<String, String> {
        match files {
            [] => Ok(String::new()),
            [file] => Ok(file.clone()),
            _ => Err(format!(
                "a project's own run script takes one {what}, and the config gives {}",
                files.len()
            )),
        }
    };
    let params: Vec<String> = req
        .parameters
        .iter()
        .map(|p| format!("{}={}", p.name, p.value))
        .collect();
    let mut inv = inv
        .env("SV_FLIST", req.filelist.as_str())
        .env("BUILD_DIR", req.dir.as_str())
        .env("DUT", req.top.as_str())
        .env("PARAMS", params.join(" "))
        .env("CONSTRAINT", req.constraints.join(" "))
        .env("FOUNDRY_ROOT", "")
        .env("FOUNDRY_CONSTRAINT", "")
        .env("ENV_FILE", one("environment file", &req.env_files)?)
        .env(kind.waiver_variable(), one("waiver file", &req.waivers)?);
    match kind {
        Kind::Cdc => {
            inv = inv.env(
                "USER_CONFIG_FILE",
                one("configuration script", &req.config_scripts)?,
            );
        }
        Kind::Rdc => {
            inv = inv.env(
                "RESET_SCENARIO_FILE",
                req.reset_scenarios.clone().unwrap_or_default(),
            );
            if req.waves {
                inv = inv.env("WAVES", "vcd");
            }
        }
    }
    Ok(inv)
}

/// Write the run script the callback `call` describes in `dir`.
pub fn write_script(call: &str, dir: &str) -> Result<(), String> {
    let script: Script = serde_json::from_str(call).map_err(|e| format!("not a script: {e}"))?;
    doris_plugin::fs::write(&doris_plugin::join(dir, SCRIPT), script.render())
}

fn level(l: Level) -> CrossingLevel {
    match l {
        Level::Info => CrossingLevel::Info,
        Level::Review => CrossingLevel::Review,
        Level::Warning => CrossingLevel::Warning,
        Level::Error => CrossingLevel::Error,
    }
}

fn message(m: report::Message) -> CrossingMessage {
    CrossingMessage {
        category: m.category.label().to_owned(),
        level: level(m.level),
        rule: m.rule,
        text: m.text,
    }
}

/// What the check found: what its log says, then the violations in its
/// report of the `NEW` policy, if it wrote one. The rules and their counts
/// are from `summary`, its report of the `ALL` policy, if it wrote that: only
/// it has a rule every violation of which a waiver matched, and the waived
/// counts.
pub fn parse(
    opts: &Options,
    report: Option<&str>,
    summary: Option<&str>,
    log: &str,
) -> Result<CrossingReport, String> {
    let mut messages: Vec<CrossingMessage> = report::parse_log(log, &opts.ignored())
        .into_iter()
        .map(message)
        .collect();
    let Some(text) = report else {
        return Ok(CrossingReport {
            reported: false,
            rules: Vec::new(),
            messages,
        });
    };
    let parsed = report::parse_report(text, "NEW")?;
    messages.extend(parsed.messages.into_iter().map(message));
    let rules = match summary {
        Some(all) => report::parse_report(all, "ALL")?.rules,
        None => parsed.rules,
    };
    let rules = rules
        .into_iter()
        .map(|r| CrossingRule {
            name: r.name,
            category: r.category.label().to_owned(),
            level: level(r.level),
            total: r.total,
            new: r.new,
            waived: r.waived,
        })
        .collect();
    Ok(CrossingReport {
        reported: true,
        rules,
        messages,
    })
}

/// A licensing error says nothing about the design: the step did not run.
/// Nor does a run that wrote no report. Otherwise a finding of a level in
/// `fail_on` fails the design.
pub fn judge(report: &CrossingReport, code: i32, log: &str, fail_on: &[CrossingLevel]) -> Outcome {
    let flow = |m: &&CrossingMessage| m.category == Category::Flow.label();
    if let Some(m) = report
        .messages
        .iter()
        .filter(flow)
        .find(|m| m.text.starts_with(report::LICENCE_ERROR))
    {
        return Outcome::StepError(format!("{}; see {log}", m.text));
    }
    if !report.reported {
        let why = report
            .messages
            .iter()
            .filter(flow)
            .find(|m| m.level == CrossingLevel::Error)
            .map(|m| format!(": {}", m.text))
            .unwrap_or_default();
        return Outcome::StepError(format!(
            "exited with code {code} without writing its report{why}; see {log}"
        ));
    }
    let count = |l: CrossingLevel| {
        report
            .messages
            .iter()
            .filter(|m| m.level == l && fail_on.contains(&l))
            .count()
    };
    let found: Vec<String> = [
        (CrossingLevel::Error, "error"),
        (CrossingLevel::Warning, "warning"),
        (CrossingLevel::Review, "review"),
        (CrossingLevel::Info, "info"),
    ]
    .into_iter()
    .filter(|(l, _)| fail_on.contains(l))
    .map(|(l, what)| {
        let n = count(l);
        format!("{n} {what}{}", if n == 1 { "" } else { "s" })
    })
    .collect();
    let any = [
        CrossingLevel::Error,
        CrossingLevel::Warning,
        CrossingLevel::Review,
        CrossingLevel::Info,
    ]
    .into_iter()
    .any(|l| count(l) > 0);
    match (any, code) {
        (false, 0) => Outcome::Passed,
        (false, _) => Outcome::StepError(format!(
            "exited with code {code} without a finding that fails it; see {log}"
        )),
        (true, _) => Outcome::Failed(format!("{}; see {log}", found.join(", "))),
    }
}

/// The tool's interfaces, for one kind.
macro_rules! guest {
    ($name:ident, $kind:expr) => {
        impl tool::Guest for $name {
            fn describe() -> Info {
                describe($kind)
            }

            fn check_options(opts: String) -> Result<(), String> {
                options::<Options>(&opts).map(|_| ())
            }

            fn probe(_opts: String) -> VersionFrom {
                VersionFrom::Command(vec!["sh".into(), "-c".into(), $kind.version_line()])
            }

            fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
                vec![]
            }

            fn run(_opts: String, call: String, dir: String) -> Result<(), String> {
                write_script(&call, &dir)
            }

            fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
                Outcome::StepError(format!("{} has no judge `{call}`", $kind.tool()))
            }
        }

        impl checker::Guest for $name {
            fn kind() -> CrossingKind {
                match $kind {
                    Kind::Cdc => CrossingKind::Cdc,
                    Kind::Rdc => CrossingKind::Rdc,
                }
            }

            fn check(opts: String, req: CrossingRequest) -> Result<CrossingPlan, String> {
                check($kind, &options(&opts)?, req)
            }

            fn parse(
                opts: String,
                report: Option<String>,
                summary: Option<String>,
                log: String,
            ) -> Result<CrossingReport, String> {
                parse(
                    &options(&opts)?,
                    report.as_deref(),
                    summary.as_deref(),
                    &log,
                )
            }

            fn judge(
                _opts: String,
                report: CrossingReport,
                code: i32,
                log: String,
                fail_on: Vec<CrossingLevel>,
            ) -> Outcome {
                judge(&report, code, &log, &fail_on)
            }
        }
    };
}

/// Meridian CDC.
pub struct Cdc;
guest!(Cdc, Kind::Cdc);

/// Meridian RDC.
pub struct Rdc;
guest!(Rdc, Kind::Rdc);

#[cfg(test)]
mod tests {
    use super::*;
    use checker::{CrossingParameter, TclVariable};

    fn request() -> CrossingRequest {
        CrossingRequest {
            dir: "/w/cdc".into(),
            script_dir: "/w/script".into(),
            filelist: "../flatten/filelist.f".into(),
            top: "chip".into(),
            defines: vec![],
            parameters: vec![CrossingParameter {
                name: "W".into(),
                value: "8".into(),
            }],
            variables: vec![TclVariable {
                name: "IS_CDC_RUN".into(),
                value: "1".into(),
            }],
            constraints: vec!["/r/a.sdc".into(), "/r/b.sdc".into()],
            env_files: vec![],
            env_lines: vec![],
            config_scripts: vec![],
            waivers: vec!["/r/waivers.tcl".into()],
            black_boxes: vec![],
            synchronizers: vec![],
            reset_synchronizers: vec![],
            reset_scenarios: None,
            waves: false,
            script: None,
        }
    }

    #[test]
    fn the_plugins_script_is_written_by_a_step_of_its_own() {
        let plan = check(Kind::Cdc, &Options::default(), request()).unwrap();
        let step = plan.script.unwrap();
        assert_eq!(step.file, "run.tcl");
        let script: Script = serde_json::from_str(&step.call).unwrap();
        assert_eq!(script.top, "chip");
        assert_eq!(script.parameters, [("W".to_owned(), "8".to_owned())]);
        assert_eq!(plan.invocation.program, "mcdc");
        assert_eq!(plan.invocation.cwd.as_deref(), Some("/w/cdc"));
        let args: Vec<_> = plan
            .invocation
            .args
            .iter()
            .map(|a| match a {
                doris_plugin::Arg::Lit(s) => s.as_str(),
                _ => "?",
            })
            .collect();
        assert_eq!(args, ["-i", "/w/script/run.tcl"]);
        assert_eq!(plan.report, "reports/cdc.new.rpt");
        assert_eq!(plan.logs, ["mcdc.log", "stdout.log"]);
        assert_eq!(plan.mkdirs, ["reports"]);
        assert_eq!(plan.invocation.resources[0].pool, "meridiancdc");

        let mut cdc = request();
        cdc.reset_scenarios = Some("/r/s.tcl".into());
        assert!(check(Kind::Cdc, &Options::default(), cdc).is_err());
    }

    #[test]
    fn a_projects_own_script_reads_opentitans_variables() {
        let mut req = request();
        req.script = Some("/r/run-rdc.tcl".into());
        req.reset_scenarios = Some("/r/s.tcl".into());
        req.waves = true;
        let opts: Options = options(r#"{"report": "REPORT/mrdc.new.rpt"}"#).unwrap();
        let plan = check(Kind::Rdc, &opts, req.clone()).unwrap();
        assert!(plan.script.is_none());
        let env: Vec<(&str, &str)> = plan
            .invocation
            .env
            .iter()
            .map(|v| {
                let doris_plugin::Arg::Lit(value) = &v.value else {
                    panic!("not text")
                };
                (v.name.as_str(), value.as_str())
            })
            .collect();
        for want in [
            ("SV_FLIST", "../flatten/filelist.f"),
            ("DUT", "chip"),
            ("PARAMS", "W=8"),
            ("CONSTRAINT", "/r/a.sdc /r/b.sdc"),
            ("RDC_WAIVER_FILE", "/r/waivers.tcl"),
            ("RESET_SCENARIO_FILE", "/r/s.tcl"),
            ("WAVES", "vcd"),
            ("ENV_FILE", ""),
        ] {
            assert!(env.contains(&want), "{want:?} not in {env:?}");
        }
        assert_eq!(plan.report, "REPORT/mrdc.new.rpt");

        req.waivers.push("/r/more.tcl".into());
        let err = check(Kind::Rdc, &opts, req).unwrap_err();
        assert!(err.contains("one waiver file"), "{err}");
    }

    const REPORT: &str = "\
Summary of Policy: NEW
 GROUP MRDC_ANALYSIS_CHECKS
 GROUP ERROR
  INSTANCE E_RST_METASTABILITY 1 1
 GROUP SDC_ENV_LINT
 GROUP REVIEW
  INSTANCE S_CONF_ENV 1 1 2
 GROUP INFO
  INSTANCE I_DONE 1 1
Rule Details of Policy: NEW
E_RST_METASTABILITY: a -> b
S_CONF_ENV: scanmode
I_DONE: done
";

    #[test]
    fn parses_the_log_then_the_report() {
        let log = "  WARN [#25010] unused\n  WARN [#40000] odd\n";
        let r = parse(&Options::default(), Some(REPORT), None, log).unwrap();
        assert!(r.reported);
        let got: Vec<_> = r
            .messages
            .iter()
            .map(|m| (m.category.as_str(), m.level, m.rule.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("flow", CrossingLevel::Warning, None),
                ("rdc", CrossingLevel::Error, Some("E_RST_METASTABILITY")),
                ("sdc", CrossingLevel::Review, Some("S_CONF_ENV")),
                ("sdc", CrossingLevel::Info, Some("I_DONE")),
            ]
        );
        assert_eq!(r.rules[1].waived, 2);

        let own: Options = options(r#"{"ignored_warnings": []}"#).unwrap();
        let r = parse(&own, None, None, log).unwrap();
        assert!(!r.reported);
        assert_eq!(r.messages.len(), 2);
        assert!(parse(&own, Some("no summary"), None, log).is_err());
    }

    #[test]
    fn findings_of_the_failing_levels_fail() {
        let all = [
            CrossingLevel::Review,
            CrossingLevel::Warning,
            CrossingLevel::Error,
        ];
        let r = parse(&Options::default(), Some(REPORT), None, "").unwrap();
        assert_eq!(
            judge(&r, 0, "stdout.log", &all),
            Outcome::Failed("1 error, 0 warnings, 1 review; see stdout.log".into())
        );
        // An info fails nothing unless it is asked to.
        let clean = CrossingReport {
            messages: r
                .messages
                .iter()
                .filter(|m| m.level == CrossingLevel::Info)
                .cloned()
                .collect(),
            ..r.clone()
        };
        assert_eq!(judge(&clean, 0, "l", &all), Outcome::Passed);
        assert!(matches!(judge(&clean, 3, "l", &all), Outcome::StepError(_)));
        assert!(matches!(
            judge(&clean, 0, "l", &[CrossingLevel::Info]),
            Outcome::Failed(_)
        ));
        // Errors only.
        assert_eq!(
            judge(&r, 0, "l", &[CrossingLevel::Error]),
            Outcome::Failed("1 error; see l".into())
        );
    }

    #[test]
    fn no_licence_or_no_report_is_a_step_error() {
        let log = "FlexNet Licensing error:-15,10.\n";
        let r = parse(&Options::default(), None, None, log).unwrap();
        assert_eq!(
            judge(&r, 1, "mrdc.log", &[CrossingLevel::Error]),
            Outcome::StepError("FlexNet Licensing error:-15,10.; see mrdc.log".into())
        );
        let r = parse(
            &Options::default(),
            None,
            None,
            "Error: cannot open 'x.sv'\n",
        )
        .unwrap();
        assert_eq!(
            judge(&r, 2, "mrdc.log", &[CrossingLevel::Error]),
            Outcome::StepError(
                "exited with code 2 without writing its report: cannot open 'x.sv'; see mrdc.log"
                    .into()
            )
        );
    }

    #[test]
    fn writes_the_script_its_callback_describes() {
        let err = write_script("{}", "/w/script").unwrap_err();
        assert!(err.contains("not a script"), "{err}");
    }
}
