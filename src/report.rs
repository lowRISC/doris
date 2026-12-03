// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! HTML reports: the parts every flow's report shares. A report page is
//! one self-contained file with its style inline, made only from result
//! files. Only the metrics page has scripts, and what it loads is written
//! beside it (see the book's "Results and reporting" chapter).

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::flows::StepResult;

/// The name of a job's page, in the job's directory, and of a flow's index,
/// in the flow's.
pub const JOB_REPORT: &str = "report.html";
pub const INDEX_REPORT: &str = "report.html";

/// Where a job page's links lead.
#[derive(Default)]
pub struct Links<'a> {
    /// The flow's index, as the page's `href` to it.
    pub index: Option<&'a str>,
    /// The job's directory, if the page is written into it. Paths under it
    /// are then shown relative to it.
    pub job_dir: Option<&'a Path>,
    /// For each step, the files to link to: what the link says and its
    /// `href`.
    pub step_files: BTreeMap<String, Vec<(String, String)>>,
}

/// The `*.log` files directly in each step's directory, with links relative
/// to the job's directory. They are the logs of the job's latest run.
pub fn step_logs(job_dir: &Path, steps: &[StepResult]) -> BTreeMap<String, Vec<(String, String)>> {
    let logs = |step: &str| {
        let mut names: Vec<String> = fs::read_dir(job_dir.join(step))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".log"))
            .collect();
        names.sort();
        names
            .into_iter()
            .map(|n| (n.clone(), format!("{step}/{n}")))
            .collect()
    };
    steps
        .iter()
        .map(|s| (s.name.clone(), logs(&s.name)))
        .collect()
}

/// The "Steps" section of a job's page: each step's outcome, time, cache
/// key and files, and what the scheduler measured of it, if the result has
/// that.
pub fn steps_section(steps: &[StepResult], links: &Links) -> String {
    let measured = steps.iter().any(|s| s.metrics.is_some());
    let mut b = String::from(
        "<h2>Steps</h2>\n<div class=\"scroll\"><table>\n<tr><th>Step</th><th>Outcome</th>\
         <th class=\"num\">Time</th>",
    );
    if measured {
        b.push_str(
            "<th class=\"num\">Waited</th><th class=\"num\">CPU</th>\
             <th class=\"num\">Memory</th><th>Held</th>",
        );
    }
    b.push_str("<th>Cached</th><th>Cache key</th><th>Files</th></tr>\n");
    for s in steps {
        let key = match &s.key {
            Some(k) => format!(
                "<span class=\"mono\" title=\"{}\">{}</span>",
                escape(k),
                escape(k.get(..16).unwrap_or(k))
            ),
            None => "<span class=\"muted\">-</span>".to_owned(),
        };
        let logs = links
            .step_files
            .get(&s.name)
            .into_iter()
            .flatten()
            .map(|(text, href)| format!("<a href=\"{}\">{}</a>", escape(href), escape(text)))
            .collect::<Vec<_>>()
            .join(" ");
        let message = s
            .message
            .as_deref()
            .map(|m| format!("<div class=\"muted\">{}</div>", escape(m)))
            .unwrap_or_default();
        let mut metrics = String::new();
        if measured {
            let dash = || "<span class=\"muted\">-</span>".to_owned();
            let m = s.metrics.as_ref();
            let held: Vec<String> = m
                .iter()
                .flat_map(|m| &m.resources)
                .map(|(pool, n)| format!("{}={}", escape(pool), crate::step::amount(pool, *n)))
                .collect();
            let _ = write!(
                metrics,
                "<td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td>{}</td>",
                m.map(|m| duration(m.waited)).unwrap_or_else(dash),
                m.and_then(|m| m.cpu_seconds)
                    .map(duration)
                    .unwrap_or_else(dash),
                m.and_then(|m| m.max_rss_bytes)
                    .map(crate::gc::size)
                    .unwrap_or_else(dash),
                if held.is_empty() {
                    dash()
                } else {
                    held.join(", ")
                },
            );
        }
        let _ = writeln!(
            b,
            "<tr><td class=\"mono\">{}</td><td>{}{message}</td><td class=\"num\">{}</td>{metrics}<td>{}</td><td>{key}</td><td>{logs}</td></tr>",
            escape(&s.name),
            badge(&s.outcome),
            duration(s.seconds),
            if s.cached { "yes" } else { "no" },
        );
    }
    b.push_str("</table></div>\n");
    if measured {
        b.push_str(
            "<p class=\"muted\">Waited is how long a step was ready but held back, by the step \
             limit (<code>-j</code>) or a resource pool. CPU is the user and system time of its \
             command and services and what they started, and Memory the most any one of those \
             processes had resident. Held is what it took from the resource pools while it ran.</p>\n",
        );
    }
    if steps.iter().any(|s| s.cached) {
        b.push_str(
            "<p class=\"muted\">A cached step did not run in this job: its outcome and outputs are \
             those of an earlier run with the same key, and its time is the time to restore them.</p>\n",
        );
    }
    b
}

