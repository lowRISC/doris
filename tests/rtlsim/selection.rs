// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! rtlsim test and seed selection (`--test NAME`, `--seed N`): exact plans, launches, results and
//! markers, plus refusals that launch nothing and leave the prior result untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::fs;
use std::path::Path;

use regex::Regex;
use serde_json::{Value, json};

use crate::launch;
use crate::{Project, read, simulator, write};

type Case = (&'static str, u32);

const ENTRY: &str = r#"{ name: "capacity", seeds: [7, 19], checks: 11 }"#;
const SMOKE: &str = r#"{ name: "smoke", seeds: [3, 5], checks: 11 }"#;
const DEFAULT: &[Case] = &[
    ("capacity", 7),
    ("capacity", 19),
    ("smoke", 3),
    ("smoke", 5),
];
const WANT: &[Case] = &[("smoke", 42)];
const JOB: &str = "rtlsim/fifo@verilator";
const RTLSIM: &[&str] = &["rtlsim"];
const VERBS: [&[&str]; 2] = [&["plan", "-v"], &["run"]];

fn ensure(ok: bool, detail: impl Display) -> Result<(), String> {
    if ok { Ok(()) } else { Err(detail.to_string()) }
}

fn want(expected: &[Case]) -> Vec<(String, Option<u32>)> {
    let mut cases: Vec<_> = expected
        .iter()
        .map(|&(n, s)| (n.to_string(), Some(s)))
        .collect();
    cases.sort();
    cases
}

fn check_result(row: &Value, job: &str, expected: &[Case], cached: bool) -> Result<(), String> {
    let policy = row.get("seed_policy").and_then(Value::as_str);
    ensure(
        row["schema"] == "dv/rtlsim-result/0" && policy == Some("per_case"),
        row,
    )?;
    ensure(row.get("native_seed").is_none(), row)?;
    ensure(row["job"] == job && row["outcome"] == "passed", row)?;
    let steps = row["steps"].as_array().ok_or("no steps")?;
    let names: Vec<&str> = steps
        .iter()
        .map(|s| s["name"].as_str())
        .collect::<Option<_>>()
        .ok_or("unnamed step")?;
    let mut runs: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| n.starts_with("run-"))
        .collect();
    runs.sort_unstable();
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    ensure(
        names.iter().filter(|n| **n == "build").count() == 1 && unique.len() == names.len(),
        format!("{names:?}"),
    )?;
    let build = steps
        .iter()
        .find(|s| s["name"] == "build")
        .ok_or("no build step")?;
    ensure(build["outcome"] == "passed", &row["steps"])?;
    let mut want_runs: Vec<String> = expected
        .iter()
        .map(|(n, s)| format!("run-{n}-{s}"))
        .collect();
    want_runs.sort();
    ensure(runs == want_runs, format!("{names:?}"))?;
    let int = |v: &Value| v.is_i64() || v.is_u64();
    let mut seen = Vec::new();
    for case in row["tests"].as_array().ok_or("no tests")? {
        ensure(
            int(&case["seed"]) && int(&case["checks"]) && case["checks"] == 11,
            case,
        )?;
        seen.push((
            case["name"].as_str().ok_or("unnamed test")?.to_string(),
            case["seed"].as_i64().ok_or("bad seed")?,
        ));
    }
    seen.sort();
    let mut want_seen: Vec<(String, i64)> = expected
        .iter()
        .map(|&(n, s)| (n.to_string(), i64::from(s)))
        .collect();
    want_seen.sort();
    ensure(seen == want_seen, &row["tests"])?;
    for step in steps
        .iter()
        .filter(|s| s["name"].as_str().is_some_and(|n| runs.contains(&n)))
    {
        ensure(
            step["outcome"] == "passed" && step["cached"] == cached,
            step,
        )?;
    }
    Ok(())
}

