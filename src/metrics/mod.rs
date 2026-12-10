// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! What the scheduler measured of a run: the run's metrics file, and the
//! summary `doris run` ends with. Each job's result file has its own steps'
//! measurements too (see `flows::StepMetrics`).

pub mod report;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::exec::{Run, StepReport};
use crate::flows::{self, StepResult};
use crate::gc;
use crate::report::duration;
use crate::step::amount;

pub const SCHEMA: &str = "doris/run-metrics/1";
/// The metrics file's name, in the flow's directory.
pub const FILE: &str = "metrics.json";
/// How many steps the summary lists.
const SLOWEST: usize = 10;

/// A run's metrics file. Times are in seconds.
#[derive(Serialize, Deserialize)]
pub struct RunMetrics {
    pub schema: String,
    pub produced_by: String,
    pub timestamp: String,
    pub command: Vec<String>,
    pub wall_seconds: f64,
    /// The step limit, `-j`, and the most steps that ran at once.
    pub max_steps: usize,
    pub peak_steps: usize,
    /// How long steps were held back by the step limit, summed over the
    /// steps.
    pub waited_seconds: f64,
    /// Summed over the steps that ran.
    pub step_seconds: f64,
    pub cpu_seconds: f64,
    /// How many times steps got no licence, and the time that took, summed
    /// over the steps.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub licence_waits: u32,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub licence_waited_seconds: f64,
    pub pools: Vec<Pool>,
    pub jobs: Vec<Job>,
}

/// How the run used one resource pool.
#[derive(Serialize, Deserialize)]
pub struct Pool {
    pub name: String,
    /// Not there if the pool was not limited. `memory` and `disk` are in
    /// bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// The most that was held at once.
    pub peak: u64,
    /// How many steps held some of it.
    pub steps: usize,
    /// How long steps were held back by it, summed over the steps.
    pub waited_seconds: f64,
}

#[derive(Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub outcome: String,
    pub steps: Vec<StepResult>,
}

impl RunMetrics {
    /// The metrics of a run of the jobs `ids`, in the order they ran in.
    pub fn new(ids: &[&str], run: &Run, command: Vec<String>) -> RunMetrics {
        let jobs: Vec<Job> = ids
            .iter()
            .zip(&run.jobs)
            .map(|(id, reports)| Job {
                id: (*id).to_owned(),
                outcome: flows::worst(reports).label().to_owned(),
                steps: flows::step_results(reports),
            })
            .collect();
        let ran: Vec<&StepReport> = run.jobs.iter().flatten().filter(|r| ran(r)).collect();
        let cpu = |r: &&StepReport| r.timing.as_ref().and_then(|t| t.usage).map(|u| u.cpu);
        RunMetrics {
            schema: SCHEMA.to_owned(),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            timestamp: flows::timestamp(),
            command,
            wall_seconds: run.metrics.wall.as_secs_f64(),
            max_steps: run.metrics.max_steps,
            peak_steps: run.metrics.peak_steps,
            waited_seconds: run.metrics.waited.as_secs_f64(),
            // An empty sum of floats is -0.0, which would be printed with its sign.
            step_seconds: ran.iter().map(|r| r.elapsed.as_secs_f64()).sum::<f64>() + 0.0,
            cpu_seconds: ran
                .iter()
                .filter_map(cpu)
                .map(|c| c.as_secs_f64())
                .sum::<f64>()
                + 0.0,
            licence_waits: ran
                .iter()
                .filter_map(|r| r.timing.as_ref())
                .map(|t| t.licence_waits)
                .sum(),
            licence_waited_seconds: ran
                .iter()
                .filter_map(|r| r.timing.as_ref())
                .map(|t| t.licence_waited.as_secs_f64())
                .sum::<f64>()
                + 0.0,
            pools: run
                .metrics
                .pools
                .iter()
                .map(|p| Pool {
                    name: p.name.clone(),
                    size: p.size,
                    peak: p.peak,
                    steps: p.steps,
                    waited_seconds: p.waited.as_secs_f64(),
                })
                .collect(),
            jobs,
        }
    }

