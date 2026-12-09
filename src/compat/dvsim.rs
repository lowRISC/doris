// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! A doris project from OpenTitan's dvsim lint configs.
//!
//! Each top has a batch, `hw/<top>/lint/<top>_lint_cfgs.hjson`, whose
//! `use_cfgs` are its lint jobs: a name and a FuseSoC core, and FuseSoC
//! arguments the configs it imports build into a `fusesoc run` command. The
//! project has the top as a design with `scope: top`, and each job as a
//! design of the top's own with a lint config, so it is linted in the top's
//! context, as dvsim lints it.
//!
//! A top's other batches, `<top>_<kind>_lint_cfgs.hjson` such as `dv` for
//! its testbenches, add designs of the top's own too. Their names end in
//! `_<kind>`, so a testbench is not named as the block it tests, and they
//! have the kind as a tag, so `-i tag=dv` selects them.
//!
//! Only what decides what is linted is read: the core, the `--target`, the
//! `--mapping`s and the `--cores-root`. Those come from the job's FuseSoC
//! command as dvsim would build it, for each lint tool dvsim has a config
//! for. A FuseSoC argument this can't translate is an error, as is a
//! command that is not the same for every tool. What dvsim reads to report
//! results, such as `rel_path`, is not used.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};

use super::{Format, Made, config_patterns, config_text, root_from_project};

mod checks;

/// The doris linters, by the name dvsim gives each tool.
const LINTERS: &[(&str, &str)] = &[
    ("verilator", "verilator"),
    ("veriblelint", "verible"),
    ("slang", "slang"),
    ("ascentlint", "ascentlint"),
];

/// What a generated file says it is.
const MADE_BY: &str = "Made by `doris --compat dvsim` from OpenTitan's dvsim configs.\nIt is made again on every run that uses it: edit those instead.";

/// The project for the repo `start` is in.
pub(super) fn project(start: &Path) -> Result<Made> {
    let root = proj_root(start)?;
    let batches = batches(&root)?;
    ensure!(
        !batches.is_empty(),
        "no batch of lint configs, hw/<top>/lint/<top>_lint_cfgs.hjson, in {}",
        root.display()
    );
    let mut files = BTreeMap::new();
    let mut linters: BTreeSet<&str> = BTreeSet::new();
    let mut cores_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut checkers: BTreeSet<checks::Kind> = BTreeSet::new();
    for top in &batches {
        let batch = Batch::read(&root, top)?;
        linters.extend(batch.linters.iter().copied());
        cores_roots.extend(batch.cores_roots.iter().cloned());
        checkers.extend(batch.checks.iter().map(|c| c.kind));
        batch.write(&mut files);
    }
    let sources: Vec<String> = batches
        .iter()
        .flat_map(Files::all)
        .map(|f| crate::sys::slashed(f.strip_prefix(&root).unwrap_or(f)))
        .collect();
    let linters: Vec<&str> = LINTERS
        .iter()
        .map(|(_, doris)| *doris)
        .filter(|l| linters.contains(l))
        .collect();
    let mut project = json!({
        "schema": "dv/project/1",
        "root": root_from_project(),
        "configs": config_patterns(Format::Dvsim),
        "cores_root": cores_roots,
        "tool": { "lint": { "linter": linters } },
    });
    // Each check flow a top has a config of, with the checker dvsim runs.
    for kind in &checkers {
        project["tool"][kind.name()] = json!({ "checker": kind.tool() });
    }
    let comment = format!("{MADE_BY}\nThe batches: {}.", sources.join(", "));
    files.insert(
        PathBuf::from("project.hjson"),
        config_text(&comment, &project),
    );
    Ok(Made { root, files })
}

/// dvsim's project root: the git checkout `start` is in.
fn proj_root(start: &Path) -> Result<PathBuf> {
    let start = crate::sys::canonicalize(start)
        .with_context(|| format!("resolving {}", start.display()))?;
    start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_owned)
        .with_context(|| format!("{} is not in a git checkout", start.display()))
}

