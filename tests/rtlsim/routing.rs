// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Shared CLI routing and preflight checks for rtlsim and TestRIG selections.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};

use crate::{Project, launch, write};

const FIFO: &str = "rtlsim/fifo@verilator";
const OTHER: &str = "rtlsim/other@vcs";
const TESTRIG: &str = "testrig/fifo@xcelium";
const JOB: &str = r"[\w.-]+/[\w.-]+@[\w.-]+";
const RES7: [&str; 2] = ["memory=128.0M", "threads=3"];
const ONLY: [&str; 3] = ["--tests", "--replay", "--seed"];
const NEGATIVE: [(&str, &[&str]); 2] = [
    ("rtl-seed-neg", &["--seed", "-1"]),
    ("rtl-seed-neg-eq", &["--seed=-1"]),
];

type Jobs = BTreeMap<String, Vec<String>>;
type Steps = BTreeMap<String, (String, Vec<String>)>;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

fn put(p: &Project, rel: &str, value: Value) {
    write(
        p.dir.join(rel),
        &(serde_json::to_string_pretty(&value).unwrap() + "\n"),
    );
}

fn workspace(step: &str) -> Project {
    let p = Project::new();
    for sub in ["secondary", "hw/engine", "hw/model", "hw/regressions"] {
        std::fs::create_dir_all(p.dir.join(sub)).unwrap();
    }
    let dut = json!({"core": "demo:dv:capacity", "top": "tb"});
    let mut resources = serde_json::Map::new();
    resources.insert(step.to_string(), json!({"threads": 3, "memory": "128M"}));
    put(
        &p,
        "hw/rtlsim.hjson",
        json!({
        "schema": "dv/rtlsim/0", "tool": {"simulator": "verilator"}, "dut": dut.clone(),
        "timeout": "5s", "resources": Value::Object(resources),
        "tests": [{"name": "capacity", "seeds": [7, 19], "checks": 11}]}),
    );
    put(
        &p,
        "hw/testrig.hjson",
        json!({
        "schema": "dv/testrig/1", "arch": "rv64icxcheri",
        "tool": {"dut": "xcelium", "reference": "sail"},
        "tests": {"count": 100, "seed": 17}, "replay": "regressions",
        "engine": {"source": "engine"}, "reference": {"source": "model"},
        "dut": {"core": "demo:dv:capacity", "top": "tb", "uvm": true, "test": "fixture"}}),
    );
    put(
        &p,
        "secondary/design.hjson",
        json!({"schema": "dv/design/1", "name": "other"}),
    );
    put(
        &p,
        "secondary/rtlsim.hjson",
        json!({
        "schema": "dv/rtlsim/0", "tool": {"simulator": "vcs"}, "dut": dut,
        "tests": [{"name": "short", "checks": 11, "seeds": [2]}]}),
    );
    put(
        &p,
        "project.hjson",
        json!({
        "schema": "dv/project/1", "cores_root": ["hw"],
        "configs": ["hw/design.hjson", "hw/rtlsim.hjson", "hw/testrig.hjson",
                    "secondary/design.hjson", "secondary/rtlsim.hjson"]}),
    );
    p
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whole-token search; `whole` also treats a dot followed by a word character as continuing it.
fn token(text: &str, tok: &str, whole: bool) -> bool {
    let edge = |c: Option<char>| c.is_none_or(|c| !is_word(c) && c != '-');
    text.char_indices()
        .map(|(i, _)| i)
        .filter(|&i| text[i..].starts_with(tok))
        .any(|i| {
            let mut rest = text[i + tok.len()..].chars();
            let next = rest.next();
            let dotted = whole && next == Some('.') && rest.next().is_some_and(is_word);
            edge(text[..i].chars().next_back()) && edge(next) && !dotted
        })
}

/// Exactly one error line, naming every needle as a whole token (backticks ignored).
fn cause(text: &str, needles: &[&str], whole: bool) -> bool {
    let error = re(r"^error\b");
    let errs: Vec<String> = text
        .lines()
        .filter(|l| error.is_match(l))
        .map(|l| l.replace('`', ""))
        .collect();
    errs.len() == 1 && needles.iter().all(|n| token(&errs[0], n, whole))
}

fn unknown_reason(text: &str) -> bool {
    cause(
        text,
        &["--test capacity", "design other", "no rtlsim test", "short"],
        true,
    )
}

fn blocks(text: &str) -> Jobs {
    let head = re(&format!("^{JOB}"));
    let (mut jobs, mut cur) = (Jobs::new(), None::<String>);
    for line in text.lines() {
        let found = head
            .find(line)
            .filter(|m| matches!(line[m.end()..].chars().next(), None | Some(' ' | ':')));
        if let Some(m) = found {
            let id = m.as_str().to_string();
            assert!(!jobs.contains_key(&id), "duplicate job header {id}");
            jobs.insert(id.clone(), Vec::new());
            cur = Some(id);
        } else if let Some(id) = cur
            .as_ref()
            .filter(|_| line.starts_with(char::is_whitespace))
        {
            jobs.get_mut(id).unwrap().push(line.to_string());
        } else if !line.trim().is_empty() {
            cur = None;
        }
    }
    jobs
}

fn runs(lines: &[String]) -> Vec<(String, String)> {
    let run = re(r"^  (run-\S+) \((.*)\)$");
    lines
        .iter()
        .filter_map(|l| run.captures(l))
        .map(|c| (c[1].to_string(), c[2].to_string()))
        .collect()
}

/// Each run step with its attributes and the commands indented under that step only.
fn owned(lines: &[String]) -> Option<Steps> {
    let run = re(r"^  (run-\S+) \((.*)\)$");
    let (mut found, mut cur) = (Steps::new(), None::<String>);
    for line in lines {
        if line.starts_with("  ") && line.chars().nth(2).is_some_and(|c| c != ' ') {
            cur = None;
            if let Some(c) = run.captures(line) {
                if found
                    .insert(c[1].to_string(), (c[2].to_string(), Vec::new()))
                    .is_some()
                {
                    return None;
                }
                cur = Some(c[1].to_string());
            }
        } else if let (Some(step), Some(cmd)) = (&cur, line.strip_prefix("    command: ")) {
            found.get_mut(step).unwrap().1.push(cmd.to_string());
        }
    }
    Some(found)
}

/// Why a run step's own command is wrong, or empty if it runs exactly its test and seed.
fn bound(job: &str, step: &str, cmds: &[String]) -> String {
    let Some(c) = re(r"^run-(.+)-(\d+)$").captures(step) else {
        return format!("{step} is not run-TEST-SEED");
    };
    if cmds.len() != 1 {
        return format!("{step} owns {} commands, want 1", cmds.len());
    }
    let native = match job.rsplit_once('@').map(|(_, sim)| sim) {
        Some("verilator") => "+verilator+seed+",
        Some("vcs") => "+ntb_random_seed=",
        _ => panic!("no native seed flag for {job}"),
    };
    let checks = [
        (r"^\+doris_\w*test", format!("+doris_test={}", &c[1])),
        (r"^\+doris_\w*seed", format!("+doris_seed={}", &c[2])),
        (
            r"^\+(verilator\+seed|ntb_random_seed)",
            format!("{native}{}", &c[2]),
        ),
    ];
    for (pattern, want) in checks {
        let pattern = re(pattern);
        let got: Vec<&str> = cmds[0]
            .split_whitespace()
            .filter(|t| pattern.is_match(t))
            .collect();
        if got != [want.as_str()] {
            return format!("{step} command has {got:?}, want exactly [{want}]");
        }
    }
    String::new()
}

fn bind(name: &str, job: &str, lines: &[String], want: &[&str]) -> Steps {
    let found = owned(lines).unwrap_or_else(|| panic!("{name}: {job} repeats a run step header"));
    let mut want = want.to_vec();
    want.sort();
    assert_eq!(
        found.keys().collect::<Vec<_>>(),
        want,
        "{name}: {job} run steps"
    );
    for (step, (_, cmds)) in &found {
        let problem = bound(job, step, cmds);
        assert!(problem.is_empty(), "{name}: {job}: {problem}");
    }
    found
}

fn commands(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|l| l.trim().strip_prefix("command: "))
        .map(str::to_string)
        .collect()
}

