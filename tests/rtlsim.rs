// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests of `doris run rtlsim` against the FIFO fixture; shared helpers live here.

#[path = "rtlsim/fifo.rs"]
mod fifo;
#[path = "rtlsim/launch.rs"]
mod launch;
#[path = "rtlsim/native.rs"]
mod native;
#[path = "rtlsim/routing.rs"]
mod routing;
#[path = "rtlsim/seedless.rs"]
mod seedless;
#[path = "rtlsim/selection.rs"]
mod selection;

use regex::bytes::Regex;
use std::env;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_doris");
const TIMEOUT: Duration = Duration::from_secs(900);

type Exec = (String, Vec<String>);

pub fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rtlsim")
}

pub fn simulator() -> String {
    let sim = match env::var("DORIS_TEST_SIM") {
        Err(env::VarError::NotPresent) => "verilator".to_string(),
        other => other.expect("DORIS_TEST_SIM must be valid unicode"),
    };
    let known = ["verilator", "vcs", "xcelium"];
    assert!(
        known.contains(&sim.as_str()),
        "DORIS_TEST_SIM={sim:?} is not one of {known:?}"
    );
    sim
}

pub fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

pub fn write(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|e| panic!("cannot create {}: {e}", parent.display()));
    }
    fs::write(path, text).unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
}

/// Whether `reason` occurs in `message` not followed by a digit or '.'.
pub fn bounded(message: &str, reason: &str) -> bool {
    message.char_indices().any(|(i, _)| {
        message[i..]
            .strip_prefix(reason)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit() || c == '.'))
    })
}

pub struct Project {
    pub root: PathBuf,
    pub dir: PathBuf,
}

impl Default for Project {
    fn default() -> Self {
        Self::new()
    }
}

impl Project {
    pub fn new() -> Self {
        let parent = env::var_os("DORIS_TEST_OUTPUT").map_or_else(env::temp_dir, PathBuf::from);
        fs::create_dir_all(&parent)
            .unwrap_or_else(|e| panic!("cannot create {}: {e}", parent.display()));
        let name: String = (thread::current().name().unwrap_or("test").chars())
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let root = (0u32..)
            .map(|n| parent.join(format!("doris-rtlsim-{}-{name}-{n}", process::id())))
            .find(|path| {
                #[cfg(unix)]
                let created = DirBuilder::new().mode(0o700).create(path);
                #[cfg(not(unix))]
                let created = DirBuilder::new().create(path);
                match created {
                    Ok(()) => true,
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                    Err(e) => panic!("cannot create {}: {e}", path.display()),
                }
            })
            .expect("endless candidates");
        let project = Self {
            dir: root.join("project"),
            root,
        };
        copy_tree(&fixture().join("hw"), &project.dir.join("hw"));
        fs::copy(
            fixture().join("project.hjson"),
            project.dir.join("project.hjson"),
        )
        .unwrap_or_else(|e| panic!("cannot copy project.hjson: {e}"));
        project
    }

    pub fn cfg(&self) -> PathBuf {
        self.dir.join("hw/rtlsim.hjson")
    }

    pub fn job(&self, sim: &str) -> PathBuf {
        self.dir.join(format!("scratch/doris/rtlsim/fifo@{sim}"))
    }

    pub fn call(&self, label: &str, args: &[&str], expected_exit: i32) -> String {
        let argv = self.argv(args);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        self.run(label, cmd, expected_exit)
    }

    pub fn traced(
        &self,
        label: &str,
        args: &[&str],
        expected_exit: i32,
    ) -> (String, Vec<Vec<String>>) {
        self.strace(label, args, expected_exit, false)
    }

    /// As `traced`, but fails unless the trace shows the Doris heartbeat and no other execve attempt at all.
    pub fn preflight(
        &self,
        label: &str,
        args: &[&str],
        expected_exit: i32,
    ) -> (String, Vec<Vec<String>>) {
        self.strace(label, args, expected_exit, true)
    }

