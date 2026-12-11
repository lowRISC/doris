// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! CDC and RDC configs from OpenTitan's dvsim ones.
//!
//! A top's CDC config, `hw/<top>/cdc/<name>_cdc_cfg.hjson`, and its RDC
//! config, `hw/<top>/rdc/<name>_rdc_cfg.hjson`, each check one design: the
//! `name`, with its `fusesoc_core`, elaborated as `dut`. Each becomes a
//! config of the design of that name, the top's job of that name if its
//! lint batch has one.
//!
//! dvsim runs OpenTitan's own scripts, `run-cdc.tcl` and `run-rdc.tcl`.
//! doris runs its checker's script instead, with what those scripts
//! hard-code given as config: the synchronizer cells, the black boxes, the
//! variables the constraints and waivers read, and the checker's settings.
//! They are written out below, from the scripts as they are. Only the RDC
//! script's `modules`, which its waivers loop over, is read from it, since
//! it changes with the design.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

use super::{context, fusesoc_command, load, substitute, vars};

/// The two flows: their name, the dvsim tool, and the config's key for
/// its waiver file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Cdc,
    Rdc,
}

impl Kind {
    pub(super) const ALL: [Kind; 2] = [Kind::Cdc, Kind::Rdc];

    pub(super) fn name(self) -> &'static str {
        match self {
            Kind::Cdc => "cdc",
            Kind::Rdc => "rdc",
        }
    }

    /// The tool dvsim runs, which is the doris checker of the same name.
    pub(super) fn tool(self) -> &'static str {
        match self {
            Kind::Cdc => "meridiancdc",
            Kind::Rdc => "meridianrdc",
        }
    }

    fn waiver_key(self) -> &'static str {
        match self {
            Kind::Cdc => "cdc_waiver_file",
            Kind::Rdc => "rdc_waiver_file",
        }
    }

    fn env_key(self) -> &'static str {
        match self {
            Kind::Cdc => "cdc_env_file",
            Kind::Rdc => "env_file",
        }
    }
}

/// One CDC or RDC config, translated.
#[derive(Debug)]
pub(super) struct Check {
    pub(super) kind: Kind,
    /// The design it checks, by name.
    pub(super) design: String,
    pub(super) core: String,
    /// The module it elaborates.
    pub(super) top: String,
    /// The doris config.
    pub(super) config: Value,
    pub(super) cores_roots: Vec<PathBuf>,
    /// The dvsim config, for messages.
    pub(super) file: PathBuf,
}

/// The CDC and RDC configs of the top whose directory is `hw/<top>`.
pub(super) fn read(root: &Path, top: &str) -> Result<Vec<Check>> {
    let mut checks = Vec::new();
    for kind in Kind::ALL {
        let dir = root.join("hw").join(top).join(kind.name());
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let suffix = format!("_{}_cfg.hjson", kind.name());
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&suffix))
            })
            .collect();
        files.sort();
        for file in files {
            let check = translate(root, &file, kind).with_context(|| file.display().to_string())?;
            if let Some(prev) = checks
                .iter()
                .find(|c: &&Check| c.kind == kind && c.design == check.design)
            {
                bail!(
                    "two {} configs check `{}`: {} and {}",
                    kind.name(),
                    check.design,
                    prev.file.display(),
                    file.display()
                );
            }
            checks.push(check);
        }
    }
    Ok(checks)
}

/// A config's value as a string, with its variables.
fn text(cfg: &Map<String, Value>, ctx: &Map<String, Value>, key: &str) -> Option<String> {
    let value = cfg.get(key)?.as_str()?;
    Some(substitute(value, &vars(ctx, cfg)))
}

/// A config's paths: a string or a list of them. An empty one is none.
fn paths(cfg: &Map<String, Value>, ctx: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    let vars = vars(ctx, cfg);
    let list = match cfg.get(key) {
        None => return Ok(Vec::new()),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| i.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .with_context(|| format!("`{key}` is not a list of paths"))?,
        Some(_) => bail!("`{key}` is not a path or a list of paths"),
    };
    let mut out = Vec::new();
    for path in list {
        let path = substitute(&path, &vars);
        ensure!(
            !path.contains('{'),
            "`{key}` names a variable that has no value: `{path}`"
        );
        if !path.is_empty() {
            out.push(path);
        }
    }
    Ok(out)
}

