// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The HTML reports of CDC and RDC: a page per job with its findings by
//! rule, the findings and the steps, and an index of the flow's jobs.
//! Everything shown comes from the jobs' result files.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{Counts, CrossingResult};
use crate::report::{self, JOB_REPORT, Links, Written, badge, escape, facts};
use crate::tools::{Crossing, Level};

/// The levels, most serious first, as the pages list them.
const LEVELS: [Level; 4] = [Level::Error, Level::Warning, Level::Review, Level::Info];

/// A result file's content, checked to be one of the flow `kind`.
pub fn parse(kind: Crossing, json: &[u8]) -> Result<CrossingResult> {
    #[derive(serde::Deserialize)]
    struct Header {
        schema: String,
    }
    let header: Header = serde_json::from_slice(json).context("not a result file")?;
    if header.schema != kind.result_schema() {
        bail!(
            "its schema is `{}`, and this doris reports on `{}` here",
            header.schema,
            kind.result_schema()
        );
    }
    Ok(serde_json::from_slice(json)?)
}

/// A level as a coloured badge.
fn level(l: Level) -> String {
    let class = match l {
        Level::Error => "fail",
        Level::Warning | Level::Review => "error",
        Level::Info => "skip",
    };
    format!("<span class=\"badge {class}\">{}</span>", l.label())
}

/// A count, muted if it is zero.
fn count(n: impl Into<u64>) -> String {
    match n.into() {
        0 => "<td class=\"num muted\">0</td>".to_owned(),
        n => format!("<td class=\"num\">{n}</td>"),
    }
}

/// The levels that fail, as a page says them.
fn fail_on(levels: &[Level]) -> String {
    if levels.is_empty() {
        return "nothing: findings are reported only".to_owned();
    }
    let names: Vec<&str> = LEVELS
        .iter()
        .filter(|l| levels.contains(l))
        .map(|l| l.label())
        .collect();
    names.join(", ")
}

/// One job's page.
pub fn job_page(r: &CrossingResult, links: &Links) -> String {
    let title = r.kind().title();
    let mut b = String::new();
    if let Some(index) = links.index {
        let _ = writeln!(
            b,
            "<div class=\"crumbs\"><a href=\"{}\">{title} results</a> / {}</div>",
            escape(index),
            escape(&r.dut)
        );
    }
    let _ = writeln!(
        b,
        "<h1>{title} results: {} {}</h1>",
        escape(&r.dut),
        badge(&r.outcome)
    );

    let mut items: Vec<(&str, String)> = vec![("Job", escape(&r.job))];
    items.push(("Timestamp", escape(&r.timestamp)));
    if let Some(rev) = &r.revision {
        items.push(("Revision", report::revision(rev)));
    }
    items.push(("Checker", escape(&r.tool.checker)));
    if r.checked {
        items.push(("Errors", r.counts.error.to_string()));
        items.push(("Warnings", r.counts.warning.to_string()));
        items.push(("Reviews", r.counts.review.to_string()));
        items.push(("Infos", r.counts.info.to_string()));
        let waived: u64 = r.rules.iter().map(|rule| rule.waived).sum();
        items.push(("Waived", waived.to_string()));
    }
    items.push(("Fails on", escape(&fail_on(&r.fail_on))));
    if let Some(until) = &r.until {
        items.push(("Stopped after", escape(until)));
    }
    b.push_str(&facts(&items));
    if let Some(m) = &r.message {
        let _ = writeln!(b, "<div class=\"message\">{}</div>", escape(m));
    }

    b.push_str("<h2>Rules</h2>\n");
    if !r.checked {
        b.push_str(
            "<p class=\"muted\">The check step did not complete, so there are no results.</p>\n",
        );
    } else if !r.reported {
        b.push_str("<p class=\"muted\">The checker wrote no report.</p>\n");
    } else if r.rules.is_empty() {
        b.push_str("<p class=\"muted\">The checker's summary lists no rule.</p>\n");
    } else {
        b.push_str(
            "<div class=\"scroll\"><table>\n<tr><th>Level</th><th>Category</th><th>Rule</th>\
             <th class=\"num\">Not waived</th><th class=\"num\">Waived</th>\
             <th class=\"num\">Total</th></tr>\n",
        );
        let mut rules: Vec<_> = r.rules.iter().collect();
        // The most serious first; the summary's order within a level.
        rules.sort_by_key(|rule| std::cmp::Reverse(rule.level));
        for rule in rules {
            let _ = writeln!(
                b,
                "<tr><td>{}</td><td>{}</td><td class=\"mono\">{}</td>{}{}{}</tr>",
                level(rule.level),
                escape(&rule.category),
                escape(&rule.name),
                count(rule.new),
                count(rule.waived),
                count(rule.total),
            );
        }
        b.push_str("</table></div>\n");
    }

    if r.checked {
        b.push_str("<h2>Findings</h2>\n");
        if r.messages.is_empty() {
            b.push_str("<p class=\"muted\">Nothing that a waiver did not match.</p>\n");
        } else {
            b.push_str(
                "<div class=\"scroll\"><table>\n<tr><th>Level</th><th>Category</th>\
                 <th>Rule</th><th>Finding</th></tr>\n",
            );
            let mut messages: Vec<_> = r.messages.iter().collect();
            messages.sort_by_key(|m| std::cmp::Reverse(m.level));
            for m in messages {
                let _ = writeln!(
                    b,
                    "<tr><td>{}</td><td>{}</td><td class=\"mono\">{}</td><td>{}</td></tr>",
                    level(m.level),
                    escape(&m.category),
                    escape(m.rule.as_deref().unwrap_or("")),
                    escape(&m.text)
                );
            }
            b.push_str(
                "</table></div>\n<p class=\"muted\">A finding of the category `flow` is from \
                 the checker's log: something about the run, not the design. The checker's \
                 reports, in the check step's directory, have each violation in full.</p>\n",
            );
        }
    }

    b.push_str(&report::steps_section(&r.steps, links));
    report::page(
        &format!("{title}: {} ({})", r.dut, r.outcome),
        &b,
        &report::footer(&r.produced_by, &r.schema),
    )
}