/// A top's lint batches: its own, `hw/<top>/lint/<top>_lint_cfgs.hjson`,
/// and its others, `<top>_<kind>_lint_cfgs.hjson`, with their kinds.
struct Files {
    top: String,
    main: PathBuf,
    others: Vec<(String, PathBuf)>,
}

impl Files {
    fn all(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.main).chain(self.others.iter().map(|(_, f)| f))
    }
}

/// Each top's batches, by top. A top is a directory with a batch of its
/// own: its other batches are only read with that one.
fn batches(root: &Path) -> Result<Vec<Files>> {
    let mut found = Vec::new();
    for dir in std::fs::read_dir(root.join("hw")).context("reading hw/")? {
        let dir = dir?.path();
        let Some(top) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lint = dir.join("lint");
        let main = lint.join(format!("{top}_lint_cfgs.hjson"));
        if !main.is_file() {
            continue;
        }
        let prefix = format!("{top}_");
        let mut others = Vec::new();
        for file in
            std::fs::read_dir(&lint).with_context(|| format!("reading {}", lint.display()))?
        {
            let file = file?.path();
            let kind = file
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(&prefix))
                .and_then(|n| n.strip_suffix("_lint_cfgs.hjson"))
                .filter(|k| !k.is_empty());
            if let Some(kind) = kind {
                others.push((kind.to_owned(), file.clone()));
            }
        }
        others.sort();
        found.push(Files {
            top: top.to_owned(),
            main,
            others,
        });
    }
    found.sort_by(|a, b| a.top.cmp(&b.top));
    Ok(found)
}

/// One top's batch, translated.
struct Batch {
    top: String,
    /// The top's core: that of its own job, if it has one, or else the core
    /// a job maps that has the top's name.
    top_core: String,
    /// The job that lints the top itself, if there is one.
    top_job: Option<Job>,
    jobs: Vec<Job>,
    /// The doris linters dvsim has a config for.
    linters: Vec<&'static str>,
    cores_roots: BTreeSet<PathBuf>,
    /// The top's CDC and RDC configs.
    checks: Vec<checks::Check>,
}

/// One `use_cfgs` entry: what its FuseSoC command lints.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    name: String,
    command: Command,
    /// The kind of the batch it is from, if not the top's own: its tag.
    kind: Option<String>,
}

/// What a `fusesoc run` command lints.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Command {
    core: String,
    target: String,
    mappings: Vec<String>,
    /// Relative to the repo root.
    cores_roots: Vec<PathBuf>,
}

impl Batch {
    fn read(root: &Path, files: &Files) -> Result<Batch> {
        let top = files.top.as_str();
        let main = &files.main;
        let in_main = || main.display().to_string();
        let (mut jobs, mut linters) = read_jobs(root, main).with_context(in_main)?;

        let top_job = jobs
            .iter()
            .position(|j| j.name == top)
            .map(|i| jobs.remove(i));
        let top_core = match &top_job {
            Some(job) => job.command.core.clone(),
            None => jobs
                .iter()
                .flat_map(|j| &j.command.mappings)
                .find(|m| core_name(m) == Some(top))
                .cloned()
                .with_context(|| {
                    format!("no job named `{top}`, and no job maps a core named `{top}`, to be the top's core")
                })
                .with_context(in_main)?,
        };

        // A job of another batch is named for its kind, so a testbench is
        // not named as the block it tests. The batch each name came from is
        // kept to name both on a clash.
        let mut from: BTreeMap<String, &Path> = jobs
            .iter()
            .map(|j| (j.name.clone(), main.as_path()))
            .collect();
        for (kind, file) in &files.others {
            let (others, more) =
                read_jobs(root, file).with_context(|| file.display().to_string())?;
            let suffix = format!("_{kind}");
            for mut job in others {
                if !job.name.ends_with(&suffix) {
                    job.name.push_str(&suffix);
                }
                job.kind = Some(kind.clone());
                if job.name == top {
                    bail!("{}: a job is named `{top}`, as the top is", file.display());
                }
                if let Some(prev) = from.insert(job.name.clone(), file) {
                    bail!(
                        "two jobs of `{top}` are named `{}`: in {} and {}",
                        job.name,
                        prev.display(),
                        file.display()
                    );
                }
                jobs.push(job);
            }
            for linter in more {
                if !linters.contains(&linter) {
                    linters.push(linter);
                }
            }
        }

        let checks = checks::read(root, top)?;
        // A check of a job's design checks the core the job lints.
        for check in &checks {
            let core = match check.design == top {
                true => Some(&top_core),
                false => jobs
                    .iter()
                    .find(|j| j.name == check.design)
                    .map(|j| &j.command.core),
            };
            if let Some(core) = core.filter(|c| core_name(c) != core_name(&check.core)) {
                bail!(
                    "{}: it checks `{}` as core `{}`, and the lint job of that name lints `{core}`",
                    check.file.display(),
                    check.design,
                    check.core
                );
            }
        }
        let cores_roots = jobs
            .iter()
            .chain(&top_job)
            .flat_map(|j| j.command.cores_roots.iter().cloned())
            .chain(checks.iter().flat_map(|c| c.cores_roots.iter().cloned()))
            .collect();
        Ok(Batch {
            top: top.to_owned(),
            top_core,
            top_job,
            jobs,
            linters,
            cores_roots,
            checks,
        })
    }

