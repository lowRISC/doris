// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! FIFO rtlsim fixture: CLI sanity, checker controls and the live Verilator lifecycle.

use crate::{Project, bounded, read, write};
use regex::Regex;
use serde_json::{Value, json};

const MUTANT: &str = "DORIS FAIL C1.equality expected=8 observed=7";
const CHECKER: &str = "DORIS FAIL C1.equality expected=8 observed=8";
pub(super) const MISSING: &str = "expected exactly one 'DORIS PASS missing 7 11', got 0";
pub(super) const DUPLICATE: &str = "expected exactly one 'DORIS PASS duplicate 7 11', got 2";
pub(super) const ERROR: &str = "DORIS FAIL deliberately reported error";

fn mutated(text: &str, from: &str, to: &str) -> String {
    let out = text.replace(from, to);
    assert_ne!(out, text, "mutation {from:?} -> {to:?} not applied");
    out
}

fn result(p: &Project, label: &str) -> Value {
    let text = read(p.job("verilator").join("result.json"));
    write(p.root.join(format!("{label}.json")), &text);
    let row: Value = serde_json::from_str(&text).expect("result.json is JSON");
    assert_eq!(row["job"], "rtlsim/fifo@verilator", "{row}");
    assert_eq!(row["schema"], "dv/rtlsim-result/0", "{row}");
    row
}

fn steps(row: &Value) -> &[Value] {
    row["steps"]
        .as_array()
        .map(Vec::as_slice)
        .expect("steps array")
}

fn has_reason(text: &str, cause: &str) -> bool {
    text.lines().any(|line| line.ends_with(cause))
}

fn strict_seed(row: &Value, name: &str, checks: u64, seed: u64) -> bool {
    matches!(row["tests"].as_array().map(Vec::as_slice), Some([t])
        if t["seed"].is_u64() && t["checks"].is_u64()
            && *t == json!({"name": name, "checks": checks, "seed": seed}))
        && row["seed_policy"] == "per_case"
        && row.get("native_seed").is_none()
}

pub(super) fn case_rows(html: &str) -> Vec<Vec<String>> {
    let (_, table) = html
        .split_once("<h2>Requested cases</h2>")
        .expect("requested cases heading");
    let table = table.split_once("</table>").map_or(table, |(t, _)| t);
    let tr = Regex::new(r"(?s)<tr>(.*?)</tr>").unwrap();
    let td = Regex::new(r"(?s)<td>(.*?)</td>").unwrap();
    let tag = Regex::new(r"<[^>]+>").unwrap();
    tr.captures_iter(table)
        .map(|r| {
            td.captures_iter(&r[1])
                .map(|c| tag.replace_all(&c[1], "").trim().to_string())
                .collect()
        })
        .filter(|r: &Vec<String>| !r.is_empty())
        .collect()
}

fn rows(name: &str, seeds: &[&str], checks: &str, outcome: &str) -> Vec<Vec<String>> {
    seeds
        .iter()
        .map(|s| [name, *s, checks, outcome].map(String::from).to_vec())
        .collect()
}

#[test]
fn cli_validates_lists_and_plans_fixture() {
    let p = Project::new();
    p.call("validate", &["validate"], 0);
    let flows = p.call("flows", &["flows"], 0);
    assert!(
        flows.split_whitespace().any(|w| w == "RTLSIM"),
        "missing RTLSIM column:\n{flows}"
    );
    let old = p.call("old-flow", &["plan", "sim", "fifo"], 2);
    assert!(
        old.contains("rtlsim"),
        "missing new flow in diagnostic:\n{old}"
    );
    p.call("plan", &["plan", "rtlsim", "fifo"], 0);
}

#[test]
fn design_named_sim_plans_under_rtlsim() {
    let p = Project::new();
    let design = p.dir.join("hw/design.hjson");
    write(&design, &read(&design).replace("fifo", "sim"));
    let text = p.call("sim-design", &["plan", "sim"], 0);
    let words: Vec<&str> = text.split_whitespace().collect();
    assert!(
        words.first() == Some(&"rtlsim") && words.contains(&"sim"),
        "design sim missing:\n{text}"
    );
}

