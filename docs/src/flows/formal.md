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

`plan` previews the steps. Add `-v` to see their commands and files.
`script` stages the design and writes the script supplied by the plugin.
SBY runs `prove` and `cover` independently. JasperGold runs one `prove`
command. Once all commands complete, `results` reads their reports through
the plugin, collects traces and checks every expected property. All steps
run afresh. To inspect the inputs alone, use `run formal fifo --until script`.
This leaves every property unchecked and marks the report partial.

After a full run open `$work/scratch/doris/formal/fifo@sby/report.html`.
The adjacent `result.json` should show four assertions as `proven` and
four covers as `covered`. Each trace path is relative to the job's
`results/` directory. Use `--debug` on the run to keep all intermediate files.

### Change the SBY cover search

To give the solver twelve steps to reach a cover point, update the temporary
copy of `formal.hjson`. Preserve the existing JasperGold options in `tools`.

```sh
sed 's/tools: {/tools: { sby: { cover_depth: 12 },/' tests/formal/hw/formal.hjson > "$work/hw/formal.hjson"
doris -C "$work" check formal fifo
doris -C "$work" run formal fifo --tool sby --debug
grep 'depth' "$work/scratch/doris/formal/fifo@sby/script/job.sby"
```

The script should contain `prove: depth 6` and `cover: depth 12`.
The example already reaches all four targets at the default bound. A deeper
search allows a later witness. It does not strengthen the induction proof.
Restore the default with `cp tests/formal/hw/formal.hjson "$work/hw/"`.

## See a counterexample

In the temporary copy, allow a push even when the FIFO is full.

```sh
sed 's/push && !full/push/' tests/formal/hw/fifo.sv > "$work/hw/fifo.sv"
doris -C "$work" run formal fifo
```

Expect exit code 1 and a counterexample for `no_overflow`. Open
`$work/scratch/doris/formal/fifo@sby/results/traces/no_overflow.vcd`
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
  tools: { jaspergold: { reset: "reset" } }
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

The optional `timeout` limits each prover command and defaults to `"180s"`.
The config also accepts `tags` and `resources`. Set a default prover in
`tool.formal` in the project or select both with
`tool: { prover: ["sby", "jaspergold"] }` in the formal config.

A resource setting applies to the jobs that have that step. For example,
when both provers are configured, the following entry reserves two threads
for SBY's cover search. JasperGold has no separate cover step.

```hjson
resources: { "cover@sby": { threads: 2 } }
```

## Select SBY or JasperGold

The example defaults to SBY. To make both tools available, copy the
original design and list both provers in the copy. For JasperGold you
need a licensed installation with `jg` on your path.

```sh
both=$(mktemp -d)
cp -R tests/formal/hw tests/formal/project.hjson "$both/"
```

In `$both/hw/formal.hjson`, replace the `tool` line with

```hjson
tool: { prover: ["sby", "jaspergold"] }
```

Run the two jobs separately with

```sh
doris -C "$both" run formal fifo --tool sby
doris -C "$both" --set pools.jaspergold=1 run formal fifo --tool jaspergold
```

Omit `--tool jaspergold` from the last command to run both. Each job
writes its own `result.json` and `report.html` under
`$both/scratch/doris/formal/` in `fifo@sby` or `fifo@jaspergold`.
Only the JasperGold command holds a `jaspergold` slot. Analysis,
elaboration, proof and trace export share a live session. When a failed
command reports FlexNet licence exhaustion on stdout or stderr, the usual
[licence policy](../running/index.md#waiting-for-licences) applies.

## What qualifies as a pass

SBY runs SMTBMC with Z3. The proof base case has a fixed depth of six.
The cover search defaults to depth six. To search further for witnesses, set
`tools: { sby: { cover_depth: 12 } }` in the formal configuration.
Use a positive integer from 1 to 4294967295. Only the cover bound changes. Larger bounds
can substantially increase runtime and memory use.

An assertion needs a completed proof by induction. Each cover needs
a witness within the search bound. A missing witness leaves the cover
unchecked.

SBY uses the clock and initial state in the RTL. The FIFO checker waits
until a synchronous reset has occurred. JasperGold uses the configured
clock, the optional active-high `tools.jaspergold.reset` signal for reset analysis
and `prove -all`. Without that signal Doris uses `reset -none`.
The example sets the signal to `reset` so JasperGold starts from
the empty queue. The FIFO checks make no assumptions about push, pop or
input data.

An unreachable or undetermined property blocks a pass, as does any
missing result. A failed assertion has a counterexample. A tool or
parsing error gives no proof credit.

Both tools implement the `formal-prover` plugin interface. This version has no FuseSoC file list,
multi-clock support, custom reset sequences, waivers or connectivity checks.