/// Says which doris made the page and which wrote the result: a page can be
/// made again, by a newer doris, long after the run.
pub fn footer(produced_by: &str, schema: &str) -> String {
    format!(
        "Report made by doris {} from a result file written by {produced_by} ({schema}).",
        env!("CARGO_PKG_VERSION"),
    )
}

/// The name of a job's directory in a past run's pages. A job ID is
/// `flow/design@tool`.
pub fn dir_name(job: &str) -> String {
    job.chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_.@".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The jobs with a result file in `flow_dir`, each with its directory, and
/// a message for each result file `parse` can't read.
pub fn load<T>(
    flow_dir: &Path,
    parse: impl Fn(&[u8]) -> Result<T>,
) -> (Vec<(PathBuf, T)>, Vec<String>) {
    let mut dirs: Vec<PathBuf> = fs::read_dir(flow_dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("result.json").is_file())
        .collect();
    dirs.sort();
    let mut warnings = Vec::new();
    let mut results = Vec::new();
    for dir in dirs {
        let file = dir.join("result.json");
        match fs::read(&file)
            .map_err(anyhow::Error::from)
            .and_then(|b| parse(&b))
        {
            Ok(r) => results.push((dir, r)),
            Err(e) => warnings.push(format!("{} left out of the report: {e:#}", file.display())),
        }
    }
    (results, warnings)
}

/// The directory name of each job with a result file in `flow_dir`, by the
/// job's ID.
pub fn job_dirs(flow_dir: &Path) -> BTreeMap<String, String> {
    let (results, _) = load(flow_dir, |json| {
        Ok(serde_json::from_slice::<serde_json::Value>(json)?)
    });
    results
        .into_iter()
        .filter_map(|(dir, result)| {
            let job = result.get("job")?.as_str()?.to_owned();
            Some((job, dir.file_name()?.to_str()?.to_owned()))
        })
        .collect()
}

/// What heads a flow's index of latest results: a link to the metrics of
/// the flow's latest run, if it has them.
pub fn latest_about(flow_dir: &Path) -> Vec<(&'static str, String)> {
    if !flow_dir.join(crate::metrics::FILE).is_file() {
        return Vec::new();
    }
    let page = crate::metrics::report::PAGE;
    vec![(
        "Metrics",
        format!("<a href=\"{page}\">of the latest run</a>"),
    )]
}

/// A flow's index page, and a message for each result file left out of it.
pub type Index = (String, Vec<String>);

/// What `write` wrote, and what it could not read.
pub struct Written {
    pub index: PathBuf,
    pub jobs: Vec<PathBuf>,
    /// A message for each result file left out.
    pub warnings: Vec<String>,
}

/// Write the page of each job named in `designs`, or of every job if it is
/// empty, and the flow's index of all jobs. `jobs` is each job's directory
/// and design, `job_page` makes the page of the job in a directory, and
/// `index` is the flow's index page with the warnings from making it.
pub fn write(
    flow: &str,
    flow_dir: &Path,
    designs: &[String],
    jobs: &[(PathBuf, String)],
    job_page: impl Fn(&Path) -> Result<String>,
    index: Index,
) -> Result<Written> {
    for d in designs {
        if !jobs.iter().any(|(_, dut)| dut == d) {
            bail!("design `{d}` has no {flow} result; run it first");
        }
    }
    let mut pages = Vec::new();
    for (dir, dut) in jobs {
        if !designs.is_empty() && !designs.contains(dut) {
            continue;
        }
        let path = dir.join(JOB_REPORT);
        crate::tree::write_atomic(&path, job_page(dir)?)?;
        pages.push(path);
    }
    let (index_html, warnings) = index;
    let path = flow_dir.join(INDEX_REPORT);
    crate::tree::write_atomic(&path, index_html)?;
    Ok(Written {
        index: path,
        jobs: pages,
        warnings,
    })
}

/// `text` with the characters HTML gives a meaning to replaced.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const STYLE: &str = r#"
:root {
  color-scheme: light dark;
  --bg: #ffffff; --fg: #1f2328; --muted: #59636e; --line: #d1d9e0; --band: #f6f8fa;
  --pass: #1a7f37; --fail: #cf222e; --error: #9a6700; --skip: #59636e;
  --rate-s: 70%; --rate-l: 86%;
  --a0: #24292f; --a1: #cf222e; --a2: #116329; --a3: #7d4e00; --a4: #0969da; --a5: #8250df; --a6: #1b7c83; --a7: #6e7781;
  --a8: #57606a; --a9: #a40e26; --a10: #1a7f37; --a11: #9a6700; --a12: #218bff; --a13: #a475f9; --a14: #3192aa; --a15: #8c959f;
  --s1: #2a78d6; --s2: #eb6834; --s3: #1baf7a; --s4: #eda100; --s5: #e87ba4; --s6: #008300; --s7: #6250d6; --s8: #e34948;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0d1117; --fg: #e6edf3; --muted: #9198a1; --line: #3d444d; --band: #151b23;
    --pass: #3fb950; --fail: #f85149; --error: #d29922; --skip: #9198a1;
    --rate-s: 45%; --rate-l: 24%;
    --a0: #484f58; --a1: #ff7b72; --a2: #3fb950; --a3: #d29922; --a4: #58a6ff; --a5: #bc8cff; --a6: #39c5cf; --a7: #b1bac4;
    --a8: #6e7681; --a9: #ffa198; --a10: #56d364; --a11: #e3b341; --a12: #79c0ff; --a13: #d2a8ff; --a14: #56d4dd; --a15: #f0f6fc;
    --s1: #3987e5; --s2: #d95926; --s3: #199e70; --s4: #c98500; --s5: #d55181; --s6: #008300; --s7: #9085e9; --s8: #e66767;
  }
}
* { box-sizing: border-box; }
body {
  margin: 0 auto; padding: 24px 16px 48px; max-width: 1100px;
  background: var(--bg); color: var(--fg);
  font: 15px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif;
}
h1 { font-size: 1.6rem; margin: 0 0 12px; }
h2 { font-size: 1.15rem; margin: 32px 0 8px; padding-bottom: 4px; border-bottom: 1px solid var(--line); }
a { color: inherit; }
code, pre, .mono { font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace; font-size: 0.9em; }
.crumbs { color: var(--muted); margin-bottom: 8px; }
.facts { display: flex; flex-wrap: wrap; gap: 6px 8px; margin: 0 0 8px; padding: 0; list-style: none; }
.facts li { border: 1px solid var(--line); border-radius: 6px; padding: 2px 8px; background: var(--band); }
.facts b { color: var(--muted); font-weight: 500; margin-right: 4px; }
.badge {
  display: inline-block; border-radius: 999px; padding: 1px 10px; font-weight: 600;
  color: var(--c); border: 1px solid var(--c); white-space: nowrap;
}
.pass { --c: var(--pass); } .fail { --c: var(--fail); } .error { --c: var(--error); } .skip { --c: var(--skip); }
h1 .badge { font-size: 1rem; vertical-align: middle; margin-left: 8px; }
.message { border-left: 4px solid var(--fail); background: var(--band); padding: 8px 12px; margin: 12px 0; white-space: pre-wrap; }
.scroll { overflow-x: auto; }
table { border-collapse: collapse; width: 100%; }
th, td { border: 1px solid var(--line); padding: 5px 10px; text-align: left; vertical-align: top; }
th { background: var(--band); white-space: nowrap; }
td.num, th.num { text-align: right; font-variant-numeric: tabular-nums; white-space: nowrap; }
td.rate { background: hsl(var(--h) var(--rate-s) var(--rate-l)); font-weight: 600; }
tr.total td { font-weight: 600; border-top-width: 2px; }
.muted { color: var(--muted); }
details { border: 1px solid var(--line); border-radius: 6px; margin: 8px 0; }
summary { padding: 6px 12px; cursor: pointer; background: var(--band); border-radius: 6px; overflow-wrap: anywhere; }
pre { margin: 0; padding: 12px; overflow-x: auto; }
body:has(.log), body:has(.cov) { max-width: none; }
body:has(td.bar) { max-width: 1400px; }
.cov { font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace; font-size: 0.85rem; }
.cov td { overflow-wrap: anywhere; scroll-margin-top: 30vh; }
.cov td.num a { color: var(--muted); text-decoration: none; }
.cov tr.zero td:nth-child(2) { color: var(--fail); font-weight: 600; }
.cov tr:target td { background: color-mix(in srgb, var(--error) 22%, transparent); }
.log {
  border: 1px solid var(--line); border-radius: 6px; padding: 8px 0;
  font: 0.85rem/1.45 ui-monospace, "SF Mono", Menlo, Consolas, monospace;
}
.log div {
  position: relative; min-height: 1.45em; padding: 0 12px 0 calc(var(--w) + 3ch);
  white-space: pre-wrap; overflow-wrap: anywhere; scroll-margin-top: 30vh;
}
.log div > a {
  position: absolute; left: 0; width: calc(var(--w) + 2ch); text-align: right;
  color: var(--muted); text-decoration: none; user-select: none;
}
.log div > a:hover { color: var(--fg); text-decoration: underline; }
.log div:target { background: color-mix(in srgb, var(--error) 22%, transparent); }
.log div:target > a { color: var(--fg); font-weight: 600; }
.ctl { color: var(--muted); font-size: 0.85em; border: 1px solid var(--line); border-radius: 3px; padding: 0 2px; }
h3 { font-size: 1rem; margin: 20px 0 6px; }
.k0 { --k: var(--muted); } .k1 { --k: var(--s1); } .k2 { --k: var(--s2); } .k3 { --k: var(--s3); } .k4 { --k: var(--s4); }
.k5 { --k: var(--s5); } .k6 { --k: var(--s6); } .k7 { --k: var(--s7); } .k8 { --k: var(--s8); }
.tiles { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 8px; margin: 0 0 4px; padding: 0; list-style: none; }
.tiles li { border: 1px solid var(--line); border-radius: 6px; padding: 8px 12px; background: var(--band); }
.tiles span, .tiles small { display: block; color: var(--muted); font-size: 0.85rem; min-height: 1.3em; }
.tiles b { display: block; font-size: 1.5rem; line-height: 1.3; font-variant-numeric: tabular-nums; }
.tabs { display: flex; flex-wrap: wrap; margin-top: 16px; }
.tabs > input { position: absolute; opacity: 0; pointer-events: none; }
.tabs > label { padding: 6px 14px; cursor: pointer; color: var(--muted); border-bottom: 2px solid transparent; font-weight: 600; }
.tabs > label:hover { color: var(--fg); }
.tabs > input:checked + label { color: var(--fg); border-bottom-color: var(--s1); }
.tabs > input:focus-visible + label { outline: 2px solid var(--s1); outline-offset: -2px; }
.tabs > section { display: none; order: 1; width: 100%; padding-top: 12px; border-top: 1px solid var(--line); }
.tabs > input:nth-of-type(1):checked ~ section:nth-of-type(1), .tabs > input:nth-of-type(2):checked ~ section:nth-of-type(2),
.tabs > input:nth-of-type(3):checked ~ section:nth-of-type(3), .tabs > input:nth-of-type(4):checked ~ section:nth-of-type(4),
.tabs > input:nth-of-type(5):checked ~ section:nth-of-type(5), .tabs > input:nth-of-type(6):checked ~ section:nth-of-type(6) { display: block; }
.tabs section > h3:first-child { margin-top: 4px; }
.cols { display: grid; grid-template-columns: repeat(auto-fit, minmax(420px, 1fr)); gap: 0 24px; }
.cols > div { min-width: 0; }
.filter { display: flex; flex-wrap: wrap; align-items: center; gap: 6px 16px; margin: 12px 0 0; }
.filter input[type=search] { font: inherit; padding: 3px 8px; min-width: 240px; color: var(--fg); background: var(--bg); border: 1px solid var(--line); border-radius: 6px; }
.filter .group { display: flex; flex-wrap: wrap; align-items: center; gap: 2px 10px; }
.filter .group b { color: var(--muted); font-weight: 500; }
.filter label { white-space: nowrap; cursor: pointer; }
.filter label i { display: inline-block; width: 10px; height: 10px; border-radius: 2px; margin: 0 4px 0 3px; }
button { font: inherit; padding: 2px 10px; color: var(--fg); background: var(--band); border: 1px solid var(--line); border-radius: 6px; cursor: pointer; }
table.runs td { white-space: nowrap; }
td.count { color: var(--c); font-weight: 600; }
.pin { cursor: default; margin-right: 4px; }
button.copy { padding: 0 8px; font-size: 0.85em; }
th.sort { cursor: pointer; user-select: none; }
th.sort:hover { color: var(--s1); }
@media print { .tabs > section { display: block; } .tabs > label { display: none; } }
td.bar { min-width: 160px; width: 28%; vertical-align: middle; }
td.bar i { display: block; height: 10px; min-width: 2px; border-radius: 0 4px 4px 0; background: var(--k); }
td.over { color: var(--fail); font-weight: 600; }
footer { margin-top: 40px; color: var(--muted); font-size: 0.85rem; }
"#;

