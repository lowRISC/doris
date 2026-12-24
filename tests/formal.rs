// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Exercise the real CLI and prover in a fresh copy for every fault.
use serde_json::Value;
use std::{env, fs, path::Path, process::Command};

const DESIGN: &str = include_str!("formal/hw/fifo.sv");
const CONFIG: &str = include_str!("formal/hw/formal.hjson");

fn run(dir: &Path, prover: &str, design: &str) -> Value {
    fs::create_dir(dir).unwrap();
    fs::create_dir(dir.join("hw")).unwrap();
    fs::write(
        dir.join("project.hjson"),
        include_str!("formal/project.hjson"),
    )
    .unwrap();
    fs::write(
        dir.join("hw/design.hjson"),
        include_str!("formal/hw/design.hjson"),
    )
    .unwrap();
    fs::write(dir.join("hw/formal.hjson"), CONFIG.replace("sby", prover)).unwrap();
    fs::write(dir.join("hw/fifo.sv"), design).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_doris"));
    cmd.arg("-C").arg(dir);
    if prover == "jaspergold" {
        cmd.args(["--set", "pools.jaspergold=1"]);
    }
    let output = cmd.args(["run", "formal", "fifo"]).output().unwrap();
    fs::write(dir.join("stdout.log"), output.stdout).unwrap();
    fs::write(dir.join("stderr.log"), output.stderr).unwrap();
    let job = dir.join(format!("scratch/doris/formal/fifo@{prover}"));
    let result: Value =
        serde_json::from_slice(&fs::read(job.join("result.json")).unwrap()).unwrap();
    let good = design == DESIGN;
    assert_eq!(
        output.status.code(),
        Some(if good { 0 } else { 1 }),
        "{dir:?}"
    );
    assert_eq!(result["outcome"], if good { "passed" } else { "failed" });
    assert_eq!(result["until"], Value::Null);
    for prop in result["properties"].as_array().unwrap() {
        if let Some(trace) = prop["trace"].as_str() {
            assert!(job.join("prove").join(trace).metadata().unwrap().len() > 0);
        }
    }
    result
}

#[test]
#[ignore = "requires SBY and Z3 or a licensed JasperGold installation"]
fn prove_and_detect_each_fault() {
    let root = env::var("DORIS_TEST_OUTPUT").expect("set DORIS_TEST_OUTPUT to a fresh directory");
    let root = Path::new(&root);
    let prover = env::var("DORIS_TEST_PROVER").unwrap_or_else(|_| "sby".into());
    assert!(matches!(prover.as_str(), "sby" | "jaspergold"));
    let result = run(&root.join("good"), &prover, DESIGN);
    let rows = result["properties"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    for (name, outcome) in [
        ("no_overflow", "proven"),
        ("no_underflow", "proven"),
        ("occupancy", "proven"),
        ("ordering", "proven"),
        ("push_full", "covered"),
        ("pop_empty", "covered"),
        ("exchange", "covered"),
        ("distinct_words", "covered"),
    ] {
        assert!(
            rows.iter()
                .any(|p| p["name"] == name && p["outcome"] == outcome)
        );
    }

    for (name, from, to) in [
        ("no_overflow", "push && !full", "push"),
        ("no_underflow", "pop && !empty", "pop"),
        ("occupancy", "level <= level + 1", "level <= level"),
        ("ordering", "head ? slot1 : slot0", "head ? slot0 : slot1"),
    ] {
        assert_eq!(DESIGN.matches(from).count(), 1);
        let result = run(&root.join(name), &prover, &DESIGN.replace(from, to));
        // A corrupt queue can violate other properties on later cycles.
        // Check the injected fault even if the summary names another failure.
        assert!(
            result["properties"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == name && p["outcome"] == "failed" && p["trace"].is_string())
        );
    }
}
