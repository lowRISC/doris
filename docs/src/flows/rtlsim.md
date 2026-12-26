<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# RTL simulation

Use `rtlsim` for a self-checking SystemVerilog testbench that terminates on its own.
One job builds one snapshot per design and simulator. Each test and seed runs
in its own directory and reads that snapshot. The scheduler can run the cases
concurrently.

RTL simulation is at version 0, which is experimental. Configs use the
schema `dv/rtlsim/0` and results use `dv/rtlsim-result/0`. Version 0 has no
compatibility guarantee, so the configuration format, commands and result
format can change in any release.

## Try the FIFO example

This quick start runs the `capacity` test on the `fifo` example design with
Verilator and seed 42. Run the commands from the top of a Doris source
checkout, with Doris, FuseSoC and Verilator on your `PATH`. They copy the
example project into a fresh directory, preview the case, run it and report
the results.

```sh
work=$(mktemp -d)
cp -R tests/rtlsim/hw tests/rtlsim/project.hjson "$work/"
doris -C "$work" plan rtlsim fifo --tool verilator --test capacity --seed 42
doris -C "$work" run rtlsim fifo --tool verilator --test capacity --seed 42
doris -C "$work" report rtlsim
```

The run executes one case, `run-capacity-42`. Its record is
`$work/scratch/doris/rtlsim/fifo@verilator/result.json`. The case's
`stdout.log` and `stderr.log` are inside `run-capacity-42`. `stdout.log`
should contain `DORIS PASS capacity 42 11` exactly once, on its own line.
Other lines, such as the Verilator summary, may also appear.

### Collect code coverage for two seeds

Continue with the temporary project above. Use Verilator with line, branch,
toggle and FSM coverage support, such as 5.054. The example has no covergroups,
so request code coverage only. Leave out `--seed` to use the configured seeds
7 and 19. Run from the same checkout root.

```sh
sed 's/dut: {/dut: { coverage: { code: true },/' tests/rtlsim/hw/rtlsim.hjson > "$work/hw/rtlsim.hjson"
doris -C "$work" run rtlsim fifo --tool verilator --test capacity
job="$work/scratch/doris/rtlsim/fifo@verilator"
cat "$job/coverage/summary.json"
```