fn after(cmds: &[String], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    for cmd in cmds {
        let tokens: Vec<&str> = cmd.split_whitespace().collect();
        values.extend(
            tokens
                .windows(2)
                .filter(|w| w[0] == flag)
                .map(|w| w[1].to_string()),
        );
    }
    values
}

// The plan quotes the absolute path before replacing the project prefix
// with <root>/. The remaining components keep their native separator.
fn replay_dir(cmds: &[String], windows: bool) -> bool {
    let mut values = Vec::new();
    for cmd in cmds {
        let tokens: Vec<&str> = cmd.split_whitespace().collect();
        for (i, t) in tokens.iter().enumerate() {
            if *t == "-d" {
                values.push(tokens.get(i + 1).copied());
            }
        }
    }
    let path = if windows {
        r"<root>/hw\regressions"
    } else {
        "<root>/hw/regressions"
    };
    let quoted = format!("'{path}'");
    match values.as_slice() {
        [Some(v)] => *v == quoted || (!windows && *v == path),
        _ => false,
    }
}

fn seeds(cmds: &[String]) -> Vec<String> {
    let (any, plain) = (re(r"^\+doris_\w*seed"), re(r"^\+doris_seed=\d+$"));
    let mut found: Vec<String> = cmds
        .iter()
        .flat_map(|c| c.split_whitespace())
        .filter(|t| any.is_match(t))
        .map(|t| if plain.is_match(t) { &t[12..] } else { t }.to_string())
        .collect();
    found.sort();
    found
}

