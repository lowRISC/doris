// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Flattening what `fusesoc run --setup` wrote into one argument file.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::{ASCENTLINT_FLAGS, ASCENTLINT_SCRIPT, FILELIST, Format, VERIBLE_FLAGS};

/// The AscentLint option that makes it wait in the licence server's queue.
const ASCENTLINT_WAIT: &str = "-wait_license";

/// What flattening reads and writes files with: the host's files in the
/// plugin, and the machine's in a test.
pub trait Files {
    fn read_to_string(&self, path: &Path) -> Result<String, String>;
    fn write(&self, path: &Path, text: &str) -> Result<(), String>;
    /// The names of a directory's entries.
    fn read_dir(&self, path: &Path) -> Result<Vec<String>, String>;
    fn exists(&self, path: &Path) -> bool;
}

/// Turn what the setup wrote in `work` for `format` into the file list
/// `filelist.f` in `dir`, with paths relative to `dir`, and the format's
/// flag file and script next to it if it has them. `top` replaces the top
/// module of the core's target, for a tool that would otherwise take both
/// as tops.
pub fn flatten(
    fs: &impl Files,
    work: &Path,
    dir: &Path,
    format: Format,
    top: Option<&str>,
) -> Result<(), String> {
    let text = match format {
        Format::Target => {
            let hint = "the core's target must use a tool with a flat filelist, such as vcs";
            let scr = find_one(fs, work, "scr", hint)?;
            rebase(fs, &fs.read_to_string(&scr)?, work, dir)
        }
        Format::Verilator => {
            let vc = find_one(fs, work, "vc", "its Verilator backend should have")?;
            let config = fs.read_to_string(&work.join("config.mk"))?;
            verilator_args(fs, &fs.read_to_string(&vc)?, &config, work, dir)
        }
        Format::Verible => {
            let edam = Edam::read(fs, work)?;
            fs.write(&dir.join(VERIBLE_FLAGS), &edam.verible_flags(work, dir)?)?;
            edam.verible_files(work, dir)?
        }
        Format::Slang => Edam::read(fs, work)?.slang_args(work, dir, top)?,
        Format::Ascentlint => {
            // Edalize's backend writes `sources.f` and a run script at
            // setup, both for its own work root. The list is rebased, and
            // the script is made again from the EDAM, as the backend made
            // it, with paths that work from the lint step's directory.
            let edam = Edam::read(fs, work)?;
            let filelist = sibling(dir, FILELIST);
            fs.write(
                &dir.join(ASCENTLINT_SCRIPT),
                &edam.ascentlint_script(work, dir, &filelist, top),
            )?;
            fs.write(
                &dir.join(ASCENTLINT_FLAGS),
                &edam.ascentlint_flags(&sibling(dir, ASCENTLINT_SCRIPT)),
            )?;
            let sources = fs.read_to_string(&work.join("sources.f")).map_err(|e| {
                format!("its AscentLint backend should have written sources.f: {e}")
            })?;
            rebase(fs, &sources, work, dir)
        }
    };
    fs.write(&dir.join(FILELIST), &text)
}

/// The file `name` in `dir`, as a step whose directory is next to `dir`
/// names it: `../flatten/filelist.f`.
fn sibling(dir: &Path, name: &str) -> String {
    let mut path = PathBuf::from("..");
    path.extend(dir.file_name());
    path.join(name).display().to_string()
}