#[test]
fn invalid_configs_fail_validate() {
    let p = Project::new();
    let cfg = p.cfg();
    let current = read(&cfg);
    for (label, from, to, needle) in [
        (
            "unknown-schema",
            "schema: dv/rtlsim/0",
            "schema: dv/doris-unknown/0",
            "unknown schema `dv/doris-unknown/0`; known:",
        ),
        (
            "repeated",
            "[7, 19]",
            "[7, 7]",
            "duplicate seed 7 for capacity",
        ),
        ("empty", "[7, 19]", "[]", "capacity needs checks and seeds"),
    ] {
        write(&cfg, &mutated(&current, from, to));
        let log = p.call(label, &["validate"], 1);
        assert!(log.contains(needle), "{label}: wrong error:\n{log}");
        write(&cfg, &current);
    }
    let uvm = mutated(&current, "dut: {", "dut: { uvm: true,");
    write(&cfg, &uvm);
    p.call("uvm-validate", &["validate"], 0);
    p.call("uvm-plan", &["plan", "rtlsim", "fifo"], 0);
    write(&cfg, &current);
}

#[test]
fn strict_seed_predicate_controls() {
    let good = json!({"tests": [{"name": "countfault", "checks": 12, "seed": 42}], "seed_policy": "per_case"});
    assert!(strict_seed(&good, "countfault", 12, 42));
    for (key, bad) in [
        ("seed", json!(42.0)),
        ("checks", json!(12.0)),
        ("seed_policy", json!("job")),
        ("seed_policy", json!(1)),
    ] {
        let mut mutant = good.clone();
        let slot = if key == "seed_policy" {
            &mut mutant
        } else {
            &mut mutant["tests"][0]
        };
        slot[key] = bad.clone();
        assert!(
            !strict_seed(&mutant, "countfault", 12, 42),
            "accepted {key}={bad}"
        );
    }
    let mut native = good.clone();
    native["native_seed"] = json!(true);
    for stale in [
        json!({"tests": good["tests"]}),
        native,
        json!({"tests": good["tests"], "native_seed": true}),
    ] {
        assert!(
            !strict_seed(&stale, "countfault", 12, 42),
            "accepted {stale}"
        );
    }
    let mut seeded =
        json!({"tests": [{"name": "mutant", "checks": 11, "seed": 7}], "seed_policy": "per_case"});
    assert!(strict_seed(&seeded, "mutant", 11, 7));
    seeded["tests"][0]["seed"] = json!(8);
    assert!(
        !strict_seed(&seeded, "mutant", 11, 7),
        "accepted wrong seed"
    );
}

#[test]
fn reason_checkers_respect_boundaries() {
    for (cause, text, expect) in [
        (MUTANT, format!("[12] %Error: {MUTANT}"), true),
        (CHECKER, CHECKER.to_string(), true),
        (
            MISSING,
            format!("DORIS simulation diagnostic: {MISSING}"),
            true,
        ),
        (DUPLICATE, DUPLICATE.to_string(), true),
        (MUTANT, format!("{MUTANT}0"), false),
        (CHECKER, format!("{CHECKER}0"), false),
        (MISSING, format!("{MISSING}0"), false),
        (DUPLICATE, format!("{DUPLICATE}0"), false),
    ] {
        assert_eq!(
            has_reason(&format!("noise\n{text}\n"), cause),
            expect,
            "{text:?}"
        );
    }
}

#[test]
fn case_row_checker_rejects_wrong_count() {
    let html = "<h2>Requested cases</h2><table><tr><th>Case</th></tr><tr><td><a href=\"c\">capacity</a></td>\
                <td>7</td><td>11</td><td>passed</td></tr></table><table><tr><td>other</td></tr></table>";
    assert_eq!(case_rows(html), rows("capacity", &["7"], "11", "passed"));
    assert_ne!(case_rows(html), rows("capacity", &["7"], "12", "passed"));
}

