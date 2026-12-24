<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Flows

**Built:** [TestRIG](../flows/testrig.md), [Lint](../flows/lint.md), [Formal](../flows/formal.md) (experimental), and [CDC and RDC](../flows/crossing.md). This page lists what each still lacks, and the flows to come.

## TestRIG

- **dvplan annotation.** mocha's Makefile annotates `ISA_V_Plan.hjson` with the IMC report through dvplan. This becomes a later step after [`coverage`](../steps/coverage.md), which already writes the report data dvplan reads. dvplan must be on the path: steps don't fetch from the network.
- **More of Verilator's coverage.** A Verilator job reports the covergroup bins that can be written as cover properties (see [instrument](../steps/instrument.md#what-is-not-rewritten)): no crosses or transition bins. Verilator's own line, branch and toggle coverage is not collected.
- **Sharing the filelist between simulators.** The jobs of a design share `model` and `engine` through the cache, but each runs `filelist` in its own directory.
- **Other reference models.** Sail is built as the CHERI model only.
- **Other simulators**, such as VCS, with URG as its coverage reporter.
- **Parallel runs.** `testrig.py -j` starts several sets of processes. In doris these are several run steps in one job, limited by the Xcelium [licence pool](../running/index.md#resource-pools).
- **Checking more of the run.** The simulator log is not scanned, and a minimum number of tests is not enforced (see [what `passed` means](../steps/run.md#what-passed-means)). [Fail patterns](../architecture/steps.md#completion-and-verdict) are built and are the way in: the `run` step has none yet.
- **Coverage across runs.** See [Open questions](index.md#open-questions).

## Lint

- **Other linters**, such as other commercial tools.
- **An exact list of the tops that use a design**, and one report row for a design across its contexts (see [De-duplicating shared IP](selection.md#de-duplicating-shared-ip)).
- **Waived messages in the result**, kept and marked, for linters that report them.

## Synthesis

Design Compiler, in full and GTECH variants.

- DC is driven by `run-syn.tcl`, which doris embeds (see [Tool scripts](tools.md#tool-scripts)).
- `parse-syn-report.py` is ported to Rust as the synthesiser's parse function.
- The GTECH run is a [variant](configuration.md#variants) of the design's one synthesis config, not a second config with overrides.
- DC licences are a [resource pool](../running/index.md#resource-pools).
- The DC run and the parsing of its reports are children of one [cache unit](../architecture/steps.md#cache-units), so the raw logs are not cached. Cache units are built, and this is the first flow to use one.
- The result holds area by module to the configured depth, timing per path group, and the stage reached.

## CDC and RDC

Built with Meridian CDC and Meridian RDC, each its own capability on one plugin interface, `crossing-checker`.

- **A full chip.** Run CDC and RDC on a full chip, such as `chip_earlgrey_asic`, to learn the `resources` a chip check needs, and exercise `parameters`, `reset_scenarios`, `waves` and a project's own `script` along the way.
- **Constraints shared with synthesis.** CDC, RDC and synthesis read the same SDC files. They belong in the design file, once, rather than in each flow's config. OpenTitan's RDC config names only `chip_earlgrey_asic.sdc`, without the `ot.sdc_setup.tcl` its CDC config reads first, which the SDC needs.
- **Saved databases between stages.** If Meridian can save and restore its database, the check could be split so that a change to a waiver runs only the stage that applies waivers and reports, not the whole analysis. As a [cache unit](../architecture/steps.md#cache-units), the databases would not be cached.
- **Per-module reports**, as OpenTitan's RDC script writes them for each of its `modules`.
- **Other checkers**, such as a structural CDC check of the synchronizer cells on an open-source netlist, as a second CDC checker.

## Formal

The first [property verification flow](../flows/formal.md) runs a single
SystemVerilog source with SBY or JasperGold. Future work includes multi-file
designs, prover plugins, connectivity checks from CSV and expected failures.
