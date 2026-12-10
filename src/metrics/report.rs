// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The metrics page of a run: where the time went, which steps took
//! longest, what ran when, and how the resource pools were used.
//!
//! The page carries the run's steps as data, and a script draws the charts
//! and tables from it, so they can be zoomed, sorted and filtered. The
//! script is in the page. The charting library it draws with, Plotly, is a
//! file written beside the page, so the page needs nothing from a network.

use std::fmt::Write;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;

use super::RunMetrics;
use crate::report::{self, duration, escape};
use crate::step::amount;

/// The page's name, beside the index of the jobs it measures.
pub const PAGE: &str = "metrics.html";
/// The directory beside the page that holds what its scripts load.
pub const ASSETS: &str = "assets";
/// The charting library's file in `ASSETS`.
pub const PLOTLY_FILE: &str = "plotly.min.js";
/// Plotly, MIT licensed, as its authors distribute it.
pub const PLOTLY: &[u8] = include_bytes!("../../assets/plotly.min.js");
/// The page's own script.
const SCRIPT: &str = include_str!("../../assets/metrics.js");

/// The `href` of a job's page from the metrics page, for the jobs that have
/// one.
pub type JobHref<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Write what the page loads into `dir`, the directory the page is in.
pub fn write_assets(dir: &Path) -> Result<()> {
    let assets = dir.join(ASSETS);
    fs::create_dir_all(&assets).with_context(|| format!("creating {}", assets.display()))?;
    let file = assets.join(PLOTLY_FILE);
    // It is large, and the same from one run to the next.
    if fs::read(&file).is_ok_and(|there| there == PLOTLY) {
        return Ok(());
    }
    crate::tree::write_atomic(&file, PLOTLY)
}

fn num(text: String) -> String {
    format!("<td class=\"num\">{text}</td>")
}

/// The headline numbers: for each a name, the number, and a note on it.
fn tiles(items: &[(&str, String, String)]) -> String {
    let mut t = String::from("<ul class=\"tiles\">\n");
    for (name, value, note) in items {
        let _ = writeln!(
            t,
            "<li><span>{}</span><b>{}</b><small>{}</small></li>",
            escape(name),
            escape(value),
            escape(note)
        );
    }
    t.push_str("</ul>\n");
    t
}

/// Named panels of which one shows at a time, the first to begin with. The
/// tabs are radio buttons, and the style shows the panel of the one that is
/// checked, so they work before the script has run.
fn tabs(panels: &[(&str, String)]) -> String {
    let mut t = String::from("<div class=\"tabs\">\n");
    for (i, (name, _)) in panels.iter().enumerate() {
        let _ = writeln!(
            t,
            "<input type=\"radio\" name=\"tab\" id=\"tab{n}\"{}><label for=\"tab{n}\">{}</label>",
            if i == 0 { " checked" } else { "" },
            escape(name),
            n = i + 1
        );
    }
    for (name, body) in panels {
        let _ = writeln!(
            t,
            "<section aria-label=\"{}\">\n{body}</section>",
            escape(name)
        );
    }
    t.push_str("</div>\n");
    t
}