    /// The top's design file, and a design file and lint config for each
    /// job, below the top's directory, so the jobs are the top's own.
    fn write(&self, files: &mut BTreeMap<PathBuf, String>) {
        let top = PathBuf::from(&self.top);
        let mut designs: Vec<(PathBuf, Value)> = Vec::new();
        designs.push((
            top.clone(),
            json!({
                "schema": "dv/design/1",
                "name": self.top,
                "core": self.top_core,
                "scope": "top",
            }),
        ));
        if let Some(job) = &self.top_job {
            files.insert(top.join("lint.hjson"), config_text(MADE_BY, &lint(job)));
        }
        for job in &self.jobs {
            let dir = top.join(&job.name);
            let mut design = json!({
                "schema": "dv/design/1",
                "name": job.name,
                "core": job.command.core,
            });
            if let Some(kind) = &job.kind {
                design["tags"] = json!([kind]);
            }
            files.insert(dir.join("lint.hjson"), config_text(MADE_BY, &lint(job)));
            designs.push((dir, design));
        }
        // A check is of the design of its name, the top's or a job's, which
        // it gives the module it elaborates; or of a design of its own.
        for check in &self.checks {
            let dir = match check.design == self.top {
                true => top.clone(),
                false => top.join(&check.design),
            };
            match designs.iter_mut().find(|(d, _)| *d == dir) {
                Some((_, design)) => design["top"] = json!(check.top),
                None => designs.push((
                    dir.clone(),
                    json!({
                        "schema": "dv/design/1",
                        "name": check.design,
                        "core": check.core,
                        "top": check.top,
                    }),
                )),
            }
            let file = dir.join(format!("{}.hjson", check.kind.name()));
            files.insert(file, config_text(MADE_BY, &check.config));
        }
        for (dir, design) in designs {
            files.insert(dir.join("design.hjson"), config_text(MADE_BY, &design));
        }
    }
}

/// A batch's jobs, and the doris linters dvsim has a config for in it.
fn read_jobs(root: &Path, file: &Path) -> Result<(Vec<Job>, Vec<&'static str>)> {
    // The batch imports each tool's config; a tool it has none for is
    // one dvsim can't lint with.
    let mut tools = Vec::new();
    let mut first_error = None;
    for (tool, doris) in LINTERS {
        let mut seen = BTreeSet::new();
        match load(file, &context(root, tool), &mut seen) {
            Ok(cfg) => {
                ensure!(
                    cfg.get("flow").and_then(Value::as_str) == Some("lint"),
                    "not a batch of the lint flow"
                );
                tools.push((*tool, *doris, cfg));
            }
            Err(e) => {
                first_error.get_or_insert(e.context(format!("loading it for {tool}")));
            }
        }
    }
    let Some((_, _, first)) = tools.first() else {
        return Err(first_error.expect("a tool was tried"));
    };
    let entries = first
        .get("use_cfgs")
        .and_then(Value::as_array)
        .context("no `use_cfgs` list")?;

    let mut jobs: Vec<Job> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let job = job(root, file, entry, &tools)
            .with_context(|| format!("use_cfgs[{i}]{}", entry_name(entry)))?;
        if jobs.iter().any(|j| j.name == job.name) {
            bail!("two jobs are named `{}`", job.name);
        }
        jobs.push(job);
    }
    Ok((jobs, tools.iter().map(|(_, doris, _)| *doris).collect()))
}

