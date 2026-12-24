// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Single-file formal property verification. One fresh job per prover.
mod prover;
pub mod report;

use crate::{
    config::{Resources, RoleTools, de_duration},
    exec::StepReport,
    flows::{self, Bindings, Role, StepResult},
    repo::{Design, Repo},
    step::{Action, ExitCodes, Outcome, Precheck, Step},
    tools::{self, Capability, ToolEnv},
    tops,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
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
    jasper_reset: Option<String>,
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
        if let Some(reset) = &self.jasper_reset {
            ensure!(
                identifier(reset),
                "formal needs a simple JasperGold reset name"
            );
        }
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
    flows::all_bindings(&bindings)
        .iter()
        .map(|b| job(repo, d, cfg, b))
        .collect()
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
    let (file, script, inv) =
        prover::driver(prover, &top, &cfg.clock, cfg.jasper_reset.as_deref())?;
    let dir = work.join("setup");
    let source = cfg.source.clone();
    let text = script.clone();
    let mut setup = Step::with_action(
        "setup",
        dir.clone(),
        Action::InProcess(Box::new(move |dir| {
            fs::copy(&source, dir.join("design.sv"))?;
            fs::write(dir.join(file), &text)?;
            Ok(())
        })),
    )
    .param("script", script)
    .input("source", &cfg.source)
    .precheck(Precheck::File(cfg.source.clone()))
    .output("design", dir.join("design.sv"))
    .output("script", dir.join(file));
    setup.volatile = true;
    let proof = work.join("prove");
    let backend = prover.to_owned();
    let expected = properties.clone();
    let mut check = Step::exec("prove", proof.clone(), inv)
        .reads(&setup.artefact("design"))
        .reads(&setup.artefact("script"))
        .output("traces", proof.join("traces"))
        .parsed(
            "properties",
            proof.join("properties.json"),
            Arc::new(move |dir| {
                let rows = prover::parse(&backend, &top, dir, &expected)?;
                Ok(serde_json::to_value(rows)?)
            }),
        );
    check.timeout = Some(cfg.timeout.unwrap_or(Duration::from_secs(180)));
    check.volatile = true;
    check.complete_on = ExitCodes::Only(if prover == "sby" {
        vec![0, 2, 4]
    } else {
        vec![0]
    });
    check.judge = Some(Arc::new(|j| {
        let Some(rows) = j
            .parsed
            .and_then(|v| serde_json::from_value::<Vec<Property>>(v.clone()).ok())
        else {
            return Outcome::StepError("missing property results".into());
        };
        prover::judge(&rows, j.code)
    }));
    let mut steps = vec![setup, check];
    flows::apply_resources(&mut steps, &cfg.resources, &[], &tools::names()?)?;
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
        if step != "prove" {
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
        let properties = if reports
            .iter()
            .any(|r| r.name == "prove" && matches!(r.outcome, Outcome::Passed | Outcome::Failed(_)))
        {
            serde_json::from_slice(&fs::read(self.work.join("prove/properties.json"))?)?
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