fn resources(attrs: &str) -> Vec<String> {
    let pattern = re(r"\b(memory|threads)=([^\s,;)]+)");
    let found = pattern.captures_iter(attrs);
    let mut found: Vec<String> = found.map(|c| format!("{}={}", &c[1], &c[2])).collect();
    found.sort();
    found
}

fn engine(name: &str, jobs: &Jobs) -> Vec<String> {
    let cmds: Vec<String> = commands(&jobs[TESTRIG])
        .into_iter()
        .filter(|c| c.contains("QCVEngine"))
        .collect();
    assert!(
        !cmds.is_empty(),
        "{name}: no QCVEngine command under {TESTRIG}"
    );
    cmds
}

fn plan(p: &Project, name: &str, args: &[&str], want: &[&str]) -> Jobs {
    let jobs = blocks(&p.call(name, args, 0));
    let mut want = want.to_vec();
    want.sort();
    assert_eq!(jobs.keys().collect::<Vec<_>>(), want, "{name}: jobs");
    for (job, lines) in &jobs {
        let cmds = commands(lines);
        assert!(!cmds.is_empty(), "{name}: {job} has no command lines");
        for c in &cmds {
            assert!(
                !c.contains("QCVEngine") || job.starts_with("testrig/"),
                "{name}: {job} owns {c}"
            );
            assert!(
                !c.contains("+doris_") || job.starts_with("rtlsim/"),
                "{name}: {job} owns {c}"
            );
        }
    }
    jobs
}

fn rtl42(p: &Project, name: &str, args: &[&str], want: &[&str]) {
    let jobs = plan(p, name, args, want);
    let test_tok = re(r"^\+doris_\w*test");
    for &job in want {
        let test = if job == OTHER { "short" } else { "capacity" };
        let cmds = commands(&jobs[job]);
        assert_eq!(seeds(&cmds), ["42"], "{name}: {job} seeds");
        let toks: BTreeSet<&str> = cmds
            .iter()
            .flat_map(|c| c.split_whitespace())
            .filter(|t| test_tok.is_match(t))
            .collect();
        let want_tok = format!("+doris_test={test}");
        assert_eq!(
            toks,
            BTreeSet::from([want_tok.as_str()]),
            "{name}: {job} test tokens"
        );
        let step = format!("run-{test}-42");
        let mut steps: Vec<String> = runs(&jobs[job]).into_iter().map(|(s, _)| s).collect();
        steps.sort();
        assert_eq!(steps, [step.as_str()], "{name}: {job} runs");
        bind(name, job, &jobs[job], &[&step]);
    }
    let run42 = runs(&jobs[FIFO])
        .into_iter()
        .rev()
        .find(|(s, _)| s == "run-capacity-42");
    let run42 = run42.map(|(_, attrs)| attrs).unwrap_or_default();
    let hold = re(r"holds ([^;)]*)")
        .captures(&run42)
        .map(|c| c[1].to_string());
    assert_eq!(
        hold.as_deref(),
        Some("threads=1"),
        "{name}: run-capacity-42 must hold only threads=1: {run42}"
    );
}