fn check_markers(out: &str, err: &str, name: &str, seed: u32) -> Result<(), String> {
    let want = format!("DORIS PASS {name} {seed} 11");
    let lines: Vec<&str> = out.lines().chain(err.lines()).collect();
    let tail = &lines[lines.len().saturating_sub(20)..];
    let passes: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| l.contains("DORIS PASS"))
        .collect();
    ensure(
        passes == [want.as_str()] && out.lines().any(|l| l == want),
        format!("want only {want:?} on stdout: {tail:?}"),
    )?;
    ensure(
        !lines.iter().any(|l| l.contains("DORIS FAIL")),
        format!("DORIS FAIL in output: {tail:?}"),
    )
}

/// A case-insensitive search; the variants other than `Re` stand in for regex lookarounds.
#[derive(Clone, Copy, Debug)]
enum Pat {
    Re(&'static str),
    /// Exact design name fifo, bare or quoted, not followed by `[\w-]` or `.\w`.
    Design,
    /// The text with no digit or comma on either side.
    Alone(&'static str),
    /// Any option other than the given one or `--help`.
    OtherFlag(&'static str),
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Pat {
    fn found(self, text: &str) -> bool {
        let re = |p: &str| Regex::new(&format!("(?i){p}")).unwrap();
        match self {
            Pat::Re(p) => re(p).is_match(text),
            Pat::Design => re(r"\bdesign (?:fifo|`fifo`|\[fifo\])")
                .find_iter(text)
                .any(|m| {
                    let mut next = text[m.end()..].chars();
                    match next.next() {
                        Some('.') => !next.next().is_some_and(word),
                        Some(c) => !(word(c) || c == '-'),
                        None => true,
                    }
                }),
            Pat::Alone(s) => text.match_indices(s).any(|(i, _)| {
                let fence = |c: char| c.is_numeric() || c == ',';
                !text[..i].chars().next_back().is_some_and(fence)
                    && !text[i + s.len()..].chars().next().is_some_and(fence)
            }),
            Pat::OtherFlag(own) => re(r"--([a-z]\w*)")
                .captures_iter(text)
                .any(|c| !c[1].eq_ignore_ascii_case(own) && !c[1].eq_ignore_ascii_case("help")),
        }
    }
}

const NAME: Pat = Pat::Re("no rtlsim test");
const RANGE: Pat = Pat::Re("1 through 2147483647");
const TWICE: Pat = Pat::Re("multiple times|more than once");
const RIG: Pat = Pat::Re("testrig");
const HUGE: Pat = Pat::Re("4294967295");
const SHARED: Pat = Pat::Re(r"<n\|random>");
const RANDOM: Pat = Pat::Re(r"\brandom\b");
const SINGLE: Pat = Pat::Re(r"\b(?:one|single)[\s-]+(?:rtlsim[\s-]+)?(?:seed|number|value)\b");
const RIG_ONLY: Pat = Pat::Re(
    r"testrig[- ](?:only|options?|jobs?|seeds?)\b|only (?:for |by |in )?testrig|no testrig",
);
const UNRELATED: Pat =
    Pat::Re("panick|traceback|internal error|no such file|permission denied|timed out");
const CLAIM: Pat = Pat::Re(r"--seed\b[^\n.;]*\b(?:is|are)\b[^\n.;]*testrig");

struct Invalid {
    label: &'static str,
    opts: &'static [&'static str],
    reason: &'static str,
    need: &'static [Pat],
    never: &'static [Pat],
}

const INVALID: &[Invalid] = &[
    Invalid {
        label: "unknown",
        opts: &["--test", "nosuch"],
        reason: "nosuch",
        need: &[
            Pat::Re(r"(?:^|\s)--test nosuch(?::|\s|$)"),
            Pat::Design,
            NAME,
            Pat::Re(r"\bcapacity\b"),
            Pat::Re(r"\bsmoke\b"),
        ],
        never: &[RANGE, TWICE, RIG],
    },
    Invalid {
        label: "prefix",
        opts: &["--test", "smok"],
        reason: "smok",
        need: &[
            Pat::Re(r"(?:^|\s)--test smok(?::|\s|$)"),
            Pat::Design,
            NAME,
            Pat::Re(r"\bcapacity\b"),
            Pat::Re(r"\bsmoke\b"),
        ],
        never: &[RANGE, TWICE, RIG],
    },
    Invalid {
        label: "zero",
        opts: &["--seed", "0"],
        reason: "seed",
        need: &[Pat::Re(r"--seed 0\b"), Pat::Re("rtlsim seed"), RANGE],
        never: &[HUGE, SHARED, NAME, TWICE, RIG, RANDOM],
    },
    Invalid {
        label: "next",
        opts: &["--seed", "2147483648"],
        reason: "seed",
        need: &[
            Pat::Re(r"--seed 2147483648\b"),
            Pat::Re("rtlsim seed"),
            RANGE,
        ],
        never: &[HUGE, SHARED, NAME, TWICE, RIG, RANDOM],
    },
    Invalid {
        label: "random",
        opts: &["--seed", "random"],
        reason: "seed",
        need: &[
            Pat::Re(r"--seed random\b"),
            Pat::Re("rtlsim seed is a number"),
            RANGE,
        ],
        never: &[HUGE, SHARED, NAME, TWICE, RIG],
    },
    Invalid {
        label: "list",
        opts: &["--seed", "7,19"],
        reason: "seed",
        need: &[Pat::Alone("7,19"), Pat::Re(r"--seed\b"), SINGLE, RANGE],
        never: &[HUGE, SHARED, NAME, TWICE, RIG_ONLY, RANDOM],
    },
    Invalid {
        label: "twice-seed",
        opts: &["--seed", "5", "--seed", "6"],
        reason: "seed",
        need: &[Pat::Re(r"--seed\b"), TWICE],
        never: &[HUGE, SHARED, RANDOM, NAME, RANGE, RIG],
    },
    Invalid {
        label: "twice-test",
        opts: &["--test", "smoke", "--test", "capacity"],
        reason: "test",
        need: &[Pat::Re(r"--test\b"), TWICE],
        never: &[NAME, RANGE, RIG],
    },
    Invalid {
        label: "tests",
        opts: &["--tests", "2"],
        reason: "--tests",
        need: &[Pat::Re(r"--tests\b"), RIG],
        never: &[NAME, RANGE, TWICE, Pat::OtherFlag("tests")],
    },
    Invalid {
        label: "replay",
        opts: &["--replay"],
        reason: "--replay",
        need: &[Pat::Re(r"--replay\b"), RIG],
        never: &[NAME, RANGE, TWICE, Pat::OtherFlag("replay")],
    },
];

fn rule(label: &str) -> &'static Invalid {
    INVALID
        .iter()
        .find(|r| r.label == label)
        .unwrap_or_else(|| panic!("no rule {label}"))
}

/// Exit 2 and one error line giving the specific reason; nothing unrelated or misleading.
fn refusal(code: i32, out: &str, rule: &Invalid) -> Result<(), String> {
    let errors: Vec<&str> = out
        .lines()
        .filter(|l| l.to_lowercase().starts_with("error"))
        .collect();
    ensure(code == 2, format!("exit {code}, want 2: {out}"))?;
    ensure(errors.len() == 1, format!("want one error line: {out}"))?;
    for pat in rule.need {
        ensure(
            pat.found(errors[0]),
            format!("missing {pat:?}: {}", errors[0]),
        )?;
    }
    for pat in rule.never.iter().chain([&UNRELATED, &CLAIM]) {
        ensure(!pat.found(out), format!("misleading {pat:?}: {out}"))?;
    }
    Ok(())
}

const GOOD: &[(&str, &str)] = &[
    (
        "unknown",
        "error: --test nosuch: design [fifo] has no rtlsim test of that name, its tests are capacity, smoke",
    ),
    (
        "prefix",
        "error: --test smok: design [fifo] has no rtlsim test of that name, its tests are capacity, smoke",
    ),
    (
        "zero",
        "error: --seed 0: an rtlsim seed is from 1 through 2147483647",
    ),
    (
        "next",
        "error: --seed 2147483648: an rtlsim seed is from 1 through 2147483647",
    ),
    (
        "random",
        "error: --seed random: an rtlsim seed is a number from 1 through 2147483647",
    ),
    (
        "list",
        "error: invalid value '7,19' for '--seed <N>': give one rtlsim seed, a number from 1 through \
              2147483647 (RTL selection; see doris run --help for TestRIG choices)",
    ),
    (
        "twice-seed",
        "error: the argument '--seed <N>' cannot be used multiple times\n\nUsage: doris run [OPTIONS]",
    ),
    (
        "twice-test",
        "error: the argument '--test <NAME>' cannot be used multiple times",
    ),
    (
        "tests",
        "error: --tests is a TestRIG option, and the selection has no TestRIG job",
    ),
    (
        "replay",
        "error: --replay is a TestRIG option, and the selection has no TestRIG job",
    ),
];

fn good(label: &str) -> &'static str {
    GOOD.iter().find(|(l, _)| *l == label).unwrap().1
}

fn fake_row(job: &str, pairs: &[Case], cached: bool) -> Value {
    let mut steps = vec![json!({"name": "build", "outcome": "passed", "cached": true})];
    steps.extend(pairs.iter().map(
        |(n, s)| json!({"name": format!("run-{n}-{s}"), "outcome": "passed", "cached": cached}),
    ));
    let tests: Vec<Value> = pairs
        .iter()
        .map(|(n, s)| json!({"name": n, "seed": s, "checks": 11}))
        .collect();
    json!({"schema": "dv/rtlsim-result/0", "seed_policy": "per_case", "job": job, "outcome": "passed",
           "tests": tests, "steps": steps})
}

/// The passing single-case row with the value at a JSON pointer replaced or added.
fn broken(path: &str, value: Value) -> Value {
    let mut row = fake_row(JOB, WANT, false);
    let (parent, key) = path.rsplit_once('/').unwrap();
    match row.pointer_mut(parent).unwrap() {
        Value::Object(map) => drop(map.insert(key.to_string(), value)),
        Value::Array(items) => items[key.parse::<usize>().unwrap()] = value,
        other => panic!("cannot edit {other}"),
    }
    row
}

#[test]
fn result_checker_accepts_exact_rows_and_rejects_other_selections() {
    let relabelled = broken(
        "/tests/0",
        json!({"label": "capacity", "name": "smoke", "seed": 42, "checks": 11}),
    );
    for (row, cached) in [
        (fake_row(JOB, WANT, false), false),
        (relabelled, false),
        (fake_row(JOB, WANT, true), true),
    ] {
        check_result(&row, JOB, WANT, cached).unwrap_or_else(|e| panic!("rejected {row}: {e}"));
    }
    let rejected = [
        (
            fake_row(JOB, &[("smoke", 42), ("capacity", 42)], false),
            false,
        ),
        (fake_row(JOB, &[("smoke", 41)], false), false),
        (fake_row("rtlsim/fifo@other", WANT, false), false),
        (fake_row(JOB, WANT, true), false),
        (fake_row(JOB, WANT, false), true),
    ];
    for (row, cached) in rejected {
        assert!(
            check_result(&row, JOB, WANT, cached).is_err(),
            "accepted {row} (cached {cached})"
        );
    }
}

#[test]
fn result_checker_rejects_damaged_fields() {
    let mut unpolicied = fake_row(JOB, WANT, false);
    unpolicied.as_object_mut().unwrap().remove("seed_policy");
    let rows = [
        broken("/tests/0/checks", json!(10)),
        broken("/tests/0/checks", json!("11")),
        broken("/tests/0/checks", json!(11.0)),
        broken("/steps/0/outcome", json!("failed")),
        broken(
            "/tests/0",
            json!({"label": "smoke", "name": "capacity", "seed": 42, "checks": 11}),
        ),
        broken("/seed_policy", json!("job")),
        broken("/seed_policy", Value::Null),
        broken("/native_seed", json!(true)),
        unpolicied,
    ];
    for row in rows {
        assert!(
            check_result(&row, JOB, WANT, false).is_err(),
            "accepted {row}"
        );
    }
}

#[test]
fn marker_checker_wants_one_pass_line_on_stdout_and_no_fail() {
    let passed = "DORIS PASS smoke 42 11";
    for (out, err) in [
        (format!("start\n{passed}\n"), ""),
        (format!("{passed}\n"), "warning: slow\n"),
    ] {
        check_markers(&out, err, "smoke", 42).unwrap();
    }
    let rejected = [
        (format!("{passed}\n{passed}"), ""),
        (passed.into(), passed),
        (passed.into(), "DORIS FAIL smoke 42"),
        (format!("DORIS FAIL smoke 42\n{passed}"), ""),
        ("DORIS PASS smoke 41 11".into(), ""),
        ("DORIS PASS smoke 42 10".into(), ""),
        (String::new(), ""),
        (String::new(), passed),
        (passed.into(), "DORIS PASS capacity 42 11"),
        (format!("# {passed}"), ""),
        (format!("{passed} extra"), ""),
    ];
    for (out, err) in rejected {
        assert!(
            check_markers(&out, err, "smoke", 42).is_err(),
            "accepted {out:?} / {err:?}"
        );
    }
}

#[test]
fn refusal_checker_accepts_the_specific_diagnostics() {
    let mut labels: Vec<&str> = GOOD.iter().map(|(l, _)| *l).collect();
    let mut rules: Vec<&str> = INVALID.iter().map(|r| r.label).collect();
    labels.sort_unstable();
    rules.sort_unstable();
    assert_eq!(labels, rules, "diagnostic controls incomplete");
    for (label, text) in GOOD {
        refusal(2, text, rule(label)).unwrap_or_else(|e| panic!("{label}: {e}"));
    }
}

#[test]
fn refusal_checker_rejects_misleading_or_unspecific_diagnostics() {
    let rig_only = "error: --replay, --tests and --seed are TestRIG options, and the selection has no TestRIG job";
    let controls: Vec<(&str, i32, String)> = vec![
        ("list", 2, "error: invalid value '7,19' for '--seed <N|random>': [value] is not random or a number up to 4294967295".into()),
        ("tests", 2, rig_only.into()),
        ("replay", 2, rig_only.into()),
        ("twice-seed", 2, "error: the argument '--seed <N|random>' cannot be used multiple times".into()),
        ("zero", 1, good("zero").into()),
        ("zero", 2, "error: invalid seed".into()),
        ("zero", 2, good("next").into()),
        ("zero", 2, format!("{}\n{}", good("zero"), good("zero"))),
        ("prefix", 2, good("zero").into()),
        ("unknown", 2, good("prefix").into()),
        ("unknown", 2, good("unknown").replace("[fifo]", "[fifoz]")),
        ("unknown", 2, good("unknown").replace("[fifo]", "`fifo.v`")),
        ("prefix", 2, good("prefix").replace("[fifo]", "[afifo]")),
        ("prefix", 2, good("prefix").replace("[fifo]", "fifo-2")),
        ("unknown", 2, good("unknown").replacen("nosuch", "nosuch-extra", 1)),
        ("unknown", 2, good("unknown").replacen("nosuch", "nosuch.0", 1)),
        ("prefix", 2, good("prefix").replacen("smok", "smok-extra", 1)),
        ("unknown", 2, "error: --test nosuch: hw/rtlsim.hjson: No such file or directory".into()),
        ("twice-test", 2, format!("thread 'main' panicked at src/cli.rs:9:5\n{}", good("twice-test"))),
        ("tests", 2, "error: --tests: no rtlsim test of that name for TestRIG".into()),
        ("list", 2, "error: --seed 7,19: an rtlsim seed is a number from 1 through 2147483647".into()),
        ("list", 2, "error: invalid value '7,1' for '--seed <N>': give one seed from 1 through 2147483647".into()),
        ("list", 2, "error: invalid value '7,19' for '--seed <N>': give one seed from 1 through 2147483647; lists are TestRIG-only".into()),
        ("tests", 2, format!("{}; use --replay", good("tests"))),
        ("replay", 2, format!("{} or --seed", good("replay"))),
    ];
    for (label, code, text) in controls {
        assert!(
            refusal(code, &text, rule(label)).is_err(),
            "{label}: accepted exit {code}: {text}"
        );
    }
}

type Snapshot = (Vec<String>, BTreeMap<String, Vec<u8>>);

/// Entry names plus result.json, report.html if present, and run-*/*.log contents.
fn snapshot(job: &Path) -> Snapshot {
    let (mut names, mut files) = (Vec::new(), BTreeMap::new());
    for entry in fs::read_dir(job).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("run-") && path.is_dir() {
            for log in fs::read_dir(&path).unwrap() {
                let log = log.unwrap().path();
                if log.extension().is_some_and(|e| e == "log") {
                    let key = format!("{name}/{}", log.file_name().unwrap().to_string_lossy());
                    files.insert(key, fs::read(&log).unwrap());
                }
            }
        } else if name == "result.json" || name == "report.html" {
            files.insert(name.clone(), fs::read(&path).unwrap());
        }
        names.push(name);
    }
    assert!(
        files.contains_key("result.json"),
        "no prior result in {}",
        job.display()
    );
    names.sort();
    (names, files)
}

