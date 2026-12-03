// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Real Intent Meridian CDC as a CDC checker. Its code is the `plugin-meridian`
//! crate's, which it shares with Meridian RDC.

use plugin_meridian::Cdc;

plugin_meridian::export!(Cdc with_types_in plugin_meridian);
