// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Strict checkers for planned and launched simulator runs, with synthetic fault injection.

use regex::Regex;
use std::fmt::Debug;
use std::panic::{UnwindSafe, catch_unwind};
use std::path::Path;

type Case = (String, Option<u32>);

const SIMS: [&str; 3] = ["verilator", "vcs", "xcelium"];
const SEEDISH: [&str; 3] = ["+verilator+seed", "+ntb_random_seed", "-svseed"];
const PROBES: [&str; 2] = ["--version", "-version"];
const SCRIPTS: [&str; 2] = [
    "@run; finish",
    "@database -open waves -shm -default; probe -create -all -depth all; run; finish",
];
const TOOLS: &str = "sim simv xmsim verilator verilator_bin verilator_bin_dbg vcs vlogan xrun \
                     xmvlog xmelab make gmake cc c++ gcc g++ clang clang++ ld fusesoc";

fn binary(sim: &str) -> &'static str {
    match sim {
        "verilator" => "sim",
        "vcs" => "simv",
        "xcelium" => "xmsim",
        _ => panic!("unknown simulator {sim}"),
    }
}

/// Executable basename each plugin names in planned run commands.
fn planned_binary(sim: &str) -> &'static str {
    match sim {
        "verilator" => "sim",
        "vcs" => "simv",
        "xcelium" => "xrun",
        _ => panic!("unknown simulator {sim}"),
    }
}

fn native(sim: &str, seed: &str) -> Vec<String> {
    match sim {
        "verilator" => vec![format!("+verilator+seed+{seed}")],
        "vcs" => vec![format!("+ntb_random_seed={seed}")],
        _ => vec!["-svseed".to_string(), seed.to_string()],
    }
}

fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

fn seedish(tok: &str) -> bool {
    let low = tok.to_ascii_lowercase();
    SEEDISH.iter().any(|s| low.starts_with(s))
}

/// Shell-style words: whitespace separated, honouring quotes and backslashes.
fn words(text: &str) -> Vec<String> {
    let (mut out, mut cur, mut quote, mut open) = (Vec::new(), String::new(), None, false);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some('"'), '\\') => cur.extend(chars.next()),
            (Some(_), _) => cur.push(c),
            (None, '\'' | '"') => (quote, open) = (Some(c), true),
            (None, '\\') => (cur.extend(chars.next()), open = true).1,
            (None, _) if c.is_whitespace() => {
                if open {
                    out.push(std::mem::take(&mut cur));
                }
                open = false;
            }
            (None, _) => (cur.push(c), open = true).1,
        }
    }
    assert!(quote.is_none(), "unterminated quote: {text}");
    if open {
        out.push(cur);
    }
    out
}

/// (test, seed) of one run; bench and exact native seed occur once, or neither for seedless.
fn case_of(sim: &str, toks: &[String], at: &str) -> Case {
    let with = |p: &str| -> Vec<&str> { toks.iter().filter_map(|t| t.strip_prefix(p)).collect() };
    let (tests, seeds) = (with("+doris_test="), with("+doris_seed="));
    let other = toks.iter().any(|t| {
        t.to_ascii_lowercase().starts_with("+doris_")
            && !t.starts_with("+doris_test=")
            && !t.starts_with("+doris_seed=")
    });
    assert!(
        tests.len() == 1 && !tests[0].is_empty() && !other,
        "want one test and no other reserved argument: {at}"
    );
    let pos: Vec<usize> = (0..toks.len()).filter(|&i| seedish(&toks[i])).collect();
    if seeds.is_empty() {
        assert!(pos.is_empty(), "seed request in a seedless case: {at}");
        return (tests[0].to_string(), None);
    }
    let valid =
        |s: &str| !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit());
    let seed = match seeds[..] {
        [s] if valid(s) => s,
        _ => panic!("bad bench seed: {at}"),
    };
    let want = native(sim, seed);
    let got = pos
        .first()
        .map_or(&[][..], |&i| &toks[i..toks.len().min(i + want.len())]);
    assert!(
        pos.len() == 1 && got == want.as_slice(),
        "native seed does not match bench seed: {at}"
    );
    let seed = seed
        .parse()
        .unwrap_or_else(|_| panic!("seed out of range: {at}"));
    (tests[0].to_string(), Some(seed))
}