    fn strace(
        &self,
        label: &str,
        args: &[&str],
        expected_exit: i32,
        strict: bool,
    ) -> (String, Vec<Vec<String>>) {
        let argv = self.argv(args);
        let trace = self.root.join("trace").join(label);
        fs::create_dir_all(self.root.join("trace")).expect("cannot create trace root");
        fs::create_dir(&trace).unwrap_or_else(|e| panic!("label {label:?} must be unique: {e}"));
        let mut cmd = Command::new("strace");
        cmd.args(["-ff", "-q", "-s", "65535", "-e", "trace=execve", "-o"])
            .arg(trace.join("t"))
            .args(&argv);
        let text = self.run(label, cmd, expected_exit);
        let execs = launches_for(&trace, &argv, strict)
            .unwrap_or_else(|e| panic!("{label}: {e}\noutput:\n{text}"));
        (text, execs)
    }

    fn argv(&self, args: &[&str]) -> Vec<String> {
        let dir = self.dir.to_str().expect("project path is not UTF-8");
        [BIN, "-C", dir]
            .iter()
            .chain(args)
            .map(|s| s.to_string())
            .collect()
    }

    fn run(&self, label: &str, mut cmd: Command, expected_exit: i32) -> String {
        let log = self.root.join(format!("{label}.log"));
        let out = OpenOptions::new().write(true).create_new(true).open(&log);
        let out = out
            .unwrap_or_else(|e| panic!("label {label:?} must be unique ({}): {e}", log.display()));
        let err = out.try_clone().expect("cannot duplicate log handle");
        cmd.env("XDG_CACHE_HOME", self.root.join("cache"))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err);
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("{label}: cannot start {:?}: {e}", cmd.get_program()));
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "{label}: timed out after {TIMEOUT:?}, see {}",
                        log.display()
                    );
                }
                Err(e) => panic!("{label}: wait failed: {e}"),
            }
        };
        let bytes = fs::read(&log).unwrap_or_else(|e| panic!("cannot read {}: {e}", log.display()));
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(
            status.code(),
            Some(expected_exit),
            "{label}: {status}, see {}:\n{text}",
            log.display()
        );
        text
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if thread::panicking() || env::var_os("DORIS_TEST_OUTPUT").is_some() {
            eprintln!("rtlsim: retained {}", self.root.display());
        } else if let Err(e) = fs::remove_dir_all(&self.root) {
            eprintln!("rtlsim: cannot remove {}: {e}", self.root.display());
        }
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap_or_else(|e| panic!("cannot create {}: {e}", to.display()));
    for entry in
        fs::read_dir(from).unwrap_or_else(|e| panic!("cannot list {}: {e}", from.display()))
    {
        let entry = entry.expect("cannot read fixture entry");
        let target = to.join(entry.file_name());
        if entry
            .file_type()
            .expect("cannot stat fixture entry")
            .is_dir()
        {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target)
                .unwrap_or_else(|e| panic!("cannot copy {}: {e}", target.display()));
        }
    }
}

/// Decodes the strace C string starting at `line[start]`; returns it and the index after it.
fn quoted(line: &[u8], start: usize) -> Result<(String, usize), String> {
    if line.get(start) != Some(&b'"') {
        return Err(format!("expected string at byte {start}"));
    }
    let (mut out, mut i) = (Vec::new(), start + 1);
    loop {
        let byte = *line.get(i).ok_or("unterminated string")?;
        i += 1;
        match byte {
            b'"' => break,
            b'\\' => {
                let esc = *line.get(i).ok_or("dangling escape")?;
                i += 1;
                out.push(match esc {
                    b'"' | b'\\' => esc,
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'0'..=b'7' => {
                        let mut value = u32::from(esc - b'0');
                        while let (true, Some(&d @ b'0'..=b'7')) =
                            (i - start < 4 || value < 32, line.get(i))
                        {
                            value = value * 8 + u32::from(d - b'0');
                            i += 1;
                            if value >= 32 {
                                break;
                            }
                        }
                        u8::try_from(value).map_err(|_| "octal escape out of range")?
                    }
                    _ => return Err(format!("unknown escape \\{}", char::from(esc))),
                });
            }
            _ => out.push(byte),
        }
    }
    Ok((
        String::from_utf8(out).map_err(|_| "argument is not UTF-8")?,
        i,
    ))
}

