// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use serde_json::{Value, json};

const NUMERIC: &str = r#"{"name": "capacity", "seeds": [7, 19], "checks": 11}"#;
const SEEDLESS: &str = r#"{"name": "reset", "seeds": "none", "checks": 4}"#;
const MISSING: &str = r#"{"name": "reset", "checks": 4}"#;
const UNTAGGED: &str = "seeds must be the string none or a list of seeds";
const DUPLICATE: &str = "duplicate field `seeds`";
const ARGS: &str = "free-form run arguments could supply a seed";

/// Parses and validates a configuration with the given tests and tool options.
type Parse = fn(&str) -> Result<RtlSimConfig, String>;
type Expansion = (&'static str, &'static str, Option<u32>);
type Case = (&'static str, Option<u32>, &'static [Expansion]);

fn from_json(text: &str) -> Result<RtlSimConfig, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

fn from_hjson(text: &str) -> Result<RtlSimConfig, String> {
    deser_hjson::from_str(text).map_err(|e| e.to_string())
}

fn outcome(tests: &[&str], tools: &Value) -> Result<(), String> {
    parsed(from_json, tests, tools)
}

fn parsed(parse: Parse, tests: &[&str], tools: &Value) -> Result<(), String> {
    let text = format!(
        r#"{{"schema": "dv/rtlsim/0", "tool": {{"simulator": "verilator"}}, "tools": {tools}, "dut": {{"core": "demo:dv:capacity", "top": "tb"}}, "timeout": "60s", "tests": [{}]}}"#,
        tests.join(", ")
    );
    checked(parse(&text))
}

fn checked(config: Result<RtlSimConfig, String>) -> Result<(), String> {
    config?.validate(None).map_err(|e| format!("{e:#}"))
}

fn rejected(label: &str, tests: &[&str], tools: &Value, cause: &str) {
    rejected_by(from_json, label, tests, tools, cause);
}

fn rejected_by(parse: Parse, label: &str, tests: &[&str], tools: &Value, cause: &str) {
    refused(label, parsed(parse, tests, tools), cause);
}

fn refused(label: &str, result: Result<(), String>, cause: &str) {
    match result {
        Ok(()) => panic!("{label}: accepted"),
        Err(e) => assert!(e.contains(cause), "{label}: expected `{cause}` in `{e}`"),
    }
}

