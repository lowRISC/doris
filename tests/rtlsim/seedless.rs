// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Seedless rtlsim tests (`seeds: "none"`): plan selection, seed and argument vetoes, input
//! shapes and report layout. No seedless case is executed.

use crate::launch::{no_tools, plan};
use crate::{Project, bounded, fixture, read, simulator, write};
use regex::{Regex, RegexSet};
use serde_json::{Value, json};
use std::sync::LazyLock;

type Case = (&'static str, Option<u32>);
type Stale = (&'static str, &'static str, fn(&mut Value));

const ENTRY: &str = r#"{ name: "capacity", seeds: [7, 19], checks: 11 }"#;
const RESET: &str = r#"{ name: "reset", seeds: "none", checks: 4 }"#;
const NUMERIC: &[Case] = &[("capacity", Some(7)), ("capacity", Some(19))];
const DEFAULT: &[Case] = &[
    ("capacity", Some(7)),
    ("capacity", Some(19)),
    ("reset", None),
];
const SEEDED: &[Case] = &[("capacity", Some(42)), ("reset", None)];
const UNRELATED: &str =
    "(?i)panick|traceback|internal error|no such file|permission denied|timed out";
static UNRELATED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(UNRELATED).unwrap());
const PLAN: &[&str] = &["plan", "-v"];
const RUN: &[&str] = &["run"];
const RT: &[&str] = &["rtlsim"];
const IMPLICIT: &[&str] = &[];
const SEED: &[&str] = &["--seed", "42"];
const RESET_SEED: &[&str] = &["--test", "reset", "--seed", "42"];
const FILTERED_SEED: &[&str] = &["--seed", "42", "-i", "flow=rtlsim"];

struct Ctx {
    p: Project,
    sim: String,
    traced: bool,
    base: String,
    mixed: String,
    alone: String,
}