fn copy_logs(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
    let Ok(entries) = fs::read_dir(from) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "log") {
            fs::copy(&path, to.join(path.file_name().unwrap())).unwrap();
        }
    }
}

struct Live {
    p: Project,
    sim: String,
    config: String,
}

impl Live {
    fn args<'a>(&'a self, verb: &[&'a str], flow: &[&'a str], opts: &[&'a str]) -> Vec<&'a str> {
        [verb, flow, &["fifo", "--tool", self.sim.as_str()], opts].concat()
    }

    fn run(&self, label: &str, expected: &[Case], opts: &[&str], flow: &[&str], cached: bool) {
        let (_, argv) = self.p.traced(label, &self.args(&["run"], flow, opts), 0);
        let job = self.p.job(&self.sim);
        let dest = self.p.root.join("saved").join(label);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::create_dir(&dest).unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
        if job.join("result.json").exists() {
            fs::copy(job.join("result.json"), dest.join("result.json")).unwrap();
        }
        for (n, s) in expected {
            copy_logs(
                &job.join(format!("run-{n}-{s}")),
                &dest.join(format!("run-{n}-{s}")),
            );
        }
        assert!(read(self.p.cfg()) == self.config, "{label}: input changed");
        let row: Value = serde_json::from_str(&read(dest.join("result.json"))).unwrap();
        let job_name = format!("rtlsim/fifo@{}", self.sim);
        check_result(&row, &job_name, expected, cached).unwrap_or_else(|e| panic!("{label}: {e}"));
        let launched = if cached { Vec::new() } else { want(expected) };
        assert_eq!(
            launch::cases(&self.sim, &argv),
            launched,
            "{label}: simulator launches"
        );
        for (n, s) in expected {
            let case = dest.join(format!("run-{n}-{s}"));
            assert!(
                case.join("stderr.log").is_file(),
                "{label}: no {}",
                case.join("stderr.log").display()
            );
            let (out, err) = (read(case.join("stdout.log")), read(case.join("stderr.log")));
            check_markers(&out, &err, n, *s).unwrap_or_else(|e| panic!("{label}: {e}"));
        }
    }

    fn plan(&self, label: &str, expected: &[Case], opts: &[&str], flow: &[&str]) {
        let (out, argv) = self
            .p
            .traced(label, &self.args(&["plan", "-v"], flow, opts), 0);
        assert_eq!(
            launch::plan(&self.sim, &out),
            want(expected),
            "{label}: planned cases"
        );
        let launched = launch::cases(&self.sim, &argv);
        assert!(launched.is_empty(), "{label}: plan launched {launched:?}");
        let forbidden: Vec<_> = argv.iter().filter(|a| planned_tool(a)).collect();
        assert!(
            forbidden.is_empty(),
            "{label} plan launched a tool {forbidden:?}"
        );
        assert!(read(self.p.cfg()) == self.config, "{label}: input changed");
    }
}

/// True when a planning argv runs a simulator, compiler or build tool other than an exact version probe.
fn planned_tool(argv: &[String]) -> bool {
    const TOOLS: &[&str] = &[
        "verilator",
        "verilator_bin",
        "verilator_bin_dbg",
        "vcs",
        "simv",
        "vlogan",
        "vhdlan",
        "xrun",
        "irun",
        "xmvlog",
        "xmvhdl",
        "xmelab",
        "xmsim",
        "iverilog",
        "vvp",
        "vsim",
        "vlog",
        "make",
        "gmake",
        "cmake",
        "ninja",
        "cc",
        "c++",
        "gcc",
        "g++",
        "clang",
        "clang++",
        "ld",
        "ccache",
    ];
    const PROBES: &[(&str, &[&str])] = &[
        ("verilator", &["--version"]),
        ("verilator_bin", &["--version"]),
        ("verilator_bin", &["--get-supported", "DEV_ASAN"]),
        ("vcs", &["-full64", "-ID"]),
        ("xrun", &["-version"]),
        // VCS version query (vcs -full64 -ID) itself runs exactly these probes
        ("gcc", &["-v"]),
        ("ld", &["--version"]),
    ];
    let Some((tool, rest)) = argv.split_first() else {
        return false;
    };
    let base = Path::new(tool)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(tool.as_str());
    if matches!(base, "perl" | "sh" | "bash" | "env")
        && rest.first().is_some_and(|a| !a.starts_with('-'))
    {
        return planned_tool(rest);
    }
    TOOLS.contains(&base)
        && !PROBES
            .iter()
            .any(|(t, a)| *t == base && rest.iter().eq(a.iter().copied()))
}

#[test]
fn planned_tool_flags_all_but_exact_version_probes() {
    let v = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
    for ok in [
        "verilator --version",
        "/usr/bin/verilator --version",
        "perl /usr/bin/verilator --version",
        "verilator_bin --version",
        "verilator_bin --get-supported DEV_ASAN",
        "vcs -full64 -ID",
        "/opt/xcelium/bin/xrun -version",
        "fusesoc --cores-root . run --setup --target sim top",
        "git rev-parse HEAD",
        "gcc -v",
        "ld --version",
    ] {
        assert!(!planned_tool(&v(ok)), "{ok} should be allowed in plan");
    }
    for bad in [
        "gcc -v -c example.c",
        "ld --version input.o",
        "xrun -R",
        "xrun -version -R",
        "verilator --version --cc",
        "verilator_bin --get-supported DEV_ASAN --version",
        "verilator_bin --version --cc",
        "vcs -ID",
        "vcs -full64 -ID -R",
        "xrun top.sv",
        "./simv +ntb_random_seed=7",
        "xmsim worklib.top",
        "verilator --binary top.sv",
        "verilator --cc top.v --build",
        "perl /usr/bin/verilator --cc top.v",
        "vcs -full64 top.sv",
        "make -C obj_dir -f Vtop.mk",
        "g++ -c Vtop.cpp",
    ] {
        assert!(planned_tool(&v(bad)), "{bad} should be forbidden in plan");
    }
}

fn siblings(job: &Path) -> BTreeSet<std::ffi::OsString> {
    let parent = job.parent().expect("job directory has a parent");
    fs::read_dir(parent)
        .unwrap_or_else(|e| panic!("cannot list {} because {e}", parent.display()))
        .map(|e| e.expect("readable directory entry"))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name())
        .collect()
}