impl RunMetrics {
    /// The run's metrics page. `index` is the `href` of the index of the
    /// run's jobs, and what to call it. `href` is where each job's page is.
    pub fn page(&self, index: Option<(&str, &str)>, href: JobHref) -> String {
        let all = || self.jobs.iter().flat_map(|j| &j.steps);
        let total = all().count();
        let cached = all().filter(|s| s.cached).count();
        let skipped = all().filter(|s| s.metrics.is_none()).count();
        let ran = all().filter(|s| !s.cached && s.metrics.is_some()).count();

        let mut b = String::new();
        if let Some((href, text)) = index {
            let _ = writeln!(
                b,
                "<div class=\"crumbs\"><a href=\"{}\">{}</a></div>",
                escape(href),
                escape(text)
            );
        }
        b.push_str("<h1>Run metrics</h1>\n");
        let _ = writeln!(
            b,
            "<p class=\"muted\"><code>{}</code>, finished {}</p>",
            escape(&self.command.join(" ")),
            escape(&self.timestamp)
        );
        let tiles = tiles(&[
            ("Wall time", duration(self.wall_seconds), String::new()),
            (
                "Step time",
                duration(self.step_seconds),
                format!("{} CPU", duration(self.cpu_seconds)),
            ),
            (
                "Steps run",
                ran.to_string(),
                format!("of {total}: {cached} cached, {skipped} skipped"),
            ),
            ("Jobs", self.jobs.len().to_string(), String::new()),
            (
                "Most steps at once",
                self.peak_steps.to_string(),
                format!("of {} (-j)", self.max_steps),
            ),
            (
                "Waited for -j",
                duration(self.waited_seconds),
                "summed over steps".to_owned(),
            ),
        ]);
        if ran == 0 {
            b.push_str(&tiles);
            b.push_str("<p>No step ran: every step was taken from the cache or skipped.</p>\n");
            return report::page("Run metrics", &b, &self.footer());
        }

        b.push_str(
            "<noscript><p class=\"message\">The charts and tables of this page are drawn by a \
             script, and scripts are off.</p></noscript>\n\
             <div id=\"filter\" class=\"filter\"></div>\n",
        );
        let summary = format!(
            "{tiles}<h3>Steps running at once</h3>\n<div id=\"sum-running\"></div>\n\
             <div class=\"cols\">\n<div>\n<h3>Longest steps</h3>\n<div id=\"sum-longest\"></div>\n</div>\n\
             <div>\n<h3>Time by step</h3>\n<div id=\"sum-by-step\"></div>\n</div>\n</div>\n\
             <h3>Resource pools</h3>\n{}",
            self.pools_table()
        );
        let timeline = "<p class=\"muted\">Each bar is a step, from when it started to when it \
             ended, in a row of its step name. Drag to zoom, scroll to zoom at the pointer, \
             double-click to see the whole run again, and click a step for its job.</p>\n\
             <div id=\"tl-steps\"></div>\n<h3>Steps running at once</h3>\n\
             <div id=\"tl-running\"></div>\n";
        let longest = "<p class=\"muted\">Click a heading to sort by it.</p>\n\
                       <div id=\"longest-steps\"></div>\n";
        let breakdown = "<h3>By step</h3>\n<div id=\"by-step\"></div>\n\
                         <div id=\"by-tool-part\"><h3>By tool</h3>\n<div id=\"by-tool\"></div></div>\n\
                         <h3>By job</h3>\n<div id=\"by-job\"></div>\n";
        let resources = format!(
            "<h3>Pools</h3>\n{}<div id=\"pool-charts\"></div>\n<h3>Use by step</h3>\n\
             <p class=\"muted\">What steps used beside what they held: a step that uses more \
             threads or memory than it holds is one the pools do not account for, and is \
             marked.</p>\n<div id=\"use-by-step\"></div>\n",
            self.pools_table()
        );
        b.push_str(&tabs(&[
            ("Summary", summary),
            ("Timeline", timeline.to_owned()),
            ("Longest steps", longest.to_owned()),
            ("Time breakdown", breakdown.to_owned()),
            ("Resources", resources),
        ]));
        // `</` would end the element the data is in.
        let data = self.data(href).to_string().replace("</", "<\\/");
        let _ = writeln!(
            b,
            "<script type=\"application/json\" id=\"metrics-data\">{data}</script>\n\
             <script src=\"{ASSETS}/{PLOTLY_FILE}\"></script>\n<script>\n{SCRIPT}</script>"
        );
        report::page("Run metrics", &b, &self.footer())
    }

    /// What the page's script draws from: the steps that ran, which are
    /// those not skipped and not taken from the cache, with short names for
    /// what every step has.
    fn data(&self, href: JobHref) -> serde_json::Value {
        // Step names in the order they come up, which is the order of their
        // colours.
        let mut names: Vec<&str> = Vec::new();
        for s in self.jobs.iter().flat_map(|j| &j.steps) {
            if !names.contains(&s.name.as_str()) {
                names.push(&s.name);
            }
        }
        let jobs: Vec<_> = self
            .jobs
            .iter()
            .map(|j| {
                json!({
                    "id": j.id,
                    "tool": j.id.rsplit_once('@').map_or("-", |(_, tool)| tool),
                    "href": href(&j.id),
                })
            })
            .collect();
        let mut steps = Vec::new();
        for (j, job) in self.jobs.iter().enumerate() {
            for s in job.steps.iter().filter(|s| !s.cached) {
                let Some(m) = &s.metrics else { continue };
                steps.push(json!({
                    "j": j,
                    "n": names.iter().position(|n| *n == s.name),
                    "s": m.started,
                    "e": m.ended,
                    "t": s.seconds,
                    "w": m.waited,
                    "cpu": m.cpu_seconds,
                    "rss": m.max_rss_bytes,
                    "held": m.resources,
                }));
            }
        }
        let pools: Vec<_> = self
            .pools
            .iter()
            .map(|p| json!({ "name": p.name, "size": p.size }))
            .collect();
        json!({
            "wall": self.wall_seconds,
            "max_steps": self.max_steps,
            "names": names,
            "jobs": jobs,
            "steps": steps,
            "pools": pools,
        })
    }

    fn footer(&self) -> String {
        report::footer(&self.produced_by, &self.schema)
    }