/// A whole page. `body` is HTML; `title` is text.
pub fn page(title: &str, body: &str, footer: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n{body}\
         <footer>{}</footer>\n</body>\n</html>\n",
        escape(title),
        escape(footer),
    )
}

/// An outcome as a coloured badge. Outcomes are the labels result files
/// use, such as `passed` and `step error`.
pub fn badge(outcome: &str) -> String {
    format!(
        "<span class=\"badge {}\">{}</span>",
        outcome_class(outcome),
        escape(outcome)
    )
}

/// The class an outcome is coloured by: `pass`, `fail`, `error` or `skip`.
pub fn outcome_class(outcome: &str) -> &'static str {
    match outcome {
        "passed" => "pass",
        "failed" => "fail",
        "step error" | "setup error" => "error",
        _ => "skip",
    }
}

/// The three count cells a results table ends with: passing, total and pass
/// rate. The rate's cell is shaded from red at 0 % to green at 100 %.
pub fn rate_cells(passed: u32, total: u32) -> String {
    format!(
        "<td class=\"num\">{passed}</td><td class=\"num\">{total}</td>{}",
        rate_cell(passed, total)
    )
}

/// The pass rate's cell alone, shaded as in [`rate_cells`].
pub fn rate_cell(passed: u32, total: u32) -> String {
    if total == 0 {
        return "<td class=\"num muted\">-</td>".to_owned();
    }
    let rate = f64::from(passed) / f64::from(total);
    format!(
        "<td class=\"num rate\" style=\"--h: {:.0}\">{:.2} %</td>",
        rate * 120.0,
        rate * 100.0
    )
}

