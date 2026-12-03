// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! TestRIG's HTML reports: a page per job with its
//! test table, counterexamples and steps, and an index of the flow's jobs.
//! Everything shown comes from the jobs' result files.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{COVERAGE_STEP, Mode, RESULT_SCHEMA, TestrigResult};
use crate::report::{self, JOB_REPORT, Links, Written, badge, escape, facts, rate_cells};
use crate::tools;

/// A result file's content, checked to be one this doris can report on.
pub fn parse(json: &[u8]) -> Result<TestrigResult> {
    #[derive(serde::Deserialize)]
    struct Header {
        schema: String,
    }
    let header: Header = serde_json::from_slice(json).context("not a result file")?;
    if header.schema != RESULT_SCHEMA {
        bail!(
            "its schema is `{}`, and this doris reports on `{RESULT_SCHEMA}`",
            header.schema
        );
    }
    Ok(serde_json::from_slice(json)?)
}

fn mode(m: Mode) -> &'static str {
    match m {
        Mode::Generate => "generate",
        Mode::Replay => "replay",
    }
}

/// Tests passed and run, over every group.
fn totals(r: &TestrigResult) -> (u32, u32) {
    r.tests
        .iter()
        .fold((0, 0), |(p, n), t| (p + t.passed, n + t.run))
}

/// Bins covered and in all, over every scope.
fn bins(r: &TestrigResult) -> (u32, u32) {
    r.coverage
        .iter()
        .fold((0, 0), |(c, n), s| (c + s.covered, n + s.total))
}

/// The "Coverage" section of a job's page, if the job collects coverage.
fn coverage_section(r: &TestrigResult) -> String {
    let Some(tool) = &r.tool.coverage else {
        return String::new();
    };
    let mut b = String::from("<h2>Coverage</h2>\n");
    if r.coverage.is_empty() {
        b.push_str(
            "<p class=\"muted\">The coverage step did not pass, so there is no coverage summary.</p>\n",
        );
        return b;
    }
    b.push_str(
        "<div class=\"scroll\"><table>\n<tr><th>Scope</th><th class=\"num\">Covergroup average</th>\
         <th class=\"num\">Bins covered</th><th class=\"num\">Bins</th><th class=\"num\">Covered</th></tr>\n",
    );
    for s in &r.coverage {
        let _ = writeln!(
            b,
            "<tr><td class=\"mono\">{}</td><td class=\"num\">{:.2} %</td>{}</tr>",
            escape(&s.name),
            s.average,
            rate_cells(s.covered, s.total)
        );
    }
    let (covered, total) = bins(r);
    let _ = writeln!(
        b,
        "<tr class=\"total\"><td colspan=\"2\">Total</td>{}</tr>\n</table></div>\n\
         <p class=\"muted\">Functional coverage of this run alone, as {} reports it. \
         The full reports are among the files of the <span class=\"mono\">{COVERAGE_STEP}</span> step.</p>",
        rate_cells(covered, total),
        escape(tool)
    );
    b
}

/// The "Instructions" section of a job's page: how often QCVEngine saw each
/// instruction. A result from before doris kept the counts has none.
fn instructions_section(r: &TestrigResult) -> String {
    if r.instructions.is_empty() {
        return String::new();
    }
    let executed: u64 = r.instructions.iter().map(|i| i.notrap + i.trap).sum();
    let trapped: u64 = r.instructions.iter().map(|i| i.trap).sum();
    let mut b = format!(
        "<h2>Instructions</h2>\n<p>{} instructions, executed {executed} times in all, {trapped} of them with a trap.</p>\n",
        r.instructions.len()
    );
    // An instruction that only ever trapped was never seen to do its work.
    let only_trapped: Vec<String> = r
        .instructions
        .iter()
        .filter(|i| i.notrap == 0)
        .map(|i| format!("<span class=\"mono\">{}</span>", escape(&i.name)))
        .collect();
    if !only_trapped.is_empty() {
        let _ = writeln!(
            b,
            "<p>{} only ever trapped: {}.</p>",
            only_trapped.len(),
            only_trapped.join(", ")
        );
    }
    b.push_str(
        "<details><summary>Every instruction</summary>\n<div class=\"scroll\"><table>\n\
         <tr><th>Instruction</th><th class=\"num\">Without a trap</th><th class=\"num\">With a trap</th>\
         <th class=\"num\">Total</th></tr>\n",
    );
    for i in &r.instructions {
        let _ = writeln!(
            b,
            "<tr><td class=\"mono\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            escape(&i.name),
            i.notrap,
            i.trap,
            i.notrap + i.trap
        );
    }
    let _ = writeln!(
        b,
        "<tr class=\"total\"><td>Total</td><td class=\"num\">{}</td><td class=\"num\">{trapped}</td>\
         <td class=\"num\">{executed}</td></tr>\n</table></div></details>\n\
         <p class=\"muted\">Counted by {} over every test of the run. \
         An instruction it never generated is not listed.</p>",
        executed - trapped,
        escape(&r.tool.engine)
    );
    b
}

