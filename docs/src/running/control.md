<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Controlling a run

A run can serve a **control socket**: its live status, and its step limit and [resource pool](index.md#resource-pools) sizes, which can be changed while it runs. It is meant for an orchestrator or coordinator that runs doris for others. It is a Unix socket, served on Linux and macOS; on Windows the setting `control.socket` is refused. For example, one that shares a site's licences between runs that are going at once reads how many licences each run holds and is waiting for, and gives each run its share.

```sh
doris run testrig --set control.socket=/run/doris/control.sock
```

The run serves HTTP/1.1 and JSON on the Unix socket at that path for as long as it runs. Anyone who can open the socket can change the run, so its directory's permissions are the only access control.

- **A socket that can't be served stops the run before any step starts.** That happens when the path is another process's live socket, or is a file that is not a socket. A socket that a run left when it died is replaced.
- **The socket is removed when the run ends**, however it ends short of being killed.
- **Nothing a client does fails the run.** A client that goes away, sends something malformed or falls behind is dropped. The run goes on with the limits it last applied.

`doris control` is a client for it:

```sh
doris control status --socket /run/doris/control.sock
doris control set pools.xcelium=2 jobs.max=8 --socket /run/doris/control.sock
doris control events --socket /run/doris/control.sock
```

`--socket` can be left out when the setting `control.socket` names the socket. The answer is printed as the run sent it.

## The status

`GET /v1/status` gives the run as it is now:

```json
{
  "schema": "dv/control-status/1",
  "state": "running",
  "generation": 1,
  "started": "2026-12-09T10:00:00.000Z",
  "steps": {
    "total": 40,
    "queued": 20,
    "waiting": 6,
    "running": 4,
    "passed": 9,
    "failed": 1,
    "error": 0,
    "skipped": 0
  },
  "by_name": [
    {
      "name": "build",
      "total": 1,
      "queued": 0,
      "waiting": 0,
      "running": 0,
      "passed": 1,
      "failed": 0,
      "error": 0,
      "skipped": 0
    },
    {
      "name": "run",
      "total": 39,
      "queued": 20,
      "waiting": 6,
      "running": 4,
      "passed": 8,
      "failed": 1,
      "error": 0,
      "skipped": 0
    }
  ],
  "limits": { "jobs.max": 8 },
  "pools": {
    "xcelium": {
      "size": 2,
      "in_use": 2,
      "waiting": 6,
      "remaining": 30,
      "min": 1
    },
    "threads": {
      "size": 16,
      "in_use": 4,
      "waiting": 6,
      "remaining": 30,
      "min": 1
    }
  }
}
```

- **`state`** is `running`, or `ended` once every step has ended. The socket goes on answering until doris exits, after it has written the results.
- **`generation`** is 0 for the limits the settings gave, and goes up by one with each change applied.
- **`steps`** counts every step of every job by phase, as the [status table](index.md#how-a-step-runs) does. `waiting` is a step that is ready and held back: by the step limit, a pool, or another job running the same step. `running` covers looking a step up in the cache as well as running it. The phases always add up to `total`, which is fixed when the run starts. **`by_name`** is the same counts for each step name, in the order the names first come up.
- **`pools`** has each pool that has a size or that a step holds some of. Sizes and amounts are whole numbers, in bytes for `memory` and `disk`.

| Field       | Is                                                                                                                                                                                                                                        |
| ----------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `size`      | The pool's size now, or `null` if it is not limited                                                                                                                                                                                       |
| `in_use`    | What running steps hold                                                                                                                                                                                                                   |
| `waiting`   | What the steps waiting to run would hold: those that are ready, and are not in the cache, whatever holds them back. How much more of the pool the run could use now                                                                       |
| `remaining` | What the steps that have not ended would hold, the running ones included: the most the run could still hold at once. It falls as steps end. A change that grows a pool can raise it, as some steps hold more of a larger pool (see below) |
| `min`       | The smallest size the pool can be given: the most any step that has not ended needs to run. 0 when no such step holds any                                                                                                                 |

Some steps hold an amount that depends on the pool's size. A step that takes every thread holds the whole `threads` pool, and a [cache unit](../architecture/steps.md#cache-units) holds enough for its children to run side by side. Given less, they run with less: a build with fewer threads, a unit's children taking turns. That is why `min` can be less than what such a step holds now.

## Events

`GET /v1/events` answers with the status, then a line for each change as it happens, each batch of changes followed by the status they led to, until the run ends. Each line is a JSON object ([NDJSON](https://github.com/ndjson/ndjson-spec)):

```json
{"event": "status", "schema": "dv/control-status/1", "state": "running", ...}
{"event": "step", "job": "aes@xcelium", "step": "run", "phase": "running", "at": "2026-12-09T10:00:01.250Z"}
{"event": "status", "schema": "dv/control-status/1", "state": "running", ...}
{"event": "limits", "generation": 2, "limits": {"jobs.max": 8}, "pools": {"xcelium": {"size": 3}, ...}}
{"event": "status", "schema": "dv/control-status/1", "state": "running", "generation": 2, ...}
...
{"event": "status", "schema": "dv/control-status/1", "state": "ended", ...}
{"event": "ended", "at": "2026-12-09T10:42:13.017Z"}
```

- **The status comes first, and again after each batch of changes**, the whole of it, as `GET /v1/status` gives it, with `"event": "status"`. A client that keeps the latest status is never out of date, and never has to work out from a `step` event which count to take one from. The `step` and `limits` events say what changed, for a client that shows or logs it. The last status, with `"state": "ended"`, comes just before `ended`.
- **A `step` event is sent each time a step's phase changes**, as the scheduler sees it between one decision and the next. A step that moves on twice within one decision has one event, for where it ended up. No event is sent for steps that are still queued from the start.
- **A `limits` event has every limit and pool size after a change**, with the change's generation.
- **A client that falls about a thousand lines behind is dropped**: its stream ends without `ended`. It can start again from a new status.

## Changing limits

`PUT /v1/limits` changes the step limit and pool sizes. The body has the keys `--set` takes, with a number, a size such as `"64G"` for `memory`, or `"unlimited"` for a pool:

```json
{ "jobs.max": 8, "pools.xcelium": 3 }
```

```json
{ "generation": 2, "applied": { "jobs.max": 8, "pools.xcelium": 3 } }
```

- **A change is applied whole, or not at all.** If any key can't be applied, none is.
- **It is applied before the answer is sent.** From then on no step starts that the new limits don't allow, and a status shows the new `generation`.
- **The settings' [limits](settings.md#limits) still apply.** A value over one is lowered to it, and `applied` shows what was applied. `"unlimited"` is the limit, if there is one.
- **Running steps are never touched.** A pool made smaller than what is in use stops more steps starting from it until the running ones end and free enough. When `in_use` is within the new `size`, the run holds no more than its share.
- **The limits stay as they were last changed**, whether or not the client is still connected.

A change is refused, with nothing applied, when:

| Answer                    | Why                                                                                                                                                                                                                                   |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `400 Bad Request`         | The body is not a JSON object of keys, a key is not `jobs.max` or `pools.NAME`, or a value is not a size the key takes. `pools.disk` can't be changed. With `resources.pin`, `pools.threads` can't be unlimited or more than the CPUs |
| `409 Conflict`            | A pool would be smaller than its `min`, so a step could never start. The answer names the pool's `key`, the `size` asked for and its `min`                                                                                            |
| `503 Service Unavailable` | The run has not started its steps yet, or has ended                                                                                                                                                                                   |

An error's body is a JSON object with an `error` message, and the `key` it is about if there is one.

## HTTP

The server is small:

- **One request per connection.** Every answer has `Connection: close`, and the connection is closed after it, so a client can read to the end.
- **Every answer but the events has a `Content-Length`.** The events have none, and end when the connection closes.
- **A request needs no headers but `Content-Length` for a body.** `Host` is not checked. A body sent with `Transfer-Encoding: chunked` is refused.
- **Paths start with `/v1`.** A later version that changes what a field means will have a new path, and a new `schema`. New fields can be added to `/v1`, so a client should ignore fields it does not know.