fn reset(seeds: &str) -> String {
    format!(r#"{{"name": "reset", "seeds": {seeds}, "checks": 4}}"#)
}

fn run_args(args: &[&str]) -> Value {
    json!({"verilator": {"run": {"args": args}}})
}

/// Inner-only, outer-only array and outer-only named positional options, with native and indirect seeds.
fn positional() -> Vec<(String, Value)> {
    let mut forms = Vec::new();
    for (kind, opts) in [
        ("native", json!(["+verilator+seed+7"])),
        ("indirect", json!(["-f", "seeds.f"])),
    ] {
        let inner = json!({"verilator": {"run": [opts.clone()]}});
        let outer = json!({"verilator": [null, {}, {}, [opts.clone()]]});
        let named = json!({"verilator": [null, {}, {}, {"args": opts}]});
        forms.push((format!("named-{kind}"), named));
        forms.push((format!("inner-{kind}"), inner));
        forms.push((format!("outer-{kind}"), outer));
    }
    forms
}

#[test]
fn numeric_mixed_and_seedless_only_declarations_validate() {
    let tables = [
        ("base", vec![NUMERIC]),
        ("mixed", vec![NUMERIC, SEEDLESS]),
        ("alone", vec![SEEDLESS]),
    ];
    for (label, tests) in tables {
        assert_eq!(outcome(&tests, &json!({})), Ok(()), "{label}");
        assert_eq!(
            parsed(from_hjson, &tests, &json!({})),
            Ok(()),
            "hjson {label}"
        );
    }
}

#[test]
fn numeric_only_configs_accept_benign_run_arguments() {
    assert_eq!(outcome(&[NUMERIC], &run_args(&["+fifo_trace"])), Ok(()));
}

#[test]
fn toml_declarations_parse_directly_with_distinct_causes() {
    let parse = |t: &str| checked(toml::from_str(t).map_err(|e| e.to_string()));
    let text = r#"schema = "dv/rtlsim/0"
timeout = "60s"
tool = { simulator = "verilator" }
dut = { core = "demo:dv:capacity", top = "tb" }

[[tests]]
name = "capacity"
seeds = [7, 19]
checks = 11

[[tests]]
name = "reset"
seeds = "none"
checks = 4
"#;
    let plain = r#"seeds = "none""#;
    assert_eq!(text.matches(plain).count(), 1);
    assert_eq!(parse(text), Ok(()), "toml");
    for (label, bad, cause) in [
        (
            "toml duplicate",
            "seeds = \"none\"\nseeds = [3]",
            "duplicate key",
        ),
        ("toml title", r#"seeds = "None""#, UNTAGGED),
        ("toml empty", "seeds = []", "reset needs checks and seeds"),
    ] {
        refused(label, parse(&text.replace(plain, bad)), cause);
    }
}

#[test]
fn malformed_missing_and_duplicate_seeds_are_rejected_with_cause() {
    // Each seeds value is parsed directly as JSON and as HJSON.
    let table = [
        ("null", "null", UNTAGGED),
        ("empty", "[]", "reset needs checks and seeds"),
        ("listed-none", r#"["none"]"#, UNTAGGED),
        ("mixed-list", r#"[3, "none"]"#, UNTAGGED),
        ("bool", "true", UNTAGGED),
        ("string-number", r#""3""#, UNTAGGED),
        ("scalar", "3", UNTAGGED),
        ("fraction", "[3.5]", UNTAGGED),
        ("zero", "[0]", "seed 0 outside 1..=2147483647"),
        (
            "above",
            "[2147483648]",
            "seed 2147483648 outside 1..=2147483647",
        ),
        ("repeat", "[3, 3]", "duplicate seed 3 for reset"),
        ("title", r#""None""#, UNTAGGED),
        ("upper", r#""NONE""#, UNTAGGED),
        ("padded", r#"" none""#, UNTAGGED),
        ("random", r#""random""#, UNTAGGED),
        ("dup", r#""none", "seeds": [3]"#, DUPLICATE),
        ("dup-first", r#"[3], "seeds": "none""#, DUPLICATE),
        ("dup-same", r#""none", "seeds": "none""#, DUPLICATE),
    ];
    for (format, parse) in [("json", from_json as Parse), ("hjson", from_hjson)] {
        for (label, seeds, cause) in table {
            rejected_by(
                parse,
                &format!("{format} {label}"),
                &[NUMERIC, &reset(seeds)],
                &json!({}),
                cause,
            );
        }
        rejected_by(
            parse,
            &format!("{format} missing"),
            &[NUMERIC, MISSING],
            &json!({}),
            "missing field `seeds`",
        );
    }
}

#[test]
fn seedless_configs_refuse_run_arguments_in_every_form() {
    let args: [&[&str]; 10] = [
        &["+fifo_trace"],
        &["+doris_seed=5"],
        &["+doris_test=capacity"],
        &["+verilator+seed+5"],
        &["+ntb_random_seed=5"],
        &["+ntb_random_seed=automatic"],
        &["-svseed", "5"],
        &["-SVSEED", "5"],
        &["-svseed=5"],
        &["-f", "seeds.f"],
    ];
    let mut forms: Vec<(String, Value)> = args.iter().map(|a| (a.join(" "), run_args(a))).collect();
    forms.extend(positional());
    for (scope, tests) in [
        ("mixed", vec![NUMERIC, SEEDLESS]),
        ("alone", vec![SEEDLESS]),
    ] {
        for (label, tools) in &forms {
            rejected(&format!("{scope} {label}"), &tests, tools, ARGS);
        }
    }
}

#[test]
fn cases_expand_with_override_exact_steps_requests_and_markers() {
    let table: &[Case] = &[
        (
            NUMERIC,
            None,
            &[
                ("run-capacity-7", "DORIS PASS capacity 7 11", Some(7)),
                ("run-capacity-19", "DORIS PASS capacity 19 11", Some(19)),
            ],
        ),
        (
            NUMERIC,
            Some(42),
            &[("run-capacity-42", "DORIS PASS capacity 42 11", Some(42))],
        ),
        (
            NUMERIC,
            Some(7),
            &[("run-capacity-7", "DORIS PASS capacity 7 11", Some(7))],
        ),
        (
            NUMERIC,
            Some(1),
            &[("run-capacity-1", "DORIS PASS capacity 1 11", Some(1))],
        ),
        (
            NUMERIC,
            Some(2147483647),
            &[(
                "run-capacity-2147483647",
                "DORIS PASS capacity 2147483647 11",
                Some(2147483647),
            )],
        ),
        (
            SEEDLESS,
            None,
            &[("run-reset", "DORIS PASS reset none 4", None)],
        ),
        (
            SEEDLESS,
            Some(42),
            &[("run-reset", "DORIS PASS reset none 4", None)],
        ),
    ];
    for &(text, seed, expected) in table {
        let test: Test = serde_json::from_str(text).unwrap();
        let actual: Vec<_> = test
            .cases(seed)
            .iter()
            .map(|c| (c.step(), c.marker(), c.requested()))
            .collect();
        let expected: Vec<_> = expected
            .iter()
            .map(|&(s, m, r)| (s.to_string(), m.to_string(), r))
            .collect();
        assert_eq!(actual, expected, "{} with {seed:?}", test.name);
    }
}