/// The config with each list of strings as the one string of its words,
/// as dvsim substitutes a list.
fn joined(cfg: &Map<String, Value>) -> Map<String, Value> {
    cfg.iter()
        .map(|(k, v)| {
            let v = match v.as_array() {
                Some(items) if items.iter().all(Value::is_string) => {
                    let words: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                    Value::String(words.join(" "))
                }
                _ => v.clone(),
            };
            (k.clone(), v)
        })
        .collect()
}

fn translate(root: &Path, file: &Path, kind: Kind) -> Result<Check> {
    let ctx = context(root, kind.tool());
    let cfg = load(file, &ctx, &mut BTreeSet::new())?;
    ensure!(
        cfg.get("flow").and_then(Value::as_str) == Some(kind.name()),
        "not a config of the {} flow",
        kind.name()
    );
    let name = text(&cfg, &ctx, "name").context("no `name`")?;
    ensure!(
        !name.contains(['/', '@', '#', '.']) && !name.is_empty(),
        "the name `{name}` can't name a doris design"
    );
    let top = text(&cfg, &ctx, "dut").unwrap_or_else(|| name.clone());

    // The filelist command, read as a lint job's is.
    let mut command_cfg = joined(&cfg);
    for (from, to) in [
        ("sv_flist_gen_cmd", "build_cmd"),
        ("sv_flist_gen_opts", "build_opts"),
    ] {
        let value = cfg
            .get(from)
            .cloned()
            .with_context(|| format!("no `{from}`"))?;
        command_cfg.insert(to.to_owned(), value);
    }
    let command =
        fusesoc_command(root, &ctx, &command_cfg).context("its FuseSoC filelist command")?;

    if let Some(params) = text(&cfg, &ctx, "params").filter(|p| !p.is_empty()) {
        bail!("`params: {params}` can't be translated: doris takes parameters by name");
    }
    let foundry = text(&cfg, &ctx, "foundry_root").unwrap_or_default();
    ensure!(
        foundry.is_empty(),
        "`foundry_root` is set, and --compat dvsim has no foundry setup to translate it to"
    );

    let waivers = paths(&cfg, &ctx, kind.waiver_key())?;
    let mut config = json!({
        "schema": format!("dv/{}/1", kind.name()),
        "target": command.target,
        "mappings": command.mappings,
        "constraints": paths(&cfg, &ctx, "sdc_file")?,
        "env_files": paths(&cfg, &ctx, kind.env_key())?,
        "waivers": waivers,
        "reads": others(&waivers, kind)?,
    });
    let mut variables = Map::new();
    // The constraints leave out what only synthesis needs.
    variables.insert("IS_CDC_RUN".into(), json!("1"));
    match kind {
        Kind::Cdc => {
            config["config_scripts"] = json!(paths(&cfg, &ctx, "cdc_config_file")?);
            // As run-cdc.tcl has them.
            config["black_boxes"] = json!([
                "ast_clks_byp",
                "prim_clock_div",
                "prim_clock_gating",
                "prim_flash"
            ]);
            config["synchronizers"] = json!(["prim_flop_2sync"]);
            config["reset_synchronizers"] = json!(["prim_rst_sync"]);
            config["env_lines"] = json!([
                "set_data_clock_domain rdata_o -module prim_fifo_async -derived_from rvalid_o"
            ]);
        }
        Kind::Rdc => {
            if let Some(file) = paths(&cfg, &ctx, "reset_scenario_file")?.first() {
                config["reset_scenarios"] = json!(file);
            }
            // As run-rdc.tcl has them.
            config["defines"] = json!(["AST_BYPASS_CLK"]);
            config["synchronizers"] = json!(["prim_flop_2sync"]);
            for (setting, value) in [
                ("ri_create_outputs_in_create_env", "true"),
                ("ri_print_module_nand2_counts", "true"),
                ("ri_max_total_range_bits", "100000"),
                ("ri_rdc_stop_at_clock_path_in_obs_analysis", "true"),
                ("ri_rdc_no_observability_on_clock_nodes", "true"),
            ] {
                variables.insert(setting.into(), json!(value));
            }
            variables.insert("modules".into(), json!(rdc_modules(root)?));
        }
    }
    config["variables"] = Value::Object(variables);
    Ok(Check {
        kind,
        design: name,
        core: command.core,
        top,
        config,
        cores_roots: command.cores_roots,
        file: file.to_owned(),
    })
}