/// One execve record: Some for `= 0`, None for a recognised failure, Err for anything else.
fn record(line: &[u8], status: &Regex) -> Result<Option<Exec>, String> {
    let (exe, mut i) = quoted(line, "execve(".len())?;
    if !line[i..].starts_with(b", [") {
        return Err("expected argv".into());
    }
    i += 3;
    let mut argv = Vec::new();
    while !line[i..].starts_with(b"]") {
        if !argv.is_empty() {
            if !line[i..].starts_with(b", ") {
                return Err("expected argument separator".into());
            }
            i += 2;
        }
        let (arg, next) = quoted(line, i)?;
        argv.push(arg);
        i = next;
    }
    let caps = status
        .captures(&line[i + 1..])
        .ok_or("unrecognised terminal status")?;
    Ok(caps.get(1).is_some().then_some((exe, argv)))
}

fn contains(line: &[u8], part: &[u8]) -> bool {
    line.windows(part.len()).any(|w| w == part)
}

/// Successful descendant executions in the `strace -ff` files of `trace`, minus the single Doris heartbeat.
fn launches(trace: &Path, heartbeat: &[String]) -> Result<Vec<Vec<String>>, String> {
    launches_for(trace, heartbeat, false)
}

/// As `launches`; with `strict` it also rejects lines other than well-formed execve records, strace notices and empty lines,
/// any failed execve attempt and any execution besides the heartbeat.
/// Unknown trace lines are rejected in both modes.
fn launches_for(
    trace: &Path,
    heartbeat: &[String],
    strict: bool,
) -> Result<Vec<Vec<String>>, String> {
    let status = Regex::new(concat!(
        r"^, (?:0x[0-9a-f]+ /\* [0-9]+ vars? \*/|NULL)\) = ",
        r"(?:(0)|-1 E[A-Z0-9]+ \([^()]*\))$"
    ))
    .expect("status pattern");
    let notice = Regex::new(r"^(?:\+\+\+|---) .* (?:\+\+\+|---)$").expect("notice pattern");
    let mut files = Vec::new();
    for entry in fs::read_dir(trace).map_err(|e| format!("{}: {e}", trace.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path.file_name().and_then(|n| n.to_str());
        let pid = name
            .and_then(|n| n.strip_prefix("t."))
            .and_then(|n| n.parse::<u32>().ok());
        files.push((
            pid.ok_or_else(|| format!("unexpected trace file {}", path.display()))?,
            path,
        ));
    }
    if files.is_empty() {
        return Err(format!("no strace output in {}", trace.display()));
    }
    files.sort();
    let mut found = Vec::new();
    for (_, path) in &files {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            return Err(format!("truncated trace {}", path.display()));
        }
        for line in bytes.split(|&b| b == b'\n') {
            let shown = || format!("{}: {}", path.display(), String::from_utf8_lossy(line));
            if contains(line, b"<unfinished") || contains(line, b"resumed>") {
                return Err(format!("split record {}", shown()));
            }
            if line.starts_with(b"execve(") {
                let exec = record(line, &status)
                    .map_err(|e| format!("malformed execve ({e}) {}", shown()))?;
                match exec {
                    Some(exec) => found.push(exec),
                    None if strict => {
                        return Err(format!("preflight attempted failed execve {}", shown()));
                    }
                    None => {}
                }
            } else if !line.is_empty() && !notice.is_match(line) {
                return Err(format!("unknown trace line {}", shown()));
            }
        }
    }
    let beats = found.iter().filter(|(exe, _)| *exe == heartbeat[0]).count();
    match found
        .iter()
        .position(|(exe, argv)| *exe == heartbeat[0] && argv == heartbeat)
    {
        Some(k) if beats == 1 => drop(found.remove(k)),
        _ => {
            return Err(format!(
                "expected one Doris heartbeat {heartbeat:?}, found {beats} executions"
            ));
        }
    }
    if strict && !found.is_empty() {
        return Err(format!("preflight attempted {found:?}"));
    }
    let full = |(exe, argv): Exec| {
        std::iter::once(exe)
            .chain(argv.into_iter().skip(1))
            .collect()
    };
    Ok(found.into_iter().map(full).collect())
}

fn q(text: &str) -> String {
    serde_json::to_string(text).expect("JSON string")
}

fn ex(exe: &str, argv: &[&str], status: &str) -> String {
    let argv: Vec<String> = argv.iter().copied().map(q).collect();
    format!(
        "execve({}, [{}], 0x7ffd0000 /* 9 vars */) = {status}\n",
        q(exe),
        argv.join(", ")
    )
}