Find the two cases in the summary. Each should have 11 checks. Compare
`run-capacity-7/coverage.dat` and `run-capacity-19/coverage.dat` with
`merge/code.json`. A point hit by both cases contributes once to the merged
hit count. The earlier run with seed 42 is outside this selection.
See [Coverage](#coverage) for the available metrics and their limits.

## Configure the design

Save the following as `rtlsim.hjson` under the design and include its path in the project file’s `configs` list.

```hjson
{
  schema: dv/rtlsim/0
  tool: { simulator: "verilator" }
  dut: { core: "demo:dv:capacity", top: "tb" }
  timeout: "60s"
  tests: [
    { name: "capacity", seeds: [7, 19], checks: 11 }
  ]
}
```

The `simulator` role can also come from `tool.rtlsim` in the project file.
The core's default target provides the testbench sources. The flow accepts
`dut.defines`, `dut.parameters`, `dut.waves`, `tags`, `resources` and tool options.
External DPI sources and `dut.test` are unsupported.
Bind one simulator or use `tool: { simulator: ["verilator", "xcelium", "vcs"] }`
to create three jobs. Each tool must be available in the execution environment.
The VCS plugin builds SystemVerilog with optional UVM 1.2 and stores the
executable and its companion files together. It requires a compatible shell and host compiler
toolchain. Its plugin has no wave recording support. Xcelium and VCS hold a
licence resource during both build and run. Allow time for licence checkout.

Test names are unique, nonempty and contain only ASCII letters, digits or
underscores. Each test requires a positive check count and a `seeds` field.
Give either a nonempty list of distinct seeds from 1 through 2147483647 or
the string `"none"` for a seedless test. Zero can request a random seed
and larger values can overflow a signed bench integer. A missing or null
`seeds`, an empty or mixed list and a numeric string are errors. The optional
timeout applies to each case.

A seedless test runs one case and supplies no seed to the bench or the
simulator. This describes the request only. A simulator may still initialize
its own random number generator, so a seedless case need not be
deterministic. A configuration with any seedless test can't set free-form
`run.args` for its simulators, because they could supply a seed. Doris rejects
such a configuration before planning, whichever tests are selected.

## Running a case

Run a configured IP directly. For example, run the capacity test on the
`fifo` design with Verilator and seed 42.

```sh
doris run rtlsim fifo --tool verilator --test capacity --seed 42
```

This runs one case, `run-capacity-42`. Use `--tool xcelium` or `--tool vcs`
when the design binds that simulator. Omit `--tool` to run every configured
simulator, or omit `--test` to run every configured test.

`--seed N` replaces the seed list of each selected numeric test for this
invocation only. Choose one number from 1 through 2147483647. It can be absent
from the configuration. Omit `--seed` to use each test's configured seeds.
A selected seedless test keeps its single case and still runs without a seed.
When every selected case is seedless, Doris rejects `--seed` before running any
job and names the seedless tests and their designs.

For example, suppose the `demo` design declares a seedless `reset` test and a
`traffic` test with seeds 7 and 19. `doris run rtlsim demo --tool verilator`
runs `run-reset`, `run-traffic-7` and `run-traffic-19`. With `--seed 42` it
runs `run-reset` and `run-traffic-42`. With `--test reset --seed 42` Doris
refuses before any job runs.

Per-step resource settings are keyed by the exact step name. Suppose
`capacity` lists seed 7 and the configuration declares settings under the
resources key `run-capacity-7`. An override with `--seed 42` runs step
`run-capacity-42`. When 42 is absent from the configuration, no
`run-capacity-42` resources key exists. Settings are not inherited from
`run-capacity-7` or from any other step. The step runs with the tool defaults,
which for Verilator here means `threads=1`.
To give seed 42 its own settings, add 42 to the test's configured seeds and
declare settings under the exact resources key `run-capacity-42`. Configured
seeds also run by default, so seed 42 then runs whenever `--seed` is omitted.
A seedless test has the single resources key `run-NAME`, for example
`run-reset`. Check the resources each step gets with `plan -v`.

```sh
doris plan -v rtlsim fifo --tool verilator --test capacity --seed 42
```

You can omit the flow name when all selected jobs are RTL simulations.
You can also name a job directly.

```sh
doris run fifo --test capacity --seed 42
doris run rtlsim/fifo@verilator --seed 42
```

Every selected design must have a test with the exact name you give.
Doris checks this before running any job. With a TestRIG job in the selection,
`--seed` applies only to TestRIG. The [CLI reference](../reference/cli.md)
describes mixed selections.

To preview the cases without running them, replace `run` with `plan`.
After a run, use `report` to see the results.

```sh
doris plan rtlsim fifo --tool verilator --test capacity --seed 42
doris report rtlsim
```

After the common filelist, flatten, optional instrument and build steps, each
numeric `run-NAME-SEED` step passes `+doris_test=NAME` and `+doris_seed=SEED`
to the bench. The same value sets the simulator's native random seed. A
seedless `run-NAME` step passes only `+doris_test=NAME` and requests no native
seed. A seedless bench must reject an unexpected `+doris_seed`. Reserve the
`+doris_` prefix for this protocol. The bench decides how the seed affects
stimulus.

| Simulator | Native argument for seed 7 |
| --------- | -------------------------- |
| Verilator | `+verilator+seed+7`        |
| Xcelium   | `-svseed 7`                |
| VCS       | `+ntb_random_seed=7`       |

Do not set a second seed through the tool's run arguments. Explicit conflicts
are rejected during planning. The random sequences may differ across tools.
For repeatability keep the simulator version, inputs, test and seed fixed.

Count comparisons as they complete. After all comparisons succeed print one
line on stdout, for example `DORIS PASS capacity 7 11`, and exit zero. A seedless test prints
`none` as its seed, for example `DORIS PASS reset none 4`. Use
`DORIS FAIL` followed by a reason for a failed check. The judge scans both
streams for conflicting protocol lines and known diagnostics. A missing,
duplicate or mismatched completion fails the step. An unexplained nonzero
exit is a step error. A bench is responsible for surfacing every failing
check through this protocol. The judge cannot infer that a comparison ran.

## Coverage

Opt in under `dut`. A Verilator example requesting both kinds is

```hjson
dut: {
  core: "demo:dv:capacity"
  top: "tb"
  coverage: { functional: true, scopes: ["capacity"], code: true }
}
```

This example requires a covergroup in the capacity module. The unmodified
FIFO has none. For that fixture use `coverage: { code: true }`. With
`functional: true`, the existing Verilator instrumentation rewrites supported
module covergroup bins. The `scopes` list selects functional coverage only.
Missing scopes, unsupported constructs listed by the instrumenter and empty
functional summaries prevent a successful collection. Each
`report-run-TEST-SEED` uses the simulator's default reporter. Xcelium uses
IMC for functional summaries and retains separate case databases.

Verilator code coverage enables line, branch, toggle and FSM instrumentation.
Use a version with all four flags (tested with 5.054). Counts describe native
coverage points for the compiled snapshot, including any bench logic.
A metric without emitted points is absent. It has no measured denominator.
The `merge` step combines only the selected cases of one build. It checks
the complete native point keys before adding counts and writes
`merge/merged.dat` and `merge/code.json`. Each run retains its own
`coverage.dat`. IMC merging and VCS coverage are unavailable.

A successful collection writes `coverage/summary.json` and a `coverage` object
in the job result. Each observation names its case, seed and check count.
When reading a Verilator result, Doris checks that the merged report and
each case have the same metrics, functional scopes and denominators. Each
merged hit count must be at least the highest individual count and at most
the sum across cases. These checks catch contradictory summaries. Use the
native databases to establish exactly which points overlap.
`merged` is null without a merged database. A zero hit count is a measurement.
A missing report is not. Inspect the current result before using files left
by earlier selections or partial runs. Consumers that validate exact step or
field lists must support these additional records before ingesting covered
runs. The collection makes no decision about requirement satisfaction.

## UVM and cocotb

With `dut.uvm: true`, Verilator, VCS and Xcelium select the case by
`+UVM_TESTNAME`. VCS adds `-ntb_opts uvm-1.2` to UVM builds. Set a default timescale in
`vcs.build.args` if the testbench declares one and the UVM package has none.
Set `UVM_HOME` for Verilator. Emit the usual completion
line, plus one zero summary each for `UVM_ERROR` and `UVM_FATAL`. Any
error or fatal diagnostic still fails the case. Zero counts of caught or
demoted UVM errors and fatals are allowed separately. They do not satisfy
the two required summary counts.

For a single cocotb 1.9 Python module on Linux, set `cocotb: "bench.py"`
beside `dut` in the flow config. The path is relative to that file.
Use Verilator, set `dut.top` to the module driven by Python and use the
decorated test function name as the Doris case name. Use numeric seeds.
The pilot excludes UVM and wave recording in this mode.

```sh
export COCOTB_ROOT="$(cocotb-config --prefix)/cocotb"
export LIBPYTHON_LOC="$(cocotb-config --libpython)"
doris run rtlsim fifo
```

The standard completion protocol still applies. The simulation must also
produce a fresh `results.xml` with one passing test matching the Python
module, function and random seed. Python cases rerun even if a previous
run passed, since imported helpers may have changed. The simulator build
is shared.

## Reading results

Under the project's work directory, `rtlsim/fifo@verilator/result.json` records
the requested cases, tools, revision when available, and individual outcomes
and cache flags in `dv/rtlsim-result/0`. Keep each run's `stdout.log` and
`stderr.log` with that file. Each case records exactly its `name`, its `seed`
as a number or `"none"`, and its required `checks`. The result field
`"seed_policy": "per_case"` records that the planner requested matching native
and bench seeds for each numeric case and neither for a seedless case. It
describes the planned request, not an observed launch. Doris refuses results
without this field, with the earlier `native_seed` field, or with cases that do
not form one contiguous group per test. Read older results with the Doris
release that wrote them. The check counts in the result are requirements.
The completion lines record what the bench reported.

A successful `--until build` says only that the selected steps succeeded.
Check `until` and the full step list before counting completed tests. Use
`--rerun` when fresh execution is required. Save the result and logs before
running another configuration in the same job directory.