pub fn cases(sim: &str, argv: &[Vec<String>]) -> Vec<Case> {
    let want = binary(sim);
    let mut got = Vec::new();
    for a in argv {
        let exe = file_name(
            a.first()
                .unwrap_or_else(|| panic!("empty argv in {argv:?}")),
        );
        let probe = matches!(&a[1..], [p] if PROBES.contains(&p.as_str()));
        if probe || !SIMS.iter().any(|s| binary(s) == exe) {
            continue;
        }
        assert_eq!(exe, want, "launched another simulator: {a:?}");
        got.push(case_of(sim, &a[1..], &format!("{a:?}")));
    }
    got.sort();
    got
}

pub fn plan(sim: &str, text: &str) -> Vec<Case> {
    let job = format!("rtlsim/fifo@{sim}");
    let step_re = Regex::new(r"^  ([A-Za-z][\w.-]*)(?: \((.*)\))?$").unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let heads: Vec<usize> = (0..lines.len())
        .filter(|&i| !lines[i].is_empty() && !lines[i].contains(char::is_whitespace))
        .collect();
    let names: Vec<&str> = heads.iter().map(|&i| lines[i]).collect();
    assert!(
        names == [job.as_str()],
        "want one unindented {job} header: {names:?}"
    );
    let (mut steps, mut cases): (Vec<(String, usize)>, Vec<Case>) = (vec![], vec![]);
    let mut owner: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if !line.starts_with("    ") && !line.trim().is_empty() {
            owner = None;
        }
        if let Some(m) = step_re.captures(line).filter(|_| i > heads[0]) {
            assert!(steps.iter().all(|s| s.0 != m[1]), "duplicate step: {line}");
            steps.push((m[1].to_string(), 0));
            owner = Some(steps.len() - 1);
            continue;
        }
        let Some((_, rest)) = line.split_once("command:") else {
            continue;
        };
        let toks = words(rest);
        let in_run = owner.is_some_and(|k| steps[k].0.starts_with("run-"));
        if !in_run
            && !toks
                .iter()
                .any(|t| t.to_ascii_lowercase().starts_with("+doris_") || seedish(t))
        {
            continue;
        }
        assert!(
            i > heads[0] && line.starts_with("    command: "),
            "command outside the {job} section: {line}"
        );
        let exe = toks
            .first()
            .map_or("", |t| t.rsplit(['/', '\\']).next().unwrap_or(""));
        assert!(
            exe == planned_binary(sim),
            "want {} command: {line}",
            planned_binary(sim)
        );
        let case = case_of(sim, &toks, line);
        let step = match owner {
            Some(k) => &mut steps[k],
            None => panic!("command outside any step: {line}"),
        };
        let want = match case.1 {
            Some(s) => format!("run-{}-{s}", case.0),
            None => format!("run-{}", case.0),
        };
        assert!(
            step.0 == want && step.1 == 0,
            "command in step {}, want {want}: {line}",
            step.0
        );
        step.1 += 1;
        if sim == "xcelium" {
            let inputs: Vec<usize> = (0..toks.len()).filter(|&k| toks[k] == "-input").collect();
            let ok = matches!(inputs[..], [k] if toks.get(k + 1).is_some_and(|s| SCRIPTS.contains(&s.as_str())));
            assert!(ok, "want one built-in -input script: {line}");
        }
        cases.push(case);
    }
    let orphans: Vec<&String> = steps
        .iter()
        .filter(|s| s.0.starts_with("run-") && s.1 != 1)
        .map(|s| &s.0)
        .collect();
    assert!(
        orphans.is_empty(),
        "run steps without one command: {orphans:?}"
    );
    cases.sort();
    cases
}

pub fn no_tools(argv: &[Vec<String>]) {
    let ran: Vec<&Vec<String>> = argv
        .iter()
        .filter(|a| {
            a.first()
                .is_some_and(|e| TOOLS.split_whitespace().any(|t| t == file_name(e)))
        })
        .collect();
    assert!(ran.is_empty(), "unexpected tool executions: {ran:?}");
}

fn rejects<T: Debug>(what: &str, check: impl FnOnce() -> T + UnwindSafe) {
    if let Ok(v) = catch_unwind(check) {
        panic!("checker accepted {what}: {v:?}");
    }
}