fn clean(name: &str, text: &str, needles: &[&str]) {
    assert!(
        !text.contains("panicked"),
        "{name}: expected clean rejection"
    );
    for n in needles {
        assert!(token(text, n, false), "{name}: reason does not mention {n}");
    }
}

fn rejected(p: &Project, name: &str, args: &[&str], needles: &[&str]) -> String {
    let text = p.call(name, args, 2);
    clean(name, &text, needles);
    text
}

fn negative_seed_reason(name: &str, text: &str) {
    clean(name, text, &["--seed", "-1", "2147483647"]);
    let line = ["invalid value '-1'", "--seed", "1 through 2147483647"];
    assert!(
        cause(text, &line, false),
        "{name}: want one error line: invalid --seed -1, range 1 through 2147483647"
    );
    assert!(
        !text.to_lowercase().contains("random"),
        "{name}: reason advertises random for rtlsim"
    );
    assert!(
        !text.contains("4294967295"),
        "{name}: reason advertises 4294967295"
    );
    assert!(
        !text.contains("-- -1"),
        "{name}: reason tells caller to use -- -1"
    );
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    files(dir)
        .into_iter()
        .map(|f| {
            (
                f.strip_prefix(dir).unwrap().to_path_buf(),
                std::fs::read(&f).unwrap(),
            )
        })
        .collect()
}

#[test]
fn unknown_test_predicate_accepts_only_the_specific_cause() {
    let good = "error: --test capacity: design `other` has no rtlsim test of that name; its tests are short";
    let cases = [
        (good.to_string(), true),
        (
            "error: unable to read capacity file for other".to_string(),
            false,
        ),
        (
            "error: --test capacity: unable to read design `other` rtlsim test file".to_string(),
            false,
        ),
        (
            "error: --test capacity: design `other` has no rtlsim test of that name".to_string(),
            false,
        ),
        (good.replace("`other`", "`other.v`"), false),
        (good.replace("`other`", "`other-2`"), false),
        (good.replace("short", "short.z"), false),
        (good.replace("capacity", "capacity.v"), false),
        (
            format!("{good}\nerror: unable to read capacity file for other"),
            false,
        ),
    ];
    for (sample, want) in cases {
        assert_eq!(unknown_reason(&sample), want, "misjudged {sample:?}");
    }
}

#[test]
fn run_step_binding_predicate_requires_one_owned_exact_command() {
    let head = "  run-capacity-42 (after build; holds threads=1)";
    let cmd = "    command: sim +verilator+seed+42 +doris_test=capacity +doris_seed=42";
    let pair = [
        head.replace("42", "7"),
        cmd.replace("42", "7"),
        head.replace("42", "19"),
        cmd.replace("42", "19"),
    ];
    let rich = "  run-capacity-7 (after build; holds memory=128.0M, threads=3)";
    let thin = "  run-capacity-7 (after build; holds threads=1)";
    let lines = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let edit = |from: &str, to: &str| vec![head.to_string(), cmd.replace(from, to)];
    let cases = [
        (lines(&[head, cmd]), true),
        (pair.to_vec(), true),
        (lines(&[&pair[0], &pair[3], &pair[2], &pair[1]]), false),
        (lines(&[head]), false),
        (lines(&[head, cmd, cmd]), false),
        (lines(&[head, cmd, head, cmd]), false),
        (lines(&[head, "  build (after nothing)", cmd]), false),
        (edit(" +verilator+seed+42", ""), false),
        (edit("+verilator+seed+42", "+verilator+seed+7"), false),
        (edit("+verilator+seed+42", "+ntb_random_seed=42"), false),
        (edit(" +doris_seed=42", ""), false),
        (edit("+doris_seed=42", "+doris_seed=7"), false),
        (edit("capacity", "short"), false),
        (lines(&[head, &format!("{cmd} +doris_test=short")]), false),
        (lines(&[rich, &pair[1]]), true),
        (lines(&[rich, thin, &pair[1]]), false),
        (lines(&[thin, rich, &pair[1]]), false),
    ];
    for (sample, want) in cases {
        let bindable = owned(&sample).is_some_and(|f| {
            !f.is_empty() && f.iter().all(|(s, (_, c))| bound(FIFO, s, c).is_empty())
        });
        assert_eq!(bindable, want, "misjudged {sample:?}");
    }
}

