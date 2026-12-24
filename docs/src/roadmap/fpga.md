<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# FPGA

The FPGA flow builds a design for an FPGA board and runs its tests on a board connected to the machine doris runs on, from the developer's working tree.

doris knows nothing about any particular FPGA, board or vendor tool. The flow is a chain of small steps, each a command the project gives: building the bitstream, building the test software, loading the board and running the tests. Each step is cached by itself where it can be, so changing a test rebuilds only the test software, and running the tests again rebuilds nothing. A project uses only the steps its board and tests need.

## The steps

```mermaid
flowchart LR
    bitstream["<b>bitstream</b><br/>synthesis, place and route"]
    splice["<b>splice</b><br/>memory contents into<br/>the bitstream"]
    software["<b>software</b><br/>test binaries"]
    program["<b>program</b><br/>load the board"]
    test["<b>test</b><br/>run the tests"]

    bitstream --> splice --> program --> test
    software --> splice
    software --> test
```

| Step        | Does                                                                                                     | Produces       | Cached                    |
| ----------- | -------------------------------------------------------------------------------------------------------- | -------------- | ------------------------- |
| `bitstream` | Builds the bitstream from the design                                                                     | `bitstream/`   | By its inputs             |
| `software`  | Builds what the tests run on the board                                                                   | `software/`    | By its inputs             |
| `splice`    | Puts memory contents, such as a boot ROM, into a built bitstream, without building it again              | `splice/`      | By the two steps it reads |
| `program`   | Loads the bitstream onto the board                                                                       | Nothing        | Never                     |
| `test`      | Runs the tests on the board, with the software                                                           | `results/`     | Never                     |

Every step is optional, but a job needs at least `test`. A step that isn't configured isn't there, and the steps after it read what the config gives instead:

- **No `bitstream`**: the board is loaded from a bitstream file the config names, such as one CI built.
- **No `software`**: the tests need nothing built, or build it themselves.
- **No `splice`**: `program` loads the bitstream as it was built. With `splice`, a change to the boot ROM rebuilds the software and splices it in, which takes seconds where a new bitstream takes hours.
- **No `program`**: the board keeps whatever it has, as for a board that loads itself at power-on.

There is one job per design and board, `fpga/<design>@<board>`.

## Caching

A step that builds something is cached by the content of its **inputs**: the files and directories of the repository the config lists for it, or the sources of the design's FuseSoC core, from a [filelist](../steps/filelist.md) step. It also keys its command and the steps it reads. doris can't see what a project's command reads, so the inputs are the config's promise: a file the command reads that isn't an input doesn't rebuild the step when it changes. A build step given no inputs runs every time.

`program` and `test` are never cached. What they act on, the board, isn't something doris can key.

## The board

The board is a [resource pool](../running/index.md#resource-pools) named after it, such as `cw340`, of one board unless the settings say there are more. `program` and `test` hold the board together, from the start of loading it to the end of the tests, so two jobs never load one board between each other's steps. The build steps don't hold it, so a job builds while another uses the board.

## Verdict and results

Each step's exit code says whether it worked. A build or `program` step that exits with a code other than 0 is a step error: it says nothing about the design. The `test` step's exit code is the verdict: 0 passes, anything else fails.

The tests leave their results in `results/`. JUnit XML there is read into the result file, so the report lists each test and its outcome, and a failing run says which tests failed.

## Config

`fpga.hjson` (schema `dv/fpga/1`), next to or below the design file:

```hjson
{
  schema: dv/fpga/1
  board: cw340
  steps: {
    bitstream: {
      command: ["util/fpga/build-bitstream.sh", "{out}"]
      core: lowrisc:systems:chip_earlgrey_cw340
    }
    software: {
      command: ["util/fpga/build-tests.sh", "{out}"]
      inputs: ["sw/device", "sw/lib"]
    }
    splice: {
      command: ["util/fpga/splice-rom.sh", "{bitstream}", "{software}/rom.vmem", "{out}"]
    }
    program: {
      command: ["util/fpga/load.sh", "{board}", "{bitstream}"]
    }
    test: {
      command: ["util/fpga/run-tests.sh", "{board}", "{software}", "{results}"]
    }
  }
  resources: {
    bitstream: { threads: 16, memory: "32G" }
  }
}
```

| Key                    | Effect                                                                                       |
| ---------------------- | -------------------------------------------------------------------------------------------- |
| `board`                | The kind of board, such as `cw340`. It follows `@` in the job's ID, and names the board pool |
| `steps.STEP.command`   | The step's program and arguments, from the repository's root, with the placeholders below    |
| `steps.STEP.inputs`    | For a build step: what it is cached by, as paths in the repository                           |
| `steps.STEP.core`      | For a build step: a FuseSoC core whose sources it is cached by, in place of `inputs`         |
| `bitstream`            | Without a `bitstream` step: the bitstream file to load                                       |
| `resources`, `tags`    | As for every flow                                                                            |

| Placeholder   | Is                                                                                         |
| ------------- | ------------------------------------------------------------------------------------------ |
| `{board}`     | The config's `board`                                                                       |
| `{out}`       | The step's own output directory                                                            |
| `{bitstream}` | The bitstream to load: `splice`'s output if there is one, else `bitstream`'s, else the file |
| `{software}`  | `software`'s output directory                                                              |
| `{results}`   | A directory for the tests' results, such as JUnit XML                                      |

A step that uses a placeholder reads the step behind it, and runs after it. A placeholder for a step the config doesn't have is an error when the config loads.

## A run

```text
$ doris run fpga top_earlgrey
fpga/top_earlgrey@cw340
├── bitstream  cached
├── software   will run
├── splice     will run
├── program    will run (volatile)
└── test       will run (volatile)
```

After a change to a test, only `software`, `splice`, `program` and `test` run: the bitstream comes from the cache. Run again with nothing changed, only `program` and `test` run.
