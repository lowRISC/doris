// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! doris's own coverage reporter: it reads the coverage file a Verilator
//! run wrote, and reports the counts of the cover properties the Verilator
//! plugin made of each covergroup bin as the covergroups they came from.

use doris_plugin::{NamedPath, Outcome, fs, host, join};
use serde::Deserialize;
use verilator_cov::{detail, html_body, read_bins, summarise};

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
use exports::doris::plugin::tool::{self, Capability, Info, Judging, VersionFrom};

/// The name config binds the reporter by.
const NAME: &str = "doris";
const SUMMARY: &str = "summary.json";
const DETAIL: &str = "detail.txt";
/// The directory of the HTML report, and the page in it.
const HTML: &str = "html";
const HTML_INDEX: &str = "html/index.html";

/// The reporter has no options.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {}

/// What the coverage step does: report on the database at this path.
#[derive(Debug, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    database: String,
    merge: Option<Vec<String>>,
}

struct DorisCov;

impl tool::Guest for DorisCov {
    fn describe() -> Info {
        Info {
            name: NAME.into(),
            licence_pools: vec![],
            licensing: None,
        }
    }

    fn check_options(opts: String) -> Result<(), String> {
        doris_plugin::options::<Options>(&opts).map(|_| ())
    }

    /// The reporter is the plugin, whose content is in every cache key of
    /// a step that uses it.
    fn probe(_opts: String) -> VersionFrom {
        VersionFrom::Version(env!("CARGO_PKG_VERSION").into())
    }

    fn key_env(_opts: String, _capability: Capability) -> Vec<String> {
        vec![]
    }

    fn run(_opts: String, call: String, dir: String) -> Result<(), String> {
        let Report { database, merge } = serde_json::from_str(&call).map_err(|e| e.to_string())?;
        let dat = fs::read_to_string(&database).map_err(|e| format!("reading {database}: {e}"))?;
        let dat = if let Some(paths) = merge {
            use verilator_cov::database::Database;
            let mut db = Database::parse(&dat)?;
            let mut cases = vec![db.code()];
            for path in paths {
                let next = Database::parse(&fs::read_to_string(&path)?)?;
                cases.push(next.code());
                db.merge(next)?;
            }
            let counters = serde_json::json!({"cases":cases, "merged":db.code()});
            fs::write(&join(&dir, "code.json"), counters.to_string())?;
            let merged = db.render();
            fs::write(&join(&dir, "merged.dat"), merged.clone())?;
            merged
        } else {
            dat
        };
        let bins = read_bins(&dat);
        let summary = serde_json::to_string_pretty(&summarise(&bins)).map_err(|e| e.to_string())?;
        fs::write(&join(&dir, SUMMARY), summary + "\n")?;
        fs::write(&join(&dir, DETAIL), detail(&bins))?;
        fs::create_dir_all(&join(&dir, HTML))?;
        let page = host::page("Functional coverage", &html_body(&bins));
        fs::write(&join(&dir, HTML_INDEX), page)
    }

    fn judge(_opts: String, call: String, _judging: Judging) -> Outcome {
        Outcome::StepError(format!("doris has no judge `{call}`"))
    }
}

impl coverage_reporter::Guest for DorisCov {
    fn reads(_opts: String) -> String {
        "Verilator".into()
    }

    fn report(_opts: String, req: ReportRequest) -> Result<ReportPlan, String> {
        let call = serde_json::to_string(&Report {
            database: req.database,
            merge: req.merge.clone(),
        })
        .map_err(|e| e.to_string())?;
        let output = |name: &str, file: &str| NamedPath {
            name: name.into(),
            path: join(&req.dir, file),
        };
        let mut outputs = vec![
            output("summary", SUMMARY),
            output("detail", DETAIL),
            output("html", HTML),
        ];
        if req.merge.is_some() {
            outputs.extend([output("merged", "merged.dat"), output("code", "code.json")]);
        }
        Ok(ReportPlan {
            action: ReportAction::Call(call),
            outputs,
            judge: None,
        })
    }

    fn summary(_opts: String) -> String {
        SUMMARY.into()
    }

    fn files(_opts: String) -> Vec<ReportFile> {
        [
            ("detail.txt", DETAIL),
            ("summary.json", SUMMARY),
            ("HTML report", HTML_INDEX),
        ]
        .into_iter()
        .map(|(label, path)| ReportFile {
            label: label.into(),
            path: path.into(),
        })
        .collect()
    }

    fn parse(_opts: String, summary: String) -> Vec<CoverageScope> {
        let scopes: Vec<verilator_cov::CoverageScope> =
            serde_json::from_str(&summary).unwrap_or_default();
        scopes
            .into_iter()
            .map(|s| CoverageScope {
                name: s.name,
                average: s.average,
                covered: s.covered,
                total: s.total,
            })
            .collect()
    }
}

export!(DorisCov);
