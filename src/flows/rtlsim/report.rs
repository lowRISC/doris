// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

use super::{NAME, RtlSimResult, parse_result};
use crate::report::{self, JOB_REPORT, Links, badge, escape};
use anyhow::{Result, bail};
use std::{fmt::Write, fs, path::Path};

fn status(job: &RtlSimResult) -> String {
    if job.until.is_some() && job.outcome == "passed" {
        badge("partial")
    } else {
        badge(&job.outcome)
    }
}

pub fn job_page(r: &RtlSimResult, links: &Links) -> String {
    let mut body = format!("<h1>{} {}</h1>", escape(&r.job), status(r));
    if let Some(step) = &r.until {
        let _ = write!(body, "<p>Partial run through {}</p>", escape(step));
    }
    let _ = write!(
        body,
        "<p>{} · {}</p>",
        escape(&r.timestamp),
        escape(r.revision.as_deref().unwrap_or("unknown revision"))
    );
    body.push_str("<h2>Requested cases</h2><table><tr><th>Test</th><th>Seed</th><th>Required checks</th><th>Outcome</th></tr>");
    for test in &r.tests {
        let name = test.step();
        let status = r
            .steps
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.outcome.as_str())
            .unwrap_or("skipped");
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape(&test.name),
            test.seed,
            test.checks,
            badge(status)
        );
    }
    body.push_str("</table>");
    if let Some(summary) = &r.coverage {
        body.push_str("<h2>Coverage</h2><table><tr><th>Case</th><th>Metric</th><th>Hit</th><th>Total</th></tr>");
        let mut rows = |label: &str, metrics: &super::coverage::Metrics| {
            for scope in &metrics.functional {
                let _ = write!(
                    body,
                    "<tr><td>{}</td><td>Functional · {}</td><td>{}</td><td>{}</td></tr>",
                    escape(label),
                    escape(&scope.name),
                    scope.covered,
                    scope.total
                );
            }
            for (metric, counts) in &metrics.code {
                let _ = write!(
                    body,
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    escape(label),
                    escape(metric),
                    counts.covered,
                    counts.total
                );
            }
        };
        for case in &summary.cases {
            rows(&case.case.step(), &case.metrics);
        }
        if let Some(merged) = &summary.merged {
            rows("Merged", merged);
        }
        body.push_str("</table>");
    }
    body.push_str(&report::steps_section(&r.steps, links));
    report::page(&r.job, &body, &report::footer(&r.produced_by, &r.schema))
}

pub fn run_index(title: &str, about: &[(&str, String)], jobs: &[&RtlSimResult]) -> String {
    let rows: Vec<_> = jobs
        .iter()
        .map(|r| (report::dir_name(&r.job), *r))
        .collect();
    index_page(title, about, &rows)
}

fn index_page(title: &str, about: &[(&str, String)], rows: &[(String, &RtlSimResult)]) -> String {
    let mut body = format!("<h1>{}</h1>{}<ul>", escape(title), report::facts(about));
    for (dir, job) in rows {
        let _ = write!(
            body,
            "<li><a href=\"{}/{JOB_REPORT}\">{}</a> {} {}</li>",
            escape(dir),
            escape(&job.job),
            status(job),
            escape(&job.timestamp)
        );
    }
    body.push_str("</ul>");
    report::page(title, &body, "")
}

pub fn latest_job(dir: &Path) -> Result<String> {
    let job = parse_result(&fs::read(dir.join("result.json"))?)?;
    Ok(job_page(
        &job,
        &Links {
            index: Some("../report.html"),
            job_dir: Some(dir),
            step_files: report::step_logs(dir, &job.steps),
        },
    ))
}

pub fn latest_index(dir: &Path) -> Result<report::Index> {
    let (results, warnings) = report::load(dir, parse_result);
    if results.is_empty() {
        // Keep each file's reason, such as an older or stale result shape.
        let mut msg = "no simulation results to report on".to_owned();
        for warning in &warnings {
            msg.push('\n');
            msg.push_str(warning);
        }
        bail!(msg);
    }
    let jobs: Vec<_> = results
        .iter()
        .map(|(path, r)| {
            (
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                r,
            )
        })
        .collect();
    Ok((
        index_page("RTL simulation results", &report::latest_about(dir), &jobs),
        warnings,
    ))
}

pub fn write(dir: &Path, designs: &[String]) -> Result<report::Written> {
    let index = latest_index(dir)?;
    let (results, _) = report::load(dir, parse_result);
    let jobs: Vec<_> = results.into_iter().map(|(p, r)| (p, r.dut)).collect();
    report::write(NAME, dir, designs, &jobs, latest_job, index)
}