/// A job's lint config.
fn lint(job: &Job) -> Value {
    json!({
        "schema": "dv/lint/1",
        "target": job.command.target,
        "mappings": job.command.mappings,
    })
}

/// ` (NAME)` for an entry with a name, for messages.
fn entry_name(entry: &Value) -> String {
    match entry.get("name").and_then(Value::as_str) {
        Some(name) => format!(" ({name})"),
        None => String::new(),
    }
}

/// The name part of a core's VLNV, `vendor:library:name[:version]`.
fn core_name(vlnv: &str) -> Option<&str> {
    vlnv.split(':').nth(2)
}

/// A `use_cfgs` entry, with the FuseSoC command each tool would run, which
/// must be the same for all.
fn job(
    root: &Path,
    batch: &Path,
    entry: &Value,
    tools: &[(&str, &str, Map<String, Value>)],
) -> Result<Job> {
    let mut command: Option<Command> = None;
    let mut name = None;
    for (tool, _, _) in tools {
        let ctx = context(root, tool);
        let mut seen = BTreeSet::from([batch.to_owned()]);
        let cfg = match entry {
            Value::Object(own) => with_imports(own.clone(), &ctx, &mut seen)?,
            Value::String(path) => {
                let path = PathBuf::from(substitute(path, &vars(&ctx, &Map::new())));
                load(&path, &ctx, &mut seen)?
            }
            _ => bail!("not a table or a file"),
        };
        let this = fusesoc_command(root, &ctx, &cfg)
            .with_context(|| format!("its FuseSoC command for {tool}"))?;
        match &command {
            None => command = Some(this),
            Some(c) if *c == this => {}
            Some(_) => bail!(
                "its FuseSoC command is not the same for every tool, which --compat dvsim can't translate"
            ),
        }
        name = cfg.get("name").and_then(Value::as_str).map(str::to_owned);
    }
    let name = name.context("no `name`")?;
    ensure!(
        !name.contains(['/', '@', '#', '.']) && !name.is_empty(),
        "the name `{name}` can't name a doris design"
    );
    Ok(Job {
        name,
        command: command.expect("a batch has a tool"),
        kind: None,
    })
}

/// The variables dvsim gives every config for one tool.
fn context(root: &Path, tool: &str) -> Map<String, Value> {
    let mut ctx = Map::new();
    ctx.insert("proj_root".into(), json!(crate::sys::slashed(root)));
    ctx.insert("tool".into(), json!(tool));
    ctx
}

/// A config file, with what it imports.
fn load(
    file: &Path,
    ctx: &Map<String, Value>,
    seen: &mut BTreeSet<PathBuf>,
) -> Result<Map<String, Value>> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let value: Value =
        deser_hjson::from_str(&text).map_err(|e| anyhow!("{}: {e}", file.display()))?;
    let Value::Object(own) = value else {
        bail!("{}: not a table", file.display());
    };
    with_imports(own, ctx, seen).with_context(|| file.display().to_string())
}

/// A config's own keys, with those of each file in its `import_cfgs`: a
/// list in both is joined, and otherwise the importing config's value wins.
/// A file imported once is not imported again.
fn with_imports(
    mut own: Map<String, Value>,
    ctx: &Map<String, Value>,
    seen: &mut BTreeSet<PathBuf>,
) -> Result<Map<String, Value>> {
    let imports = match own.remove("import_cfgs") {
        None => Vec::new(),
        Some(Value::Array(list)) => list,
        Some(_) => bail!("`import_cfgs` is not a list"),
    };
    for import in imports {
        let import = import
            .as_str()
            .context("an `import_cfgs` entry is not a string")?;
        let path = substitute(import, &vars(ctx, &own));
        ensure!(
            !path.contains('{'),
            "`{import}` names a variable that has no value: `{path}`"
        );
        let path = PathBuf::from(path);
        if !seen.insert(path.clone()) {
            continue;
        }
        for (key, value) in load(&path, ctx, seen)? {
            match (own.get_mut(&key), value) {
                (None, value) => {
                    own.insert(key, value);
                }
                (Some(Value::Array(mine)), Value::Array(theirs)) => mine.extend(theirs),
                (Some(_), _) => {}
            }
        }
    }
    Ok(own)
}