/// One job's page.
pub fn job_page(r: &TestrigResult, links: &Links) -> String {
    let mut b = String::new();
    if let Some(index) = links.index {
        let _ = writeln!(
            b,
            "<div class=\"crumbs\"><a href=\"{}\">TestRIG results</a> / {}</div>",
            escape(index),
            escape(&r.dut)
        );
    }
    let _ = writeln!(
        b,
        "<h1>TestRIG results: {} {}</h1>",
        escape(&r.dut),
        badge(&r.outcome)
    );

    let mut items: Vec<(&str, String)> = vec![("Job", escape(&r.job))];
    items.push(("Timestamp", escape(&r.timestamp)));
    if let Some(rev) = &r.revision {
        items.push(("Revision", report::revision(rev)));
    }
    items.push(("DUT", escape(&r.tool.dut)));
    items.push(("Reference", escape(&r.tool.reference)));
    items.push(("Engine", escape(&r.tool.engine)));
    items.push(("Mode", mode(r.mode).to_owned()));
    if let Some(seed) = r.seed {
        items.push(("Seed", seed.to_string()));
    }
    if let Some(n) = r.tests_requested {
        items.push(("Tests per group", n.to_string()));
    }
    if let Some(until) = &r.until {
        items.push(("Stopped after", escape(until)));
    }
    b.push_str(&facts(&items));
    if let Some(m) = &r.message {
        let _ = writeln!(b, "<div class=\"message\">{}</div>", escape(m));
    }

    // Test results: a table of name, passing, total and pass rate.
    b.push_str("<h2>Test results</h2>\n");
    if r.tests.is_empty() {
        b.push_str(
            "<p class=\"muted\">The run step did not complete, so there are no test results.</p>\n",
        );
    } else {
        let name = match r.mode {
            Mode::Generate => "Test group",
            Mode::Replay => "Trace",
        };
        let _ = writeln!(
            b,
            "<div class=\"scroll\"><table>\n<tr><th>{name}</th><th>Description</th><th>Outcome</th>\
             <th class=\"num\">Passing</th><th class=\"num\">Total</th><th class=\"num\">Pass rate</th></tr>"
        );
        for t in &r.tests {
            let _ = writeln!(
                b,
                "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td>{}</tr>",
                escape(&t.name),
                escape(t.description.as_deref().unwrap_or("")),
                badge(&t.outcome),
                rate_cells(t.passed, t.run)
            );
        }
        let (passed, run) = totals(r);
        let _ = writeln!(
            b,
            "<tr class=\"total\"><td colspan=\"3\">Total</td>{}</tr>\n</table></div>",
            rate_cells(passed, run)
        );
        let skipped = r.tests.iter().filter(|t| t.outcome == "skipped").count();
        if skipped > 0 {
            let _ = writeln!(
                b,
                "<p class=\"muted\">{skipped} skipped: QCVEngine leaves out the groups the architecture doesn't support.</p>"
            );
        }
    }

    b.push_str(&coverage_section(r));
    b.push_str(&instructions_section(r));

    // Counterexamples, in place of failure buckets.
    b.push_str("<h2>Counterexamples</h2>\n");
    if r.counterexamples.is_empty() {
        b.push_str("<p class=\"muted\">None.</p>\n");
    }
    for c in &r.counterexamples {
        let shown = links
            .job_dir
            .and_then(|d| c.file.strip_prefix(d).ok())
            .unwrap_or(&c.file);
        let _ = writeln!(
            b,
            "<details open><summary class=\"mono\">{}</summary><pre>{}</pre></details>",
            escape(&shown.display().to_string()),
            escape(&c.trace)
        );
    }

    b.push_str(&report::steps_section(&r.steps, links));
    report::page(
        &format!("TestRIG: {} ({})", r.dut, r.outcome),
        &b,
        &report::footer(&r.produced_by, &r.schema),
    )
}