/// The cells of a row's counts: one per level, or dashes if the check did
/// not complete.
fn counts(r: &CrossingResult) -> String {
    if !r.checked {
        return "<td class=\"num muted\">-</td>".repeat(LEVELS.len());
    }
    let c: &Counts = &r.counts;
    LEVELS.iter().map(|l| count(c.get(*l) as u64)).collect()
}

/// An index of jobs: one row per job, each linking to `href`, its page.
/// `about` is facts about what the jobs have in common, with HTML values,
/// and `note` is text shown under the table.
pub fn index_page(
    title: &str,
    about: &[(&str, String)],
    note: &str,
    jobs: &[(String, &CrossingResult)],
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
        "<div class=\"scroll\"><table>\n<tr><th>Design</th><th>Checker</th><th>Outcome</th>\
         <th class=\"num\">Errors</th><th class=\"num\">Warnings</th>\
         <th class=\"num\">Reviews</th><th class=\"num\">Infos</th>\
         <th>Revision</th><th>Timestamp</th></tr>\n",
    );
    for (href, r) in jobs {
        let _ = writeln!(
            b,
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td>{}<td>{}</td><td>{}</td></tr>",
            escape(href),
            escape(&r.dut),
            escape(&r.tool.checker),
            badge(&r.outcome),
            counts(r),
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
pub fn run_index(title: &str, about: &[(&str, String)], jobs: &[&CrossingResult]) -> String {
    let rows: Vec<(String, &CrossingResult)> = jobs
        .iter()
        .map(|r| (format!("{}/{JOB_REPORT}", report::dir_name(&r.job)), *r))
        .collect();
    index_page(title, about, "The jobs of one run.", &rows)
}

/// The flow's index: the latest result of each job in `flow_dir`.
fn latest_index(kind: Crossing, flow_dir: &Path) -> Result<report::Index> {
    let (results, warnings) = report::load(flow_dir, |json| parse(kind, json));
    if results.is_empty() {
        bail!(
            "no {} result to report on in {}; `doris run {}` writes them",
            kind.name(),
            flow_dir.display(),
            kind.name()
        );
    }
    let rows: Vec<(String, &CrossingResult)> = results
        .iter()
        .map(|(dir, r)| {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            (format!("{name}/{JOB_REPORT}"), r)
        })
        .collect();
    let note = "Each row is the latest result of that job. Jobs are not necessarily from the \
                same run: compare the revisions and timestamps.";
    let about = report::latest_about(flow_dir);
    let title = format!("{} results", kind.title());
    Ok((index_page(&title, &about, note, &rows), warnings))
}

pub fn latest_cdc_index(flow_dir: &Path) -> Result<report::Index> {
    latest_index(Crossing::Cdc, flow_dir)
}

pub fn latest_rdc_index(flow_dir: &Path) -> Result<report::Index> {
    latest_index(Crossing::Rdc, flow_dir)
}

/// The page of the job whose directory is `job_dir`, from its result file,
/// of either flow.
pub fn latest_job(job_dir: &Path) -> Result<String> {
    let file = job_dir.join("result.json");
    let json = fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let r: CrossingResult = serde_json::from_slice(&json)
        .with_context(|| format!("{}: not a CDC or RDC result", file.display()))?;
    let links = Links {
        index: Some("../report.html"),
        job_dir: Some(job_dir),
        step_files: report::step_logs(job_dir, &r.steps),
    };
    Ok(job_page(&r, &links))
}

/// Write the page of each job named in `designs`, or of every job if it is
/// empty, and the flow's index of all jobs.
pub fn write(kind: Crossing, flow_dir: &Path, designs: &[String]) -> Result<Written> {
    let index = latest_index(kind, flow_dir)?;
    let (results, _) = report::load(flow_dir, |json| parse(kind, json));
    let jobs: Vec<(PathBuf, String)> = results.into_iter().map(|(dir, r)| (dir, r.dut)).collect();
    report::write(kind.name(), flow_dir, designs, &jobs, latest_job, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{
        "schema": "dv/rdc-result/1", "dut": "chip<1>", "produced_by": "doris 0.1.0",
        "tool": {"checker": "meridianrdc"},
        "revision": "0123456789abcdef0123", "timestamp": "2026-12-03T18:19:17Z",
        "job": "rdc/earlgrey/chip@meridianrdc", "outcome": "failed",
        "message": "1 error, 0 warnings, 1 review; see rdc/stdout.log",
        "checked": true, "reported": true, "fail_on": ["error", "warning", "review"],
        "counts": {"error": 1, "warning": 0, "review": 1, "info": 0},
        "rules": [
            {"name": "S_CONF_ENV", "category": "sdc", "level": "review", "total": 3, "new": 1, "waived": 2},
            {"name": "E_RST_METASTABILITY", "category": "rdc", "level": "error", "total": 1, "new": 1, "waived": 0}
        ],
        "messages": [
            {"category": "sdc", "level": "review", "rule": "S_CONF_ENV", "text": "scanmode <x>"},
            {"category": "rdc", "level": "error", "rule": "E_RST_METASTABILITY", "text": "a -> b"}
        ],
        "steps": [{"name": "rdc", "outcome": "failed", "seconds": 4.2, "cached": false}]
    }"#;

    #[test]
    fn a_job_page_lists_rules_and_findings_most_serious_first() {
        let r = parse(Crossing::Rdc, RESULT.as_bytes()).unwrap();
        let page = job_page(&r, &Links::default());
        assert!(page.contains("RDC results: chip&lt;1&gt;"));
        assert!(page.contains("<b>Errors</b>1"));
        assert!(page.contains("<b>Waived</b>2"));
        assert!(page.contains("<b>Fails on</b>error, warning, review"));
        assert!(page.contains("scanmode &lt;x&gt;"));
        let error = page.find("E_RST_METASTABILITY").unwrap();
        let review = page.find("S_CONF_ENV").unwrap();
        assert!(error < review, "the error is listed first");
    }

    #[test]
    fn a_check_that_did_not_complete_has_no_counts() {
        let json = RESULT.replace("\"checked\": true", "\"checked\": false");
        let r = parse(Crossing::Rdc, json.as_bytes()).unwrap();
        let page = job_page(&r, &Links::default());
        assert!(page.contains("did not complete"));
        assert!(!page.contains("<b>Errors</b>"));
        let index = index_page("RDC", &[], "", &[("x".into(), &r)]);
        assert!(index.contains(&"<td class=\"num muted\">-</td>".repeat(4)));
    }

    #[test]
    fn a_result_of_the_other_flow_is_refused() {
        let err = parse(Crossing::Cdc, RESULT.as_bytes()).err().unwrap();
        assert!(format!("{err:#}").contains("dv/rdc-result/1"));
    }

    #[test]
    fn writes_job_pages_and_an_index() {
        let flow = std::env::temp_dir().join(format!("doris-rdc-report-{}", std::process::id()));
        let _ = fs::remove_dir_all(&flow);
        let job = flow.join("chip");
        fs::create_dir_all(job.join("rdc")).unwrap();
        fs::write(job.join("result.json"), RESULT).unwrap();
        fs::write(job.join("rdc").join("stdout.log"), "").unwrap();

        let written = write(Crossing::Rdc, &flow, &[]).unwrap();
        assert_eq!(written.jobs, [job.join("report.html")]);
        let index = fs::read_to_string(&written.index).unwrap();
        assert!(index.contains("<a href=\"chip/report.html\">chip&lt;1&gt;</a>"));
        assert!(index.contains("RDC results"));
        assert!(write(Crossing::Cdc, &flow, &[]).is_err());
        fs::remove_dir_all(flow).unwrap();
    }
}
