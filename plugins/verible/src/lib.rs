// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Verible as a linter: `verible-verilog-lint`, a style linter. It checks
//! each file by itself, without preprocessing or elaborating it.

use doris_plugin::lint::{Place, message, source_place, verdict};
use doris_plugin::{
    ExitCodes, FilelistFormat, Invocation, LintMessage, Outcome, Severity, StepOptions, options,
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
use exports::doris::plugin::tool::{self, Capability, Info, Judging, VersionFrom};

/// The `tools.verible` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The lint step.
    #[serde(default)]
    pub lint: StepOptions,
}

const PROGRAM: &str = "verible-verilog-lint";

/// Verible writes syntax errors to one stream and rule violations to the
/// other. Which is which has changed between versions, so both are read.
const LOGS: &[&str] = &["stdout.log", "stderr.log"];

/// What `xargs` exits with when a command it ran exited with 1 to 125.
const XARGS_COMMAND_FAILED: i32 = 123;

struct Verible;

impl tool::Guest for Verible {
    fn describe() -> Info {
        Info {
            name: "verible".into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec![PROGRAM.into(), "--version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("verible has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("verible has no judge `{call}`"))
    }
}

impl linter::Guest for Verible {
    fn backend(_opts: String) -> FilelistFormat {
        FilelistFormat::Verible
    }

    fn lint(opts: String, req: LintRequest) -> Result<LintPlan, String> {
        let opts: Options = options(&opts)?;
        // Verible takes the files to lint as arguments and reads no
        // argument file, and the files are only known once the filelist
        // step has run. So `xargs` reads them from the flattened list. It
        // runs Verible more than once if they don't fit one command line,
        // and each run gets the same flags from the flag file.
        let inv = Invocation::new("xargs")
            .needs([PROGRAM])
            .tool()
            .arg("-a")
            .arg(&req.filelist)
            // xargs reads `\n` as a newline: one file per line.
            .args(["-d", "\\n", PROGRAM])
            // Relative to the step's directory, like the paths in the list.
            .arg(format!("--flagfile={}", req.flag_file))
            // After the flag file, so they win over the target's.
            .args(&opts.lint.args)
            .cwd(req.dir);
        Ok(LintPlan {
            invocation: inv,
            // Verible exits 1 for a violation or a syntax error, which the
            // flags make fatal, and xargs then exits 123.
            complete_on: ExitCodes::Only(vec![0, XARGS_COMMAND_FAILED]),
        })
    }

    fn logs(_opts: String) -> Vec<String> {
        LOGS.iter().map(|l| (*l).to_owned()).collect()
    }

    fn parse(_opts: String, log: String) -> Vec<LintMessage> {
        parse(&log)
    }

    fn judge(_opts: String, messages: Vec<LintMessage>, code: i32, log: String) -> Outcome {
        verdict(&messages, code, &log)
    }
}

export!(Verible);

/// `FILE:LINE:COLUMN` at the start of a message, where the column can be a
/// range (`3-9`) and a range over several lines adds `:LINE:COLUMN`.
fn place(place: &str) -> Option<Place> {
    let mut parts = place.split(':');
    let file = parts.next().filter(|f| !f.is_empty())?;
    let line: u32 = parts.next()?.parse().ok()?;
    let column = parts.next()?;
    let column = column.split_once('-').map_or(column, |(first, _)| first);
    Some((file.into(), line, Some(column.parse().ok()?)))
}

/// The messages in Verible's output. Each is one line:
/// `FILE:LINE:COLUMN: TEXT [Style: SECTION] [RULE]` for a rule violation,
/// and `FILE:LINE:COLUMN: TEXT` for a syntax error. A violation is a
/// warning and a syntax error is an error.
pub fn parse(log: &str) -> Vec<LintMessage> {
    let mut out = Vec::new();
    for line in log.lines() {
        let Some((at, text)) = line.split_once(": ") else {
            continue;
        };
        let Some(at) = place(at).or_else(|| source_place(at)) else {
            continue;
        };
        let text = text.trim();
        let rule = text
            .strip_suffix(']')
            .and_then(|t| t.rsplit_once('['))
            .filter(|(_, rule)| !rule.is_empty() && !rule.contains(' '));
        let (text, rule) = match rule {
            Some((text, rule)) => (text.trim_end(), Some(rule.to_owned())),
            None => (text, None),
        };
        let severity = if rule.is_some() {
            Severity::Warning
        } else {
            Severity::Error
        };
        out.push(message(severity, rule, Some(at), text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_violations_and_syntax_errors() {
        let log = "\
../filelist/work/src/a_0/rtl/a.sv:1:23-25: input port names must end with _i, _ni or _pi [Style: suffixes-for-signals-and-types] [port-name-suffix]
../filelist/work/src/a_0/rtl/a.sv:4:1:6:3: Explicitly define a storage type [Style: constants] [explicit-parameter-storage-type]
../filelist/work/src/a_0/rtl/b.sv:2:12: syntax error at token \";\"
Usage: verible-verilog-lint [options] <file> [<file>...]
";
        let got = parse(log);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].severity, Severity::Warning);
        assert_eq!(got[0].rule.as_deref(), Some("port-name-suffix"));
        assert_eq!(
            got[0].file.as_deref(),
            Some("../filelist/work/src/a_0/rtl/a.sv")
        );
        assert_eq!((got[0].line, got[0].column), (Some(1), Some(23)));
        assert_eq!(
            got[0].text,
            "input port names must end with _i, _ni or _pi [Style: suffixes-for-signals-and-types]"
        );
        assert_eq!((got[1].line, got[1].column), (Some(4), Some(1)));
        assert_eq!(
            got[1].rule.as_deref(),
            Some("explicit-parameter-storage-type")
        );
        assert_eq!(got[2].severity, Severity::Error);
        assert_eq!(got[2].rule, None);
        assert_eq!(got[2].text, "syntax error at token \";\"");
    }
}