/// The waiver files beside each of `waivers` that it may source: OpenTitan's
/// main waiver file sources one for each module.
fn others(waivers: &[String], kind: Kind) -> Result<Vec<String>> {
    let prefix = format!("{}_waivers.", kind.name());
    let mut found = Vec::new();
    for waiver in waivers {
        let waiver = Path::new(waiver);
        let Some(dir) = waiver.parent() else { continue };
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut here: Vec<String> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p != waiver)
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".tcl"))
            })
            .map(|p| crate::sys::slashed(&p))
            .collect();
        here.sort();
        found.extend(here);
    }
    Ok(found)
}

/// The modules run-rdc.tcl names in `set modules {...}`, which the RDC
/// waivers loop over: the words of one string, as Tcl's list.
fn rdc_modules(root: &Path) -> Result<String> {
    let script = root.join("hw/rdc/tools/meridianrdc/run-rdc.tcl");
    let Ok(text) = std::fs::read_to_string(&script) else {
        return Ok(String::new());
    };
    let Some(start) = text.find("set modules {") else {
        return Ok(String::new());
    };
    let rest = &text[start + "set modules {".len()..];
    let end = rest
        .find('}')
        .with_context(|| format!("{}: `set modules {{` has no end", script.display()))?;
    let words: Vec<&str> = rest[..end].split_whitespace().collect();
    Ok(words.join(" "))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs;

    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// OpenTitan's common configs, cut down to what is read.
    pub(in crate::compat::dvsim) fn opentitan_checks(root: &Path) {
        for kind in ["cdc", "rdc"] {
            put(
                root,
                &format!("hw/{kind}/tools/dvsim/common_{kind}_cfg.hjson"),
                &format!(
                    "{{\n  flow: {kind}\n  build_dir: \"{{scratch_path}}/{{build_mode}}\"\n  sv_flist_gen_cmd: \"fusesoc\"\n  fusesoc_cores_root_dirs: [\"--cores-root {{proj_root}}/hw\"]\n  sv_flist_gen_flags: [\"--mapping=lowrisc:prim_generic:all:0.1\"]\n  sv_flist_gen_opts: [\"{{fusesoc_cores_root_dirs}}\",\n    \"run\"\n    \"{{sv_flist_gen_flags}}\",\n    \"--target=syn\",\n    \"--tool icarus\",\n    \"--work-root={{build_dir}}/fusesoc-work\",\n    \"--setup\",\n    \"{{fusesoc_core}}\"]\n  params: \"\"\n}}\n"
                ),
            );
        }
        put(
            root,
            "hw/top_a/cdc/chip_a_asic_cdc_cfg.hjson",
            "{\n  name: chip_a_asic\n  fusesoc_core: lowrisc:systems:chip_a_asic:0.1\n  import_cfgs: [\"{proj_root}/hw/cdc/tools/dvsim/common_cdc_cfg.hjson\"]\n  tool: meridiancdc\n  sdc_file: [\n    \"{proj_root}/hw/top_a/syn/setup.tcl\",\n    \"{proj_root}/hw/top_a/syn/chip_a_asic.sdc\",\n  ]\n  cdc_waiver_file: \"\"\n  cdc_env_file: \"{proj_root}/hw/top_a/cdc/user_intent.env\"\n  cdc_config_file: \"{proj_root}/hw/top_a/cdc/user_configuration.tcl\"\n  foundry_root: \"\"\n}\n",
        );
        put(
            root,
            "hw/top_a/rdc/chip_a_asic_rdc_cfg.hjson",
            "{\n  name: chip_a_asic\n  fusesoc_core: lowrisc:systems:chip_a_asic:0.1\n  import_cfgs: [\"{proj_root}/hw/rdc/tools/dvsim/common_rdc_cfg.hjson\"]\n  tool: meridianrdc\n  sdc_file: \"{proj_root}/hw/top_a/syn/chip_a_asic.sdc\"\n  env_file: \"{proj_root}/hw/top_a/rdc/chip_a_asic.env\"\n  reset_scenario_file: \"{proj_root}/hw/top_a/rdc/chip_a_asic_scenario.tcl\"\n  rdc_waiver_file: \"{proj_root}/hw/top_a/rdc/rdc_waivers.tcl\"\n  foundry_root: \"\"\n}\n",
        );
        put(root, "hw/top_a/rdc/rdc_waivers.tcl", "\n");
        put(root, "hw/top_a/rdc/rdc_waivers.spi_device.tcl", "\n");
        put(
            root,
            "hw/rdc/tools/meridianrdc/run-rdc.tcl",
            "set x 1\nset modules {\n  spi_device\n  kmac\n}\n",
        );
    }

    fn checkout(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("doris-checks-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git")).unwrap();
        root
    }

    #[test]
    fn a_cdc_config_has_what_run_cdc_tcl_hard_codes() {
        let root = checkout("cdc");
        opentitan_checks(&root);
        let checks = read(&root, "top_a").unwrap();
        assert_eq!(checks.len(), 2);
        let cdc = &checks[0];
        assert_eq!(cdc.kind, Kind::Cdc);
        assert_eq!(
            (cdc.design.as_str(), cdc.core.as_str(), cdc.top.as_str()),
            (
                "chip_a_asic",
                "lowrisc:systems:chip_a_asic:0.1",
                "chip_a_asic"
            )
        );
        assert_eq!(cdc.cores_roots, [PathBuf::from("hw")]);
        let c = &cdc.config;
        assert_eq!(c["schema"], "dv/cdc/1");
        assert_eq!(c["target"], "syn");
        assert_eq!(c["mappings"], json!(["lowrisc:prim_generic:all:0.1"]));
        let r = crate::sys::slashed(&root);
        assert_eq!(
            c["constraints"],
            json!([
                format!("{r}/hw/top_a/syn/setup.tcl"),
                format!("{r}/hw/top_a/syn/chip_a_asic.sdc")
            ])
        );
        // An empty waiver file is none.
        assert_eq!(c["waivers"], json!([]));
        assert_eq!(
            c["config_scripts"],
            json!([format!("{r}/hw/top_a/cdc/user_configuration.tcl")])
        );
        assert_eq!(c["synchronizers"], json!(["prim_flop_2sync"]));
        assert_eq!(c["reset_synchronizers"], json!(["prim_rst_sync"]));
        assert_eq!(c["variables"]["IS_CDC_RUN"], "1");
        assert!(
            c["black_boxes"]
                .as_array()
                .unwrap()
                .contains(&json!("prim_flash"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_rdc_config_has_its_scenarios_waivers_and_modules() {
        let root = checkout("rdc");
        opentitan_checks(&root);
        let checks = read(&root, "top_a").unwrap();
        let rdc = &checks[1];
        assert_eq!(rdc.kind, Kind::Rdc);
        let c = &rdc.config;
        let r = crate::sys::slashed(&root);
        assert_eq!(
            c["constraints"],
            json!([format!("{r}/hw/top_a/syn/chip_a_asic.sdc")])
        );
        assert_eq!(
            c["reset_scenarios"],
            json!(format!("{r}/hw/top_a/rdc/chip_a_asic_scenario.tcl"))
        );
        assert_eq!(
            c["waivers"],
            json!([format!("{r}/hw/top_a/rdc/rdc_waivers.tcl")])
        );
        // What the waiver file sources is read too.
        assert_eq!(
            c["reads"],
            json!([format!("{r}/hw/top_a/rdc/rdc_waivers.spi_device.tcl")])
        );
        assert_eq!(c["variables"]["modules"], "spi_device kmac");
        // The checker's script sets the waivers' directory itself.
        assert!(c["variables"].get("RDC_WAIVER_DIR").is_none());
        assert_eq!(c["variables"]["ri_max_total_range_bits"], "100000");
        assert_eq!(c["defines"], json!(["AST_BYPASS_CLK"]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_can_not_be_translated_is_an_error() {
        let root = checkout("untranslatable");
        opentitan_checks(&root);
        let file = root.join("hw/top_a/cdc/chip_a_asic_cdc_cfg.hjson");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(
            &file,
            text.replace("foundry_root: \"\"", "foundry_root: \"/f\""),
        )
        .unwrap();
        let err = format!("{:#}", read(&root, "top_a").unwrap_err());
        assert!(err.contains("foundry_root"), "{err}");
        fs::write(&file, text.replace("foundry_root: \"\"", "params: \"W=8\"")).unwrap();
        let err = format!("{:#}", read(&root, "top_a").unwrap_err());
        assert!(err.contains("params"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }
}
