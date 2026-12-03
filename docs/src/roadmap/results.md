<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Results

**Built:** two result formats, `dv/testrig-result/1` and `dv/lint-result/1`, with the version of each tool a job used, HTML reports and `doris report view`. See [Results and reports](../running/results.md) and [Cache and results](../architecture/storage.md#result-files).

## More in today's results

- **Tool versions in the reports.** A result file has them as `versions`. The HTML pages don't show them yet.
- **The build of doris.** `produced_by` is the release version, not the build.
- **Waived lint messages**, kept and marked. Today the linter applies the waivers, so doris never sees a waived message.
- **The origin of vendored IP**: the upstream URL and revision (see [Vendored IP](vendoring.md)).

## Formats for the planned flows

Each flow gets its own `schema` name and typed body, defined by the Rust types:

| Flow      | Body (first version)                                                         |
| --------- | ---------------------------------------------------------------------------- |
| Synthesis | Area by module to the configured depth, timing per path group, stage reached |
| Formal    | Property results: proven, failed with trace, unreachable, undetermined       |

## Published schemas

Each result format is published as JSON Schema, generated from the Rust types. Today the format is defined by the types alone.

## Reports

- **Markdown reports**, beside the HTML ones.
- **De-duplicated shared IP** is reported once, listing the tops it covers (see [De-duplicating shared IP](selection.md#de-duplicating-shared-ip)).
