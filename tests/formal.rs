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
            assert!(job.join("results").join(trace).metadata().unwrap().len() > 0);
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

// Exercise the installed component and the normal licence scheduler. The
// stub only emits reports. It neither interprets Tcl nor proves anything.
#[cfg(unix)]
#[test]
fn jasper_retries_exhaustion_and_rejects_incomplete_reports() {
    use std::os::unix::fs::PermissionsExt;
    let dir = env::temp_dir().join(format!(
        "doris-formal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::create_dir(dir.join("hw")).unwrap();
    for file in ["project.hjson", "hw/design.hjson", "hw/fifo.sv"] {
        fs::copy(Path::new("tests/formal").join(file), dir.join(file)).unwrap();
    }
    fs::write(
        dir.join("hw/formal.hjson"),
        CONFIG.replace("sby", "jaspergold"),
    )
    .unwrap();
    let jg = dir.join("jg");
    fs::write(
        &jg,
        r#"#!/bin/sh
set -eu
if [ "$1" = -version ]; then echo stub; exit 0; fi
test "$3" = ../script/job.tcl
grep -qx 'reset reset' "$3"
echo run >> "$COUNT"
if [ "$(wc -l < "$COUNT")" -eq 1 ]; then
  echo 'FlexNet Licensing error: -4,132' >&2
  exit 1
fi
mkdir waves
for p in no_overflow no_underflow occupancy ordering; do
  echo "assert <embedded>::fifo.$p proven"
done > results.txt
for p in push_full pop_empty exchange distinct_words; do
  echo "cover <embedded>::fifo.$p covered"
done >> results.txt
if [ "$CASE" != truncated ]; then echo DONE >> results.txt; fi
"#,
    )
    .unwrap();
    fs::set_permissions(&jg, fs::Permissions::from_mode(0o700)).unwrap();
    let count = dir.join("count");
    let path = env::join_paths(
        std::iter::once(dir.clone()).chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    for (case, success) in [("complete", true), ("truncated", false)] {
        let output = Command::new(env!("CARGO_BIN_EXE_doris"))
            .arg("-C")
            .arg(&dir)
            .args([
                "--set",
                "pools.jaspergold=1",
                "--set",
                "licences.wait=doris",
                "--set",
                "licences.retry=1s",
                "--set",
                "licences.timeout=8s",
                "run",
                "formal",
                "fifo",
            ])
            .env("PATH", &path)
            .env("CASE", case)
            .env("COUNT", &count)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{output:?} in {dir:?}");
        let result: Value = serde_json::from_slice(
            &fs::read(dir.join("scratch/doris/formal/fifo@jaspergold/result.json")).unwrap(),
        )
        .unwrap();
        let steps = result["steps"].as_array().unwrap();
        assert_eq!(
            steps
                .iter()
                .map(|s| s["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["script", "prove", "results"]
        );
        assert_eq!(steps[1]["metrics"]["resources"]["jaspergold"], 1);
        for s in [&steps[0], &steps[2]] {
            assert!(s["metrics"]["resources"].get("jaspergold").is_none());
        }
        assert_eq!(
            fs::read_to_string(&count).unwrap().lines().count(),
            if success { 2 } else { 3 }
        );
        if success {
            assert_eq!(result["outcome"], "passed");
        } else {
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("incomplete JasperGold report"),
                "{result}"
            );
            assert!(
                result["properties"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|p| p["outcome"] == "unchecked")
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
