<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Scheduling and remote execution

**Built:** steps run on the local machine only. One module both schedules and runs. The steps of every job are scheduled as one graph, up to `-j` at once and within the [resource pools](../running/index.md#resource-pools), and every step is [measured](../running/index.md#metrics). See [How steps are run](../architecture/steps.md#how-steps-are-run).

## A scheduler and an executor

Two parts with a narrow boundary between them:

- **Scheduler**: walks the step graph, checks the cache, and hands ready steps to an executor. It enforces the step limit and the resource pools, as it does today.
- **Executor**: runs one step and returns its exit status, logs and output paths. The local executor runs processes, streams logs to files and the terminal, and kills the process group on cancel.

What this adds to the code as it is:

- **The boundary itself.** Today the code that walks the graph also starts the processes, and nothing calls through a trait.
- **Enforcing what a step holds on a remote machine**, where locally it is enforced with cgroups (see [Enforcing resources](steps.md#enforcing-resources)).
- **Logs on the terminal** as well as in files.
- **An async runtime**, in place of a thread per running step.

Launchers only see steps. No launcher knows a tool, and one scheduler serves them all.

## Sharing licences between runs

Resource pools are counted within one run. Two runs at once, in one checkout or in two, or on two hosts, each start up to their own pool sizes, so together they can ask the licence server for more than the site has. A step whose tool then gets no licence gives back what it holds and is started again later (see [Waiting for licences](../running/index.md#waiting-for-licences)), so nothing fails, but each run only finds out by trying.

**Built:** each run's share can be set from outside while it runs. A run with [`control.socket`](../running/control.md) shows how much of each pool it holds, waits for and could still use, and takes new pool sizes and a new step limit at once, so a coordinator can move licences from one run to another as their needs change. Without one, give each run a share with `--set pools.NAME=N`.

What is still needed is a pool that several processes and hosts count against together with no coordinator: a pool server, a lock directory on a shared filesystem with one file per licence, or the licence server's own count.

## Remote execution

Because steps declare their inputs and outputs, a remote executor can stage files in and out, as Bazel's remote execution API does. Schedulers such as LSF or Slurm can be added the same way, using a shared filesystem instead of staging. Nothing is built for remote execution beyond keeping steps self-describing.

## Other platforms

**Built:** doris runs on Linux, macOS and Windows. See [Where doris runs](../reference/cli.md#where-doris-runs).

What is not: enforcing what a step holds off Linux. A Windows job object can limit a step's memory and CPU rate as a cgroup does, and would fit behind `resources.enforce`. macOS has nothing to do it with.