/// The variables a config's strings can name: dvsim's, then the config's
/// own string and number keys.
fn vars(ctx: &Map<String, Value>, cfg: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in ctx.iter().chain(cfg) {
        let text = match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        vars.entry(key.clone()).or_insert(text);
    }
    vars
}

/// `text` with each `{name}` whose variable has a value replaced by it, and
/// again in what that gives, a few times over. Others are left as they are.
fn substitute(text: &str, vars: &BTreeMap<String, String>) -> String {
    let mut text = text.to_owned();
    for _ in 0..8 {
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            match after.find('}') {
                Some(close) if vars.contains_key(&after[..close]) => {
                    out.push_str(&vars[&after[..close]]);
                    rest = &after[close + 1..];
                }
                _ => {
                    out.push('{');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        if out == text {
            break;
        }
        text = out;
    }
    text
}

/// What the config's `fusesoc run` command lints.
fn fusesoc_command(
    root: &Path,
    ctx: &Map<String, Value>,
    cfg: &Map<String, Value>,
) -> Result<Command> {
    let mut vars = vars(ctx, cfg);
    // An entry with no extra arguments has none.
    vars.entry("additional_fusesoc_argument".into())
        .or_default();
    let build_cmd = cfg
        .get("build_cmd")
        .and_then(Value::as_str)
        .context("no `build_cmd`")?;
    ensure!(
        substitute(build_cmd, &vars).split_whitespace().last() == Some("fusesoc"),
        "`build_cmd` does not run fusesoc: `{build_cmd}`"
    );
    let opts = cfg
        .get("build_opts")
        .and_then(Value::as_array)
        .context("no `build_opts` list")?;
    let mut words = Vec::new();
    for opt in opts {
        let opt = opt
            .as_str()
            .context("a `build_opts` entry is not a string")?;
        words.extend(substitute(opt, &vars).split_whitespace().map(str::to_owned));
    }

    let mut words = words.into_iter();
    let (mut ran, mut core, mut target) = (false, None, None);
    let (mut mappings, mut cores_roots) = (Vec::new(), Vec::new());
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if word.starts_with("--") => {
                (flag.to_owned(), Some(value.to_owned()))
            }
            _ => (word.clone(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| words.next())
                .with_context(|| format!("`{flag}` has no value"))
        };
        match flag.as_str() {
            // doris gives FuseSoC these itself.
            "--tool" | "--work-root" => {
                value()?;
            }
            "--cores-root" => {
                let dir = resolved(&value()?)?;
                let rel = Path::new(&dir)
                    .strip_prefix(root)
                    .with_context(|| format!("--cores-root `{dir}` is not in the repo"))?;
                cores_roots.push(rel.to_owned());
            }
            // doris runs the setup as a step of its own.
            "--setup" => {}
            "--target" => target = Some(resolved(&value()?)?),
            "--mapping" => mappings.push(resolved(&value()?)?),
            "run" if !ran => ran = true,
            f if f.starts_with('-') => bail!("FuseSoC option `{word}` can't be translated"),
            _ if ran && core.is_none() => core = Some(resolved(&word)?),
            _ => bail!("unexpected `{word}` in the FuseSoC command"),
        }
    }
    ensure!(ran, "the FuseSoC command has no `run`");
    Ok(Command {
        core: core.context("the FuseSoC command names no core")?,
        target: target.context("the FuseSoC command has no `--target`")?,
        mappings,
        cores_roots,
    })
}

/// `word`, which must name no variable left without a value.
fn resolved(word: &str) -> Result<String> {
    ensure!(
        !word.contains('{'),
        "`{word}` names a variable that has no value"
    );
    Ok(word.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A checkout laid out as OpenTitan's: the common lint config, a config
    /// for two tools, and a batch for one top.
    fn checkout(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("doris-dvsim-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git")).unwrap();
        put(
            &root,
            "hw/lint/tools/dvsim/common_lint_cfg.hjson",
            r#"{
  flow: lint
  lint_root: "{proj_root}/hw/lint"
  import_cfgs: ["{lint_root}/tools/dvsim/{tool}.hjson"]
  build_dir: "{scratch_path}/{build_mode}"
  build_cmd: "{job_prefix} fusesoc"
  build_opts: ["--cores-root {proj_root}/hw",
               "run",
               "--target={flow}",
               "--tool={tool}",
               "--work-root={build_dir}/fusesoc-work",
               "--mapping=lowrisc:prim_generic:all:0.1",
               "{additional_fusesoc_argument}",
               "{fusesoc_core}"]
  report_severities: ["info", "warning", "error"]
}
"#,
        );
        for tool in ["verilator", "veriblelint"] {
            put(
                &root,
                &format!("hw/lint/tools/dvsim/{tool}.hjson"),
                &format!("{{\n  tool: \"{tool}\"\n  is_style_lint: False\n}}\n"),
            );
        }
        put(
            &root,
            "hw/top_a/lint/top_a_lint_cfgs.hjson",
            r#"// The batch.
{
  name: top_a_batch
  flow: lint
  import_cfgs: ["{proj_root}/hw/lint/tools/dvsim/{tool}.hjson"]
  rel_path: "hw/top_a/lint/{tool}/summary"
  use_cfgs: [{    name: uart
                  fusesoc_core: lowrisc:ip:uart
                  import_cfgs: ["{proj_root}/hw/lint/tools/dvsim/common_lint_cfg.hjson"]
                  additional_fusesoc_argument: "--mapping=lowrisc:systems:top_a:0.1"
                  rel_path: "hw/ip/uart/lint/{tool}"
             },
             {    name: chip_a
                  fusesoc_core: lowrisc:systems:chip_a
                  import_cfgs: ["{proj_root}/hw/lint/tools/dvsim/common_lint_cfg.hjson"],
                  rel_path: "hw/top_a/lint/{tool}",
             }
            ]
}
"#,
        );
        // Another batch: its jobs are named for its kind, unless they are.
        put(
            &root,
            "hw/top_a/lint/top_a_dv_lint_cfgs.hjson",
            r#"{
  name: top_a_dv_batch
  flow: "lint"
  import_cfgs: ["{proj_root}/hw/lint/tools/dvsim/{tool}.hjson"]
  use_cfgs: [{    name: uart
                  fusesoc_core: lowrisc:dv:uart_sim
                  import_cfgs: ["{proj_root}/hw/lint/tools/dvsim/common_lint_cfg.hjson"]
                  additional_fusesoc_argument: "--mapping=lowrisc:systems:top_a:0.1"
             },
             {    name: tlul_dv
                  fusesoc_core: lowrisc:dv:tlul_sim
                  import_cfgs: ["{proj_root}/hw/lint/tools/dvsim/common_lint_cfg.hjson"]
             }
            ]
}
"#,
        );
        // Not a batch of top_a's.
        put(&root, "hw/top_a/lint/top_a.waiver", "");
        root
    }

    #[test]
    fn a_batch_becomes_a_top_and_its_own_designs() {
        let root = checkout("batch");
        let made = project(&root.join("hw")).unwrap();
        assert_eq!(made.root, crate::sys::canonicalize(&root).unwrap());
        let names: Vec<_> = made.files.keys().map(|p| crate::sys::slashed(p)).collect();
        assert_eq!(
            names,
            [
                "project.hjson",
                "top_a/chip_a/design.hjson",
                "top_a/chip_a/lint.hjson",
                "top_a/design.hjson",
                "top_a/tlul_dv/design.hjson",
                "top_a/tlul_dv/lint.hjson",
                "top_a/uart/design.hjson",
                "top_a/uart/lint.hjson",
                "top_a/uart_dv/design.hjson",
                "top_a/uart_dv/lint.hjson",
            ]
        );
        let value =
            |f: &str| -> Value { deser_hjson::from_str(&made.files[Path::new(f)]).unwrap() };
        let project = value("project.hjson");
        assert_eq!(project["root"], "../../..");
        assert_eq!(project["cores_root"], json!(["hw"]));
        assert_eq!(
            project["tool"]["lint"]["linter"],
            json!(["verilator", "verible"])
        );
        // No job is the top's own, so its core is the one a job maps.
        assert_eq!(
            value("top_a/design.hjson")["core"],
            "lowrisc:systems:top_a:0.1"
        );
        assert_eq!(value("top_a/design.hjson")["scope"], "top");
        assert_eq!(value("top_a/uart/design.hjson")["core"], "lowrisc:ip:uart");
        let lint = value("top_a/uart/lint.hjson");
        assert_eq!(lint["target"], "lint");
        assert_eq!(
            lint["mappings"],
            json!(["lowrisc:prim_generic:all:0.1", "lowrisc:systems:top_a:0.1"])
        );
        // An entry with no extra arguments.
        assert_eq!(
            value("top_a/chip_a/lint.hjson")["mappings"],
            json!(["lowrisc:prim_generic:all:0.1"])
        );
        // The testbench, named for its batch.
        assert_eq!(value("top_a/uart_dv/design.hjson")["name"], "uart_dv");
        assert_eq!(
            value("top_a/uart_dv/design.hjson")["core"],
            "lowrisc:dv:uart_sim"
        );
        assert_eq!(value("top_a/uart_dv/design.hjson")["tags"], json!(["dv"]));
        assert!(value("top_a/uart/design.hjson").get("tags").is_none());
        assert_eq!(
            value("top_a/uart_dv/lint.hjson")["mappings"],
            json!(["lowrisc:prim_generic:all:0.1", "lowrisc:systems:top_a:0.1"])
        );
        assert!(
            made.files[Path::new("project.hjson")]
                .contains("hw/top_a/lint/top_a_dv_lint_cfgs.hjson")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_name_two_batches_give_is_an_error() {
        let root = checkout("clash");
        let dv = root.join("hw/top_a/lint/top_a_dv_lint_cfgs.hjson");
        let text = fs::read_to_string(&dv).unwrap();
        fs::write(&dv, text.replace("name: tlul_dv", "name: uart_dv")).unwrap();
        let err = format!("{:#}", project(&root).err().unwrap());
        // `uart` is named `uart_dv` too.
        assert!(
            err.contains("two jobs of `top_a` are named `uart_dv`"),
            "{err}"
        );

        // One from the top's own batch and one from another.
        fs::write(&dv, text).unwrap();
        let main = root.join("hw/top_a/lint/top_a_lint_cfgs.hjson");
        let text = fs::read_to_string(&main).unwrap();
        fs::write(&main, text.replace("name: chip_a", "name: uart_dv")).unwrap();
        let err = format!("{:#}", project(&root).err().unwrap());
        assert!(
            err.contains("two jobs of `top_a` are named `uart_dv`: in "),
            "{err}"
        );
        assert!(err.contains("top_a_dv_lint_cfgs.hjson"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_tops_cdc_and_rdc_configs_check_a_design_of_the_top() {
        let root = checkout("checks");
        checks::tests::opentitan_checks(&root);
        let file = super::super::project(Format::Dvsim, &root).unwrap();
        let (repo, diag) = crate::repo::Repo::discover(&root, Some(&file)).unwrap();
        let errors: Vec<String> = diag.errors.iter().map(|e| format!("{e:#}")).collect();
        assert!(errors.is_empty(), "{errors:#?}");
        let repo = repo.unwrap();
        // No lint job is named as the checks' design, so it is one of its
        // own, with the module they elaborate.
        let chip = repo
            .designs
            .iter()
            .find(|d| d.qualified() == "top_a/chip_a_asic")
            .unwrap();
        assert_eq!(chip.top.as_deref(), Some("chip_a_asic"));
        assert!(chip.cdc.is_some() && chip.rdc.is_some() && chip.lint.is_none());
        assert_eq!(repo.tool_defaults["cdc"]["checker"].list(), ["meridiancdc"]);
        assert_eq!(repo.tool_defaults["rdc"]["checker"].list(), ["meridianrdc"]);

        // A check named as a lint job is of its design, which it gives a top.
        for kind in ["cdc", "rdc"] {
            let cfg = root.join(format!("hw/top_a/{kind}/chip_a_asic_{kind}_cfg.hjson"));
            let text = fs::read_to_string(&cfg).unwrap();
            fs::write(&cfg, text.replace("chip_a_asic", "chip_a")).unwrap();
        }
        let file = super::super::project(Format::Dvsim, &root).unwrap();
        let (repo, _) = crate::repo::Repo::discover(&root, Some(&file)).unwrap();
        let repo = repo.unwrap();
        let chip = repo
            .designs
            .iter()
            .find(|d| d.qualified() == "top_a/chip_a")
            .unwrap();
        assert_eq!(chip.top.as_deref(), Some("chip_a"));
        assert!(chip.cdc.is_some() && chip.rdc.is_some() && chip.lint.is_some());
        assert!(!file.parent().unwrap().join("top_a/chip_a_asic").exists());

        // It must check the core the job lints.
        let cfg = root.join("hw/top_a/cdc/chip_a_asic_cdc_cfg.hjson");
        let text = fs::read_to_string(&cfg).unwrap();
        fs::write(&cfg, text.replace("systems:chip_a:", "systems:chip_b:")).unwrap();
        let err = format!("{:#}", project(&root).err().unwrap());
        assert!(err.contains("the lint job of that name lints"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_project_loads_as_any_other() {
        let root = checkout("load");
        let file = super::super::project(Format::Dvsim, &root).unwrap();
        let (repo, diag) = crate::repo::Repo::discover(&root, Some(&file)).unwrap();
        let errors: Vec<String> = diag.errors.iter().map(|e| format!("{e:#}")).collect();
        assert!(errors.is_empty(), "{errors:#?}");
        let repo = repo.unwrap();
        assert_eq!(repo.root, crate::sys::canonicalize(&root).unwrap());
        assert_eq!(repo.cores_root, [repo.root.join("hw")]);
        let names: Vec<_> = repo.designs.iter().map(|d| d.qualified()).collect();
        assert_eq!(
            names,
            [
                "top_a",
                "top_a/chip_a",
                "top_a/tlul_dv",
                "top_a/uart",
                "top_a/uart_dv"
            ]
        );
        assert!(repo.designs[3].lint.is_some());
        let linters = repo.tool_defaults["lint"]["linter"].list();
        assert_eq!(linters, ["verilator", "verible"]);

        // Made again: a job that is gone takes its files with it.
        let batch = root.join("hw/top_a/lint/top_a_lint_cfgs.hjson");
        let text = fs::read_to_string(&batch).unwrap();
        fs::write(&batch, text.replace("name: chip_a", "name: chip_b")).unwrap();
        super::super::project(Format::Dvsim, &root).unwrap();
        let dir = file.parent().unwrap();
        assert!(!dir.join("top_a/chip_a").exists());
        assert!(dir.join("top_a/chip_b/lint.hjson").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_can_not_be_translated_is_an_error() {
        let root = checkout("strict");
        let common = root.join("hw/lint/tools/dvsim/common_lint_cfg.hjson");
        let text = fs::read_to_string(&common).unwrap();
        fs::write(&common, text.replace("\"run\",", "\"run\", \"--flag=x\",")).unwrap();
        let err = format!("{:#}", project(&root).err().unwrap());
        assert!(err.contains("use_cfgs[0] (uart)"), "{err}");
        assert!(
            err.contains("FuseSoC option `--flag=x` can't be translated"),
            "{err}"
        );

        // A command that is not the same for every tool.
        fs::write(&common, text.replace("--target={flow}", "--target={tool}")).unwrap();
        let err = format!("{:#}", project(&root).err().unwrap());
        assert!(err.contains("not the same for every tool"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn variables_are_replaced_until_none_is_left() {
        let vars: BTreeMap<String, String> = [("a", "{b}/x"), ("b", "y")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(substitute("{a} {c} {", &vars), "y/x {c} {");
    }
}
