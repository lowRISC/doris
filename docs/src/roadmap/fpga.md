<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# FPGA boards

The FPGA flow runs a design's tests on an FPGA board from the developer's working tree, with no CI system or pull request in between.

The board can be on the machine doris runs on, or lent by a server. doris defines the API a server implements to lend boards, the [remote boards API](#the-remote-boards-api), and has its client built in, so a site that wants to lend boards to doris implements the server side and nothing else.

## The pieces

```mermaid
flowchart LR
    subgraph dev["developer's machine"]
        tree["working tree<br/>(uncommitted changes)"]
        subgraph doris["doris run fpga"]
            snapshot["<b>snapshot</b><br/>bundle against a base"]
            script["<b>script</b><br/>run.sh"]
            submit["<b>submit</b><br/>remote boards client"]
        end
    end

    subgraph server["a server lending boards"]
        api["remote boards API"]
        host["host with a board<br/>sh run.sh"]
        mirror[("git mirror")]
    end

    tree --> snapshot --> script --> submit
    submit -- "claim, with the job" --> api
    api -- "job" --> host
    mirror -- "base" --> host
    host -- "results/,<br/>exit code" --> api
    api -- "state, log, results,<br/>exit code" --> submit
```

## The steps

There is one job per design, `fpga/<design>@<board>`.

| Step       | Local or remote | Does                                                                 | Produces                           |
| ---------- | --------------- | -------------------------------------------------------------------- | ---------------------------------- |
| `run`      | Local           | Runs the project's `command` on a board connected to this machine    | `results/`                         |
| `snapshot` | Remote          | Records the working tree as a commit, in a bundle                    | `snapshot.bundle`, `snapshot.json` |
| `script`   | Remote          | A job directory of the bundle and the script that runs it            | `run.sh`, `snapshot.bundle`        |
| `submit`   | Remote          | Claims a board with the job, shows its log, and collects its results | `results/`, `claim.json`           |

doris doesn't know how a project's tests are built or loaded onto a board. The project's `command` does that, and its exit code is the verdict: 0 passes, anything else fails. The command gets two placeholders, `{board}` and `{results}`, a directory for results such as JUnit XML.

## The snapshot

The working tree, with its uncommitted and untracked changes, goes to the board as a git bundle, committed in a scratch repository so the developer's own is left as it was. With a `remote.base`, such as `upstream/main`, the bundle holds only the changes beyond it; without one, the whole tree.

## The job

`script` writes `run.sh` beside the bundle. On the board's host, it:

1. fetches the base, if there is one, from the first of `remote.fetch` that has it, such as a git mirror on the host, then GitHub;
2. fetches the snapshot from the bundle and checks it out;
3. runs the project's `command` in it, with `{results}` the `results/` directory beside `run.sh`;
4. exits with the command's code, or 125 if it couldn't check the snapshot out.

The script is plain `sh` and `git`, so the board's host needs nothing of doris.

## The remote boards API

What a server implements to lend boards to doris. doris sends a job, follows it, and collects its results. A server is free in how it queues claims, picks boards and limits who may claim them.

### Routes

| Route                                                 | Does                                                                                                        |
| ----------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `POST /api/v1/claims?kind=command&boardType=B&user=U` | Make a claim for a board of type `B`, for user `U`. The body is the job, as a gzipped tar. `201`, the claim |
| `GET /api/v1/claims/{id}`                             | The claim                                                                                                   |
| `GET /api/v1/claims/{id}/events`                      | The claim's events, as Server-Sent Events, until it finishes                                                |
| `GET /api/v1/claims/{id}/results`                     | Once it has finished, the job's `results/` as a gzipped tar. `409` before, `410` once collected or if none  |
| `DELETE /api/v1/claims/{id}/results`                  | The results were collected: the server may remove them. `204`                                               |
| `DELETE /api/v1/claims/{id}`                          | Cancel the claim. `202`                                                                                     |

A claim's ID is chosen by the server, and should be long and random: holding it is what lets a client follow or cancel the claim. Errors are `400` for a bad request, such as a board type the server can't lend, and `404` for a claim that isn't there, each with a plain-text message. `kind=command` is the only kind doris makes; a server may offer others.

### A claim

```json
{
  "id": "0f3c...",
  "kind": "command",
  "boardType": "cw340",
  "user": "jdoe",
  "phase": "Finished",
  "board": "q-1-7psp20425107",
  "position": null,
  "reason": "Failed",
  "exitCode": 2
}
```

| Field      | Is                                                                                                                       |
| ---------- | ------------------------------------------------------------------------------------------------------------------------ |
| `phase`    | `Pending` (waiting for a board), `Bound` (holding one, the job starting or running) or `Finished`                        |
| `board`    | The board held, once bound: the server's name for it                                                                     |
| `position` | While pending, if the server queues claims: its place in the queue, from 1                                               |
| `reason`   | Once finished: `Succeeded` or `Failed` (the job's exit), `Expired`, `Cancelled` or `Lost` (the board went from under it) |
| `exitCode` | The job's exit code, if it ran to the end                                                                                |

### Running the job

The server unpacks the job in an empty directory on a host with a board of the claim's type, and runs `sh run.sh` there. When it exits, the server sends back what is in `results/` beside it, if anything, and finishes the claim with its exit code. A job that couldn't be fetched or unpacked counts as exit code 125, as one that couldn't check its snapshot out does. A server runs a job at most once.

### Events

`GET /api/v1/claims/{id}/events` is a `text/event-stream`. Each event's data is JSON.

| Event   | Data                                   | Sent                                    |
| ------- | -------------------------------------- | --------------------------------------- |
| `state` | The claim                              | First, and whenever its state changes   |
| `log`   | `{"text": "..."}`, the next of the log | As the job writes it                    |
| `end`   | The finished claim                     | Last: the server then closes the stream |

- Each `log` event's `id` is the log's length up to its end, in bytes. A client that reconnects with it as `Last-Event-ID` gets the log from there, so nothing is shown twice or lost.
- A server should send the log in batches rather than an event per write, and a comment line when nothing else has been sent for a while, so proxies keep the connection open.

### What doris does with it

`submit` makes the claim, shows its state and log as they come, reconnecting from the last `log` event if the stream drops, and on `end` collects the results into `results/` and deletes them on the server. Interrupting doris cancels the claim. The job's exit code is the step's verdict; a claim that finished without one fails the step, with its `reason` as the error.

## Config

The project says where its tests run. Which server lends the boards is the developer's or site's [setting](../running/settings.md), `fpga.server`, not the project's.

```hjson
{
  schema: dv/fpga/1
  board: cw340
  command: ["ci/scripts/fpga.sh", "{board}", "{results}"]
  remote: {
    base: upstream/main
    fetch: ["/srv/git/opentitan.git", "https://github.com/lowRISC/opentitan.git"]
  }
}
```

```sh
doris run fpga top_earlgrey --set fpga.server=<server URL>
```

Without `remote`, the flow runs `command` locally, in the `run` step. `result.json` (schema `dv/fpga-result/1`) records the board type, and for a remote run the snapshot's commit, base and size, and the claim: its ID, the board it held, its `reason` and exit code.

## A run

A design with an uncommitted change to `hw/top/rtl.sv`, whose command records what it ran into its results, then exits with 3:

```text
$ doris run fpga
15:51:35 [ start ] fpga/top@cw340: snapshot
15:51:35 [ pass  ] fpga/top@cw340: snapshot (0.0s)
15:51:35 [ start ] fpga/top@cw340: script
15:51:35 [ pass  ] fpga/top@cw340: script (0.0s)
15:51:35 [ start ] fpga/top@cw340: submit
15:52:30 [ FAIL  ] fpga/top@cw340: submit (55.0s): the command exited with code 3
fpga/top@cw340: failed (result: scratch/doris/fpga/top@cw340/result.json)
```

The job sent was `run.sh` and `snapshot.bundle`. What ran on the board, with the uncommitted change, and the results that came back:

```text
== what the fake tests ran
module top; /* uncommitted change */ endmodule
== the results that came back
test.xml
what-ran.sv
```

The repository afterwards still has only the uncommitted change:

```text
 M hw/top/rtl.sv
?? hw/top/exit-code
```