fn want() -> Vec<Case> {
    vec![("reset".to_string(), None), ("smoke".to_string(), Some(42))]
}

fn tail(sim: &str) -> &'static str {
    if sim == "xcelium" {
        " -input '@run; finish'"
    } else {
        ""
    }
}

fn smoke(sim: &str) -> String {
    format!(
        "+doris_test=smoke +doris_seed=42 {}",
        native(sim, "42").join(" ")
    )
}

fn launch(sim: &str, exe: &str, args: &str) -> Vec<String> {
    words(&format!("/work/{exe} {args}{}", tail(sim)))
}

#[test]
fn cases_checker_controls() {
    for sim in SIMS {
        let exe = binary(sim);
        let go = |args: &str| launch(sim, exe, args);
        let (s, r, c) = (
            go(&smoke(sim)),
            go("+doris_test=reset"),
            go("+doris_test=capacity"),
        );
        let mut dup = [want(), want()].concat();
        dup.sort();
        let got = cases(sim, &[s.clone(), r.clone(), s.clone(), r.clone()]);
        assert_eq!(got, dup, "{sim} duplicate launches keep multiplicity");
        assert_ne!(got, want(), "{sim} duplicate");
        assert_ne!(
            cases(sim, std::slice::from_ref(&r)),
            want(),
            "{sim} missing"
        );
        assert_ne!(
            cases(sim, &[s.clone(), r.clone(), c.clone()]),
            want(),
            "{sim} extra"
        );
        assert!(
            !cases(sim, std::slice::from_ref(&s)).is_empty(),
            "{sim} unexpected"
        );
        assert_ne!(cases(sim, &[s.clone(), c]), want(), "{sim} wrong test");
        rejects(&format!("{sim} bare launch"), || {
            cases(sim, &[vec![format!("/work/{exe}")]])
        });
        let seed = smoke(sim).replace("+doris_test=smoke", "");
        assert_ne!(seed, smoke(sim), "{sim} seed without test");
        rejects(&format!("{sim} seed without test"), || {
            cases(sim, &[go(&seed)])
        });
    }
}

fn head(step: &str) -> String {
    format!("  {step} (holds cpu 1; timeout 10m)\n")
}

fn fake_plan(sim: &str, runs: &[(&str, &str)]) -> String {
    let job = format!("rtlsim/fifo@{sim}");
    let mut text = format!(
        "{job}\n{}    dir:     scratch/doris/{job}/build\n    command: make all\n",
        head("build")
    );
    for (step, args) in runs {
        text += &format!(
            "{}    dir:     scratch/doris/{job}/{step}\n    command: {} {args}{}\n",
            head(step),
            planned_binary(sim),
            tail(sim)
        );
    }
    text
}

fn good(sim: &str) -> String {
    fake_plan(
        sim,
        &[
            ("run-reset", "+doris_test=reset"),
            ("run-smoke-42", smoke(sim).as_str()),
        ],
    )
}

fn bad_args(sim: &str) -> Vec<(&'static str, String)> {
    let n = |s: &str| native(sim, s).join(" ");
    let other = native(
        if sim == "verilator" {
            "vcs"
        } else {
            "verilator"
        },
        "42",
    )
    .join(" ");
    let misspelt = match sim {
        "verilator" => "+verilator+seed=42",
        "vcs" => "+ntb_random_seed+42",
        _ => "-svseed=42",
    };
    let bench = "+doris_test=smoke +doris_seed=42";
    vec![
        ("mismatched native", format!("{bench} {}", n("41"))),
        ("missing native", bench.to_string()),
        (
            "duplicate native",
            format!("{bench} {} {}", n("42"), n("42")),
        ),
        ("native case", format!("{bench} {}", n("42").to_uppercase())),
        ("misspelt native", format!("{bench} {misspelt}")),
        ("wrong native", format!("{bench} {other}")),
        ("missing numeric native", format!("{bench} {}", n(""))),
        (
            "duplicate bench seed",
            format!("{bench} +doris_seed=42 {}", n("42")),
        ),
        (
            "duplicate test",
            format!("{bench} +doris_test=smoke {}", n("42")),
        ),
        (
            "extra reserved",
            format!("{bench} {} +doris_extra=1", n("42")),
        ),
        (
            "reserved case",
            format!("+doris_test=smoke +DORIS_SEED=42 {}", n("42")),
        ),
        (
            "leading zero seed",
            format!("+doris_test=smoke +doris_seed=042 {}", n("042")),
        ),
        ("seed on reset", format!("+doris_test=reset {}", n("42"))),
    ]
}