    fn pools_table(&self) -> String {
        if self.pools.is_empty() {
            return "<p class=\"muted\">No step held anything from a pool.</p>\n".to_owned();
        }
        let mut t = String::from(
            "<div class=\"scroll\"><table>\n<tr><th>Pool</th><th class=\"num\">Size</th>\
             <th class=\"num\">Peak</th><th>Peak of size</th><th class=\"num\">Steps</th>\
             <th class=\"num\">Steps waited</th></tr>\n",
        );
        for p in &self.pools {
            let share = p.size.map(|s| p.peak as f64 / s.max(1) as f64);
            let bar = |share: f64| {
                format!(
                    "<td class=\"bar k1\"><i style=\"width: {:.1}%\"></i></td>",
                    (share * 100.0).clamp(0.0, 100.0)
                )
            };
            let _ = writeln!(
                t,
                "<tr><td><code>{}</code></td>{}{}{}{}{}</tr>",
                escape(&p.name),
                num(p
                    .size
                    .map_or("not limited".to_owned(), |s| amount(&p.name, s))),
                num(amount(&p.name, p.peak)),
                share.map_or("<td></td>".to_owned(), bar),
                num(p.steps.to_string()),
                num(duration(p.waited_seconds)),
            );
        }
        t.push_str("</table></div>\n");
        t
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::flows::{StepMetrics, StepResult};
    use crate::metrics::{Job, Pool, SCHEMA};

    fn step(name: &str, started: f64, ended: f64, cached: bool, threads: u64) -> StepResult {
        StepResult {
            name: name.to_owned(),
            outcome: "passed".to_owned(),
            message: None,
            seconds: ended - started,
            key: None,
            cached,
            metrics: Some(StepMetrics {
                started,
                ended,
                waited: 0.0,
                key_seconds: 0.0,
                cpu_seconds: (!cached).then_some((ended - started) * 3.0),
                max_rss_bytes: (!cached).then_some(2 << 30),
                memory_peak_bytes: None,
                parallelism: None,
                parallelism_p95: None,
                disk_peak_bytes: None,
                resources: if cached {
                    BTreeMap::new()
                } else {
                    BTreeMap::from([("threads".to_owned(), threads)])
                },
                tool: None,
                parts: Vec::new(),
                licence_waits: 0,
                licence_waited: 0.0,
            }),
            children: Vec::new(),
        }
    }

    fn run() -> RunMetrics {
        let job = |id: &str, steps| Job {
            id: id.to_owned(),
            outcome: "passed".to_owned(),
            steps,
        };
        RunMetrics {
            schema: SCHEMA.to_owned(),
            produced_by: "doris test".to_owned(),
            timestamp: "2026-01-01T00:00:00Z".to_owned(),
            command: vec!["doris".into(), "run".into(), "lint".into()],
            wall_seconds: 100.0,
            max_steps: 4,
            peak_steps: 2,
            waited_seconds: 0.0,
            licence_waits: 0,
            licence_waited_seconds: 0.0,
            step_seconds: 150.0,
            cpu_seconds: 450.0,
            pools: vec![Pool {
                name: "threads".to_owned(),
                size: Some(4),
                peak: 3,
                steps: 3,
                waited_seconds: 5.0,
            }],
            jobs: vec![
                job(
                    "lint/a@slang",
                    vec![
                        step("filelist", 0.0, 10.0, false, 1),
                        step("lint", 10.0, 100.0, false, 2),
                    ],
                ),
                job(
                    "lint/b</script>@verible",
                    vec![
                        step("filelist", 0.0, 0.0, true, 0),
                        step("lint", 20.0, 70.0, false, 1),
                    ],
                ),
            ],
        }
    }

    #[test]
    fn the_page_carries_the_steps_that_ran() {
        let m = run();
        let href = |job: &str| {
            job.ends_with("slang")
                .then(|| "a@slang/report.html".to_owned())
        };
        let data = m.data(&href);
        assert_eq!(data["names"], json!(["filelist", "lint"]));
        assert_eq!(
            data["jobs"][0],
            json!({"id": "lint/a@slang", "tool": "slang", "href": "a@slang/report.html"})
        );
        assert_eq!(data["jobs"][1]["href"], json!(null));
        // A cached step ran nothing, and is not there.
        let steps = data["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps[1],
            json!({
                "j": 0, "n": 1, "s": 10.0, "e": 100.0, "t": 90.0, "w": 0.0,
                "cpu": 270.0, "rss": 2u64 << 30, "held": {"threads": 2},
            })
        );

        let page = m.page(Some(("report.html", "Lint results")), &href);
        // The summary comes first, and is the tab that shows.
        assert_eq!(page.matches(" checked>").count(), 1);
        assert!(page.contains("id=\"tab1\" checked><label for=\"tab1\">Summary</label>"));
        assert!(page.contains("<b>3</b><small>of 4: 1 cached, 0 skipped</small>"));
        // The library is beside the page, and nothing is fetched from afar.
        assert!(page.contains("<script src=\"assets/plotly.min.js\"></script>"));
        assert!(!page.contains("http://") && !page.contains("https://"));
        // A job's name can't end the data early.
        assert!(page.contains("lint/b<\\/script>@verible"));
        // Every place the script draws in is in the page.
        let drawn = [
            "drawTable(\"",
            "byName(\"",
            "groupTable(\"",
            "drawRunning(\"",
        ];
        for id in drawn.iter().flat_map(|call| SCRIPT.split(call).skip(1)) {
            let id = id.split('"').next().unwrap();
            assert!(page.contains(&format!("id=\"{id}\"")), "no `{id}`");
        }
    }

    #[test]
    fn a_run_from_the_cache_has_no_charts() {
        let mut m = run();
        for s in m.jobs.iter_mut().flat_map(|j| &mut j.steps) {
            s.cached = true;
        }
        let page = m.page(None, &|_| None);
        assert!(page.contains("No step ran"));
        assert!(!page.contains("<script"));
    }
}
