#!/usr/bin/env bash
# Copyright lowRISC and contributors.
# Licensed under the Apache License, Version 2.0, see LICENSE for details.
# SPDX-License-Identifier: Apache-2.0

# Build the embedded tool plugins into prebuilt/, for the crate published to
# crates.io. That crate has no plugin sources (cargo leaves nested packages
# out of a package), so its build.rs embeds these components instead.
#
# Usage: scripts/prebuild-plugins.sh
# Run it in the dev shell before `cargo package` or `cargo publish`, which
# then need --allow-dirty: prebuilt/ is not tracked by git.

set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
rm -rf prebuilt
# Checking doris runs build.rs, which builds the plugins and copies them out.
DORIS_EXPORT_PLUGINS="$root/prebuilt" cargo check --locked --package doris
shopt -s nullglob
plugins=(prebuilt/*.wasm)
if [ ${#plugins[@]} -eq 0 ]; then
  echo "error: build.rs wrote no plugins to prebuilt/" >&2
  exit 1
fi
ls -l prebuilt
