<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# API documentation

The API documentation is generated from the Rust source with rustdoc, and is published with this book:

**[doris API documentation](../api/doris/index.html)**

It covers every module, type and function of the crate, private items included, since doris is a binary and has no public library interface. Start from the module list, or from these:

| Item                                                           | Is                                            |
| -------------------------------------------------------------- | --------------------------------------------- |
| [`step::Step`](../api/doris/step/struct.Step.html)             | One step of a job, as a flow plans it         |
| [`step::Invocation`](../api/doris/step/struct.Invocation.html) | One program and how to start it               |
| [`flows::Job`](../api/doris/flows/trait.Job.html)              | What every flow's job provides                |
| [`tools`](../api/doris/tools/index.html)                       | The capability traits, and tools from plugins |
| [`config`](../api/doris/config/index.html)                     | The config file types                         |
| [`cache`](../api/doris/cache/index.html)                       | Cache keys and entries                        |
| [`gc`](../api/doris/gc/index.html)                             | GC roots and collection                       |

[Code layout](architecture.md) explains how the modules fit together.

The link above works on the published site and in a `nix build .#docs` build. In a local `mdbook serve` preview, build the API documentation yourself:

```sh
cargo doc --no-deps --document-private-items --open
```