/// `path` made absolute against `base`, without `.` or `..`.
fn resolve(base: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in base.join(path).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` relative to `base`. Both are absolute and have no `.` or `..`.
fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let p: Vec<_> = path.components().collect();
    let b: Vec<_> = base.components().collect();
    let common = p.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out = PathBuf::new();
    for _ in common..b.len() {
        out.push("..");
    }
    for c in &p[common..] {
        out.push(c);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// The parts of an EDAM file a linter's command line is made from. FuseSoC
/// writes one, `<name>.eda.yml`, in the work root for every tool: the files
/// of the target's filesets with their types, its parameters, its top
/// module, and the options the target gives each tool.
///
/// Edalize's Verible and slang backends write no files at setup. They make
/// the command line from the EDAM when they run the tool, so doris makes
/// the same one from the same file.
#[derive(Debug, Deserialize)]
struct Edam {
    #[serde(default)]
    toplevel: serde_yaml::Value,
    #[serde(default)]
    files: Vec<EdamFile>,
    #[serde(default)]
    parameters: BTreeMap<String, EdamParam>,
    #[serde(default)]
    tool_options: BTreeMap<String, BTreeMap<String, serde_yaml::Value>>,
}

#[derive(Debug, Deserialize)]
struct EdamFile {
    name: String,
    #[serde(default)]
    file_type: String,
    #[serde(default)]
    is_include_file: bool,
    include_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EdamParam {
    paramtype: Option<String>,
    default: Option<serde_yaml::Value>,
}

/// A scalar as Edalize writes it on a command line: a bool is `1` or `0`.
fn scalar(v: &serde_yaml::Value) -> Option<String> {
    match v {
        serde_yaml::Value::Bool(b) => Some(if *b { "1" } else { "0" }.to_owned()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// A tool option that is a list of strings. One string is a list of one.
fn strings(v: Option<&serde_yaml::Value>) -> Vec<String> {
    match v {
        Some(serde_yaml::Value::Sequence(items)) => items.iter().filter_map(scalar).collect(),
        Some(other) => scalar(other).into_iter().collect(),
        None => Vec::new(),
    }
}

/// `path`, which is relative to `base`, relative to `to`.
fn rel(path: &str, base: &Path, to: &Path) -> String {
    relative_to(&resolve(base, Path::new(path)), to)
        .display()
        .to_string()
}

impl Edam {
    fn read(fs: &impl Files, work: &Path) -> Result<Edam, String> {
        let file = find_one(fs, work, "yml", "it should have written an EDAM file")?;
        Self::parse(&fs.read_to_string(&file)?).map_err(|e| format!("{}: {e}", file.display()))
    }

    fn parse(text: &str) -> Result<Edam, String> {
        serde_yaml::from_str(text).map_err(|e| e.to_string())
    }

    fn option(&self, tool: &str, key: &str) -> Option<&serde_yaml::Value> {
        self.tool_options.get(tool)?.get(key)
    }

    /// The files of one type, in the order of the filesets.
    fn of_type<'a>(&'a self, file_type: &'a str) -> impl Iterator<Item = &'a str> {
        self.files
            .iter()
            .filter(move |f| f.file_type == file_type)
            .map(|f| f.name.as_str())
    }

    /// The Verilog and SystemVerilog files to compile. Include files are
    /// not among them: they are read where they are included.
    fn sources(&self) -> Result<Vec<&str>, String> {
        let sources: Vec<&str> = self
            .files
            .iter()
            .filter(|f| !f.is_include_file)
            .filter(|f| {
                f.file_type.starts_with("verilogSource")
                    || f.file_type.starts_with("systemVerilogSource")
            })
            .map(|f| f.name.as_str())
            .collect();
        if sources.is_empty() {
            return Err("the core's target has no Verilog or SystemVerilog source file".into());
        }
        Ok(sources)
    }

    /// The directory of each include file, once each: its `include_path`
    /// if it has one, otherwise the directory it is in.
    fn incdirs(&self) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        for f in self.files.iter().filter(|f| f.is_include_file) {
            let dir = match &f.include_path {
                Some(p) => p.clone(),
                None => Path::new(&f.name)
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            };
            let dir = if dir.is_empty() { ".".to_owned() } else { dir };
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// The target's parameters of one kind that have a value, as
    /// `NAME=VALUE`.
    fn params(&self, paramtype: &str) -> Vec<String> {
        self.parameters
            .iter()
            .filter(|(_, p)| p.paramtype.as_deref() == Some(paramtype))
            .filter_map(|(name, p)| Some(format!("{name}={}", scalar(p.default.as_ref()?)?)))
            .collect()
    }

    /// Verible's flags, one per line, as Edalize's `veriblelint` backend
    /// passes them: the target's `rules`, `ruleset` and `verible_lint_args`,
    /// the rules file (file type `veribleLintRules`) and the waiver files
    /// (`veribleLintWaiver`) of its filesets.
    fn verible_flags(&self, base: &Path, to: &Path) -> Result<String, String> {
        const TOOL: &str = "veriblelint";
        let mut flags = vec!["--lint_fatal".to_owned(), "--parse_fatal".to_owned()];
        let rules = strings(self.option(TOOL, "rules"));
        if !rules.is_empty() {
            flags.push(format!("--rules={}", rules.join(",")));
        }
        if let Some(ruleset) = self.option(TOOL, "ruleset").and_then(scalar) {
            flags.push(format!("--ruleset={ruleset}"));
        }
        flags.extend(strings(self.option(TOOL, "verible_lint_args")));
        let configs: Vec<&str> = self.of_type("veribleLintRules").collect();
        match configs.as_slice() {
            [] => {}
            [one] => flags.push(format!("--rules_config={}", rel(one, base, to))),
            _ => {
                return Err(format!(
                    "Verible takes one rules file, and the target has {}: {}",
                    configs.len(),
                    configs.join(", ")
                ));
            }
        }
        let waivers: Vec<String> = self
            .of_type("veribleLintWaiver")
            .map(|w| rel(w, base, to))
            .collect();
        if !waivers.is_empty() {
            flags.push(format!("--waiver_files={}", waivers.join(",")));
        }
        Ok(flags.join("\n") + "\n")
    }

    /// The files Verible lints, one per line.
    fn verible_files(&self, base: &Path, to: &Path) -> Result<String, String> {
        let files: Vec<String> = self.sources()?.iter().map(|s| rel(s, base, to)).collect();
        Ok(files.join("\n") + "\n")
    }

    /// A slang command file, as Edalize's `slang` backend makes its command
    /// line: defines, parameters, include directories, sources, the
    /// target's `slang_options` and its top module, with `--error-limit 0`
    /// unless the options set a limit. `top` replaces the
    /// target's top module. slang would take two `--top` as two tops.
    fn slang_args(&self, base: &Path, to: &Path, top: Option<&str>) -> Result<String, String> {
        let mut lines = Vec::new();
        lines.extend(self.params("vlogdefine").iter().map(|d| format!("-D {d}")));
        lines.extend(self.params("vlogparam").iter().map(|p| format!("-G {p}")));
        lines.extend(
            self.incdirs()
                .iter()
                .map(|d| format!("-I {}", rel(d, base, to))),
        );
        lines.extend(self.sources()?.iter().map(|s| rel(s, base, to)));
        let options = strings(self.option("slang", "slang_options"));
        // slang stops reporting after 20 errors unless told otherwise, and
        // the result should count them all. It takes the option only once.
        if !options.iter().any(|o| o.contains("--error-limit")) {
            lines.push("--error-limit 0".to_owned());
        }
        lines.extend(options);
        let tops = match top {
            Some(t) => vec![t.to_owned()],
            None => strings(Some(&self.toplevel)),
        };
        lines.extend(
            tops.iter()
                .filter(|t| !t.is_empty())
                .map(|t| format!("--top {t}")),
        );
        Ok(lines.join("\n") + "\n")
    }

    /// AscentLint's run script, as Edalize's `ascentlint` backend writes
    /// `run-ascentlint.tcl`: it sources the waiver files (file type
    /// `waiver`) and then the Tcl files (`tclSource`) of the target's
    /// filesets, analyzes the files of `filelist`, elaborates the top with
    /// the target's parameters, and writes the violations to
    /// `ascentlint.rpt`. `top` replaces the target's top module.
    fn ascentlint_script(
        &self,
        base: &Path,
        to: &Path,
        filelist: &str,
        top: Option<&str>,
    ) -> String {
        let mut lines = Vec::new();
        for file_type in ["waiver", "tclSource"] {
            lines.extend(
                self.of_type(file_type)
                    .map(|f| format!("source {}", rel(f, base, to))),
            );
        }
        lines.push(format!("analyze -f {filelist}"));
        // As Edalize gives them: a string in double quotes, a bool as 1 or 0.
        let params: Vec<String> = self
            .parameters
            .iter()
            .filter(|(_, p)| p.paramtype.as_deref() == Some("vlogparam"))
            .filter_map(|(name, p)| {
                let value = match p.default.as_ref()? {
                    serde_yaml::Value::String(s) => format!("\"{s}\""),
                    other => scalar(other)?,
                };
                Some(format!("{{ {name} {value} }}"))
            })
            .collect();
        let top = match top {
            Some(t) => t.to_owned(),
            None => strings(Some(&self.toplevel)).join(" "),
        };
        lines.push(match params.as_slice() {
            [] => format!("elaborate {top}"),
            _ => format!("elaborate -params {{ {} }} {top}", params.join(" ")),
        });
        lines.push(
            "report_policy -skip_empty_summary_status -compat -output ascentlint.rpt NEW".into(),
        );
        lines.push("exit".into());
        lines.join("\n") + "\n"
    }

    /// AscentLint's command-line options, one per line: `-i` and the run
    /// script, then the target's `ascentlint_options`. Edalize's Makefile
    /// gives the options to the shell, which splits them into words; they
    /// are split on white space here, without the shell's quoting.
    ///
    /// `-wait_license` is left out: whether to wait for a licence is the
    /// site's choice, `licences.wait`, not the core's, and doris adds it to
    /// AscentLint's command when the site has the tool wait.
    fn ascentlint_flags(&self, script: &str) -> String {
        let mut flags = vec!["-i".to_owned(), script.to_owned()];
        for option in strings(self.option("ascentlint", "ascentlint_options")) {
            flags.extend(
                option
                    .split_whitespace()
                    .filter(|w| *w != ASCENTLINT_WAIT)
                    .map(str::to_owned),
            );
        }
        flags.join("\n") + "\n"
    }
}

/// The one file with extension `ext` that FuseSoC wrote in `work`.
fn find_one(fs: &impl Files, work: &Path, ext: &str, hint: &str) -> Result<PathBuf, String> {
    let found: Vec<PathBuf> = fs
        .read_dir(work)?
        .into_iter()
        .map(|name| work.join(name))
        .filter(|p| p.extension().is_some_and(|e| e == ext))
        .collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!(
            "FuseSoC wrote no .{ext} filelist in {}; {hint}",
            work.display()
        )),
        _ => Err(format!(
            "more than one .{ext} filelist in {}",
            work.display()
        )),
    }
}

/// One Verilator argument file from what FuseSoC's Verilator backend wrote:
/// the `.vc` file with its paths rebased, then the target's
/// `verilator_options`, which the backend keeps in `config.mk` for its
/// Makefile. They are copied as written: Verilator reads quoted strings in
/// an argument file the way the Makefile's shell would.
///
/// `--Mdir` is left out, because the step that runs Verilator says where it
/// may write. So is `--exe`, which only means something to a build.
fn verilator_args(fs: &impl Files, vc: &str, config_mk: &str, base: &Path, to: &Path) -> String {
    let mut out = String::new();
    for line in vc.lines() {
        let option = line.split_whitespace().next().unwrap_or("");
        if option == "--Mdir" || option == "--exe" {
            continue;
        }
        if option.starts_with("--") {
            // A long option and its value, such as `--top-module top`. The
            // value is a name, not a path, even if a file is called that.
            out.push_str(line.trim());
            out.push('\n');
        } else {
            out.push_str(&rebase(fs, line, base, to));
        }
    }
    let options = config_mk
        .lines()
        .find_map(|l| l.strip_prefix("VERILATOR_OPTIONS"))
        .and_then(|l| l.trim_start().strip_prefix(":="))
        .map(str::trim)
        .unwrap_or("");
    if !options.is_empty() {
        out.push_str(options);
        out.push('\n');
    }
    out
}

/// Rewrite each path in a filelist that is relative to `base` so that it is
/// relative to `to`: plain file arguments, `+incdir+` directories and `-I`
/// include directories. Options are left alone, as are absolute paths and
/// paths that don't exist relative to `base`, or that the host does not
/// let the plugin see: those outside the job's directory.
fn rebase(fs: &impl Files, text: &str, base: &Path, to: &Path) -> String {
    let fix = |p: &str| -> String {
        if !Path::new(p).is_absolute() && fs.exists(&base.join(p)) {
            relative_to(&resolve(base, Path::new(p)), to)
                .display()
                .to_string()
        } else {
            p.to_owned()
        }
    };
    let mut out = String::new();
    for line in text.lines() {
        let words: Vec<String> = line
            .split_whitespace()
            .map(|w| {
                if let Some(dirs) = w.strip_prefix("+incdir+") {
                    let dirs: Vec<String> = dirs.split('+').map(fix).collect();
                    format!("+incdir+{}", dirs.join("+"))
                } else if let Some(dir) = w.strip_prefix("-I") {
                    format!("-I{}", fix(dir))
                } else if w.starts_with(['-', '+']) {
                    w.to_owned()
                } else {
                    fix(w)
                }
            })
            .collect();
        out.push_str(&words.join(" "));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The machine's files.
    struct Disk;

    impl Files for Disk {
        fn read_to_string(&self, path: &Path) -> Result<String, String> {
            fs::read_to_string(path).map_err(|e| e.to_string())
        }

        fn write(&self, path: &Path, text: &str) -> Result<(), String> {
            fs::write(path, text).map_err(|e| e.to_string())
        }

        fn read_dir(&self, path: &Path) -> Result<Vec<String>, String> {
            let mut names: Vec<String> = fs::read_dir(path)
                .map_err(|e| e.to_string())?
                .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
                .collect();
            names.sort();
            Ok(names)
        }

        fn exists(&self, path: &Path) -> bool {
            path.exists()
        }
    }

    #[test]
    fn rebases_existing_paths() {
        let job = std::env::temp_dir().join(format!("doris-flist-{}", std::process::id()));
        let base = job.join("filelist/work");
        fs::create_dir_all(base.join("src/inc")).unwrap();
        fs::write(base.join("src/a.sv"), "").unwrap();
        let text = "+define+FOO=1\n+incdir+src/inc\nsrc/a.sv\n-sverilog\nmissing.sv\n";
        let out = rebase(&Disk, text, &base, &job.join("flatten"));
        assert_eq!(
            out,
            "+define+FOO=1\n+incdir+../filelist/work/src/inc\n../filelist/work/src/a.sv\n-sverilog\nmissing.sv\n"
        );
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn flattens_what_the_verilator_backend_writes() {
        let job = std::env::temp_dir().join(format!("doris-vc-{}", std::process::id()));
        let base = job.join("filelist/work");
        fs::create_dir_all(base.join("src/inc")).unwrap();
        fs::write(base.join("src/a.sv"), "").unwrap();
        fs::write(base.join("src/a.vlt"), "").unwrap();
        // A file named like the top module is not the top module.
        fs::write(base.join("top"), "").unwrap();
        let vc = "--Mdir .\n+incdir+src/inc\n-CFLAGS -Isrc/inc\nsrc/a.vlt\nsrc/a.sv\n\
                  --top-module top\n--exe\n\n-DSYNTHESIS=1\n";
        let config = "#Auto generated by Edalize\n\nTOP_MODULE        := top\n\
                      VERILATOR_OPTIONS := -Wall --unroll-count 72 -CFLAGS \"-Wall -DX\"\n\
                      MAKE_OPTIONS      := \n";
        let out = verilator_args(&Disk, vc, config, &base, &job.join("flatten"));
        assert_eq!(
            out,
            "+incdir+../filelist/work/src/inc\n-CFLAGS -I../filelist/work/src/inc\n\
             ../filelist/work/src/a.vlt\n../filelist/work/src/a.sv\n--top-module top\n\
             -DSYNTHESIS=1\n-Wall --unroll-count 72 -CFLAGS \"-Wall -DX\"\n"
        );
        // A target with no options adds no line.
        let config = "VERILATOR_OPTIONS := \n";
        let out = verilator_args(&Disk, "src/a.sv\n", config, &base, &job.join("flatten"));
        assert_eq!(out, "../filelist/work/src/a.sv\n");
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn flattens_a_target_filelist_and_names_a_missing_one() {
        let job = std::env::temp_dir().join(format!("doris-scr-{}", std::process::id()));
        let (work, dir) = (job.join("filelist/work"), job.join("flatten"));
        fs::create_dir_all(work.join("src")).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(work.join("src/a.sv"), "").unwrap();
        let (out, flags) = (dir.join("filelist.f"), dir.join("verible.flags"));
        let err = flatten(&Disk, &work, &dir, Format::Target, None).unwrap_err();
        assert!(err.contains("FuseSoC wrote no .scr filelist"), "{err}");
        fs::write(work.join("a_0.scr"), "src/a.sv\n").unwrap();
        flatten(&Disk, &work, &dir, Format::Target, None).unwrap();
        assert_eq!(
            fs::read_to_string(&out).unwrap(),
            "../filelist/work/src/a.sv\n"
        );
        assert!(!flags.exists());
        fs::write(work.join("b_0.scr"), "").unwrap();
        let err = flatten(&Disk, &work, &dir, Format::Target, None).unwrap_err();
        assert!(err.contains("more than one .scr"), "{err}");
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn flattens_for_verible_into_files_and_flags() {
        let job = std::env::temp_dir().join(format!("doris-vbl-{}", std::process::id()));
        let (work, dir) = (job.join("filelist/work"), job.join("flatten"));
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(work.join("a_0.eda.yml"), EDAM).unwrap();
        let (out, flags) = (dir.join("filelist.f"), dir.join("verible.flags"));
        flatten(&Disk, &work, &dir, Format::Verible, None).unwrap();
        assert!(
            fs::read_to_string(&out)
                .unwrap()
                .contains("../filelist/work/src/a_0/rtl/a.v")
        );
        assert!(
            fs::read_to_string(&flags)
                .unwrap()
                .starts_with("--lint_fatal\n")
        );
        fs::remove_dir_all(job).unwrap();
    }

    const EDAM: &str = "\
name: a_0
toplevel: a
parameters:
  SYNTHESIS:
    datatype: bool
    paramtype: vlogdefine
    default: true
  Width:
    datatype: int
    paramtype: vlogparam
    default: 8
  Unset:
    datatype: int
    paramtype: vlogparam
tool_options:
  veriblelint:
    ruleset: all
    rules:
    - -line-length
    - no-tabs
    verible_lint_args:
    - --autofix=no
  slang:
    slang_options:
    - -Wextra
    - --error-limit 0
files:
- file_type: veribleLintRules
  name: src/lint_0/rules.verible_lint
- file_type: veribleLintWaiver
  name: src/lint_0/common.vbl
- file_type: veribleLintWaiver
  name: src/a_0/lint/a.vbl
- file_type: systemVerilogSource
  is_include_file: true
  name: src/a_0/rtl/a.svh
- file_type: systemVerilogSource
  is_include_file: true
  include_path: src/a_0
  name: src/a_0/inc/b.svh
- file_type: systemVerilogSource
  name: src/a_0/rtl/a_pkg.sv
- file_type: vlt
  name: src/a_0/lint/a.vlt
- file_type: verilogSource-2005
  name: src/a_0/rtl/a.v
vpi: []
";

    #[test]
    fn makes_verible_flags_and_files_from_the_edam() {
        let edam = Edam::parse(EDAM).unwrap();
        let (base, to) = (Path::new("/j/filelist/work"), Path::new("/j/flatten"));
        assert_eq!(
            edam.verible_flags(base, to).unwrap(),
            "--lint_fatal\n--parse_fatal\n--rules=-line-length,no-tabs\n--ruleset=all\n--autofix=no\n\
             --rules_config=../filelist/work/src/lint_0/rules.verible_lint\n\
             --waiver_files=../filelist/work/src/lint_0/common.vbl,../filelist/work/src/a_0/lint/a.vbl\n"
        );
        // Include files are not linted by themselves.
        assert_eq!(
            edam.verible_files(base, to).unwrap(),
            "../filelist/work/src/a_0/rtl/a_pkg.sv\n../filelist/work/src/a_0/rtl/a.v\n"
        );
        // A target with no options and no rules file gives the fixed flags.
        let bare = Edam::parse("files:\n- file_type: systemVerilogSource\n  name: a.sv\n").unwrap();
        assert_eq!(
            bare.verible_flags(base, to).unwrap(),
            "--lint_fatal\n--parse_fatal\n"
        );
        let two = EDAM.replace(
            "veribleLintWaiver\n  name: src/lint_0",
            "veribleLintRules\n  name: src/lint_0",
        );
        let err = Edam::parse(&two)
            .unwrap()
            .verible_flags(base, to)
            .unwrap_err();
        assert!(err.to_string().contains("takes one rules file"), "{err}");
        let none = Edam::parse("files: []\n").unwrap();
        assert!(none.verible_files(base, to).is_err());
    }

    #[test]
    fn makes_a_slang_command_file_from_the_edam() {
        let edam = Edam::parse(EDAM).unwrap();
        let (base, to) = (Path::new("/j/filelist/work"), Path::new("/j/flatten"));
        let common = "-D SYNTHESIS=1\n-G Width=8\n-I ../filelist/work/src/a_0/rtl\n-I ../filelist/work/src/a_0\n\
                      ../filelist/work/src/a_0/rtl/a_pkg.sv\n../filelist/work/src/a_0/rtl/a.v\n\
                      -Wextra\n--error-limit 0\n";
        assert_eq!(
            edam.slang_args(base, to, None).unwrap(),
            format!("{common}--top a\n")
        );
        // The design file's top replaces the target's.
        assert_eq!(
            edam.slang_args(base, to, Some("b")).unwrap(),
            format!("{common}--top b\n")
        );
        // Every error is reported, unless the target sets a limit itself.
        let bare = Edam::parse("files:\n- file_type: systemVerilogSource\n  name: a.sv\n").unwrap();
        assert_eq!(
            bare.slang_args(base, to, None).unwrap(),
            "../filelist/work/a.sv\n--error-limit 0\n"
        );
    }

    /// What FuseSoC writes for `--tool=ascentlint`: the EDAM, and the
    /// backend's `sources.f`.
    const ASCENTLINT_EDAM: &str = "\
name: a_0
toplevel: a
parameters:
  Mode:
    datatype: str
    paramtype: vlogparam
    default: fast
  Width:
    datatype: int
    paramtype: vlogparam
    default: 8
  SYNTHESIS:
    datatype: bool
    paramtype: vlogdefine
    default: true
tool_options:
  ascentlint:
    ascentlint_options:
    - -wait_license
    - -stop_on_error -x
files:
- file_type: tclSource
  name: src/lint_0/ascentlint-config.tcl
- file_type: waiver
  name: src/lint_0/common.waiver
- file_type: waiver
  name: src/a_0/lint/a.waiver
- file_type: systemVerilogSource
  name: src/a_0/rtl/a.sv
";

    #[test]
    fn flattens_for_ascentlint_into_a_list_a_script_and_flags() {
        let job = std::env::temp_dir().join(format!("doris-ri-{}", std::process::id()));
        let (work, dir) = (job.join("filelist/work"), job.join("flatten"));
        fs::create_dir_all(work.join("src/a_0/rtl")).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(work.join("src/a_0/rtl/a.sv"), "").unwrap();
        fs::write(work.join("a_0.eda.yml"), ASCENTLINT_EDAM).unwrap();
        let err = flatten(&Disk, &work, &dir, Format::Ascentlint, None).unwrap_err();
        assert!(err.contains("should have written sources.f"), "{err}");
        fs::write(
            work.join("sources.f"),
            "+define+SYNTHESIS=1\n+incdir+src/a_0/rtl\nsrc/a_0/rtl/a.sv\n",
        )
        .unwrap();
        flatten(&Disk, &work, &dir, Format::Ascentlint, Some("b")).unwrap();
        let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(
            read("filelist.f"),
            "+define+SYNTHESIS=1\n+incdir+../filelist/work/src/a_0/rtl\n../filelist/work/src/a_0/rtl/a.sv\n"
        );
        // Waivers before the Tcl files, as Edalize sources them, and the
        // design file's top in place of the target's.
        assert_eq!(
            read("ascentlint.tcl"),
            "source ../filelist/work/src/lint_0/common.waiver\n\
             source ../filelist/work/src/a_0/lint/a.waiver\n\
             source ../filelist/work/src/lint_0/ascentlint-config.tcl\n\
             analyze -f ../flatten/filelist.f\n\
             elaborate -params { { Mode \"fast\" } { Width 8 } } b\n\
             report_policy -skip_empty_summary_status -compat -output ascentlint.rpt NEW\n\
             exit\n"
        );
        assert_eq!(
            read("ascentlint.flags"),
            "-i\n../flatten/ascentlint.tcl\n-stop_on_error\n-x\n"
        );
        fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn an_ascentlint_script_without_parameters_elaborates_the_targets_top() {
        let edam = Edam::parse("toplevel: a\nfiles: []\n").unwrap();
        let (base, to) = (Path::new("/j/filelist/work"), Path::new("/j/flatten"));
        let script = edam.ascentlint_script(base, to, "../flatten/filelist.f", None);
        assert!(script.contains("\nelaborate a\n"), "{script}");
        assert_eq!(edam.ascentlint_flags("s.tcl"), "-i\ns.tcl\n");
    }
}
