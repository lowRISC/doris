// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Native simulator seeding, checker diagnostics and random stream replay.

use std::collections::HashMap;
use std::fs;

use regex::Regex;
use serde_json::Value;

use crate::fifo::{DUPLICATE, ERROR, MISSING};
use crate::launch::plan;
use crate::{Project, bounded, fixture, read, simulator, write};

/// Exit status of a run whose tests fail.
const FAILED: i32 = 1;
/// Exit status of a refused configuration.
const REFUSED: i32 = 2;

fn samples(text: &str) -> Vec<String> {
    let re = Regex::new(r"(?m)^SAMPLE ([0-9a-fA-F]{8})$").unwrap();
    re.captures_iter(text).map(|c| c[1].to_string()).collect()
}

fn replayed(first: &[Vec<String>], second: &[Vec<String>]) -> bool {
    first == second && first.len() == 2 && first[0] != first[1]
}

fn caused(name: &str, message: &str) -> bool {
    let reason = match name {
        "missing" => MISSING,
        "duplicate" => DUPLICATE,
        "error" => ERROR,
        _ => return false,
    };
    message.contains(reason) && bounded(message, reason)
}

fn run(
    project: &Project,
    sim: &str,
    label: &str,
    name: &str,
    seeds: &[u32],
    success: bool,
    rerun: bool,
) -> Vec<Vec<String>> {
    let mut args = vec!["run", "rtlsim", "fifo"];
    if rerun {
        args.push("--rerun");
    }
    project.call(label, &args, if success { 0 } else { FAILED });
    let (job, dest) = (project.job(sim), project.root.join(label));
    fs::create_dir_all(&dest).unwrap();
    fs::copy(job.join("result.json"), dest.join("result.json")).unwrap();
    let row: Value = serde_json::from_str(&read(dest.join("result.json"))).unwrap();
    assert_eq!(row["schema"], "dv/rtlsim-result/0", "{row}");
    let job_name = format!("rtlsim/fifo@{sim}");
    assert!(
        row["seed_policy"] == "per_case"
            && row.get("native_seed").is_none()
            && row["job"] == job_name,
        "{row}"
    );
    assert_eq!(
        row["outcome"],
        if success { "passed" } else { "failed" },
        "{}",
        row["message"]
    );
    let list = row["steps"].as_array().unwrap();
    let steps: HashMap<&str, &Value> = list
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s))
        .collect();
    assert!(
        steps.len() == list.len() && steps.contains_key("build"),
        "{list:?}"
    );
    assert_eq!(steps["build"]["outcome"], "passed", "{list:?}");
    let got: Vec<Value> = row["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["seed"].clone())
        .collect();
    let want: Vec<Value> = seeds.iter().map(|&s| Value::from(s)).collect();
    assert_eq!(got, want, "{}", row["tests"]);
    let mut streams = Vec::new();
    for seed in seeds {
        let step = format!("run-{name}-{seed}");
        let case = dest.join(&step);
        fs::create_dir_all(&case).unwrap();
        for entry in fs::read_dir(job.join(&step)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "log") {
                fs::copy(&path, case.join(path.file_name().unwrap())).unwrap();
            }
        }
        let detail = steps
            .get(step.as_str())
            .unwrap_or_else(|| panic!("missing step {step}: {list:?}"));
        assert!(
            detail["outcome"] == row["outcome"] && detail["cached"].as_bool() == Some(false),
            "{detail}"
        );
        let text = fs::read_to_string(case.join("stdout.log")).unwrap();
        match name {
            "stream" => {
                let found = samples(&text);
                assert_eq!(found.len(), 8, "{text}");
                streams.push(found);
            }
            "capacity" => {
                let pass = format!("DORIS PASS capacity {seed} 11");
                assert_eq!(text.lines().filter(|l| *l == pass).count(), 1, "{text}");
            }
            "mutant" | "checker" => {
                let value = if name == "mutant" { 7 } else { 8 };
                let reason = format!("DORIS FAIL C1.equality expected=8 observed={value}");
                let message = detail["message"].as_str().unwrap_or_default();
                assert!(
                    message.contains(&reason) && bounded(message, &reason),
                    "{detail}"
                );
            }
            "missing" | "duplicate" | "error" => {
                let message = detail["message"].as_str().unwrap_or_default();
                assert!(caused(name, message), "{detail}");
            }
            _ => {}
        }
    }
    streams
}

#[test]
fn caused_accepts_bounded_reasons_and_rejects_generic_or_foreign_failures() {
    let cases = [
        ("missing", MISSING),
        ("duplicate", DUPLICATE),
        ("error", ERROR),
    ];
    for (name, reason) in cases {
        for (tail, expect) in [
            ("", true),
            ("\n", true),
            (" at t=5", true),
            ("0", false),
            ("5", false),
            (".0", false),
        ] {
            let message = format!("x: {reason}{tail}");
            assert_eq!(caused(name, &message), expect, "{name} {message:?}");
        }
        assert!(!caused(name, ""), "{name}");
        assert!(!caused(name, "DORIS FAIL"), "{name}");
        for other in [
            "missing",
            "duplicate",
            "error",
            "mutant",
            "checker",
            "capacity",
            "stream",
        ] {
            if other != name {
                let message = format!("x: {reason}");
                assert!(!caused(other, &message), "{other} {message:?}");
            }
        }
    }
    for generic in [
        "DORIS FAIL",
        "DORIS FAIL deliberately",
        "DORIS FAIL reported error",
        "deliberately reported error",
        "test failed",
        "expected exactly one 'DORIS PASS error 7 11', got 0",
    ] {
        assert!(!caused("error", generic), "{generic:?}");
    }
    for (name, near) in [
        (
            "missing",
            "expected exactly one 'DORIS PASS missing 7 11', got 1",
        ),
        (
            "missing",
            "expected exactly one 'DORIS PASS missing 17 11', got 0",
        ),
        (
            "duplicate",
            "expected exactly one 'DORIS PASS duplicate 7 11', got 1",
        ),
        (
            "duplicate",
            "expected exactly one 'DORIS PASS duplicate 7 12', got 2",
        ),
    ] {
        assert!(!caused(name, near), "{name} {near:?}");
    }
}

