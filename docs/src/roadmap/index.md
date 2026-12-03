<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Roadmap

This part lists what is designed but **not built**. Nothing in it works today. What is built is described in the rest of this book, and [Architecture](../architecture/index.md#what-is-built) has a summary of it.

The pages describe planned behaviour in the present tense, as a design does. The design can still change before it is built. When something here is built, it moves to the main parts in the same change.

## Flows

doris starts with TestRIG and lint, adds CDC and RDC, and then two more flows, one at a time. UVM simulation is not planned.

| Flow                       | Tools                                 | Status                                                              |
| -------------------------- | ------------------------------------- | ------------------------------------------------------------------- |
| TestRIG                    | Xcelium, Verilator, Sail              | Built. [Outstanding](flows.md#testrig): dvplan annotation, and more |
| Lint                       | Verilator, Verible, slang, AscentLint | Built. [Outstanding](flows.md#lint): other linters, and more        |
| Synthesis                  | Design Compiler (full and GTECH)      | [Planned](flows.md#synthesis)                                       |
| CDC                        | Meridian CDC                          | Built. [Next](flows.md#cdc-and-rdc): a full chip                    |
| RDC                        | Meridian RDC                          | Built. [Next](flows.md#cdc-and-rdc): a full chip                    |
| Formal (FPV, connectivity) | JasperGold                            | [Planned](flows.md#formal)                                          |
| UVM simulation             | VCS, Xcelium                          | Not planned                                                         |

## Outstanding, by area

| Area                                            | Not built                                                                                                                             |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| [Flows](flows.md)                               | Synthesis, formal. CDC and RDC on a full chip. dvplan annotation, a second reference model                                            |
| [Configuration](configuration.md)               | More project and design keys, variants, JSON Schema, YAML, `doris convert`                                                            |
| [Selecting jobs](selection.md)                  | The `package` and `variant` attributes, metrics of a run of several flows, `doris tops` and `doris ip`                                |
| [Vendored IP](vendoring.md)                     | Origins from lock files, package names and manifests, vendoring in doris                                                              |
| [Settings](settings.md)                         | `dirs.work`, `dirs.cache` and `output.*`, and limits on more keys                                                                     |
| [Tool capabilities](tools.md)                   | Flows as plugins, distributing plugins, flows registered in one place, options checked against steps, more capabilities, tool scripts |
| [Step model](steps.md)                          | Normalised exports, enforcement on a remote machine, flows that use more of the model                                                 |
| [Profiling resources](profiling.md)             | Thread sweeps, and `doris resources --write`                                                                                          |
| [Cache](cache.md)                               | Keys on the build, include files, a file index, blobs, a shared cache                                                                 |
| [Results](results.md)                           | Waived messages, formats for the planned flows, published schemas, Markdown                                                           |
| [Scheduling and remote execution](launchers.md) | A separate executor interface, logs on the terminal, remote executors                                                                 |

## Goals still to meet

- **A launcher interface** that [allows remote backends](launchers.md). Shared resources, such as licences, threads and memory, are already [modelled by the scheduler](../running/index.md#resource-pools).
- **JSON Schema** for every config and result format, so editors can validate and autocomplete.

## Milestones

Each milestone ends with something that runs. No dates are set. Four are done: TestRIG with Xcelium, Verilator and Sail; TestRIG coverage; lint with Verilator, Verible and slang from native configs; and AscentLint as a fourth linter, checked against its own report on a real run.

1. **dvplan annotation** as a step after TestRIG's `coverage`.
2. **Synthesis with Design Compiler.** DC as a synthesiser with an embedded `run-syn.tcl`, `parse-syn-report.py` ported to Rust, the GTECH variant, and a `dc` licence pool.
   - Done when: area and timing are validated against DC's own reports.
3. **CDC and RDC** with Meridian: built, with a run script made from typed config and OpenTitan's configs translated.
   - Next: a full chip.
4. **Formal** with JasperGold, including connectivity checks from CSV.

## Validating a flow

- **A flow's results are validated directly.** doris's parsed results are checked against the tools' own reports, and against small designs with known, seeded findings.

## Open questions

- **Coverage across runs.** The likely rule: runs whose input artefacts are identical and that differ only in seed can have their coverage merged. Where merged coverage is stored is not designed.
- **Tool scripts.** How much of a tool's script, such as `run-syn.tcl`, a project may replace, and how partners point at foundry libraries. The answer depends on the tool, so it is decided when each tool's plugin is written.
- **Flow options on the command line.** `--replay`, `--tests` and `--seed` belong to TestRIG but sit on the shared `plan` and `run` commands. How a flow's own options are attached once there are many flows is not designed.
- **De-duplicating shared IP.** Planning each shared IP once per top depends on cache keys being quick to compute. If they are not, shared IP may be run once in a neutral context instead (see [De-duplicating shared IP](selection.md#de-duplicating-shared-ip)).
- **Default settings values.** The defaults in [Settings](../running/settings.md#keys) are placeholders to be agreed.
