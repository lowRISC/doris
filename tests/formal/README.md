<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Formal flow tests

The [user guide](../../docs/src/flows/formal.md) uses this example.
`cargo test --workspace` checks result parsing without external provers.
To exercise the CLI, set a fresh private output directory for each run.

```sh
export DORIS_TEST_OUTPUT=$(mktemp -d)
DORIS_TEST_PROVER=sby cargo test -p doris --test formal -- --ignored
```

For a licensed installation repeat with a new directory and
`DORIS_TEST_PROVER=jaspergold`. The tests keep logs and waveforms in
the output directory. Keep them private.

The FIFO must prove all four assertions and reach all four covers.
The tests then remove the full and empty guards separately, break the
level update and reverse the output selection. Each run must exit 1
with a counterexample trace for the expected assertion.
