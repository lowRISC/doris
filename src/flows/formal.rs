// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Single-file formal property verification. One fresh job per prover.
mod prover;
pub mod report;

use crate::{
    config::{Resources, RoleTools, ToolOptions, de_duration},
    exec::StepReport,
    flows::{self, Bindings, Role, StepResult},
    repo::{Design, Repo},
    step::{Outcome, Step},
    tools::{self, Capability, ToolEnv},
    tops,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const NAME: &str = "formal";
pub const SCHEMA: &str = "dv/formal/0";
pub const RESULT_SCHEMA: &str = "dv/formal-result/0";
pub const ROLES: &[Role] = &[Role {
    name: "prover",
    capability: Capability::FormalProver,
    optional: false,
}];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(rename = "schema")]
    _schema: String,
    #[serde(default)]
    tool: RoleTools,
    pub source: PathBuf,
    clock: String,
    #[serde(default)]
    tools: ToolOptions,
    assertions: Vec<String>,
    covers: Vec<String>,
    #[serde(default, deserialize_with = "de_duration")]
    timeout: Option<Duration>,
    #[serde(default)]
    pub resources: Resources,
    #[serde(default)]
    pub tags: Vec<String>,
}

fn identifier(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub fn check_top(d: &Design) -> Result<&str> {
    let top = d
        .top
        .as_deref()
        .context("formal needs top in the design file")?;
    ensure!(identifier(top), "formal needs a simple top module name");
    Ok(top)
}

impl Config {
    pub fn validate(&self, defaults: Option<&RoleTools>) -> Result<()> {
        flows::bound(NAME, ROLES, &self.tool, defaults)?;
        self.tools.check(NAME, &[Capability::FormalProver])?;
        ensure!(identifier(&self.clock), "formal needs a simple clock name");
        ensure!(
            !self.assertions.is_empty() && !self.covers.is_empty(),
            "formal needs named assertions and covers"
        );
        let mut seen = BTreeSet::new();
        for id in self.assertions.iter().chain(&self.covers) {
            ensure!(
                identifier(id) && seen.insert(id),
                "invalid or repeated property `{id}`"
            );
        }
        ensure!(
            self.source.extension().is_some_and(|ext| ext == "sv") && self.source.is_relative(),
            "source must be a relative .sv file"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Property {
    name: String,
    kind: String,
    outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace: Option<String>,
}

pub struct Job {
    id: String,
    design: String,
    config: PathBuf,
    work: PathBuf,
    steps: Vec<Step>,
    attrs: crate::select::Attrs,
    until: Option<String>,
    prover: String,
    properties: Vec<Property>,
}

pub fn plan(repo: &Repo, d: &Design) -> Result<Vec<Job>> {
    let f = d.formal.as_ref().context("missing formal config")?;
    let cfg = &f.config;
    let bindings = flows::bound(NAME, ROLES, &cfg.tool, repo.tool_defaults.get(NAME))?;
    let mut jobs = flows::all_bindings(&bindings)
        .iter()
        .map(|b| job(repo, d, cfg, b))
        .collect::<Result<Vec<_>>>()?;

    // A step can belong to just one prover. Check a shared key against all
    // the plans, but a key for a configured prover against its own plan.
    let mut known = Vec::new();
    for key in cfg.resources.keys() {
        let (step, tool) = flows::split_tool(key);
        let has_step = |job: &Job| job.steps.iter().any(|s| s.name == step);
        if let Some(job) = jobs.iter().find(|j| Some(j.prover.as_str()) == tool) {
            ensure!(
                has_step(job),
                "resources.{key}: no step named `{step}` for `{}`",
                job.prover
            );
        }
        if jobs.iter().any(has_step) {
            known.push(step);
        }
    }
    let tools = tools::names()?;
    for job in &mut jobs {
        flows::apply_resources(&mut job.steps, &cfg.resources, &known, &tools)?;
    }
    Ok(jobs)
}

fn job(repo: &Repo, d: &Design, cfg: &Config, b: &Bindings) -> Result<Job> {
    let top = check_top(d)?.to_owned();
    let prover = b.tool("prover")?;
    let design = d.qualified();
    let id = format!("{NAME}/{design}@{prover}");
    let work = repo
        .work_dir()
        .join(NAME)
        .join(format!("{}@{prover}", tops::dir_name(&design)));
    let config = d
        .formal
        .as_ref()
        .context("missing formal config")?
        .file
        .clone();
    let properties: Vec<_> = [("assert", &cfg.assertions), ("cover", &cfg.covers)]
        .into_iter()
        .flat_map(|(kind, names)| {
            names.iter().map(move |name| Property {
                name: name.clone(),
                kind: kind.into(),
                outcome: "unchecked".into(),
                trace: None,
            })
        })
        .collect();
    let provider = tools::formal_prover(prover, &cfg.tools)?;
    let request = tools::FormalRequest {
        source: "../script/design.sv".into(),
        top,
        clock: cfg.clock.clone(),
        assertions: cfg.assertions.clone(),
        covers: cfg.covers.clone(),
    };
    let plan = provider.plan(&request)?;
    let steps = prover::steps(
        provider,
        request,
        plan,
        &work,
        &cfg.source,
        cfg.timeout.unwrap_or(Duration::from_secs(180)),
        properties.clone(),
    )?;
    Ok(Job {
        id,
        design,
        config,
        work,
        steps,
        attrs: flows::attrs(NAME, d, None, b.roles(), &cfg.tags),
        until: None,
        prover: prover.into(),
        properties,
    })
}

#[derive(Serialize, Deserialize)]
pub struct FormalResult {
    schema: String,
    pub job: String,
    dut: String,
    prover: String,
    versions: BTreeMap<String, String>,
    produced_by: String,
    revision: Option<String>,
    timestamp: String,
    until: Option<String>,
    pub outcome: String,
    message: Option<String>,
    properties: Vec<Property>,
    pub steps: Vec<StepResult>,
}

pub(super) fn parse_result(bytes: &[u8]) -> Result<FormalResult> {
    let r: FormalResult = serde_json::from_slice(bytes)?;
    ensure!(r.schema == RESULT_SCHEMA, "expected {RESULT_SCHEMA}");
    Ok(r)
}

impl flows::Job for Job {
    fn id(&self) -> &str {
        &self.id
    }
    fn attrs(&self) -> &crate::select::Attrs {
        &self.attrs
    }
    fn work_dir(&self) -> &Path {
        &self.work
    }
    fn design(&self) -> &str {
        &self.design
    }
    fn config(&self) -> &Path {
        &self.config
    }
    fn steps(&self) -> &[Step] {
        &self.steps
    }
    fn stop_after(&mut self, step: &str) -> Result<()> {
        flows::prune(&mut self.steps, step)?;
        if step != "results" {
            self.until = Some(step.into());
        }
        Ok(())
    }
    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        env: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)> {
        let worst = flows::worst(reports);
        let properties = if reports.iter().any(|r| {
            r.name == "results" && matches!(r.outcome, Outcome::Passed | Outcome::Failed(_))
        }) {
            serde_json::from_slice(&fs::read(self.work.join("results/properties.json"))?)?
        } else {
            self.properties.clone()
        };
        let result = FormalResult {
            schema: RESULT_SCHEMA.into(),
            job: self.id.clone(),
            dut: self.design.clone(),
            prover: self.prover.clone(),
            versions: flows::tool_versions(&self.steps, env),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            revision: flows::git_revision(&repo.root),
            timestamp: flows::timestamp(),
            until: self.until.clone(),
            outcome: worst.label().into(),
            message: worst.message().map(str::to_owned),
            properties,
            steps: flows::step_results(reports),
        };
        fs::create_dir_all(&self.work)?;
        let file = self.work.join("result.json");
        crate::tree::write_atomic(&file, serde_json::to_string_pretty(&result)? + "\n")?;
        Ok((worst, file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Names;
    use crate::step::{MEMORY, THREADS};

    #[test]
    fn resources_follow_each_provers_steps() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formal");
        let (repo, diag) = Repo::discover(&root, None).unwrap();
        assert!(diag.errors.is_empty(), "{:?}", diag.errors);
        let mut repo = repo.unwrap();
        let mut plan_with = |resources: &str| {
            let cfg = &mut repo.designs[0].formal.as_mut().unwrap().config;
            cfg.tool.insert(
                "prover".into(),
                Names::Many(vec!["sby".into(), "jaspergold".into()]),
            );
            cfg.resources = serde_json::from_str(resources).unwrap();
            plan(&repo, &repo.designs[0])
        };

        let jobs = plan_with(
            r#"{
                "cover": {"memory": "1G"},
                "cover@sby": {"threads": 2},
                "prove": {"threads": 3},
                "prove@jaspergold": {"threads": 4}
            }"#,
        )
        .unwrap();
        let steps = |prover: &str| &jobs.iter().find(|j| j.prover == prover).unwrap().steps;
        let sby = steps("sby");
        let jasper = steps("jaspergold");
        let cover = sby
            .iter()
            .find(|s| s.name == "cover")
            .unwrap()
            .resources(16);
        assert_eq!((cover[MEMORY], cover[THREADS]), (1 << 30, 2));
        assert!(!jasper.iter().any(|s| s.name == "cover"));
        for (steps, threads) in [(sby, 3), (jasper, 4)] {
            let prove = steps
                .iter()
                .find(|s| s.name == "prove")
                .unwrap()
                .resources(16);
            assert_eq!(prove[THREADS], threads);
            assert!(!prove.contains_key(MEMORY));
        }

        for (key, expected) in [
            ("cvoer@sby", "cvoer"),
            ("cover@sbby", "sbby"),
            ("cover@jaspergold", "cover"),
        ] {
            let err = plan_with(&format!(r#"{{"{key}": {{"threads": 2}}}}"#))
                .err()
                .unwrap();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }
}
