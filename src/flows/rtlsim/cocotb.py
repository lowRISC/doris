# Copyright lowRISC and contributors.
# Licensed under the Apache License, Version 2.0, see LICENSE for details.
# SPDX-License-Identifier: Apache-2.0

"""Run a single cocotb case and check its identity and verdict."""

import os
from pathlib import Path
import subprocess
import sys
import xml.etree.ElementTree as ET

report = Path(os.environ["COCOTB_RESULTS_FILE"])
if report.exists():
    sys.exit("DORIS FAIL stale cocotb report")
status = subprocess.run(sys.argv[1:], check=False).returncode
if status:
    sys.exit(status if status > 0 else 1)
try:
    root = ET.parse(report).getroot()
except (OSError, ET.ParseError):
    sys.exit("DORIS FAIL missing or unreadable cocotb report")

cases = root.findall("./testsuite/testcase")
seeds = root.findall("./testsuite/property[@name='random_seed']")
if (
    root.tag != "testsuites"
    or len(root.findall("./testsuite")) != 1
    or len(cases) != 1
    or len(list(root.iter("testcase"))) != 1
    or cases[0].get("name") != os.environ["TESTCASE"]
    or cases[0].get("classname") != os.environ["MODULE"]
    or Path(cases[0].get("file", "")).resolve() != Path(os.environ["DORIS_COCOTB_SOURCE"]).resolve()
    or len(cases[0])
    or len(seeds) != 1
    or seeds[0].get("value") != os.environ["RANDOM_SEED"]
    or any(node.tag in ("failure", "error", "skipped") for node in root.iter())
    or any(
        node.get(key, "0") != "0"
        for node in root.iter()
        for key in ("failures", "errors", "skipped")
    )
):
    sys.exit("DORIS FAIL unexpected cocotb case, seed or outcome")