fn bad_plans(sim: &str) -> Vec<(&'static str, String)> {
    let (job, g, s) = (format!("rtlsim/fifo@{sim}"), good(sim), smoke(sim));
    let body = g.split_once('\n').unwrap().1;
    let run = format!("{} {s}{}", planned_binary(sim), tail(sim));
    let mut bad = vec![
        ("wrong job", g.replacen(&job, "rtlsim/fifo@other", 1)),
        ("header with colon", g.replacen(&job, &format!("{job}:"), 1)),
        ("indented header", format!("  {g}")),
        ("missing header", body.to_string()),
        ("duplicate job", format!("{g}{job}\n")),
        ("second job", format!("{g}rtlsim/fifo@other\n")),
        ("header after commands", format!("{body}{job}\n")),
        (
            "unindented command",
            g.replace(&format!("    command: {run}"), &format!("command: {run}")),
        ),
        (
            "wrong step",
            g.replace(&head("run-smoke-42"), &head("run-smoke-41")),
        ),
        ("command under build", g.replace("make all", &run)),
        (
            "command without step",
            format!("{job}\n    command: {run}\n"),
        ),
        (
            "command in another step",
            g.replace(&head("run-smoke-42"), ""),
        ),
        ("orphan step", format!("{g}{}", head("run-capacity-7"))),
        (
            "colon step header",
            g.replace(&head("run-smoke-42"), "  run-smoke-42:\n"),
        ),
        (
            "duplicate step",
            fake_plan(sim, &[("run-smoke-42", s.as_str()); 2]),
        ),
        (
            "second bare command",
            g.replace(
                &format!("    command: {run}\n"),
                &format!("    command: {run}\n    command: {}\n", planned_binary(sim)),
            ),
        ),
    ];
    if sim == "xcelium" {
        let input = " -input '@run; finish'";
        bad.extend([
            ("missing -input", g.replace(input, "")),
            ("altered -input", g.replace("@run; finish", "@run;finish")),
            ("duplicate -input", g.replace(input, &input.repeat(2))),
        ]);
    }
    bad
}

#[test]
fn plan_rejects_wrong_executable_with_correct_args() {
    for sim in SIMS {
        let (g, exe) = (good(sim), planned_binary(sim));
        let cmd = |e: &str| format!("    command: {e} ");
        for path in [format!("/work/obj_dir/{exe}"), format!("'C:\\work\\{exe}'")] {
            let text = g.replace(&cmd(exe), &cmd(&path));
            assert_ne!(text, g, "{sim} {path} leaves the plan unchanged");
            assert_eq!(plan(sim, &text), want(), "{sim} plan running {path}");
        }
        for wrong in ["sim", "simv", "xrun", "xmsim", "verilator", "make"] {
            if wrong == exe {
                continue;
            }
            for path in [
                wrong.to_string(),
                format!("/work/{wrong}"),
                format!("'C:\\work\\{wrong}'"),
            ] {
                let all = g.replace(&cmd(exe), &cmd(&path));
                let one = g.replacen(&cmd(exe), &cmd(&path), 1);
                for text in [all, one] {
                    assert_ne!(text, g, "{sim} {path} leaves the plan unchanged");
                    rejects(&format!("{sim} plan running {path}"), || plan(sim, &text));
                }
            }
        }
    }
}

#[test]
fn plan_and_cases_accept_well_formed_runs() {
    for sim in SIMS {
        let exe = binary(sim);
        assert_eq!(plan(sim, &good(sim)), want(), "{sim} plan");
        let argv = [
            words("/usr/bin/verilator --cc fifo.sv"),
            vec![format!("/work/{exe}"), "-version".to_string()],
            launch(sim, exe, &smoke(sim)),
            launch(sim, exe, "+doris_test=reset"),
        ];
        assert_eq!(cases(sim, &argv), want(), "{sim} launches");
    }
}

#[test]
fn plan_accepts_xcelium_waves_script() {
    let waves = good("xcelium").replace("'@run; finish'", &format!("'{}'", SCRIPTS[1]));
    assert_eq!(plan("xcelium", &waves), want());
}