impl Ctx {
    fn new(traced: bool) -> Self {
        let (p, sim) = (Project::new(), simulator());
        let text = read(fixture().join("hw/rtlsim.hjson"));
        let listed = read(p.dir.join("project.hjson"));
        assert!(
            text.matches(ENTRY).count() == 1
                && text.matches("verilator").count() == 1
                && text.matches("5s").count() == 1
                && text.matches("  tests:").count() == 1
                && text.contains(r#"dut: { core: "demo:dv:capacity", top: "tb" }"#)
                && !text.contains("reset")
                && listed.matches("hw/rtlsim.hjson").count() == 1,
            "fixture changed"
        );
        let base = text.replace("verilator", &sim).replace("5s", "60s");
        let mixed = base.replace(ENTRY, &format!("{ENTRY}\n    {RESET}"));
        let alone = base.replace(ENTRY, RESET);
        Ctx {
            p,
            sim,
            traced,
            base,
            mixed,
            alone,
        }
    }

    fn argv<'a>(&'a self, verb: &[&'a str], flow: &[&'a str], opts: &[&'a str]) -> Vec<&'a str> {
        [verb, flow, &["fifo", "--tool", self.sim.as_str()][..], opts].concat()
    }

    fn invalid(&self, label: &str, name: &str, body: &str) {
        write(self.p.dir.join(name), body);
        let (out, trace) = self.p.traced(label, &["validate"], 1);
        let cause = cause(label);
        assert!(
            out.to_lowercase().contains("seed")
                && diagnosed(&out, cause)
                && !UNRELATED_RE.is_match(&out),
            "{label} exit 1 want one error header and {cause:?} in {out}"
        );
        no_tools(&trace);
    }

    fn planned(&self, label: &str, config: &str, flow: &[&str], opts: &[&str], want: &[Case]) {
        write(self.p.cfg(), config);
        let argv = self.argv(PLAN, flow, opts);
        let out = if self.traced {
            let (out, children) = self.p.traced(label, &argv, 0);
            let launched = launched_simulator(&children);
            assert!(
                launched.is_none(),
                "{label} launched simulator {launched:?}"
            );
            out
        } else {
            self.p.call(label, &argv, 0)
        };
        let mut got = plan(&self.sim, &out);
        got.sort();
        let mut want: Vec<_> = want.iter().map(|&(t, s)| (t.to_string(), s)).collect();
        want.sort();
        assert_eq!(got, want, "{label}: {out}");
    }

    /// Exit 2, no tool launched (when traced) and no job output left behind.
    fn refuse(
        &self,
        label: &str,
        config: &str,
        verb: &[&str],
        flow: &[&str],
        opts: &[&str],
    ) -> String {
        write(self.p.cfg(), config);
        let argv = self.argv(verb, flow, opts);
        let out = if self.traced {
            let (out, children) = self.p.traced(label, &argv, 2);
            no_tools(&children);
            out
        } else {
            self.p.call(label, &argv, 2)
        };
        let job = self.p.job(&self.sim);
        let runs = std::fs::read_dir(&job).map_or(0, |d| {
            d.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("run-"))
                .count()
        });
        assert!(
            !job.join("result.json").exists() && runs == 0,
            "{label} left job output"
        );
        out
    }

    fn seed_veto(&self, label: &str, config: &str, verb: &[&str], flow: &[&str], opts: &[&str]) {
        let out = self.refuse(label, config, verb, flow, opts);
        let err = refusal(label, &out, &[r"\breset\b", r"\bseedless\b"]);
        assert!(
            bounded(&err, "--seed 42") && seed_cause(&err),
            "{label}: wrong override cause: {err}"
        );
    }

    fn args_veto(&self, label: &str, config: &str, verb: &[&str]) {
        let sim = format!(r"\b{}\b", regex::escape(&self.sim));
        let out = self.refuse(label, config, verb, RT, &[]);
        let err = refusal(
            label,
            &out,
            &[
                r"\brun\.args\b",
                r"\bseedless\b",
                sim.as_str(),
                r"\breset\b",
            ],
        );
        assert!(
            args_cause(&err, &self.sim),
            "{label}: wrong args cause: {err}"
        );
    }
}

/// Exactly one error line carrying every pattern, and nothing unrelated in the output.
fn refusal(label: &str, out: &str, need: &[&str]) -> String {
    let errors: Vec<&str> = out
        .lines()
        .filter(|l| l.to_lowercase().starts_with("error"))
        .collect();
    assert_eq!(
        errors.len(),
        1,
        "{label}: want exactly one error line: {out}"
    );
    let hit = RegexSet::new(need.iter().map(|p| format!("(?i){p}")))
        .unwrap()
        .matches(errors[0]);
    for (i, pat) in need.iter().enumerate() {
        assert!(hit.matched(i), "{label}: {pat} missing from {}", errors[0]);
    }
    assert!(
        !UNRELATED_RE.is_match(out),
        "{label}: unrelated failure: {out}"
    );
    errors[0].to_string()
}

/// Each part in order, as in the diagnostic.
fn ordered(err: &str, parts: &[&str]) -> bool {
    let mut rest = err;
    for p in parts {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    true
}

fn seed_cause(err: &str) -> bool {
    let head = "--seed 42 would change no case: every selected rtlsim test is seedless";
    ordered(err, &[head, "test reset of design", "fifo"])
        && !err.contains("run.args")
        && !err.contains("no rtlsim test")
}

fn args_cause(err: &str, sim: &str) -> bool {
    let head = format!("test reset is seedless, so {sim} options");
    ordered(
        err,
        &[
            head.as_str(),
            "run.args",
            "free-form run arguments could supply a seed",
        ],
    ) && !err.contains("would change no case")
        && !err.contains("no rtlsim test")
}

fn unknown_cause(err: &str) -> bool {
    regex::Regex::new(r"(?:^|\s)--test nosuch(?::|\s|$)")
        .unwrap()
        .is_match(err)
        && err.contains("no rtlsim test")
        && err.contains("fifo")
        && !err.contains("seedless")
        && !err.contains("would change no case")
}

#[test]
fn cause_checkers_accept_good_and_reject_wrong_causes() {
    let seed = "error: --seed 42 would change no case: every selected rtlsim test is seedless (test reset of design `fifo`)";
    let args = "error: test reset is seedless, so vcs options must be an object with run absent or an object and run.args absent or empty, as free-form run arguments could supply a seed";
    let unknown = "error: --test nosuch matches no rtlsim test of design `fifo`";
    assert!(seed_cause(seed) && args_cause(args, "vcs") && unknown_cause(unknown));
    let (sa, su) = (format!("{seed}; {args}"), format!("{unknown}; {seed}"));
    let (other, cut, spi, longer) = (
        seed.replace("test reset", "test capacity"),
        args.replace("free-form run", "run"),
        unknown.replace("fifo", "spi"),
        unknown.replace("nosuch", "nosuchx"),
    );
    for bad in [args, unknown, sa.as_str(), other.as_str()] {
        assert!(!seed_cause(bad), "{bad}");
    }
    for bad in [seed, unknown, sa.as_str(), cut.as_str()] {
        assert!(!args_cause(bad, "vcs"), "{bad}");
    }
    assert!(!args_cause(args, "xcelium"));
    for bad in [seed, args, su.as_str(), spi.as_str(), longer.as_str()] {
        assert!(!unknown_cause(bad), "{bad}");
    }
    let (dashed, dotted) = (
        unknown.replace("nosuch", "nosuch-extra"),
        unknown.replace("nosuch", "nosuch.0"),
    );
    for bad in [dashed.as_str(), dotted.as_str()] {
        assert!(!unknown_cause(bad), "{bad}");
    }
}

fn with_tools(config: &str, sim: &str, tools: &Value) -> String {
    config.replace(
        "  tests:",
        &format!("  tools: {{\"{sim}\": {tools}}}\n  tests:"),
    )
}

fn with_args(config: &str, sim: &str, args: Value) -> String {
    with_tools(config, sim, &json!({ "run": { "args": args } }))
}

fn case_rows(html: &str) -> Vec<Vec<String>> {
    crate::fifo::case_rows(html)
        .into_iter()
        .map(|mut r| {
            r.truncate(3);
            r
        })
        .filter(|r: &Vec<String>| !r.is_empty())
        .collect()
}

const SIMULATORS: &[&str] = &[
    "sim",
    "simv",
    "xmsim",
    "xrun",
    "xmvlog",
    "xmelab",
    "verilator",
    "verilator_bin",
    "vcs",
];

/// First launched program whose basename is one of the original simulator executables.
pub(super) fn launched_simulator<A, S>(children: &[A]) -> Option<String>
where
    A: AsRef<[S]>,
    S: AsRef<str>,
{
    children.iter().find_map(|argv| {
        let program = argv.as_ref().first()?.as_ref();
        let name = std::path::Path::new(program).file_name()?.to_str()?;
        SIMULATORS.contains(&name).then(|| program.to_string())
    })
}

fn rows_page(rows: &[[&str; 4]]) -> String {
    let body: String = rows
        .iter()
        .map(|r| {
            let cells: String = r.iter().map(|c| format!("<td>{c}</td>")).collect();
            format!("<tr>{cells}</tr>")
        })
        .collect();
    format!(
        "<html><h2>Requested cases</h2><table><tr><th>Test</th><th>Seed</th><th>Checks</th><th>Status</th></tr>{body}</table><table><tr><td>other</td><td>1</td><td>2</td></tr></table></html>"
    )
}

#[test]
fn case_rows_controls() {
    let good = [
        ["capacity", "7", "11"],
        ["capacity", "19", "11"],
        ["reset", "none", "4"],
    ];
    let want: Vec<Vec<String>> = good
        .iter()
        .map(|r| r.iter().map(|c| c.to_string()).collect())
        .collect();
    let rows: Vec<[&str; 4]> = good.iter().map(|&[t, s, c]| [t, s, c, "failed"]).collect();
    assert_eq!(case_rows(&rows_page(&rows)), want, "row checker");
    let tagged = case_rows(&rows_page(&[[
        "<a href='#reset'>reset</a>",
        " none ",
        "<b>4</b>",
        "failed",
    ]]));
    assert_eq!(tagged, want[2..].to_vec(), "row checker kept markup");
    let numeric = case_rows(&rows_page(&[["reset", "0", "4", "failed"]]));
    assert_ne!(
        numeric,
        want[2..].to_vec(),
        "row checker accepted a numeric seed"
    );
    assert!(
        std::panic::catch_unwind(|| case_rows("<h1>no cases</h1>")).is_err(),
        "row checker accepted a page without the requested cases table"
    );
}

#[test]
fn plan_guard_controls() {
    let allowed = [
        vec!["fusesoc", "--cores-root", ".", "run", "demo:dv:capacity"],
        vec!["/usr/bin/fusesoc", "--version"],
        vec!["/usr/bin/git", "rev-parse", "HEAD"],
        vec!["git", "--version"],
    ];
    assert_eq!(
        launched_simulator(&allowed),
        None,
        "guard rejected fusesoc or git"
    );
    let empty: [Vec<&str>; 0] = [];
    assert_eq!(
        launched_simulator(&empty),
        None,
        "guard rejected no launches"
    );
    for name in ["xrun", "vcs", "simv"] {
        let children = [vec!["fusesoc", "run"], vec![name, "-version"]];
        assert_eq!(
            launched_simulator(&children),
            Some(name.to_string()),
            "guard accepted {name} version probe"
        );
    }
    let probes: [&[&str]; 5] = [&[], &["--version"], &["-version"], &["-ID"], &["-V"]];
    for name in SIMULATORS {
        for probe in probes {
            for program in [
                name.to_string(),
                format!("/opt/tools/bin/{name}"),
                format!("./{name}"),
            ] {
                let mut argv = vec![program.clone()];
                argv.extend(probe.iter().map(|a| a.to_string()));
                let children = vec![
                    vec!["fusesoc".to_string(), "run".to_string()],
                    argv,
                    vec!["git".to_string(), "status".to_string()],
                ];
                assert_eq!(
                    launched_simulator(&children),
                    Some(program.clone()),
                    "guard accepted {program} {probe:?}"
                );
            }
        }
    }
}

fn vetoes(c: &Ctx, verb: &[&str]) {
    let v = verb[0];
    for (name, config, flow, opts) in [
        ("reset-seed", &c.mixed, RT, RESET_SEED),
        ("alone-seed", &c.alone, RT, SEED),
        ("implicit-reset-seed", &c.mixed, IMPLICIT, RESET_SEED),
        ("filtered-alone-seed", &c.alone, IMPLICIT, FILTERED_SEED),
    ] {
        c.seed_veto(&format!("{name}-{v}"), config, verb, flow, opts);
    }
    let label = format!("base-unknown-{v}");
    let err = refusal(
        &label,
        &c.refuse(&label, &c.base, verb, RT, &["--test", "nosuch"]),
        &[r"\bcapacity\b"],
    );
    assert!(unknown_cause(&err), "{label}: wrong unknown cause: {err}");
    c.args_veto(
        &format!("args-mixed-{v}"),
        &with_args(&c.mixed, &c.sim, json!(["+fifo_trace"])),
        verb,
    );
    c.args_veto(
        &format!("args-alone-{v}"),
        &with_args(&c.alone, &c.sim, json!(["+fifo_trace"])),
        verb,
    );
    if verb == PLAN {
        let config = c.mixed.replace(r#"seeds: "none""#, "seeds: null");
        refusal(
            "unselected-invalid",
            &c.refuse(
                "unselected-invalid",
                &config,
                verb,
                RT,
                &["--test", "capacity"],
            ),
            &["seed"],
        );
    }
}

fn free_args(c: &Ctx) {
    let table: [&[&str]; 10] = [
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
    for (i, args) in table.iter().enumerate() {
        c.args_veto(
            &format!("args-{i}"),
            &with_args(&c.mixed, &c.sim, json!(args)),
            PLAN,
        );
    }
}

fn positional(c: &Ctx, verb: &[&str]) {
    let flag = match c.sim.as_str() {
        "verilator" => "+verilator+seed+",
        "vcs" => "+ntb_random_seed=",
        "xcelium" => "-svseed",
        other => panic!("unknown simulator {other}"),
    };
    let native = if c.sim == "xcelium" {
        json!([flag, "7"])
    } else {
        json!([format!("{flag}7")])
    };
    let prefix = if c.sim == "verilator" {
        json!([null, {}, {}])
    } else {
        json!([{}])
    };
    let outer = |last: Value| {
        let mut seq = prefix.clone();
        seq.as_array_mut().unwrap().push(last);
        seq
    };
    for (kind, opts) in [("", native), ("file-", json!(["-f", "seeds.f"]))] {
        let shapes = [
            ("inner", json!({ "run": [opts] })),
            ("outer", outer(json!([opts]))),
            ("outer-named", outer(json!({ "args": opts }))),
        ];
        for (shape, tools) in shapes {
            for (scope, config) in [("", &c.mixed), ("alone-", &c.alone)] {
                let label = format!("args-positional-{kind}{scope}{shape}-{}", verb[0]);
                c.args_veto(&label, &with_tools(config, &c.sim, &tools), verb);
            }
        }
    }
}

#[test]
fn numeric_controls_plan_as_declared() {
    numeric(&Ctx::new(false));
}

fn numeric(c: &Ctx) {
    write(c.p.cfg(), &c.base);
    c.p.call("base-validate", &["validate"], 0);
    c.planned("base-default", &c.base, RT, &[], NUMERIC);
    c.planned("base-seed", &c.base, RT, SEED, &[("capacity", Some(42))]);
    c.planned(
        "base-args",
        &with_args(&c.base, &c.sim, json!(["+fifo_trace"])),
        RT,
        &[],
        NUMERIC,
    );
}

#[test]
fn seedless_selection_plans_one_unseeded_case() {
    selection(&Ctx::new(false));
}

fn selection(c: &Ctx) {
    write(c.p.cfg(), &c.mixed);
    c.p.call("validate", &["validate"], 0);
    let reset: &[Case] = &[("reset", None)];
    type Row<'a> = (&'a str, &'a str, &'a [&'a str], &'a [&'a str], &'a [Case]);
    let table: [Row<'_>; 12] = [
        ("default", &c.mixed, RT, &[], DEFAULT),
        ("test-reset", &c.mixed, RT, &["--test", "reset"], reset),
        (
            "test-capacity",
            &c.mixed,
            RT,
            &["--test", "capacity"],
            NUMERIC,
        ),
        ("seed", &c.mixed, RT, SEED, SEEDED),
        (
            "seed-existing",
            &c.mixed,
            RT,
            &["--seed", "7"],
            &[("capacity", Some(7)), ("reset", None)],
        ),
        (
            "seed-min",
            &c.mixed,
            RT,
            &["--seed", "1"],
            &[("capacity", Some(1)), ("reset", None)],
        ),
        (
            "seed-max",
            &c.mixed,
            RT,
            &["--seed", "2147483647"],
            &[("capacity", Some(2147483647)), ("reset", None)],
        ),
        (
            "test-seed",
            &c.mixed,
            RT,
            &["--test", "capacity", "--seed", "42"],
            &[("capacity", Some(42))],
        ),
        ("implicit-seed", &c.mixed, IMPLICIT, SEED, SEEDED),
        ("filtered-seed", &c.mixed, IMPLICIT, FILTERED_SEED, SEEDED),
        ("alone", &c.alone, RT, &[], reset),
        ("alone-test", &c.alone, RT, &["--test", "reset"], reset),
    ];
    for (label, config, flow, opts, want) in table {
        c.planned(label, config, flow, opts, want);
    }
}

#[test]
fn seed_override_unknown_test_and_run_args_vetoes_are_specific() {
    vetoes(&Ctx::new(false), PLAN);
}

#[test]
fn free_form_run_args_are_refused_on_seedless_paths() {
    free_args(&Ctx::new(false));
}

#[test]
fn positional_run_options_are_refused_on_seedless_paths() {
    positional(&Ctx::new(false), PLAN);
}

#[test]
fn json_and_toml_declarations_plan_like_hjson() {
    formats(&Ctx::new(false));
}

fn formats(c: &Ctx) {
    let sim = c.sim.as_str();
    let doc = json!({
        "schema": "dv/rtlsim/0", "tool": { "simulator": sim },
        "dut": { "core": "demo:dv:capacity", "top": "tb" }, "timeout": "60s",
        "tests": [{ "name": "capacity", "seeds": [7, 19], "checks": 11 },
                  { "name": "reset", "seeds": "none", "checks": 4 }],
    });
    let toml = format!(
        "schema = \"dv/rtlsim/0\"\ntimeout = \"60s\"\ntool = {{ simulator = \"{sim}\" }}\n\
         dut = {{ core = \"demo:dv:capacity\", top = \"tb\" }}\n\n[[tests]]\nname = \"capacity\"\n\
         seeds = [7, 19]\nchecks = 11\n\n[[tests]]\nname = \"reset\"\nseeds = \"none\"\nchecks = 4\n"
    );
    let listing = c.p.dir.join("project.hjson");
    let listed = read(&listing);
    for (name, body, plain, others) in [
        (
            "hw/rtlsim.json",
            serde_json::to_string_pretty(&doc).unwrap(),
            r#""seeds": "none""#,
            &[
                r#""seeds": "none", "seeds": [3]"#,
                r#""seeds": [3], "seeds": "none""#,
                r#""seeds": null"#,
                r#""seeds": "None""#,
            ][..],
        ),
        (
            "hw/rtlsim.toml",
            toml,
            r#"seeds = "none""#,
            &[
                "seeds = \"none\"\nseeds = [3]",
                r#"seeds = "None""#,
                "seeds = []",
            ][..],
        ),
    ] {
        assert_eq!(body.matches(plain).count(), 1, "{name}");
        let kind = name.rsplit_once('.').unwrap().1;
        write(&listing, &listed.replace("hw/rtlsim.hjson", name));
        write(c.p.dir.join(name), &body);
        c.planned(&format!("format-{kind}"), &c.mixed, RT, &[], DEFAULT);
        c.planned(&format!("format-seed-{kind}"), &c.mixed, RT, SEED, SEEDED);
        if c.traced {
            for (i, bad) in others.iter().enumerate() {
                c.invalid(
                    &format!("format-bad-{kind}-{i}"),
                    name,
                    &body.replace(plain, bad),
                );
            }
        }
    }
    write(&listing, &listed);
}

#[test]
#[ignore = "needs strace"]
#[cfg(target_os = "linux")]
fn validate_rejects_malformed_seed_declarations_without_tools() {
    let c = Ctx::new(true);
    for (label, value) in [
        ("null", "null"),
        ("empty", "[]"),
        ("listed-none", r#"["none"]"#),
        ("mixed-list", r#"[3, "none"]"#),
        ("bool", "true"),
        ("string-number", r#""3""#),
        ("scalar", "3"),
        ("fraction", "[3.5]"),
        ("zero", "[0]"),
        ("above", "[2147483648]"),
        ("repeat", "[3, 3]"),
        ("title", r#""None""#),
        ("upper", r#""NONE""#),
        ("padded", r#"" none""#),
        ("random", r#""random""#),
        ("dup", r#""none", seeds: [3]"#),
        ("dup-first", r#"[3], seeds: "none""#),
        ("dup-same", r#""none", seeds: "none""#),
    ] {
        let body = c
            .mixed
            .replace(r#"seeds: "none""#, &format!("seeds: {value}"));
        c.invalid(&format!("hjson-{label}"), "hw/rtlsim.hjson", &body);
    }
    let missing = c.mixed.replace(r#" seeds: "none","#, "");
    c.invalid("hjson-missing", "hw/rtlsim.hjson", &missing);
}

fn cause(label: &str) -> &'static str {
    const UNTAGGED: &str = "seeds must be the string none or a list of seeds";
    match label.strip_prefix("hjson-").unwrap_or(label) {
        "null" | "listed-none" | "mixed-list" | "bool" | "string-number" | "scalar" => UNTAGGED,
        "fraction" | "title" | "upper" | "padded" | "random" => UNTAGGED,
        "format-bad-json-2" | "format-bad-json-3" | "format-bad-toml-1" => UNTAGGED,
        "empty" | "format-bad-toml-2" => "reset needs checks and seeds",
        "zero" => "seed 0 outside 1..=2147483647",
        "above" => "seed 2147483648 outside 1..=2147483647",
        "repeat" => "duplicate seed 3 for reset",
        "dup" | "dup-first" | "dup-same" => "duplicate field `seeds`",
        "format-bad-json-0" | "format-bad-json-1" => "duplicate field `seeds`",
        "format-bad-toml-0" => "duplicate key",
        "missing" => "missing field `seeds`",
        _ => panic!("no expected cause for {label}"),
    }
}

fn diagnosed(out: &str, cause: &str) -> bool {
    let header = |l: &str| l.trim_start().to_lowercase().starts_with("error:");
    out.lines().filter(|l| header(l)).count() == 1 && out.contains(cause)
}

#[test]
fn diagnosed_requires_one_header_and_expected_cause() {
    let dup = cause("hjson-dup");
    let good = format!("Error: invalid hw/rtlsim.hjson\n\nCaused by:\n    {dup} at line 4");
    assert!(diagnosed(&good, dup), "{good}");
    for bad in [
        format!("Error: invalid hw/rtlsim.hjson\nerror: {dup}"),
        format!("invalid hw/rtlsim.hjson\n    {dup}"),
        format!("Error: invalid\n    {}", cause("hjson-title")),
        String::new(),
    ] {
        assert!(!diagnosed(&bad, dup), "{bad}");
    }
}

#[test]
fn report_lists_seedless_case_and_refuses_stale_layouts() {
    reports(&Ctx::new(false));
}

fn reports(c: &Ctx) {
    let sim = c.sim.as_str();
    write(c.p.cfg(), &c.mixed);
    let job = c.p.job(sim);
    let page = job.join("report.html");
    let report = |label: &str, data: &Value, code: i32| {
        write(job.join("result.json"), &data.to_string());
        if page.exists() {
            std::fs::remove_file(&page).unwrap();
        }
        if c.traced {
            let (out, children) = c.p.traced(label, &["report", "rtlsim"], code);
            no_tools(&children);
            out
        } else {
            c.p.call(label, &["report", "rtlsim"], code)
        }
    };
    let row = json!({
        "schema": "dv/rtlsim-result/0", "seed_policy": "per_case", "job": format!("rtlsim/fifo@{sim}"),
        "dut": "fifo", "tool": { "simulator": sim }, "versions": {}, "produced_by": "doris", "tags": [],
        "timestamp": "2026-12-23T00:00:00Z", "outcome": "failed", "steps": [],
        "tests": [{ "name": "capacity", "checks": 11, "seed": 7 }, { "name": "capacity", "checks": 11, "seed": 19 },
                  { "name": "reset", "checks": 4, "seed": "none" }],
    });
    let out = report("report-log-only", &row, 0);
    assert!(page.is_file(), "log-only report: {out}");
    let want = [
        ["capacity", "7", "11"],
        ["capacity", "19", "11"],
        ["reset", "none", "4"],
    ];
    assert_eq!(
        case_rows(&read(&page)),
        want.map(|r| r.map(String::from).to_vec()),
        "report: {out}"
    );
    let stale: [Stale; 8] = [
        ("job-flag", "native_seed", |m| {
            m.as_object_mut().unwrap().remove("seed_policy");
            m["native_seed"] = json!(true);
        }),
        ("hybrid", "native_seed", |m| m["native_seed"] = json!(true)),
        ("no-policy", "seed_policy", |m| {
            m.as_object_mut().unwrap().remove("seed_policy");
        }),
        ("job-policy", "seed_policy", |m| {
            m["seed_policy"] = json!("job")
        }),
        ("old-schema", "schema", |m| {
            m["schema"] = json!("dv/rtlsim-result/1")
        }),
        ("case-flag", "native_seed", |m| {
            m["tests"][2]["native_seed"] = json!(false)
        }),
        ("seed-null", "seed must be", |m| {
            m["tests"][2]["seed"] = Value::Null
        }),
        ("seed-word", "seed must be", |m| {
            m["tests"][2]["seed"] = json!("None")
        }),
    ];
    for (name, cause, change) in stale {
        let mut data = row.clone();
        change(&mut data);
        let label = format!("report-{name}");
        let out = report(&label, &data, 2);
        assert!(
            !page.exists() && out.to_lowercase().contains(cause),
            "{label}: {cause} not proven: {out}"
        );
        assert!(
            !UNRELATED_RE.is_match(&out),
            "{label}: unrelated failure: {out}"
        );
    }
}

#[test]
#[ignore = "requires strace on Linux"]
fn refusals_launch_no_tool_under_strace() {
    let c = Ctx::new(true);
    numeric(&c);
    selection(&c);
    vetoes(&c, PLAN);
    vetoes(&c, RUN);
    free_args(&c);
    positional(&c, PLAN);
    positional(&c, RUN);
    formats(&Ctx::new(true));
    reports(&Ctx::new(true));
}
