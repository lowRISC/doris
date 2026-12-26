// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Single-module cocotb 1.9 benches. Use the same binary, timeout, log
//! judge, positive check count and per-case seed contract as SV benches.
use super::*;
use crate::step::Invocation;

pub(super) struct Bench {
    source: PathBuf,
    pub root: PathBuf,
}

impl Bench {
    pub fn new(source: &Path, config: &Path, simulator: &str) -> Result<Self> {
        ensure!(simulator == "verilator", "cocotb requires Verilator");
        let source =
            crate::config::resolve_path(config.parent().context("no config directory")?, source);
        let name = source
            .file_stem()
            .and_then(|s| s.to_str())
            .context("missing cocotb module")?;
        ensure!(
            source.extension().is_some_and(|v| v == "py")
                && valid_test_name(name)
                && !name.starts_with(|c: char| c.is_ascii_digit()),
            "cocotb needs a Python module file"
        );
        let root = PathBuf::from(
            std::env::var("COCOTB_ROOT")
                .context("set COCOTB_ROOT to the cocotb 1.9 package directory")?,
        );
        ensure!(
            root.is_absolute()
                && root.to_str().is_some_and(|r| r
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_./-".contains(&c))),
            "invalid COCOTB_ROOT for the Verilator linker"
        );
        Ok(Self { source, root })
    }

    pub fn wrap(&self, mut inv: Invocation, case: &Case, top: &str) -> Result<Invocation> {
        let module = self.source.file_stem().unwrap().to_str().unwrap();
        let pythonpath = std::env::join_paths([
            self.root.parent().context("invalid cocotb root")?,
            self.source.parent().unwrap(),
        ])?;
        let seed = case
            .requested()
            .context("cocotb requires an explicit seed")?;
        // Keep the native launch in the scheduler's process group. Some
        // cocotb failures exit zero, so validate the fresh xUnit file too.
        let program = std::mem::replace(&mut inv.program, "python3".into());
        inv.args.splice(
            ..0,
            [
                Arg::from("-I"),
                Arg::from("-c"),
                Arg::from(include_str!("cocotb.py")),
                Arg::from(program),
            ],
        );
        Ok(inv
            .tool(tools::program("python3", &["--version"]))
            .env("PYTHONPATH", pythonpath)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("MODULE", module)
            .env("DORIS_COCOTB_SOURCE", &self.source)
            .env("TESTCASE", &case.name)
            .env("TOPLEVEL", top)
            .env("TOPLEVEL_LANG", "verilog")
            .env("COCOTB_RESULTS_FILE", "results.xml")
            .env("RANDOM_SEED", seed.to_string())
            .env(
                "LIBPYTHON_LOC",
                std::env::var("LIBPYTHON_LOC")
                    .context("set LIBPYTHON_LOC with cocotb-config --libpython")?,
            ))
    }

    pub fn outputs(&self, step: Step) -> Step {
        let xml = step.dir.join("results.xml");
        let mut step = step.input("python", &self.source).output("xunit", xml);
        // Imports and the Python environment may change independently of
        // the selected source file. Never reuse their verdict.
        step.volatile = true;
        step
    }
}
