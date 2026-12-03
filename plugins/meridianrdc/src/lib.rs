// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Real Intent Meridian RDC as a RDC checker. Its code is the `plugin-meridian`
//! crate's, which it shares with Meridian CDC.

use plugin_meridian::Rdc;

plugin_meridian::export!(Rdc with_types_in plugin_meridian);