#[test]
fn stream_checks_accept_exact_replays_and_reject_near_misses() {
    let good: Vec<String> = (0..8).map(|i| format!("SAMPLE {i:08x}")).collect();
    assert_eq!(
        samples(&good.join("\n")),
        (0..8).map(|i| format!("{i:08x}")).collect::<Vec<_>>()
    );
    for bad in [
        "SAMPLE 1234567",
        "SAMPLE 123456789",
        " SAMPLE 12345678",
        "SAMPLE 1234567g",
        "SAMPLE 12345678 ",
    ] {
        assert!(samples(bad).is_empty(), "{bad:?}");
    }
    let (a, b, c) = (
        vec!["a".to_string()],
        vec!["b".to_string()],
        vec!["c".to_string()],
    );
    let cases = [
        (vec![a.clone(), b.clone()], vec![a.clone(), b.clone()], true),
        (vec![a.clone(), b.clone()], vec![a.clone(), c], false),
        (vec![a.clone(), a.clone()], vec![a.clone(), a], false),
    ];
    for (first, second, expect) in cases {
        assert_eq!(replayed(&first, &second), expect, "{first:?} vs {second:?}");
    }
}

#[test]
#[ignore = "requires the DORIS_TEST_SIM simulator"]
fn native_seeds_checkers_and_stream_replay() {
    let sim = simulator();
    let flag = match sim.as_str() {
        "verilator" => "+verilator+seed+",
        "xcelium" => "-svseed ",
        "vcs" => "+ntb_random_seed=",
        other => panic!("unsupported simulator {other}"),
    };
    let project = Project::new();
    let cfg = project.cfg();
    let base = read(&cfg).replace("verilator", &sim).replace("5s", "60s");
    write(&cfg, &base);
    let text = project.call("plan", &["plan", "-v", "rtlsim", "fifo"], 0);
    let planned = plan(&sim, &text);
    for seed in [7u32, 19] {
        assert!(
            planned.iter().any(|(_, s)| *s == Some(seed)),
            "missing native seed {seed}: {planned:?}"
        );
        let (native, doris) = (format!("{flag}{seed}"), format!("+doris_seed={seed}"));
        let bound = text
            .lines()
            .any(|l| l.contains("command:") && l.contains(&native) && l.contains(&doris));
        assert!(bound, "missing native seed {seed}");
    }
    for bad in ["0", "2147483648"] {
        write(&cfg, &base.replace("[7, 19]", &format!("[{bad}]")));
        let out = project.call(&format!("bad-{bad}"), &["validate"], FAILED);
        let number = |line: &str, value: &str| {
            Regex::new(&format!(r"(^|[^0-9]){value}([^0-9]|$)"))
                .unwrap()
                .is_match(line)
        };
        let reported = out.lines().any(|l| {
            l.contains("seed") && number(l, bad) && number(l, "1") && number(l, "2147483647")
        });
        assert!(reported, "{bad}: {out}");
    }
    let args = if sim == "xcelium" {
        vec![flag.trim().to_string(), "23".into()]
    } else {
        vec![format!("{flag}23")]
    };
    let tools = format!(
        "  tools: {{{sim}: {{run: {{args: {}}}}}}}\n  tests:",
        serde_json::to_string(&args).unwrap()
    );
    write(&cfg, &base.replace("  tests:", &tools));
    let out = project.call("override", &["plan", "rtlsim", "fifo"], REFUSED);
    let diagnostic = match sim.as_str() {
        "verilator" => "native seed conflicts with +verilator+seed+",
        "xcelium" => "native seed conflicts with -svseed",
        "vcs" => "native seed conflicts with +ntb_random_seed",
        other => panic!("unsupported simulator {other}"),
    };
    let conflict = out.lines().any(|l| l.contains(diagnostic));
    assert!(conflict, "override: {out}");
    write(&cfg, &base);
    run(
        &project,
        &sim,
        "positive",
        "capacity",
        &[7, 19],
        true,
        false,
    );
    for name in ["missing", "duplicate", "error", "mutant", "checker"] {
        write(
            &cfg,
            &base
                .replace("\"capacity\"", &format!("{name:?}"))
                .replace("[7, 19]", "[7]"),
        );
        run(&project, &sim, name, name, &[7], false, false);
    }
    fs::copy(
        fixture().join("random_stream.sv"),
        project.dir.join("hw/random_stream.sv"),
    )
    .unwrap();
    let core = "CAPI=2:\nname: demo:dv:stream:0.1\nfilesets:\n  rtl:\n    files: [random_stream.sv]\n    file_type: systemVerilogSource\ntargets:\n  default:\n    filesets: [rtl]\n    default_tool: vcs\n    toplevel: random_stream\n";
    write(project.dir.join("hw/stream.core"), core);
    write(
        &cfg,
        &base
            .replace("capacity", "stream")
            .replace("\"tb\"", "\"random_stream\"")
            .replace("checks: 11", "checks: 8"),
    );
    let first = run(&project, &sim, "stream", "stream", &[7, 19], true, false);
    let second = run(&project, &sim, "replay", "stream", &[7, 19], true, true);
    assert!(replayed(&first, &second), "{first:?} vs {second:?}");
}
