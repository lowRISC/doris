<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# cdc and rdc

Runs a crossing checker on the run script. Used by [CDC and RDC](../flows/crossing.md), where its outcome is the result. The step is named after the flow: `cdc` in a CDC job and `rdc` in an RDC job.

|                |                                                                                                                   |
| -------------- | ----------------------------------------------------------------------------------------------------------------- |
| **Depends on** | [`filelist`](filelist.md) (the sources), [`flatten`](flatten.md) (the list naming them) and [`script`](script.md) |
| **Runs in**    | `cdc/` or `rdc/`                                                                                                  |
| **Outputs**    | `reports/`, `stdout.log`, and `findings.json`: what the checker found, parsed from its report and log             |
| **Timeout**    | `timeout` from the config. None by default                                                                        |

| Checker       | Command                              | Keyed by the version printed by              | Report                    | Log                               |
| ------------- | ------------------------------------ | -------------------------------------------- | ------------------------- | --------------------------------- |
| `meridiancdc` | `mcdc -i ../script/run.tcl [<args>]` | `mcdc -version`, the line `Meridian CDC ...` | `cdc/reports/cdc.new.rpt` | `cdc/mcdc.log`, else `stdout.log` |
| `meridianrdc` | `mrdc -i ../script/run.tcl [<args>]` | `mrdc -version`, the line `Meridian RDC ...` | `rdc/reports/rdc.new.rpt` | `rdc/mrdc.log`, else `stdout.log` |

`<args>` is `tools.<checker>.check.args`. With the config's own `script`, `-i` names it, and the environment has what OpenTitan's scripts read (see [A project's own script](../flows/crossing.md#a-projects-own-script)). Each run holds one licence from the checker's [resource pool](../running/index.md#resource-pools). `reports/` is made before the checker starts, so it is there even if the checker stops early.

**The cache key** covers the sources and the filelist, the run script, every file the config names (constraints, environment files, configuration scripts, waivers, reset scenarios, and `reads`), the checker's version and its plugin.

## The parsed findings

When the checker has run, doris parses its reports and log once, in-process, into `findings.json`. A report's summary, between `Summary of Policy: <POLICY>` and `Rule Details of Policy: <POLICY>`, gives each rule's category, from its section (`SDC_ENV_LINT`, `M?DC_SETUP_CHECKS`, `M?DC_ANALYSIS_CHECKS`), and level, from the group within it (`ERROR`, `WARNING`, `REVIEW`, `INFO`), with its counts. A group within a level, such as RDC's `E_RST_METASTABILITY`, holds rules of its own, one per reset scenario. The rules and their waived counts are read from `reports/<kind>.all.rpt`, and the findings from the details of `reports/<kind>.new.rpt`: rows that start with a rule and its `RuleDataId`, all the rows of one id being one violation. A rule listed under two levels has the first, the higher, and the counts of both. The log's errors and warnings come first, with the category `flow`.

## What `passed` means

See [the flow's page](../flows/crossing.md#what-passed-means).

## To check by hand

Compare each rule's `new` count with the number of its violations in `result.json`, as on [the flow's page](../flows/crossing.md#checking-a-run-by-hand), and read the reports in `reports/`.