/// An index of jobs: one row per job, each linking to `href`, its page.
/// `about` is facts about what the jobs have in common, with HTML values,
/// and `note` is text shown under the table.
pub fn index_page(
    title: &str,
    about: &[(&str, String)],
    note: &str,
    jobs: &[(String, &TestrigResult)],
) -> String {
    let mut b = format!("<h1>{}</h1>\n", escape(title));
    let count = |outcome: &str| jobs.iter().filter(|(_, r)| r.outcome == outcome).count();
    let mut items = about.to_vec();
    items.extend([
        ("Jobs", jobs.len().to_string()),
        ("Passed", count("passed").to_string()),
        ("Failed", count("failed").to_string()),
        (
            "Other",
            (jobs.len() - count("passed") - count("failed")).to_string(),
        ),
    ]);
    b.push_str(&facts(&items));
    b.push_str(
        "<div class=\"scroll\"><table>\n<tr><th>Design</th><th>DUT</th><th>Outcome</th>\
         <th class=\"num\">Passing</th><th class=\"num\">Total</th><th class=\"num\">Pass rate</th>\
         <th class=\"num\">Bins covered</th><th>Mode</th><th class=\"num\">Seed</th>\
         <th>Revision</th><th>Timestamp</th></tr>\n",
    );
    for (href, r) in jobs {
        let (passed, run) = totals(r);
        let coverage = match bins(r) {
            (_, 0) => "<td class=\"num muted\">-</td>".to_owned(),
            (covered, total) => format!(
                "<td class=\"num\">{:.2} %</td>",
                f64::from(covered) / f64::from(total) * 100.0
            ),
        };
        let _ = writeln!(
            b,
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td>{}{coverage}<td>{}</td><td class=\"num\">{}</td><td>{}</td><td>{}</td></tr>",
            escape(href),
            escape(&r.dut),
            escape(&r.tool.dut),
            badge(&r.outcome),
            rate_cells(passed, run),
            mode(r.mode),
            r.seed.map_or("-".to_owned(), |s| s.to_string()),
            r.revision
                .as_deref()
                .map(report::revision)
                .unwrap_or_default(),
            escape(&r.timestamp),
        );
    }
    let _ = writeln!(b, "</table></div>\n<p class=\"muted\">{}</p>", escape(note));
    let footer = jobs
        .first()
        .map(|(_, r)| report::footer(&r.produced_by, &r.schema))
        .unwrap_or_default();
    report::page(title, &b, &footer)
}

/// The index of one past run's jobs. `title` and `about` head it.
pub fn run_index(title: &str, about: &[(&str, String)], jobs: &[&TestrigResult]) -> String {
    let rows: Vec<(String, &TestrigResult)> = jobs
        .iter()
        .map(|r| (format!("{}/{JOB_REPORT}", report::dir_name(&r.job)), *r))
        .collect();
    index_page(title, about, "The jobs of one run.", &rows)
}

/// The flow's index: the latest result of each job in `flow_dir`.
pub fn latest_index(flow_dir: &Path) -> Result<report::Index> {
    let (results, warnings) = report::load(flow_dir, parse);
    if results.is_empty() {
        bail!(
            "no TestRIG result to report on in {}; `doris run testrig` writes them",
            flow_dir.display()
        );
    }
    let rows: Vec<(String, &TestrigResult)> = results
        .iter()
        .map(|(dir, r)| {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            (format!("{name}/{JOB_REPORT}"), r)
        })
        .collect();
    let note = "Each row is the latest result of that job. Jobs are not necessarily from the \
                same run: compare the revisions and timestamps.";
    let about = report::latest_about(flow_dir);
    Ok((index_page("TestRIG results", &about, note, &rows), warnings))
}

/// The page of the job whose directory is `job_dir`, from its result file.
pub fn latest_job(job_dir: &Path) -> Result<String> {
    let file = job_dir.join("result.json");
    let json = fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let r = parse(&json).with_context(|| file.display().to_string())?;
    let mut step_files = report::step_logs(job_dir, &r.steps);
    // The coverage step's reports, beside its logs.
    // The reporter the result names. Its options change nothing here.
    let reporter = r
        .tool
        .coverage
        .as_deref()
        .and_then(|name| tools::coverage_reporter(name, &Default::default()).ok());
    if let (Some(files), Some(reporter)) = (step_files.get_mut(COVERAGE_STEP), reporter) {
        for (text, file) in reporter.files() {
            if job_dir.join(COVERAGE_STEP).join(&file).exists() {
                files.push((text, format!("{COVERAGE_STEP}/{file}")));
            }
        }
    }
    let links = Links {
        index: Some("../report.html"),
        job_dir: Some(job_dir),
        step_files,
    };
    Ok(job_page(&r, &links))
}

