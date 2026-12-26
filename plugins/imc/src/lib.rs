// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Cadence IMC as a coverage reporter. It reads the databases Xcelium
//! writes.

use doris_plugin::{
    Invocation, NamedPath, Outcome, StepOptions, flexnet_no_licence, fs, join, options,
};
use serde::Deserialize;

wit_bindgen::generate!({
    world: "doris:plugin/coverage-reporter-plugin",
    path: "../../wit",
    with: {
        "doris:plugin/types@0.1.0": doris_plugin::types,
        "doris:plugin/host@0.1.0": doris_plugin::host,
    },
});

use exports::doris::plugin::coverage_reporter::{
    self, CoverageScope, ReportAction, ReportFile, ReportPlan, ReportRequest,
};
use exports::doris::plugin::tool::{self, Capability, Info, Judging, Licensing, VersionFrom};

/// The resource pool an `imc` holds one of: the site's IMC licences.
pub const POOL: &str = "imc";
const SUMMARY: &str = "summary.txt";
const DETAIL: &str = "detail.txt";
const HTML: &str = "html";
/// The judge of the coverage step: IMC's exit code says nothing.
const JUDGE: &str = "errors";

/// The `tools.imc` table of a flow config file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    /// The coverage step.
    #[serde(default)]
    pub coverage: StepOptions,
}

/// A path as one Tcl word.
fn tcl_word(path: &str) -> String {
    format!("{{{path}}}")
}

struct Imc;

impl tool::Guest for Imc {
    fn describe() -> Info {
        Info {
            name: "imc".into(),
            licence_pools: vec![POOL.into()],
            licensing: Some(Licensing {
                queue_args: vec!["-licqueue".into()],
                no_licence: flexnet_no_licence(),
                licence_resumed: vec![],
                logs: vec![],
            }),
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        options::<Options>(&opts).map(|_| ())
    }

    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Command(vec!["imc".into(), "-version".into()])
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, _dir: String) -> Result<(), String> {
        Err(format!("imc has no callback `{call}`"))
    }

    /// IMC exits with code 0 whatever happened, so an error is found in
    /// what it printed: a line starting `*E,` or `*F,`. Its messages go to
    /// stderr.
    fn judge(_opts: String, call: String, judging: Judging) -> Outcome {
        if call != JUDGE {
            return Outcome::StepError(format!("imc has no judge `{call}`"));
        }
        for name in ["stderr.log", "stdout.log"] {
            let log = join(&judging.dir, name);
            let text = fs::read_to_string(&log).unwrap_or_default();
            if let Some(line) = text
                .lines()
                .find(|l| l.starts_with("*E,") || l.starts_with("*F,"))
            {
                return Outcome::StepError(format!("{}; see {log}", line.trim_end()));
            }
        }
        Outcome::Passed
    }
}

impl coverage_reporter::Guest for Imc {
    fn reads(_opts: String) -> String {
        "Cadence".into()
    }

    fn report(opts: String, req: ReportRequest) -> Result<ReportPlan, String> {
        if req.merge.is_some() {
            return Err("IMC database merging is unavailable".into());
        }
        let opts: Options = options(&opts)?;
        // The reports are written relative to the step's directory, where
        // IMC runs. `report` is IMC's legacy text report: `report_metrics`
        // only writes HTML.
        let covergroups = "-type -all -metrics covergroup -source off";
        let commands = [
            format!("load -run {}", tcl_word(&req.database)),
            // Keeps the HTML report's data in a file of its own, which
            // dvplan reads.
            "config reports.detachable_report_data -set true".to_owned(),
            format!("report -summary {covergroups} -out {SUMMARY}"),
            format!("report -detail {covergroups} -out {DETAIL}"),
            format!(
                "report_metrics -out {HTML} -overwrite -detail -metrics all -kind aggregate \
                 -source on -exclComments -assertionStatus -allAssertionCounters -all"
            ),
        ];
        let invocation = Invocation::new("imc")
            .tool()
            .args(&opts.coverage.args)
            .arg("-execcmd")
            .arg(commands.join("; "))
            // One of the site's IMC licences, for as long as it runs.
            .resource(POOL, 1)
            .cwd(&req.dir);
        let output = |name: &str, file: &str| NamedPath {
            name: name.into(),
            path: join(&req.dir, file),
        };
        Ok(ReportPlan {
            action: ReportAction::Exec(invocation),
            outputs: vec![
                output("summary", SUMMARY),
                output("detail", DETAIL),
                output("html", HTML),
            ],
            judge: Some(JUDGE.into()),
        })
    }

    fn summary(_opts: String) -> String {
        SUMMARY.into()
    }

    fn files(_opts: String) -> Vec<ReportFile> {
        [
            ("summary.txt", SUMMARY),
            ("detail.txt", DETAIL),
            ("HTML report", "html/index.html"),
        ]
        .into_iter()
        .map(|(label, path)| ReportFile {
            label: label.into(),
            path: path.into(),
        })
        .collect()
    }

    /// The rows of the covergroup summary, one per module:
    ///
    /// ```text
    /// name            CoverGroup Average   CoverGroup Covered
    /// ---------------------------------------------------------
    /// isa_coverage    89.18%               84.92% (107/126)
    /// ```
    fn parse(_opts: String, summary: String) -> Vec<CoverageScope> {
        summary.lines().filter_map(parse_row).collect()
    }
}

export!(Imc);

fn parse_row(line: &str) -> Option<CoverageScope> {
    let mut words = line.split_whitespace();
    let name = words.next()?;
    let average = words.next()?.strip_suffix('%')?.parse().ok()?;
    words.next()?.strip_suffix('%')?;
    let (covered, total) = words
        .next()?
        .strip_prefix('(')?
        .strip_suffix(')')?
        .split_once('/')?;
    Some(CoverageScope {
        name: name.to_owned(),
        average,
        covered: covered.parse().ok()?,
        total: total.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_covergroup_summary() {
        let summary = "\
name                                     CoverGroup Average   CoverGroup Covered
-----------------------------------------------------------------------------------
alu_coverage                             100.00%              100.00% (16/16)
isa_coverage                             89.18%               84.92% (107/126)
empty_scope                              n/a                  n/a
";
        let rows: Vec<_> = summary
            .lines()
            .filter_map(parse_row)
            .map(|s| (s.name, s.average, s.covered, s.total))
            .collect();
        assert_eq!(
            rows,
            [
                ("alu_coverage".to_owned(), 100.0, 16, 16),
                ("isa_coverage".to_owned(), 89.18, 107, 126),
            ]
        );
    }
}