#[test]
#[ignore = "requires verilator and strace"]
fn verilator_fifo_lifecycle() {
    let p = Project::new();
    let (cfg, job) = (p.cfg(), p.job("verilator"));
    let original = read(&cfg);
    let expected_steps = [
        "build",
        "filelist",
        "flatten",
        "instrument",
        "run-capacity-19",
        "run-capacity-7",
    ];
    for (label, flags, cached) in [
        ("fresh", &[][..], false),
        ("cached", &[][..], true),
        ("rerun", &["--rerun"][..], false),
    ] {
        let args: Vec<&str> = ["run", "rtlsim", "fifo"]
            .iter()
            .chain(flags)
            .copied()
            .collect();
        p.call(label, &args, 0);
        let row = result(&p, label);
        assert_eq!(row["outcome"], "passed", "{label}: {row}");
        let seeds = [7, 19].map(|s| json!({"name": "capacity", "checks": 11, "seed": s}));
        assert_eq!(row["tests"], json!(seeds), "{label}: {row}");
        let mut names: Vec<&str> = steps(&row)
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, expected_steps, "{label}");
        for step in steps(&row) {
            assert!(
                step["outcome"] == "passed" && step["cached"] == cached,
                "{label}: {step}"
            );
            let name = step["name"].as_str().unwrap();
            if let Some(case) = name.strip_prefix("run-") {
                let stdout = read(job.join(name).join("stdout.log"));
                let line = format!(
                    "DORIS PASS capacity {} 11",
                    case.rsplit('-').next().unwrap()
                );
                assert_eq!(
                    stdout.lines().filter(|l| *l == line).count(),
                    1,
                    "{label}:\n{stdout}"
                );
            }
        }
    }

    p.call("report", &["report", "rtlsim"], 0);
    let earlier = read(job.join("report.html"));
    write(p.root.join("report.html"), &earlier);
    assert!(earlier.contains("capacity"), "missing case in report");
    let index = read(job.parent().unwrap().join("report.html"));
    assert!(
        index.contains("href=\"fifo@verilator/report.html\""),
        "latest index does not link the job"
    );
    assert_eq!(
        case_rows(&earlier),
        rows("capacity", &["7", "19"], "11", "passed")
    );
    assert_ne!(
        case_rows(&earlier),
        rows("capacity", &["7", "19"], "12", "passed")
    );

    let covered = read(p.cfg());
    write(
        p.cfg(),
        &mutated(&covered, r#"name: "capacity""#, r#"name: "error""#),
    );
    p.call("failed-case", &["run", "rtlsim", "fifo"], 1);
    assert!(result(&p, "failed-case").get("coverage").is_none());
    write(p.cfg(), &covered);
    p.call("partial", &["run", "rtlsim", "fifo", "--until", "build"], 0);
    assert_eq!(
        result(&p, "partial")["until"],
        "build",
        "missing partial marker"
    );
    let q = Project::new();
    let qjob = q.job("verilator");
    write(qjob.join("result.json"), &read(p.root.join("partial.json")));
    let (_, children) = q.traced("partial-report", &["report", "rtlsim"], 0);
    crate::launch::no_tools(&children);
    for dir in [qjob.parent().unwrap(), qjob.as_path()] {
        assert!(
            read(dir.join("report.html")).contains(">partial<"),
            "{} lacks partial status",
            dir.display()
        );
    }

    // The fixture always makes 11 comparisons, but countfault requires 12.
    let line = "{ name: \"capacity\", seeds: [7, 19], checks: 11 }";
    let counted = mutated(
        &original,
        line,
        &format!("{line}\n    {{ name: \"countfault\", seeds: [13], checks: 12 }}"),
    );
    assert_eq!(
        counted.matches("countfault").count(),
        1,
        "countfault mutation not applied"
    );
    write(&cfg, &counted);
    p.call(
        "countfault",
        &[
            "run",
            "rtlsim",
            "fifo",
            "--test",
            "countfault",
            "--seed",
            "42",
        ],
        1,
    );
    let row = result(&p, "countfault");
    assert_eq!(row["outcome"], "failed", "{row}");
    assert_eq!(
        row["tests"],
        json!([{"name": "countfault", "checks": 12, "seed": 42}]),
        "{row}"
    );
    assert!(strict_seed(&row, "countfault", 12, 42), "{row}");
    let runs: Vec<&Value> = steps(&row)
        .iter()
        .filter(|s| s["name"].as_str().is_some_and(|n| n.starts_with("run-")))
        .collect();
    assert!(
        runs.len() == 1 && runs[0]["name"] == "run-countfault-42" && runs[0]["outcome"] == "failed",
        "{runs:?}"
    );
    assert_eq!(
        runs[0]["message"], "DORIS simulation diagnostic: DORIS PASS countfault 42 11",
        "{}",
        runs[0]
    );
    let stdout = read(job.join("run-countfault-42/stdout.log"));
    let passes = stdout
        .lines()
        .filter(|l| *l == "DORIS PASS countfault 42 11")
        .count();
    assert!(passes == 1 && !stdout.contains("DORIS FAIL"), "{stdout}");
    let html = read(job.join("report.html"));
    write(p.root.join("countfault-report.html"), &html);
    assert_eq!(
        case_rows(&html),
        rows("countfault", &["42"], "12", "failed")
    );
    write(&cfg, &original);

    for (name, cause) in [
        ("missing", MISSING),
        ("error", ERROR),
        ("duplicate", DUPLICATE),
        ("mutant", MUTANT),
        ("checker", CHECKER),
    ] {
        write(
            &cfg,
            &original
                .replace("\"capacity\"", &format!("\"{name}\""))
                .replace("[7, 19]", "[7]"),
        );
        p.call(name, &["run", "rtlsim", "fifo"], 1);
        let row = result(&p, name);
        let step_name = format!("run-{name}-7");
        let step = steps(&row)
            .iter()
            .find(|s| s["name"] == step_name.as_str())
            .unwrap_or_else(|| panic!("no {step_name}: {row}"));
        assert!(
            row["outcome"] == "failed" && step["outcome"] == "failed",
            "{step}"
        );
        let message = step["message"].as_str().unwrap_or_default();
        if matches!(name, "mutant" | "checker") {
            let log = read(job.join(&step_name).join("stdout.log"));
            assert!(
                log.contains("DORIS FAIL C1.equality expected=8")
                    && log.contains(cause)
                    && has_reason(&log, cause),
                "{log}"
            );
            assert!(message.contains(cause) && bounded(message, cause), "{step}");
        } else {
            assert!(
                message.contains("DORIS") && message.contains(cause),
                "{step}"
            );
        }
        assert!(strict_seed(&row, name, 11, 7), "{row}");
        assert!(has_reason(message, cause), "{step}");
    }
    write(&cfg, &original);
}

