<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Assets

Files doris carries in its binary and writes beside the reports that load them, so a report needs nothing from a network when it is viewed.

| File            | What it is                                                                                                                                         |
| --------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `plotly.min.js` | [Plotly](https://plotly.com/javascript/) 4.3.0, MIT licensed, as distributed at `cdn.plot.ly/plotly-4.3.0.min.js`. Draws the metrics page's charts |
| `metrics.js`    | The metrics page's own script. It is put in the page, not beside it                                                                                |

To move to a newer Plotly, replace `plotly.min.js` with the new release's file and update the version here. `doris run` then writes the new file over the old one in each flow's `assets` directory.