#[test]
fn bounded_requires_reason_not_followed_by_digit_or_dot() {
    for value in [7, 8] {
        let want = format!("DORIS FAIL C1.equality expected=8 observed={value}");
        for (tail, expect) in [
            ("", true),
            ("\n", true),
            (" at t=5", true),
            ("0", false),
            ("5", false),
            (".0", false),
        ] {
            assert_eq!(
                bounded(&format!("x: {want}{tail}"), &want),
                expect,
                "{want:?} + {tail:?}"
            );
        }
    }
    for (message, reason, expect) in [
        ("passed=10 failed=0", "passed=1", false),
        ("passed=1 failed=0", "passed=1", true),
        ("count=11, count=1", "count=1", true),
        ("count=1.5 count=12", "count=1", false),
    ] {
        assert_eq!(bounded(message, reason), expect, "{message:?} / {reason:?}");
    }
}

#[test]
fn strace_parser_keeps_escaped_argv_and_rejects_damaged_traces() {
    let project = Project::new();
    let heartbeat = ["/b/doris", "-C", "/p", "run"];
    let ok = ex(heartbeat[0], &heartbeat, "0");
    let tool = ex(
        "/usr/bin/verilator",
        &["verilator", "a b", "q\"\\", "t\tx"],
        "0",
    );
    let enoent = ex(
        "/usr/bin/vcs",
        &["vcs"],
        "-1 ENOENT (No such file or directory)",
    );
    let octal = "execve(\"/x/e\", [\"e\", \"caf\\303\\251\"], NULL) = 0\n";
    let cases = [
        (
            "escaped argv",
            vec![format!("{ok}{enoent}+++ exited with 0 +++\n"), tool.clone()],
            Ok(vec![vec!["/usr/bin/verilator", "a b", "q\"\\", "t\tx"]]),
        ),
        (
            "octal escape",
            vec![ok.clone() + octal],
            Ok(vec![vec!["/x/e", "café"]]),
        ),
        ("preflight refusal", vec![ok.clone()], Ok(vec![])),
        ("missing trace", vec![], Err("no strace output")),
        ("missing heartbeat", vec![tool.clone()], Err("heartbeat")),
        (
            "duplicate heartbeat",
            vec![ok.clone(), ok.clone()],
            Err("heartbeat"),
        ),
        (
            "truncated string",
            vec![ok.clone(), tool.replace("\"a b\"", "\"a\"...")],
            Err("malformed"),
        ),
        (
            "truncated file",
            vec![ok.clone(), tool[..30].to_string()],
            Err("truncated"),
        ),
        (
            "missing status",
            vec![ok.clone(), tool.replace(" = 0", "")],
            Err("malformed"),
        ),
        (
            "split record",
            vec![ok.clone(), tool.replace(") = 0", " <unfinished ...>")],
            Err("split record"),
        ),
        (
            "wrong doris argv",
            vec![
                ex(heartbeat[0], &["/b/doris", "-C", "/q", "run"], "0"),
                tool.clone(),
            ],
            Err("heartbeat"),
        ),
        (
            "duplicate tool",
            vec![ok.clone(), tool.repeat(2)],
            Ok(vec![vec!["/usr/bin/verilator", "a b", "q\"\\", "t\tx"]; 2]),
        ),
        (
            "cut env",
            vec![ok.clone(), tool.replace(" 9 vars */)", " 9")],
            Err("malformed"),
        ),
        (
            "unknown status",
            vec![ok.clone(), tool.replace("= 0", "= ?")],
            Err("malformed"),
        ),
        (
            "trailing junk",
            vec![ok.clone(), tool.replace("= 0", "= 0 junk")],
            Err("malformed"),
        ),
        (
            "bare errno",
            vec![ok.clone(), ex("/usr/bin/vcs", &["vcs"], "-1 ENOENT")],
            Err("malformed"),
        ),
        (
            "truncated argv",
            vec![ok.clone(), tool.replace("]", ", ...]")],
            Err("malformed"),
        ),
    ];
    let heartbeat: Vec<String> = heartbeat.iter().map(|s| s.to_string()).collect();
    for (name, files, want) in cases {
        let dir = project.root.join("fake").join(name.replace(' ', "-"));
        fs::create_dir_all(&dir).expect("fake trace dir");
        for (pid, text) in (100..).zip(&files) {
            write(dir.join(format!("t.{pid}")), text);
        }
        match (launches(&dir, &heartbeat), want) {
            (Ok(got), Ok(want)) => assert_eq!(got, want, "{name}"),
            (Err(err), Err(part)) => assert!(err.contains(part), "{name}: {err}"),
            (got, _) => panic!("{name}: unexpected {got:?}"),
        }
    }
}

