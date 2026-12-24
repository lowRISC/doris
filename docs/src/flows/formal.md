<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Formal

Use `formal` to prove named assertions and check that the cases they describe
are reachable. Doris creates one job per design and prover. Version 0 is
experimental. The config (`dv/formal/0`) and result (`dv/formal-result/0`)
formats can change.

## Try the FIFO example

The FIFO stores two eight-bit words. At each rising edge, synchronous
reset empties the queue and takes priority over both requests. Otherwise
the FIFO accepts a push if it has space and a pop if it has data, using
the occupancy at the start of the cycle.

If both requests arrive together, an empty FIFO accepts only the push,
a full FIFO accepts only the pop, and a FIFO holding one word replaces
that word after presenting it for the pop. The output is meaningful only
while the FIFO holds data.

The FIFO uses a circular buffer. A separate reference queue shifts words
and predicts accepted transfers from the input requests.

| Assertion      | What must hold after reset                                        | Cover            | Scenario                            |
| -------------- | ----------------------------------------------------------------- | ---------------- | ----------------------------------- |
| `no_overflow`  | A full FIFO blocks writes                                         | `push_full`      | Push while full                     |
| `no_underflow` | An empty FIFO blocks reads                                        | `pop_empty`      | Pop while empty                     |
| `occupancy`    | The level and flags match the reference queue                     | `exchange`       | Push and pop with one word stored   |
| `ordering`     | The oldest word is at the output and any second word is preserved | `distinct_words` | Pop with two different words stored |

From the top of a Doris checkout, put the built `doris`, SBY with
`--live jsonl` support, Yosys, `yosys-smtbmc` and Z3 on your path.

```sh
work=$(mktemp -d)
cp -R tests/formal/hw tests/formal/project.hjson "$work/"
doris -C "$work" validate
doris -C "$work" check formal fifo
doris -C "$work" plan formal fifo
doris -C "$work" run formal fifo
doris -C "$work" report formal
```

`plan` previews the two steps. Add `-v` to see the command and files.
`setup` stages the design and generates the prover script. `prove` runs
the prover and reads the individual results. Both steps run afresh every
time. To inspect just the inputs, use `run formal fifo --until setup`.
This leaves every property unchecked and marks the report partial.

After a full run open `$work/scratch/doris/formal/fifo@sby/report.html`.
The adjacent `result.json` should show four assertions as `proven` and
four covers as `covered`. Each trace path is relative to the job's
`prove/` directory. Use `--debug` on the run to keep all intermediate files.

## See a counterexample

In the temporary copy, allow a push even when the FIFO is full.

```sh
sed 's/push && !full/push/' tests/formal/hw/fifo.sv > "$work/hw/fifo.sv"
doris -C "$work" run formal fifo
```

Expect exit code 1 and a counterexample for `no_overflow`. Open
`$work/scratch/doris/formal/fifo@sby/prove/traces/no_overflow.vcd`
in a waveform viewer. Look for two accepted pushes followed by a cycle
with `full`, `push` and `write_en` all high.
Restore the original with `cp tests/formal/hw/fifo.sv "$work/hw/"`.

## Configure a design

List the design file and the formal config in the project's `configs`.
Set `top` in `design.hjson` to the module name. Save this as `formal.hjson`
next to the source.

```hjson
{
  schema: dv/formal/0
  tool: { prover: "sby" }
  source: fifo.sv
  clock: clk
  jasper_reset: reset
  assertions: ["no_overflow", "no_underflow", "occupancy", "ordering"]
  covers: ["push_full", "pop_empty", "exchange", "distinct_words"]
}
```

Use one self-contained `.sv` file relative to the config, a single clock,
and simple identifiers for the top, clock and property labels. List every
assertion and cover at the top level. Both lists must be nonempty and
labels must be unique across them. The label lists specify which results
Doris expects. The SystemVerilog defines the actual properties and any
assumptions. Check that each cover exercises the intended condition.

The optional `timeout` limits the prove step and defaults to `"180s"`.
The config also accepts `tags` and `resources`. Set a default prover in
`tool.formal` in the project or select both with
`tool: { prover: ["sby", "jaspergold"] }` in the formal config.

## Select SBY or JasperGold

The example defaults to SBY. To make both tools available, copy the
original design and list both provers in the copy. For JasperGold you
need a licensed installation with `jg` on your path.

```sh
both=$(mktemp -d)
cp -R tests/formal/hw tests/formal/project.hjson "$both/"
sed 's/"sby"/["sby", "jaspergold"]/' tests/formal/hw/formal.hjson > "$both/hw/formal.hjson"
doris -C "$both" run formal fifo --tool sby
doris -C "$both" --set pools.jaspergold=1 run formal fifo --tool jaspergold
```

Omit `--tool jaspergold` from the last command to run both. Each job
writes its own `result.json` and `report.html` under
`$both/scratch/doris/formal/` in `fifo@sby` or `fifo@jaspergold`.
The JasperGold job holds one `jaspergold` resource during proof.

## What qualifies as a pass

SBY runs SMTBMC with Z3 in `prove` and `cover` modes at depth six.
An assertion needs a completed proof by induction. Each cover needs
a witness within the search bound. A missing witness leaves the cover
unchecked.

SBY uses the clock and initial state in the RTL. The FIFO checker waits
until a synchronous reset has occurred. JasperGold uses the configured
clock, the optional active-high `jasper_reset` signal for reset analysis
and `prove -all`. Without that signal Doris uses `reset -none`.
The example specifies `jasper_reset: reset` so JasperGold starts from
the empty queue. The FIFO checks make no assumptions about push, pop or
input data.

An unreachable or undetermined property blocks a pass, as does any
missing result. A failed assertion has a counterexample. A tool or
parsing error gives no proof credit.

These are built-in drivers. This version has no FuseSoC file list,
multi-clock support, custom reset sequences, waivers or connectivity checks.
