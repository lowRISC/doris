// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! slang as a linter: it parses, elaborates and type checks the design,
//! and reports what the SystemVerilog standard does not allow, with
//! warnings for what is legal but suspect.

use doris_plugin::lint::{message, source_place, verdict};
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

/// The `tools.slang` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The lint step.
    #[serde(default)]
    pub lint: StepOptions,
}

/// slang writes its diagnostics to stderr and a summary to stdout.
const LOGS: &[&str] = &["stderr.log", "stdout.log"];

struct Slang;

impl tool::Guest for Slang {
    fn describe() -> Info {
        Info {
            name: "slang".into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec!["slang".into(), "--version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("slang has no callback `{call}`"))
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("slang has no judge `{call}`"))
    }
}

impl linter::Guest for Slang {
    fn backend(_opts: String) -> FilelistFormat {
        FilelistFormat::Slang
    }

    fn lint(opts: String, req: LintRequest) -> Result<LintPlan, String> {
        let opts: Options = options(&opts)?;
        // The top module is in the command file: the flatten step puts the
        // design file's there in place of the target's.
        let inv = Invocation::new("slang")
            .tool()
            .arg("-f")
            .arg(&req.filelist)
            // After the argument file, so they win over the target's.
            .args(&opts.lint.args)
            .cwd(req.dir);
        Ok(LintPlan {
            invocation: inv,
            // slang's exit code says what kind of failure it had, and the
            // codes are not the same in every version. The messages decide.
            complete_on: ExitCodes::Any,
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

export!(Slang);

/// The messages in slang's output. Each starts a line:
/// `FILE:LINE:COLUMN: error: TEXT` or `... warning: TEXT [-WNAME]`, without
/// the place if it is not about a place in the source. Notes, and the source
/// lines shown under a message, are left in the log.
pub fn parse(log: &str) -> Vec<LintMessage> {
    let mut out = Vec::new();
    for line in log.lines() {
        let found = [
            ("error: ", Severity::Error),
            ("warning: ", Severity::Warning),
        ]
        .into_iter()
        .find_map(|(word, severity)| {
            if let Some(text) = line.strip_prefix(word) {
                return Some((severity, None, text));
            }
            let (at, text) = line.split_once(&format!(": {word}"))?;
            Some((severity, Some(source_place(at)?), text))
        });
        let Some((severity, place, text)) = found else {
            continue;
        };
        let text = text.trim();
        let rule = text
            .strip_suffix(']')
            .and_then(|t| t.rsplit_once(" [-W"))
            .filter(|(_, rule)| !rule.is_empty() && !rule.contains(' '));
        let (text, rule) = match rule {
            Some((text, rule)) => (text, Some(rule.to_owned())),
            None => (text, None),
        };
        out.push(message(severity, rule, place, text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_errors_and_warnings() {
        let log = "\
../filelist/work/src/a_0/rtl/c.sv:4:14: warning: implicit conversion truncates from 8 to 4 bits [-Wwidth-trunc]
  assign q = spare;
           ~ ^~~~~
../filelist/work/src/a_0/rtl/c.sv:5:3: error: unknown module 'mm'
  mm u();
  ^~
../filelist/work/src/a_0/rtl/c.sv:2:3: note: declared here
error: 'zz' is not a valid top-level module
warning: no top-level modules found in design [-Wmissing-top]
Top level design units:
    c

Build failed: 2 errors, 2 warnings
";
        let got = parse(log);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0].severity, Severity::Warning);
        assert_eq!(got[0].rule.as_deref(), Some("width-trunc"));
        assert_eq!(
            got[0].text,
            "implicit conversion truncates from 8 to 4 bits"
        );
        assert_eq!(
            got[0].file.as_deref(),
            Some("../filelist/work/src/a_0/rtl/c.sv")
        );
        assert_eq!((got[0].line, got[0].column), (Some(4), Some(14)));
        assert_eq!(got[1].severity, Severity::Error);
        assert_eq!(got[1].rule, None);
        assert_eq!(got[1].text, "unknown module 'mm'");
        assert_eq!((got[2].severity, &got[2].file), (Severity::Error, &None));
        assert_eq!(got[2].text, "'zz' is not a valid top-level module");
        assert_eq!(got[3].rule.as_deref(), Some("missing-top"));
    }
}