#[test]
fn strict_preflight_rejects_failed_attempts_and_accepts_heartbeat_alone() {
    let project = Project::new();
    let heartbeat = ["/b/doris", "-C", "/p", "run"];
    let ok = ex(heartbeat[0], &heartbeat, "0");
    let enoent = ex(
        "/usr/bin/vcs",
        &["vcs"],
        "-1 ENOENT (No such file or directory)",
    );
    let heartbeat: Vec<String> = heartbeat.iter().map(|s| s.to_string()).collect();
    let tool = ex("/usr/bin/verilator", &["verilator", "--version"], "0");
    let notices = concat!(
        "--- SIGCHLD {si_signo=SIGCHLD, si_code=CLD_EXITED, si_pid=101, si_uid=1000, si_status=0, si_utime=0, si_stime=0} ---\n",
        "+++ exited with 0 +++\n"
    );
    let cases = [
        ("heartbeat alone", vec![ok.clone()], None, Some(0)),
        (
            "heartbeat with notices",
            vec![ok.clone() + notices, notices.to_string()],
            None,
            Some(0),
        ),
        (
            "failed attempt",
            vec![ok.clone(), enoent.clone()],
            Some("attempted"),
            Some(0),
        ),
        (
            "failed attempt after heartbeat",
            vec![ok.clone() + &enoent + notices],
            Some("attempted"),
            Some(0),
        ),
        (
            "successful launch",
            vec![ok.clone(), tool.clone()],
            Some("attempted"),
            Some(1),
        ),
        (
            "unknown line",
            vec![ok.clone() + "strace chatter\n"],
            Some("unknown trace line"),
            None,
        ),
        (
            "blank-looking line",
            vec![ok.clone() + "   \n"],
            Some("unknown trace line"),
            None,
        ),
        (
            "indented execve",
            vec![ok.clone(), format!("  {tool}")],
            Some("unknown trace line"),
            None,
        ),
        (
            "indented failed execve",
            vec![ok.clone(), format!("\t{enoent}")],
            Some("unknown trace line"),
            None,
        ),
        (
            "indented notice",
            vec![ok.clone() + " +++ exited with 0 +++\n"],
            Some("unknown trace line"),
            None,
        ),
        (
            "malformed execve",
            vec![ok.clone(), tool.replace(" = 0", "")],
            Some("malformed"),
            None,
        ),
        (
            "malformed failure",
            vec![
                ok.clone(),
                enoent.replace(" (No such file or directory)", ""),
            ],
            Some("malformed"),
            None,
        ),
        (
            "missing heartbeat",
            vec![tool.clone()],
            Some("heartbeat"),
            None,
        ),
        ("missing trace", vec![], Some("no strace output"), None),
        (
            "split record",
            vec![ok.clone(), tool.replace(") = 0", " <unfinished ...>")],
            Some("split record"),
            None,
        ),
    ];
    for (name, files, strict, ordinary) in cases {
        let dir = project.root.join("strict").join(name.replace(' ', "-"));
        fs::create_dir_all(&dir).expect("strict trace dir");
        for (pid, text) in (100..).zip(&files) {
            write(dir.join(format!("t.{pid}")), text);
        }
        match (launches_for(&dir, &heartbeat, true), strict) {
            (Ok(got), None) => assert!(got.is_empty(), "{name}: {got:?}"),
            (Err(err), Some(part)) => assert!(err.contains(part), "{name}: {err}"),
            (got, _) => panic!("{name}: unexpected {got:?}"),
        }
        match (launches(&dir, &heartbeat), ordinary) {
            (Ok(got), Some(n)) => assert_eq!(got.len(), n, "{name} ordinary {got:?}"),
            (Err(_), None) => {}
            (got, _) => panic!("{name} ordinary unexpected {got:?}"),
        }
    }
}