    /// The metrics file at `path`.
    pub fn read(path: &Path) -> Result<RunMetrics> {
        let json = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&json).with_context(|| path.display().to_string())
    }

    /// Write the metrics page of the flow whose directory is `flow_dir`,
    /// from its metrics file, and return where it is. `None` if the flow
    /// has no metrics file: nothing has run since doris measured runs.
    pub fn write_page(flow_dir: &Path) -> Result<Option<PathBuf>> {
        let file = flow_dir.join(FILE);
        if !file.is_file() {
            return Ok(None);
        }
        let page = RunMetrics::read(&file)?.latest_page(flow_dir);
        report::write_assets(flow_dir)?;
        let path = flow_dir.join(report::PAGE);
        crate::tree::write_atomic(&path, page)?;
        Ok(Some(path))
    }

    /// The metrics page of a flow's latest run, with links to the pages of
    /// the jobs in `flow_dir`.
    pub fn latest_page(&self, flow_dir: &Path) -> String {
        let dirs = crate::report::job_dirs(flow_dir);
        let href = |job: &str| Some(format!("{}/{}", dirs.get(job)?, crate::report::JOB_REPORT));
        self.page(Some((crate::report::INDEX_REPORT, "Latest results")), &href)
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        crate::tree::write_atomic(path, serde_json::to_string_pretty(self)? + "\n")
    }

    /// The summary a run ends with: the totals, the steps that took longest,
    /// and how each resource pool was used.
    pub fn summary(&self) -> Vec<String> {
        let steps = || {
            self.jobs
                .iter()
                .flat_map(|j| j.steps.iter().map(move |s| (j, s)))
        };
        let total = steps().count();
        let cached = steps().filter(|(_, s)| s.cached).count();
        let skipped = steps().filter(|(_, s)| s.metrics.is_none()).count();
        let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let mut lines = vec![format!(
            "metrics: {} in {}: {} ran, {cached} cached, {skipped} skipped; {} wall, {} of steps, {} CPU; at most {} at once (-j {})",
            plural(total, "step"),
            plural(self.jobs.len(), "job"),
            total - cached - skipped,
            duration(self.wall_seconds),
            duration(self.step_seconds),
            duration(self.cpu_seconds),
            plural(self.peak_steps, "step"),
            self.max_steps,
        )];

        let dash = || "-".to_owned();
        let mut slowest: Vec<_> = steps()
            .filter(|(_, s)| !s.cached && s.metrics.is_some())
            .collect();
        // A step's time is its run, without working out its key first,
        // which is shown apart.
        let run_time = |s: &StepResult| {
            let key = s.metrics.as_ref().map_or(0.0, |m| m.key_seconds);
            (s.seconds - key).max(0.0)
        };
        slowest.sort_by(|a, b| run_time(b.1).total_cmp(&run_time(a.1)));
        let more = slowest.len().saturating_sub(SLOWEST);
        slowest.truncate(SLOWEST);
        if !slowest.is_empty() {
            let head = [
                "STEP", "TIME", "KEY", "WAITED", "CPU", "BUSY", "MEMORY", "HELD",
            ];
            let mut rows = vec![head.map(String::from).to_vec()];
            // A step not measured in a cgroup has only its largest process's
            // memory, which is marked.
            let mut largest_only = false;
            for (job, s) in slowest {
                let m = s.metrics.as_ref().expect("filtered above");
                let held: Vec<String> = m
                    .resources
                    .iter()
                    .map(|(pool, n)| format!("{pool}={}", amount(pool, *n)))
                    .collect();
                rows.push(vec![
                    format!("{}: {}", job.id, s.name),
                    duration(run_time(s)),
                    if m.key_seconds >= 0.05 {
                        duration(m.key_seconds)
                    } else {
                        dash()
                    },
                    if m.waited >= 0.05 {
                        duration(m.waited)
                    } else {
                        dash()
                    },
                    m.cpu_seconds.map(duration).unwrap_or_else(dash),
                    match (m.parallelism, m.parallelism_p95) {
                        (Some(mean), Some(p95)) if p95 >= mean + 0.5 => {
                            format!("{mean:.1}, {p95:.1}")
                        }
                        (Some(mean), _) => format!("{mean:.1}"),
                        _ => dash(),
                    },
                    match (m.memory_peak_bytes, m.max_rss_bytes) {
                        (Some(peak), _) => gc::size(peak),
                        (None, Some(rss)) => {
                            largest_only = true;
                            format!("{}*", gc::size(rss))
                        }
                        (None, None) => dash(),
                    },
                    if held.is_empty() {
                        dash()
                    } else {
                        held.join(", ")
                    },
                ]);
            }
            lines.extend(crate::columns(&rows).into_iter().map(|l| format!("  {l}")));
            if more > 0 {
                lines.push(format!("  and {} that took less", plural(more, "step")));
            }
            if largest_only {
                lines.push(
                    "  * the memory of the largest process, not of the whole step: see `resources.measure`"
                        .to_owned(),
                );
            }
        }

        if !self.pools.is_empty() {
            let head = ["POOL", "SIZE", "PEAK", "STEPS", "WAITED"].map(String::from);
            let mut rows = vec![head.to_vec()];
            for p in &self.pools {
                rows.push(vec![
                    p.name.clone(),
                    p.size.map_or("unlimited".into(), |s| amount(&p.name, s)),
                    amount(&p.name, p.peak),
                    p.steps.to_string(),
                    duration(p.waited_seconds),
                ]);
            }
            lines.extend(crate::columns(&rows).into_iter().map(|l| format!("  {l}")));
        }
        if self.waited_seconds >= 0.05 {
            lines.push(format!(
                "  steps waited {} in all for the step limit (-j {})",
                duration(self.waited_seconds),
                self.max_steps
            ));
        }
        if self.licence_waits > 0 {
            let steps = steps()
                .filter(|(_, s)| s.metrics.as_ref().is_some_and(|m| m.licence_waits > 0))
                .count();
            lines.push(format!(
                "  {} got no licence {} in all, and waited {} for one (licences.wait)",
                plural(steps, "step"),
                match self.licence_waits {
                    1 => "once".to_owned(),
                    n => format!("{n} times"),
                },
                duration(self.licence_waited_seconds)
            ));
        }
        lines
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_zero_f64(x: &f64) -> bool {
    *x == 0.0
}

/// Whether a step ran in this run: it was neither cached nor skipped.
fn ran(r: &StepReport) -> bool {
    !r.cached && r.timing.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{self, PoolUse, Timing, Usage};
    use crate::step::Outcome;
    use std::time::Duration;

    fn step(name: &str, seconds: u64, cached: bool, timing: Option<Timing>) -> StepReport {
        StepReport {
            name: name.to_owned(),
            outcome: match timing {
                Some(_) => Outcome::Passed,
                None => Outcome::Skipped,
            },
            elapsed: Duration::from_secs(seconds),
            key: None,
            cached,
            timing,
            children: Vec::new(),
        }
    }

    fn timing(waited: u64, usage: Option<Usage>, held: &[(&str, u64)]) -> Option<Timing> {
        Some(Timing {
            started: Duration::from_secs(waited),
            ended: Duration::from_secs(waited + 1),
            waited: Duration::from_secs(waited),
            looking: Duration::ZERO,
            usage,
            measured: None,
            resources: held.iter().map(|(p, n)| (p.to_string(), *n)).collect(),
            parts: Vec::new(),
            licence_waits: 0,
            licence_waited: Duration::ZERO,
        })
    }

    #[test]
    fn summarises_a_run() {
        let used = Some(Usage {
            cpu: Duration::from_secs(150),
            max_rss: 3 << 30,
        });
        // One measured in a cgroup, which counts every compiler at once.
        let mut measured = timing(0, used, &[("xcelium", 1)]);
        // Working out its key took 5 s of its 80.
        measured.as_mut().unwrap().looking = Duration::from_secs(5);
        measured.as_mut().unwrap().measured = Some(crate::enforce::Measured {
            memory_peak: Some(12 << 30),
            cpu: Some(Duration::from_secs(150)),
            parallelism: Some(2.0),
            parallelism_p95: Some(7.5),
            disk_peak: 1 << 20,
            parts: Vec::new(),
        });
        let run = Run {
            jobs: vec![
                vec![
                    step("filelist", 0, true, timing(0, None, &[])),
                    step("build", 80, false, measured),
                ],
                vec![
                    step("build", 20, false, timing(70, used, &[("xcelium", 1)])),
                    step("run", 0, false, None),
                ],
            ],
            metrics: exec::RunMetrics {
                wall: Duration::from_secs(96),
                max_steps: 8,
                peak_steps: 2,
                waited: Duration::ZERO,
                pools: vec![PoolUse {
                    name: "xcelium".into(),
                    size: Some(1),
                    peak: 1,
                    steps: 2,
                    waited: Duration::from_secs(70),
                }],
            },
        };
        let metrics = RunMetrics::new(&["testrig/a@xcelium", "testrig/b@xcelium"], &run, vec![]);
        assert_eq!(
            metrics.summary(),
            [
                "metrics: 4 steps in 2 jobs: 2 ran, 1 cached, 1 skipped; 1 m 36 s wall, 1 m 40 s of steps, 5 m 0 s CPU; at most 2 steps at once (-j 8)",
                "  STEP                      TIME      KEY    WAITED    CPU       BUSY      MEMORY  HELD",
                "  testrig/a@xcelium: build  1 m 15 s  5.0 s  -         2 m 30 s  2.0, 7.5  12.0G   xcelium=1",
                "  testrig/b@xcelium: build  20.0 s    -      1 m 10 s  2 m 30 s  -         3.0G*   xcelium=1",
                "  * the memory of the largest process, not of the whole step: see `resources.measure`",
                "  POOL     SIZE  PEAK  STEPS  WAITED",
                "  xcelium  1     1     2      1 m 10 s",
            ]
        );
        // A result file written before steps were measured still loads.
        let old = r#"{"name": "lint", "outcome": "passed", "seconds": 1.0, "cached": false}"#;
        let step: StepResult = serde_json::from_str(old).unwrap();
        assert!(step.metrics.is_none());
    }
}