#[test]
fn plan_ids_without_selectors_lists_every_configured_job() {
    let p = workspace("run-capacity-7");
    let text = p.call("ids", &["plan", "--ids"], 0);
    let id = re(&format!("^{JOB}$"));
    let mut ids: Vec<&str> = text.lines().filter(|l| id.is_match(l)).collect();
    ids.sort();
    assert_eq!(ids, [FIFO, OTHER, TESTRIG]);
}

#[test]
fn replay_dir_accepts_exactly_one_native_regressions_dir() {
    let cmd = |tail: &str| vec![format!("QCVEngine -n 1 --seed 7 {tail}")];
    let two = |tail: &str| [cmd(tail), cmd(tail)].concat();
    for (c, unix, windows) in [
        (cmd("-d '<root>/hw/regressions'"), true, false),
        (cmd("-d <root>/hw/regressions"), true, false),
        (cmd(r"-d '<root>/hw\regressions'"), false, true),
        (cmd("-d '<root>/hw/other'"), false, false),
        (cmd("-d '<root>/hw/../hw/regressions'"), false, false),
        (cmd(r"-d '<root>/hw\regressionsx'"), false, false),
        (cmd(r"-d '<root>/hw\regressions"), false, false),
        (cmd(r"-d <root>/hw\regressions"), false, false),
        (cmd(""), false, false),
        (
            cmd("-d '<root>/hw/regressions' -d '<root>/hw/regressions'"),
            false,
            false,
        ),
        (cmd(r"-d '<root>/hw\regressions' -d"), false, false),
        (two(r"-d '<root>/hw\regressions'"), false, false),
    ] {
        assert_eq!(replay_dir(&c, false), unix, "unix {c:?}");
        assert_eq!(replay_dir(&c, true), windows, "windows {c:?}");
    }
}

#[test]
fn testrig_options_reach_only_the_engine_command() {
    let p = workspace("run-capacity-7");
    let args = [
        "plan", "-v", "testrig", "fifo", "--tests", "10", "--seed", "42",
    ];
    let cmds = engine("testrig", &plan(&p, "testrig", &args, &[TESTRIG]));
    assert_eq!(
        (after(&cmds, "-n"), after(&cmds, "--seed")),
        (vec!["10".into()], vec!["42".into()])
    );
    for seed in ["0", "42", "4294967295"] {
        let name = format!("testrig-seed-{seed}");
        let jobs = plan(
            &p,
            &name,
            &["plan", "-v", "testrig", "fifo", "--seed", seed],
            &[TESTRIG],
        );
        assert_eq!(after(&engine(&name, &jobs), "--seed"), [seed], "{name}");
    }
    let jobs = plan(
        &p,
        "random",
        &["plan", "-v", "testrig", "fifo", "--seed", "random"],
        &[TESTRIG],
    );
    let vals = after(&engine("random", &jobs), "--seed");
    let u32_like = |v: &str| {
        re(r"^(0|[1-9][0-9]*)$").is_match(v) && v.parse::<u128>().is_ok_and(|n| n < 1 << 32)
    };
    assert!(
        vals.len() == 1 && u32_like(&vals[0]),
        "--seed random must give exactly one u32 --seed, got {vals:?}"
    );
    let jobs = plan(
        &p,
        "replay",
        &["plan", "-v", "testrig", "fifo", "--replay"],
        &[TESTRIG],
    );
    let replay_cmds = engine("replay", &jobs);
    assert!(
        replay_dir(&replay_cmds, cfg!(windows)),
        "--replay must give exactly one native regressions -d, got {replay_cmds:?}"
    );
    let args = ["plan", "testrig", "fifo", "--replay", "--tests", "10"];
    rejected(&p, "conflict", &args, &["--replay", "--tests"]);
}

