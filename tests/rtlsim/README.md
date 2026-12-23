<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# RTL simulation tests

These notes are for Doris developers. The user guide is
`docs/src/flows/rtlsim.md`.

`hw/` and `project.hjson` form the example project used by the user guide's
quick start. Keep the guide and the fixture in step.

## Default tests

```sh
cargo test -p doris
```

This runs the RTL simulation tests that need no external tools. The RTL
simulation tests that trace processes or launch simulators are ignored by
default.

## Simulation and trace tests

These tests have the following requirements.

- Linux with `strace` installed and permission to trace child processes.
- FuseSoC on `PATH`.
- Verilator on `PATH`.
- For VCS or Xcelium, that simulator on `PATH` with a licence available.
  VCS also needs a compatible shell and host compiler toolchain.

Run them in a single invocation.

```sh
export DORIS_TEST_OUTPUT="$(mktemp -d)"
DORIS_TEST_SIM=verilator cargo test -p doris --test rtlsim -- --ignored --test-threads=1
```

`DORIS_TEST_SIM` selects the simulator for the simulator-specific tests. Set
it to `vcs` or `xcelium` to check another simulator. The same invocation also
runs standalone tests that always use Verilator and the routing fixture, so
Verilator is required for every choice of simulator.

`--test-threads=1` stops the simulations and traces from competing with each
other.

Set `DORIS_TEST_OUTPUT` to the absolute path of a new directory that only you
can read. The tests keep command logs and process traces there. Treat those
files as private, because command arguments can include local paths. Do not
commit or share them.