#[test]
fn checkers_reject_malformed_seed_arguments() {
    for sim in SIMS {
        for (what, args) in bad_args(sim) {
            let text = fake_plan(sim, &[("run-smoke-42", args.as_str())]);
            rejects(&format!("{sim} plan with {what}"), || plan(sim, &text));
            let argv = [launch(sim, binary(sim), &args)];
            rejects(&format!("{sim} launch with {what}"), || cases(sim, &argv));
        }
    }
}

#[test]
fn plan_rejects_bad_job_and_step_structure() {
    for sim in SIMS {
        for (what, text) in bad_plans(sim) {
            assert_ne!(text, good(sim), "{sim} {what} leaves the plan unchanged");
            rejects(&format!("{sim} plan with {what}"), || plan(sim, &text));
        }
    }
}

#[test]
fn plan_follows_verbose_step_syntax() {
    for sim in SIMS {
        let (job, exe, t) = (format!("rtlsim/fifo@{sim}"), planned_binary(sim), tail(sim));
        let lines = [
            job.clone(),
            "  build".to_string(),
            format!("    dir:     scratch/doris/{job}/build"),
            "    command: make all".to_string(),
            "  run-reset (holds cpu 1)".to_string(),
            format!("    dir:     scratch/doris/{job}/run-reset"),
            format!("    command: {exe} +doris_test=reset{t}"),
            "  run-smoke-42 (holds cpu 1; timeout 10m)".to_string(),
            "    key:     0123abcd".to_string(),
            format!("    command: {exe} {}{t}", smoke(sim)),
        ];
        let text = lines.join("\n") + "\n";
        assert_eq!(plan(sim, &text), want(), "{sim} verbose plan");
        let swap = |k: usize, new: &str| {
            let mut l = lines.clone();
            l[k] = new.to_string();
            l.join("\n") + "\n"
        };
        let cmd = lines[9].as_str();
        let bad = [
            (
                "command at step indent",
                swap(9, &cmd.replacen("    ", "  ", 1)),
            ),
            ("over-indented command", swap(9, &format!(" {cmd}"))),
            (
                "tab-indented command",
                swap(9, &cmd.replacen("    ", "\t", 1)),
            ),
            (
                "command after step-level field",
                swap(8, "  key:     0123abcd"),
            ),
            ("command under build", swap(3, cmd)),
            (
                "command under another run step",
                swap(7, "    dir:     elsewhere"),
            ),
            ("colon step header", swap(7, "  run-smoke-42:")),
            ("step keyword header", swap(7, "  step run-smoke-42")),
            (
                "three space step header",
                swap(7, &format!(" {}", lines[7])),
            ),
            (
                "unclosed step flags",
                swap(7, "  run-smoke-42 (holds cpu 1; timeout 10m"),
            ),
            (
                "unspaced step flags",
                swap(7, "  run-smoke-42(holds cpu 1; timeout 10m)"),
            ),
        ];
        for (what, text_bad) in bad {
            assert_ne!(text_bad, text, "{sim} {what} leaves the plan unchanged");
            rejects(&format!("{sim} plan with {what}"), || plan(sim, &text_bad));
        }
    }
}

#[test]
fn cases_reject_wrong_executables_and_unknown_simulators() {
    for sim in SIMS {
        for other in SIMS.into_iter().filter(|&o| o != sim) {
            let argv = [launch(sim, binary(other), &smoke(sim))];
            rejects(&format!("{} launched for {sim}", binary(other)), || {
                cases(sim, &argv)
            });
        }
        rejects(&format!("{sim} empty argv"), || cases(sim, &[vec![]]));
    }
    rejects("unknown simulator", || cases("questa", &[]));
}

#[test]
fn no_tools_flags_simulator_build_and_core_tools() {
    no_tools(&[]);
    no_tools(&[words("/usr/bin/true")]);
    for tool in [
        "/opt/verilator/bin/verilator_bin",
        "/work/sim",
        "/work/simv",
        "/cad/xrun",
        "/usr/bin/make",
        "/usr/bin/gcc",
    ] {
        let argv = [vec![tool.to_string(), "--version".to_string()]];
        rejects(tool, || no_tools(&argv));
    }
}