#[test]
fn mixed_selection_routes_seed_to_testrig_and_keeps_rtl_resources() {
    let p = workspace("run-capacity-7");
    let jobs = plan(
        &p,
        "mixed-seed",
        &["plan", "-v", "fifo", "--seed", "42"],
        &[TESTRIG, FIFO],
    );
    assert_eq!(
        after(&engine("mixed-seed", &jobs), "--seed"),
        ["42"],
        "TestRIG lacks --seed 42"
    );
    let rtl = &jobs[FIFO];
    let steps = runs(rtl);
    let mut names: Vec<&str> = steps.iter().map(|(s, _)| s.as_str()).collect();
    names.sort();
    assert_eq!(names, ["run-capacity-19", "run-capacity-7"]);
    assert_eq!(seeds(&commands(rtl)), ["19", "7"]);
    let attrs = steps
        .iter()
        .rev()
        .find(|(s, _)| s == "run-capacity-7")
        .map(|(_, a)| a.as_str())
        .unwrap();
    assert_eq!(resources(attrs), RES7, "run-capacity-7 resources");
    bind(
        "mixed-seed",
        FIFO,
        rtl,
        &["run-capacity-7", "run-capacity-19"],
    );

    let args = ["plan", "-v", FIFO, "--test", "capacity", "--seed", "7"];
    let found = bind(
        "seed7",
        FIFO,
        &plan(&p, "seed7", &args, &[FIFO])[FIFO],
        &["run-capacity-7"],
    );
    assert_eq!(
        resources(&found["run-capacity-7"].0),
        RES7,
        "explicit seed 7 resources"
    );

    let text = rejected(
        &p,
        "mixed-test",
        &["plan", "-v", "fifo", "--test", "capacity"],
        &["--test"],
    );
    let line = ["--test capacity", "not every chosen job is an rtlsim job"];
    assert!(
        cause(&text, &line, false),
        "want one error line: --test capacity needs every chosen job to be rtlsim"
    );
}

#[test]
fn narrowing_to_rtl_by_tool_exclusion_id_or_flow_runs_seed_42() {
    let p = workspace("run-capacity-7");
    let s = ["--test", "capacity", "--seed", "42"];
    rtl42(
        &p,
        "tool",
        &[&["plan", "-v", "--tool", "verilator"][..], &s].concat(),
        &[FIFO],
    );
    let exclude = ["plan", "-v", "-x", "flow=testrig", "-x", "design=other"];
    rtl42(&p, "exclude", &[&exclude[..], &s].concat(), &[FIFO]);
    rtl42(
        &p,
        "exact",
        &[&["plan", "-v", FIFO][..], &s].concat(),
        &[FIFO],
    );
    rtl42(
        &p,
        "flow",
        &["plan", "-v", "rtlsim", "--seed", "42"],
        &[FIFO, OTHER],
    );
}

#[test]
fn resource_for_impossible_step_is_rejected() {
    let p = workspace("run-capacity-999");
    let args = [
        "plan",
        "--tool",
        "verilator",
        "--test",
        "capacity",
        "--seed",
        "42",
    ];
    let text = rejected(&p, "typo", &args, &["run-capacity-999"]);
    let line = ["resources", "no step named run-capacity-999"];
    assert!(
        cause(&text, &line, false),
        "want one error line: resources has no step named run-capacity-999"
    );
}