#[test]
fn coverage_plans_require_capabilities() {
    let p = Project::new();
    let config = read(p.cfg());
    for (key, field) in [
        ("empty", "{}"),
        ("scope", "{ code: true, scopes: [\"capacity\"] }"),
    ] {
        write(
            p.cfg(),
            &mutated(&config, "dut: {", &format!("dut: {{ coverage: {field},")),
        );
        assert!(p.call(key, &["validate"], 1).contains("coverage"));
    }
    let code = mutated(&config, "dut: {", "dut: { coverage: { code: true },");
    write(p.cfg(), &code);
    let plan = p.call("code", &["plan", "-v", "rtlsim", "fifo"], 0);
    for flag in [
        "--coverage-line",
        "--coverage-branch",
        "--coverage-fsm",
        "--coverage-toggle",
    ] {
        assert!(plan.contains(flag), "{plan}");
    }
    for sim in ["vcs", "xcelium"] {
        write(p.cfg(), &mutated(&code, "verilator", sim));
        let log = p.call(sim, &["plan", "rtlsim", "fifo"], 2);
        assert!(log.contains("code coverage"), "{log}");
    }
}

#[test]
#[ignore = "requires Verilator with branch and FSM coverage"]
fn coverage_per_seed_and_merged() {
    let p = Project::new();
    let config = read(p.cfg());
    let source = p.dir.join("hw/capacity.sv");
    let bins = r#"
    covergroup cg @(posedge clk iff (!reset));
        occupancy: coverpoint count {
            bins full_bin = {8};
            bins never_bin = {9};
        }
    endgroup
    cg inst = new();
endmodule"#;
    write(&source, &mutated(&read(&source), "endmodule", bins));
    write(
        p.cfg(),
        &mutated(
            &config,
            "dut: {",
            r#"dut: { coverage: { functional: true, code: true, scopes: ["capacity"] },"#,
        ),
    );
    let job = p.job("verilator");
    for (label, extra, n) in [
        ("both", &[][..], 2),
        ("cached", &[][..], 2),
        ("one", &["--seed", "19"][..], 1),
    ] {
        let args: Vec<_> = ["run", "rtlsim", "fifo"]
            .into_iter()
            .chain(extra.iter().copied())
            .collect();
        p.call(label, &args, 0);
        let row = result(&p, label);
        let observations = &row["coverage"];
        let cases = observations["cases"].as_array().unwrap();
        assert_eq!(cases.len(), n);
        for (i, case) in cases.iter().enumerate() {
            assert_eq!(case["case"], row["tests"][i]);
            let seed = case["case"]["seed"].as_u64().unwrap();
            assert!(
                job.join(format!("run-capacity-{seed}/coverage.dat"))
                    .is_file()
            );
            assert_eq!(case["metrics"]["functional"][0]["covered"], 1);
            assert_eq!(case["metrics"]["functional"][0]["total"], 2);
            for metric in ["line", "branch", "toggle"] {
                let c = &case["metrics"]["code"][metric];
                assert!(c["covered"].as_u64().unwrap() > 0);
                assert_eq!(c["total"], observations["merged"]["code"][metric]["total"]);
            }
        }
        assert_eq!(observations["merged"]["functional"][0]["covered"], 1);
        assert_eq!(observations["merged"]["functional"][0]["total"], 2);
        assert!(job.join("merge/merged.dat").is_file());
    }
    let covered = read(p.cfg());
    write(
        p.cfg(),
        &mutated(&covered, r#"name: "capacity""#, r#"name: "error""#),
    );
    p.call("failed-case", &["run", "rtlsim", "fifo"], 1);
    assert!(result(&p, "failed-case").get("coverage").is_none());
    write(p.cfg(), &covered);
    p.call("partial", &["run", "rtlsim", "fifo", "--until", "build"], 0);
    assert!(result(&p, "partial").get("coverage").is_none());
    write(&source, &mutated(&read(&source), bins, "endmodule"));
    p.call("no-bins", &["run", "rtlsim", "fifo"], 3);
    let row = result(&p, "no-bins");
    assert!(row.get("coverage").is_none());
    assert!(
        steps(&row)
            .iter()
            .any(|s| s["name"] == "coverage" && s["outcome"] != "passed"),
        "{row}"
    );
}

#[test]
#[ignore = "requires cocotb 1.9 and Verilator"]
fn cocotb_verdict_requires_passing_xunit_and_completion() {
    let p = Project::new();
    let cfg = read(p.cfg())
        .replace("top: \"tb\"", "top: \"capacity\"")
        .replace("  timeout:", "  cocotb: \"bench.py\"\n  timeout:")
        .replace("[7, 19]", "[7]")
        .replace("checks: 11", "checks: 2");
    write(p.cfg(), &cfg);
    let source = p.dir.join("hw/bench.py");
    let script = r#"import cocotb
from cocotb.triggers import Timer

@cocotb.test()
async def capacity(dut):
    dut.add.value = 0
    dut.remove.value = 0
    dut.inject.value = 0
    dut.clk.value = 0
    dut.reset.value = 1
    for count in (0, 1):
        await Timer(1,units="ns")
        dut.clk.value = 1
        await Timer(1,units="ns")
        assert int(dut.count.value) == count
        dut.clk.value = 0
        dut.reset.value = 0
        dut.add.value = 1
    print("DORIS PASS capacity 7 2",flush=True)
"#;
    write(&source, script);
    p.call("pass", &["run", "rtlsim", "fifo"], 0);
    let xml = p.job("verilator").join("run-capacity-7/results.xml");
    assert!(read(&xml).contains("name=\"capacity\""));
    write(
        &source,
        &format!("{script}    assert False, 'late failure'\n"),
    );
    let log = p.call("late", &["run", "rtlsim", "fifo"], 1);
    assert!(read(xml).contains("<failure"));
    assert!(log.contains("DORIS FAIL unexpected cocotb"), "{log}");
}

#[test]
#[ignore = "requires Verilator with FSM coverage"]
fn code_only_counts_fsm_states_and_arcs() {
    let p = Project::new();
    let cfg = read(p.cfg())
        .replace("dut: {", "dut: { coverage: { code: true },")
        .replace("[7, 19]", "[7]")
        .replace("checks: 11", "checks: 3");
    write(p.cfg(), &cfg);
    write(
        p.dir.join("hw/tb.sv"),
        r#"module tb;
    typedef enum logic [1:0] {Idle, Busy, Done} state_t;
    state_t state,next;
    bit clk,reset;
    always #1 clk=~clk;
    always_ff @(posedge clk) begin
        if (reset) state<=Idle;
        else state<=next;
    end
    always_comb begin
        next=state;
        case (state)
            Idle: next=Busy;
            Busy: next=Done;
            Done: next=Idle;
            default: next=Idle;
        endcase
    end
    initial begin
        reset=1;
        #2 reset=0;
        #2 if (state !== Busy) $fatal(1, "DORIS FAIL Busy");
        #2 if (state !== Done) $fatal(1, "DORIS FAIL Done");
        #2 if (state !== Idle) $fatal(1, "DORIS FAIL Idle");
        $display("DORIS PASS capacity 7 3");
        $finish;
    end
endmodule"#,
    );
    p.call("fsm", &["run", "rtlsim", "fifo"], 0);
    let row = result(&p, "fsm");
    let merged = &row["coverage"]["merged"];
    assert_eq!(merged["functional"], json!([]));
    assert_eq!(merged["code"]["fsm_state"], json!({"covered":3,"total":3}));
    assert_eq!(merged["code"]["fsm_arc"]["covered"], 3);
}