/// Write the page of each job named in `designs`, or of every job if it is
/// empty, and the flow's index of all jobs. `flow_dir` holds the jobs'
/// directories, each with its result file.
pub fn write(flow_dir: &Path, designs: &[String]) -> Result<Written> {
    let index = latest_index(flow_dir)?;
    let (results, _) = report::load(flow_dir, parse);
    let jobs: Vec<(PathBuf, String)> = results.into_iter().map(|(dir, r)| (dir, r.dut)).collect();
    report::write("TestRIG", flow_dir, designs, &jobs, latest_job, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{
        "schema": "dv/testrig-result/1", "dut": "core<1>", "produced_by": "doris 0.1.0",
        "tool": {"dut": "xcelium", "reference": "sail", "engine": "QCVEngine", "coverage": "imc"},
        "revision": "0123456789abcdef0123 (dirty)", "timestamp": "2026-11-18T18:19:17Z",
        "job": "testrig/core@xcelium", "mode": "generate", "tests_requested": 10, "seed": 7,
        "outcome": "failed", "message": "1 test failed",
        "tests": [
            {"name": "arith", "description": "Arithmetic", "outcome": "passed", "passed": 10, "run": 10},
            {"name": "mem", "description": "Memory", "outcome": "failed", "passed": 3, "run": 4},
            {"name": "tsc", "outcome": "skipped", "passed": 0, "run": 0}
        ],
        "counterexamples": [{"file": "/w/counterexamples/k/f.S", "trace": ".4byte 0x13 # <nop>"}],
        "coverage": [
            {"name": "alu_coverage", "average": 100.0, "covered": 16, "total": 16},
            {"name": "isa_coverage", "average": 89.18, "covered": 107, "total": 126}
        ],
        "instructions": [
            {"name": "lui", "notrap": 30, "trap": 0},
            {"name": "sw", "notrap": 6, "trap": 8},
            {"name": "c.<x>", "notrap": 0, "trap": 2}
        ],
        "steps": [{"name": "run", "outcome": "failed", "message": "1 test failed",
                   "seconds": 108.2, "key": "25bbc07ac9571bd3495029a8", "cached": false}]
    }"#;

    #[test]
    fn a_job_page_shows_the_result_and_escapes_it() {
        let r = parse(RESULT.as_bytes()).unwrap();
        let page = job_page(&r, &Links::default());
        assert!(page.contains("TestRIG results: core&lt;1&gt;"));
        assert!(page.contains("<b>Seed</b>7"));
        // 13 of 14 tests passed.
        assert!(page.contains("<td class=\"num\">13</td><td class=\"num\">14</td>"));
        assert!(page.contains("92.86 %"));
        assert!(page.contains(".4byte 0x13 # &lt;nop&gt;"));
        assert!(page.contains("1 m 48 s"));
        // 123 of 142 bins are covered.
        assert!(page.contains("<td class=\"num\">89.18 %</td><td class=\"num\">107</td>"));
        assert!(page.contains("<td class=\"num\">123</td><td class=\"num\">142</td>"));
        // 46 instructions were executed, 10 of them with a trap.
        assert!(page.contains("3 instructions, executed 46 times in all, 10 of them with a trap."));
        assert!(page.contains("1 only ever trapped: <span class=\"mono\">c.&lt;x&gt;</span>."));
        assert!(page.contains(
            "<td class=\"mono\">sw</td><td class=\"num\">6</td><td class=\"num\">8</td><td class=\"num\">14</td>"
        ));
        // No job directory, so no links into one.
        assert!(!page.contains("<a href"));
    }

    #[test]
    fn other_schemas_are_refused() {
        let other = RESULT.replace("testrig-result/1", "testrig-result/9");
        let err = parse(other.as_bytes()).err().unwrap();
        assert!(format!("{err:#}").contains("dv/testrig-result/9"));
    }

    #[test]
    fn writes_job_pages_and_an_index() {
        let flow = std::env::temp_dir().join(format!("doris-report-{}", std::process::id()));
        let _ = fs::remove_dir_all(&flow);
        let job = flow.join("core");
        fs::create_dir_all(job.join("run")).unwrap();
        fs::write(job.join("result.json"), RESULT).unwrap();
        fs::write(job.join("run").join("stdout.log"), "").unwrap();
        fs::create_dir_all(flow.join("old")).unwrap();
        fs::write(flow.join("old").join("result.json"), "{}").unwrap();

        let written = write(&flow, &[]).unwrap();
        assert_eq!(written.jobs, [job.join("report.html")]);
        assert_eq!(written.warnings.len(), 1);
        let index = fs::read_to_string(&written.index).unwrap();
        assert!(index.contains("<a href=\"core/report.html\">core&lt;1&gt;</a>"));
        let page = fs::read_to_string(&written.jobs[0]).unwrap();
        assert!(page.contains("<a href=\"run/stdout.log\">stdout.log</a>"));
        assert!(page.contains("<a href=\"../report.html\">"));

        assert!(write(&flow, &["missing".into()]).is_err());
        fs::remove_dir_all(flow).unwrap();
    }
}