/// A list of labelled facts, shown as a row of chips. Values are HTML.
pub fn facts(items: &[(&str, String)]) -> String {
    let mut out = String::from("<ul class=\"facts\">\n");
    for (label, value) in items {
        let _ = writeln!(out, "<li><b>{}</b>{value}</li>", escape(label));
    }
    out.push_str("</ul>\n");
    out
}

/// A duration as a person would write it: `0.05 s`, `12.3 s`, `1 m 48 s`.
pub fn duration(seconds: f64) -> String {
    if seconds < 1.0 {
        format!("{seconds:.2} s")
    } else if seconds < 60.0 {
        format!("{seconds:.1} s")
    } else {
        let s = seconds.round() as u64;
        if s < 3600 {
            format!("{} m {} s", s / 60, s % 60)
        } else {
            format!("{} h {} m", s / 3600, s % 3600 / 60)
        }
    }
}

/// A commit shortened to 12 characters, keeping a ` (dirty)` mark. The full
/// text is the tooltip.
pub fn revision(rev: &str) -> String {
    let (hash, mark) = rev
        .split_once(' ')
        .map_or((rev, ""), |(h, _)| (h, &rev[h.len()..]));
    let short = hash.get(..12).unwrap_or(hash);
    format!(
        "<span class=\"mono\" title=\"{}\">{}{}</span>",
        escape(rev),
        escape(short),
        escape(mark)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(escape("a<b & \"c\"'"), "a&lt;b &amp; &quot;c&quot;&#39;");
    }

    #[test]
    fn formats_durations_and_revisions() {
        assert_eq!(duration(0.054), "0.05 s");
        assert_eq!(duration(108.2), "1 m 48 s");
        assert_eq!(duration(3725.0), "1 h 2 m");
        assert!(revision("0123456789abcdef (dirty)").contains(">0123456789ab (dirty)<"));
    }
}