#[test]
#[ignore = "requires the simulator from DORIS_TEST_SIM and strace on Linux"]
fn selection_launches_exactly_the_chosen_tests_and_seeds() {
    let (sim, p) = (simulator(), Project::new());
    let text = read(p.cfg());
    let count = |s: &str| text.matches(s).count();
    assert!(
        count(ENTRY) == 1 && count("verilator") == 1 && count("5s") == 1 && !text.contains("smoke"),
        "fixture changed"
    );
    let edited = text
        .replace("verilator", &sim)
        .replace("5s", "60s")
        .replace(ENTRY, &format!("{ENTRY}\n    {SMOKE}"));
    write(p.cfg(), &edited);
    let config = read(p.cfg());
    assert!(
        config.matches("checks: 11").count() == 2 && config.contains("\"smoke\""),
        "smoke test not added"
    );
    let live = Live { p, sim, config };

    // The combined selection runs first so an old binary fails here.
    let both = ["--test", "smoke", "--seed", "42"];
    live.run("combined", WANT, &both, RTLSIM, false);
    live.run("combined-warm", WANT, &both, RTLSIM, true);
    live.plan("plan-combined", WANT, &both, RTLSIM);
    live.plan("plan-default", DEFAULT, &[], RTLSIM);
    live.plan(
        "plan-test",
        &[("smoke", 3), ("smoke", 5)],
        &["--test", "smoke"],
        RTLSIM,
    );
    live.plan(
        "plan-seed",
        &[("capacity", 42), ("smoke", 42)],
        &["--seed", "42"],
        RTLSIM,
    );
    live.plan(
        "plan-existing",
        &[("capacity", 7), ("smoke", 7)],
        &["--seed", "7"],
        RTLSIM,
    );
    live.plan(
        "plan-min",
        &[("capacity", 1)],
        &["--test", "capacity", "--seed", "1"],
        RTLSIM,
    );
    let max = ["--seed", "2147483647", "--test", "capacity"];
    live.plan("plan-max", &[("capacity", 2147483647)], &max, RTLSIM);
    live.run("max", &[("capacity", 2147483647)], &max, RTLSIM, false);
    let implicit = ["--test", "capacity", "--seed", "43"];
    live.plan("plan-implicit", &[("capacity", 43)], &implicit, &[]);
    live.run("implicit", &[("capacity", 43)], &implicit, &[], false);
    let filtered = ["--test", "smoke", "--seed", "44", "-i", "flow=rtlsim"];
    live.plan("plan-filtered", &[("smoke", 44)], &filtered, &[]);
    live.run("filtered", &[("smoke", 44)], &filtered, &[], false);

    let job = live.p.job(&live.sim);
    for rule in INVALID {
        let before = snapshot(&job);
        for verb in VERBS {
            let label = format!("{}-{}", rule.label, verb[0]);
            let dirs = siblings(&job);
            let (out, argv) = live
                .p
                .traced(&label, &live.args(verb, RTLSIM, rule.opts), 2);
            assert!(
                out.to_lowercase().contains(rule.reason),
                "{label}: no {:?} diagnostic: {out}",
                rule.reason
            );
            refusal(2, &out, rule).unwrap_or_else(|e| panic!("{label}: {e}"));
            launch::no_tools(&argv);
            assert!(snapshot(&job) == before, "{label} changed the prior result");
            assert!(
                siblings(&job) == dirs,
                "{label} changed the sibling directories"
            );
        }
        let stray = before
            .0
            .iter()
            .any(|n| n.starts_with("run-nosuch") || n.starts_with("run-smok-"));
        assert!(
            !stray,
            "{}: stray run directory in {:?}",
            rule.label, before.0
        );
    }
    assert!(read(live.p.cfg()) == live.config, "input changed");
    live.run("restored", DEFAULT, &[], RTLSIM, false);
    live.run(
        "seed-only",
        &[("capacity", 47), ("smoke", 47)],
        &["--seed", "47"],
        RTLSIM,
        false,
    );
    live.run(
        "test-only-warm",
        &[("smoke", 3), ("smoke", 5)],
        &["--test", "smoke"],
        RTLSIM,
        true,
    );
}