#[test]
fn testrig_only_flags_on_rtl_give_only_the_relevant_reason() {
    let p = workspace("run-capacity-7");
    let cases: [(&str, &[&str], &[&str]); 3] = [
        (
            "--tests",
            &["--tests", "10"],
            &["--tests 10", "TestRIG option", "no TestRIG job"],
        ),
        (
            "--replay",
            &["--replay"],
            &["--replay", "TestRIG option", "no TestRIG job"],
        ),
        (
            "--seed",
            &["--seed", "random"],
            &["--seed random", "1 through 2147483647"],
        ),
    ];
    for (flag, extra, why) in cases {
        let name = format!("rtl-only{}", &flag[1..]);
        let args = [&["plan", "fifo", "--tool", "verilator"][..], extra].concat();
        let text = rejected(&p, &name, &args, &[flag]);
        assert!(
            cause(&text, why, false),
            "{name}: want one error line naming {why:?}"
        );
        let stray: Vec<&str> = ONLY
            .into_iter()
            .filter(|o| *o != flag && text.contains(o))
            .collect();
        assert!(
            stray.is_empty(),
            "{name}: reason for {flag} also blames {stray:?}"
        );
    }
}

#[test]
fn negative_rtl_seed_in_plan_gets_range_diagnostic() {
    let p = workspace("run-capacity-7");
    for (neg, extra) in NEGATIVE {
        let name = format!("{neg}-plan");
        let text = p.call(
            &name,
            &[&["plan", "fifo", "--tool", "verilator"][..], extra].concat(),
            2,
        );
        negative_seed_reason(&name, &text);
    }
}

#[test]
fn malformed_numeric_seed_names_value_and_asks_for_one_seed_number() {
    let p = workspace("run-capacity-7");
    type Flow = (
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    );
    let flows: [Flow; 2] = [
        ("testrig", &["testrig", "fifo"], &[], &["TestRIG", "--help"]),
        (
            "rtl",
            &["fifo", "--tool", "verilator"],
            &["1 through 2147483647"],
            &[],
        ),
    ];
    for (flow, extra, line, anywhere) in flows {
        for bad in ["abc", "4294967296"] {
            let name = format!("{flow}-seed-{bad}");
            let args = [&["plan"][..], extra, &["--seed", bad][..]].concat();
            let text = rejected(&p, &name, &args, &[&["--seed", bad][..], anywhere].concat());
            let invalid = format!("invalid value '{bad}'");
            let needles = [
                &[invalid.as_str(), "--seed", "use one seed number"][..],
                line,
            ]
            .concat();
            assert!(
                cause(&text, &needles, false),
                "{name}: want one error line naming {needles:?}"
            );
            assert!(
                !text.to_lowercase().contains("expected exactly one seed"),
                "{name}: misleading seed count error"
            );
        }
    }
}

#[test]
#[ignore = "requires strace"]
fn unknown_test_on_second_design_fails_in_preflight_without_output() {
    let p = workspace("run-capacity-7");
    let before = snapshot(&p.dir);
    let args = ["run", "rtlsim", "--test", "capacity", "--seed", "42"];
    let (text, argv) = p.preflight("unknown", &args, 2);
    assert!(
        unknown_reason(&text),
        "want one error line: --test capacity, design other, no rtlsim test, short"
    );
    assert!(argv.is_empty(), "preflight launched {argv:?}");
    launch::no_tools(&argv);
    assert!(
        snapshot(&p.dir) == before,
        "workspace changed by rejected run"
    );
    let results: Vec<PathBuf> = files(&p.root)
        .into_iter()
        .filter(|f| f.file_name().is_some_and(|n| n == "result.json"))
        .collect();
    assert!(results.is_empty(), "result.json written: {results:?}");
}

#[test]
#[ignore = "requires strace"]
fn negative_rtl_seed_in_run_gets_range_diagnostic_without_launch() {
    let p = workspace("run-capacity-7");
    for (neg, extra) in NEGATIVE {
        let name = format!("{neg}-run");
        let (text, argv) = p.traced(
            &name,
            &[&["run", "fifo", "--tool", "verilator"][..], extra].concat(),
            2,
        );
        negative_seed_reason(&name, &text);
        launch::no_tools(&argv);
    }
}
