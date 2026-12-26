// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Real Intent AscentLint as a linter: it analyzes and elaborates the
//! design, and checks it against the rules of the policy its run script
//! loads.

use doris_plugin::lint::{message, source_place, verdict};
use doris_plugin::{
    ExitCodes, FilelistFormat, Invocation, LintMessage, Outcome, Severity, StepOptions,
    flexnet_no_licence, options,
};
use serde::Deserialize;

wit_bindgen::generate!({
    world: "doris:plugin/linter-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::linter::{self, LintPlan, LintRequest};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, Licensing, VersionFrom};

/// The `tools.ascentlint` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The lint step.
    #[serde(default)]
    pub lint: StepOptions,
}

const PROGRAM: &str = "ascentlint";

/// The line of `ascentlint -version` that names the release and its build,
/// such as `AscentLint 2022.A.P23.1 for RHEL7.0-64, Rev 217613, Built On
/// 01/29/2026 At 10:04:29`.
const VERSION_LINE: &str = "ascentlint -version | grep -m 1 '^[[:space:]]*AscentLint '";

/// The resource pool a run holds one of: the site's AscentLint licences.
pub const POOL: &str = "ascentlint";

/// The run script has AscentLint write its violations to the report; the
/// log has what went wrong in reading the design, and licensing.
const REPORT: &str = "ascentlint.rpt";
const LOG: &str = "ascentlint.log";

/// What `xargs` exits with when the command it ran exited with 1 to 125,
/// and with 255.
const XARGS_COMMAND_FAILED: i32 = 123;
const XARGS_COMMAND_255: i32 = 124;

/// How the log starts a line that says no licence could be had.
const LICENCE_ERROR: &str = "FlexNet Licensing error";

struct Ascentlint;

impl tool::Guest for Ascentlint {
    fn describe() -> Info {
        Info {
            name: "ascentlint".into(),
            licence_pools: vec![POOL.into()],
            licensing: Some(Licensing {
                queue_args: vec!["-wait_license".into()],
                no_licence: flexnet_no_licence(),
                licence_resumed: vec![],
                logs: vec![LOG.into()],
            }),
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        // `-version` prints a banner with the date, the host and the working
        // directory, which would change every step's cache key on every run.
        // Its line that names the release and build is the version; grep
        // fails if there is none.
        VersionFrom::Command(vec!["sh".into(), "-c".into(), VERSION_LINE.into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("ascentlint has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("ascentlint has no judge `{call}`"))
    }
}

impl linter::Guest for Ascentlint {
    fn backend(_opts: String) -> FilelistFormat {
        FilelistFormat::Ascentlint
    }

    fn lint(opts: String, req: LintRequest) -> Result<LintPlan, String> {
        let opts: Options = options(&opts)?;
        // AscentLint's options are in the flag file, with `-i` and the run
        // script, and are only known once the filelist step has run. So
        // `xargs` reads them from it, one per line, and puts them last.
        let inv = Invocation::new("xargs")
            .needs([PROGRAM])
            .tool()
            .resource(POOL, 1)
            .arg("-a")
            .arg(&req.flag_file)
            .args(["-d", "\\n", PROGRAM, "-log", LOG])
            .args(&opts.lint.args)
            .cwd(req.dir);
        Ok(LintPlan {
            invocation: inv,
            // AscentLint's exit codes are not documented to say what it
            // found, so its messages decide. xargs exits 126 or 127 if it
            // could not start it, and 125 if it was killed.
            complete_on: ExitCodes::Only(vec![0, XARGS_COMMAND_FAILED, XARGS_COMMAND_255]),
        })
    }

    fn logs(_opts: String) -> Vec<String> {
        vec![REPORT.into(), LOG.into()]
    }

    fn parse(_opts: String, log: String) -> Vec<LintMessage> {
        parse(&log)
    }

    fn judge(_opts: String, messages: Vec<LintMessage>, code: i32, log: String) -> Outcome {
        judge(&messages, code, &log)
    }
}

export!(Ascentlint);

/// A licensing error says nothing about the design: the step did not run.
pub fn judge(messages: &[LintMessage], code: i32, log: &str) -> Outcome {
    match messages.iter().find(|m| m.text.starts_with(LICENCE_ERROR)) {
        Some(m) => Outcome::StepError(format!("{}; see {LOG}", m.text)),
        None => verdict(messages, code, log),
    }
}

/// The messages in AscentLint's report and log.
///
/// The report has a table for each rule, with `-compat`: each row is its
/// severity, `E`, `W` or `I`, then `RULE:`, `FILE:LINE` and the text, in
/// columns padded with spaces, and then columns that are left out. `FILE` is
/// the file's name only. A violation found at several places has a row for
/// each, and each row is a message, as OpenTitan's parser counts them; the
/// report's summary counts the violation once. Infos are not messages: they
/// fail nothing. A text too long for its line goes on in the next, which is
/// left out.
///
/// In the log, `Error: `, `ERROR` and `  ERR ` start an error in reading the
/// design or running the script, and `Warning: ` and `  WARN ` a warning,
/// except that a licence will expire. A licensing error is an error.
pub fn parse(log: &str) -> Vec<LintMessage> {
    let mut out = Vec::new();
    for line in log.lines() {
        if let Some(m) = violation(line).or_else(|| flow(line)) {
            out.push(m);
        }
    }
    out
}

/// What separates the report's columns, at the least.
const COLUMN_GAP: &str = "   ";

/// A line of the report.
fn violation(line: &str) -> Option<LintMessage> {
    let (severity, rest) = line.split_once(' ')?;
    let severity = match severity {
        "E" => Severity::Error,
        "W" => Severity::Warning,
        _ => return None,
    };
    // The rule is what makes it a violation, and not the table's header or
    // another line that starts with a letter.
    let (rule, rest) = rest.trim_start().split_once(':')?;
    let is_rule = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
    if rule.is_empty() || !rule.chars().all(is_rule) {
        return None;
    }
    let (rule, rest) = (Some(rule.to_owned()), rest.trim());
    let (place, text) = match rest.split_once(char::is_whitespace) {
        Some((at, text)) => match source_place(at) {
            Some(place) => (Some(place), text.trim()),
            None => (None, rest),
        },
        None => (source_place(rest), ""),
    };
    let text = if text.is_empty() { rest } else { text };
    // The text's column is padded to the longest in its table, and is
    // followed by `AuxLocation`, `RuleContentStatus` and `Comments`, each
    // three spaces after the one before.
    let text = text.split(COLUMN_GAP).next().unwrap_or(text).trim_end();
    Some(message(severity, rule, place, text))
}

/// A line of the log.
fn flow(line: &str) -> Option<LintMessage> {
    if line.starts_with(LICENCE_ERROR) {
        return Some(message(Severity::Error, None, None, line.trim()));
    }
    if line.starts_with("Warning: License will expire") {
        return None;
    }
    let found = [
        ("Error: ", Severity::Error),
        ("ERROR", Severity::Error),
        ("  ERR ", Severity::Error),
        ("Warning: ", Severity::Warning),
        ("  WARN ", Severity::Warning),
    ]
    .into_iter()
    .find_map(|(prefix, severity)| Some((severity, line.strip_prefix(prefix)?)));
    let (severity, text) = found?;
    let text = text.trim_start_matches(':').trim();
    Some(message(severity, None, None, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_violations_from_the_report() {
        // As AscentLint 2022.A writes a table: a header, columns padded to
        // the longest in the table, a violation at two places, columns
        // after the text, and, as the user guide shows, a text that goes on
        // in the next line.
        let report = "\
S   RuleName        Location        Details                                AuxLocation   RuleContentStatus   Comments
-   -------------   -------------   ------------------------------------   -----------   -----------------   --------

E   MULTI_DRIVEN:   uart_core.sv:8  'y' has 2 drivers, also driven at                    New
design.v:6
E   MULTI_DRIVEN:   uart.sv:40      'q' has 2 drivers                      uart.sv:41    New

W   NOT_READ:       uart.sv:7       Signal 'spare' is not read from                      New
I   CASE_INC:       uart_core.sv:117 Case statement tag not specified for value 'h3      New
W NO_PLACE: The design has a property
E is not a violation: it has no rule
";
        let got = parse(report);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0].severity, Severity::Error);
        assert_eq!(got[0].rule.as_deref(), Some("MULTI_DRIVEN"));
        assert_eq!(got[0].file.as_deref(), Some("uart_core.sv"));
        assert_eq!((got[0].line, got[0].column), (Some(8), None));
        assert_eq!(got[0].text, "'y' has 2 drivers, also driven at");
        assert_eq!(got[1].file.as_deref(), Some("uart.sv"));
        assert_eq!(got[1].line, Some(40));
        assert_eq!(got[1].text, "'q' has 2 drivers");
        assert_eq!(got[2].severity, Severity::Warning);
        assert_eq!(got[2].rule.as_deref(), Some("NOT_READ"));
        assert_eq!(got[2].text, "Signal 'spare' is not read from");
        assert_eq!(got[3].rule.as_deref(), Some("NO_PLACE"));
        assert_eq!(got[3].file, None);
        assert_eq!(got[3].text, "The design has a property");
    }

    #[test]
    fn reads_errors_and_warnings_from_the_log() {
        let log = "\
Warning: License will expire in 10 days
Warning: something about the run
  ERR [#40001] could not open file 'b.sv'
  WARN [#39024] a construct is not supported
Error: elaboration failed
Info: done
";
        let got = parse(log);
        let texts: Vec<_> = got.iter().map(|m| (m.severity, m.text.as_str())).collect();
        assert_eq!(
            texts,
            [
                (Severity::Warning, "something about the run"),
                (Severity::Error, "[#40001] could not open file 'b.sv'"),
                (Severity::Warning, "[#39024] a construct is not supported"),
                (Severity::Error, "elaboration failed"),
            ]
        );
        assert!(got.iter().all(|m| m.rule.is_none() && m.file.is_none()));
    }

    #[test]
    fn a_licensing_error_is_a_step_error_and_a_violation_fails() {
        let log = "FlexNet Licensing error:-15,10. System Error: 111\n";
        let got = parse(log);
        assert!(matches!(judge(&got, 123, LOG), Outcome::StepError(_)));
        let got = parse("W  NOT_READ: a.sv:7 Signal 'spare' is not read from\n");
        assert!(matches!(judge(&got, 123, REPORT), Outcome::Failed(_)));
        assert_eq!(judge(&[], 0, REPORT), Outcome::Passed);
        assert!(matches!(judge(&[], 123, REPORT), Outcome::StepError(_)));
    }
}
