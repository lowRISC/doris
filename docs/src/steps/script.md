<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# script

Writes the run script a checker runs, from the flow's config. Used by [CDC and RDC](../flows/crossing.md). The checker's plugin does this itself, as a [callback](../architecture/plugins.md#plans-and-callbacks), not as a command, so there are no logs. A config that names its own `script` has no `script` step.

|                 |                        |
| --------------- | ---------------------- |
| **Depends on**  | Nothing                |
| **Output**      | `script/run.tcl`       |
| **Passes when** | The script was written |

**The cache key** covers the plugin's hash and what it was asked: everything of the config the script is made from, such as the synchronizers, black boxes, variables, and the paths of the constraints and waivers. It does not cover the content of those files: the check step's key does. So a changed waiver runs the check again with the same script, and a changed synchronizer writes the script again.

The script's stages are on the [flow's page](../flows/crossing.md#the-run-script).

## To check by hand

Read `script/run.tcl`. `doris run cdc DESIGN --until script` writes it without running the checker, which needs no licence.
