// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Lint's HTML reports: a page per job with its message counts by rule, the
//! messages and the steps, and an index of the flow's jobs. Everything shown
//! comes from the jobs' result files.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{LintResult, RESULT_SCHEMA};
use crate::report::{self, JOB_REPORT, Links, Written, badge, escape, facts};
use crate::tools::{LintMessage, Severity};

/// A result file's content, checked to be one this doris can report on.
pub fn parse(json: &[u8]) -> Result<LintResult> {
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

/// A severity as a coloured badge.
fn severity(s: Severity) -> String {
    let class = match s {
        Severity::Error => "fail",
        Severity::Warning => "error",
    };
    format!("<span class=\"badge {class}\">{}</span>", s.label())
}

/// A count, muted if it is zero.
fn count(n: usize) -> String {
    match n {
        0 => "<td class=\"num muted\">0</td>".to_owned(),
        n => format!("<td class=\"num\">{n}</td>"),
    }
}

/// Where a message points, linked to the file if it is in the job's
/// directory and the page is too.
fn place(m: &LintMessage, links: &Links) -> String {
    let Some(file) = &m.file else {
        return "<span class=\"muted\">-</span>".to_owned();
    };
    let mut text = file.display().to_string();
    if let Some(line) = m.line {
        let _ = write!(text, ":{line}");
        if let Some(column) = m.column {
            let _ = write!(text, ":{column}");
        }
    }
    let linked = links.job_dir.is_some() && file.is_relative() && !file.starts_with("..");
    if linked {
        format!(
            "<a class=\"mono\" href=\"{}\">{}</a>",
            escape(&file.display().to_string()),
            escape(&text)
        )
    } else {
        format!("<span class=\"mono\">{}</span>", escape(&text))
    }
}

/// One job's page.
pub fn job_page(r: &LintResult, links: &Links) -> String {
    let mut b = String::new();
    if let Some(index) = links.index {
        let _ = writeln!(
            b,
            "<div class=\"crumbs\"><a href=\"{}\">Lint results</a> / {}</div>",
            escape(index),
            escape(&r.dut)
        );
    }
    let _ = writeln!(
        b,
        "<h1>Lint results: {} {}</h1>",
        escape(&r.dut),
        badge(&r.outcome)
    );

    let mut items: Vec<(&str, String)> = vec![("Job", escape(&r.job))];
    items.push(("Timestamp", escape(&r.timestamp)));
    if let Some(rev) = &r.revision {
        items.push(("Revision", report::revision(rev)));
    }
    items.push(("Linter", escape(&r.tool.linter)));
    if r.linted {
        items.push(("Errors", r.errors.to_string()));
        items.push(("Warnings", r.warnings.to_string()));
    }
    if let Some(until) = &r.until {
        items.push(("Stopped after", escape(until)));
    }
    b.push_str(&facts(&items));
    if let Some(m) = &r.message {
        let _ = writeln!(b, "<div class=\"message\">{}</div>", escape(m));
    }

    b.push_str("<h2>Messages by rule</h2>\n");
    if !r.linted {
        b.push_str(
            "<p class=\"muted\">The lint step did not complete, so there are no lint results.</p>\n",
        );
    } else if r.messages.is_empty() {
        b.push_str("<p class=\"muted\">The linter reported nothing.</p>\n");
    } else {
        b.push_str(
            "<div class=\"scroll\"><table>\n<tr><th>Severity</th><th>Rule</th>\
             <th class=\"num\">Messages</th></tr>\n",
        );
        for (sev, rule, n) in r.by_rule() {
            let rule = match rule {
                Some(rule) => format!("<span class=\"mono\">{}</span>", escape(rule)),
                None => "<span class=\"muted\">no rule</span>".to_owned(),
            };
            let _ = writeln!(
                b,
                "<tr><td>{}</td><td>{rule}</td>{}</tr>",
                severity(sev),
                count(n)
            );
        }
        let _ = writeln!(
            b,
            "<tr class=\"total\"><td colspan=\"2\">Total</td>{}</tr>\n</table></div>",
            count(r.messages.len())
        );

        b.push_str(
            "<h2>Messages</h2>\n<div class=\"scroll\"><table>\n<tr><th>Severity</th><th>Rule</th>\
             <th>Where</th><th>Message</th></tr>\n",
        );
        for m in &r.messages {
            let _ = writeln!(
                b,
                "<tr><td>{}</td><td class=\"mono\">{}</td><td>{}</td><td>{}</td></tr>",
                severity(m.severity),
                escape(m.rule.as_deref().unwrap_or("")),
                place(m, links),
                escape(&m.text)
            );
        }
        b.push_str(
            "</table></div>\n<p class=\"muted\">Files are named from the job's directory: they \
             are the copies FuseSoC made of the sources, which are what the linter read. The \
             linter's log has the source line and the instance of each message.</p>\n",
        );
    }
    if r.linted {
        b.push_str(
            "<p class=\"muted\">Waived messages are not listed or counted: the linter does not \
             report what a waiver file turns off.</p>\n",
        );
    }

    b.push_str(&report::steps_section(&r.steps, links));
    report::page(
        &format!("Lint: {} ({})", r.dut, r.outcome),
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
    jobs: &[(String, &LintResult)],
) -> String {
    let mut b = format!("<h1>{}</h1>\n", escape(title));
    let outcomes = |outcome: &str| jobs.iter().filter(|(_, r)| r.outcome == outcome).count();
    let mut items = about.to_vec();
    items.extend([
        ("Jobs", jobs.len().to_string()),
        ("Passed", outcomes("passed").to_string()),
        ("Failed", outcomes("failed").to_string()),
        (
            "Other",
            (jobs.len() - outcomes("passed") - outcomes("failed")).to_string(),
        ),
    ]);
    b.push_str(&facts(&items));
    b.push_str(
        "<div class=\"scroll\"><table>\n<tr><th>Design</th><th>Linter</th><th>Outcome</th>\
         <th class=\"num\">Errors</th><th class=\"num\">Warnings</th>\
         <th>Revision</th><th>Timestamp</th></tr>\n",
    );
    for (href, r) in jobs {
        let counts = if r.linted {
            format!("{}{}", count(r.errors), count(r.warnings))
        } else {
            "<td class=\"num muted\">-</td><td class=\"num muted\">-</td>".to_owned()
        };
        let _ = writeln!(
            b,
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td>{counts}<td>{}</td><td>{}</td></tr>",
            escape(href),
            escape(&r.dut),
            escape(&r.tool.linter),
            badge(&r.outcome),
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
pub fn run_index(title: &str, about: &[(&str, String)], jobs: &[&LintResult]) -> String {
    let rows: Vec<(String, &LintResult)> = jobs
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
            "no lint result to report on in {}; `doris run lint` writes them",
            flow_dir.display()
        );
    }
    let rows: Vec<(String, &LintResult)> = results
        .iter()
        .map(|(dir, r)| {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            (format!("{name}/{JOB_REPORT}"), r)
        })
        .collect();
    let note = "Each row is the latest result of that job. Jobs are not necessarily from the \
                same run: compare the revisions and timestamps.";
    let about = report::latest_about(flow_dir);
    Ok((index_page("Lint results", &about, note, &rows), warnings))
}

/// The page of the job whose directory is `job_dir`, from its result file.
pub fn latest_job(job_dir: &Path) -> Result<String> {
    let file = job_dir.join("result.json");
    let json = fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let r = parse(&json).with_context(|| file.display().to_string())?;
    let links = Links {
        index: Some("../report.html"),
        job_dir: Some(job_dir),
        step_files: report::step_logs(job_dir, &r.steps),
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
    report::write("lint", flow_dir, designs, &jobs, latest_job, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{
        "schema": "dv/lint-result/1", "dut": "top<1>", "produced_by": "doris 0.1.0",
        "tool": {"linter": "verilator"},
        "revision": "0123456789abcdef0123", "timestamp": "2026-11-18T18:19:17Z",
        "job": "lint/top@verilator", "outcome": "failed",
        "message": "1 lint error, 2 lint warnings",
        "linted": true, "errors": 1, "warnings": 2,
        "messages": [
            {"severity": "warning", "rule": "UNUSEDSIGNAL", "file": "filelist/work/src/a_0/rtl/a.sv",
             "line": 12, "column": 14, "text": "Signal is not used: 'x<3>'"},
            {"severity": "error", "text": "Cannot find file containing module: 'm'"},
            {"severity": "warning", "rule": "UNUSEDSIGNAL", "file": "/opt/lib/b.sv",
             "line": 3, "text": "Signal is not used: 'y'"}
        ],
        "steps": [{"name": "lint", "outcome": "failed", "message": "1 lint error, 2 lint warnings",
                   "seconds": 4.2, "key": "25bbc07ac9571bd3495029a8", "cached": false}]
    }"#;

    #[test]
    fn a_job_page_counts_by_rule_and_escapes() {
        let r = parse(RESULT.as_bytes()).unwrap();
        // Errors come first, though the rule with warnings has more.
        assert_eq!(
            r.by_rule(),
            [
                (Severity::Error, None, 1),
                (Severity::Warning, Some("UNUSEDSIGNAL"), 2)
            ]
        );
        let page = job_page(&r, &Links::default());
        assert!(page.contains("Lint results: top&lt;1&gt;"));
        assert!(page.contains("<b>Errors</b>1"));
        assert!(page.contains("<b>Warnings</b>2"));
        assert!(page.contains("Signal is not used: &#39;x&lt;3&gt;&#39;"));
        assert!(page.contains("filelist/work/src/a_0/rtl/a.sv:12:14"));
        // No job directory, so no links into one.
        assert!(!page.contains("<a href") && !page.contains("<a class"));
    }

    #[test]
    fn a_step_that_did_not_complete_has_no_counts() {
        let json = RESULT
            .replace("\"linted\": true", "\"linted\": false")
            .replace("\"outcome\": \"failed\"", "\"outcome\": \"step error\"");
        let r = parse(json.as_bytes()).unwrap();
        let page = job_page(&r, &Links::default());
        assert!(page.contains("did not complete"));
        assert!(!page.contains("<b>Errors</b>"));
    }

    #[test]
    fn other_schemas_are_refused() {
        let other = RESULT.replace("lint-result/1", "testrig-result/1");
        let err = parse(other.as_bytes()).err().unwrap();
        assert!(format!("{err:#}").contains("dv/testrig-result/1"));
    }

    #[test]
    fn writes_job_pages_and_an_index() {
        let flow = std::env::temp_dir().join(format!("doris-lint-report-{}", std::process::id()));
        let _ = fs::remove_dir_all(&flow);
        let job = flow.join("top");
        fs::create_dir_all(job.join("lint")).unwrap();
        fs::write(job.join("result.json"), RESULT).unwrap();
        fs::write(job.join("lint").join("stderr.log"), "").unwrap();

        let written = write(&flow, &[]).unwrap();
        assert_eq!(written.jobs, [job.join("report.html")]);
        let index = fs::read_to_string(&written.index).unwrap();
        assert!(index.contains("<a href=\"top/report.html\">top&lt;1&gt;</a>"));
        assert!(index.contains("<td class=\"num\">1</td><td class=\"num\">2</td>"));
        let page = fs::read_to_string(&written.jobs[0]).unwrap();
        assert!(page.contains("<a href=\"lint/stderr.log\">stderr.log</a>"));
        // A file in the job's directory is linked; one outside is not.
        assert!(page.contains("href=\"filelist/work/src/a_0/rtl/a.sv\""));
        // (`/opt` is only absolute on Unix.)
        assert!(cfg!(windows) || !page.contains("href=\"/opt/lib/b.sv\""));

        assert!(write(&flow, &["missing".into()]).is_err());
        fs::remove_dir_all(flow).unwrap();
    }
}
