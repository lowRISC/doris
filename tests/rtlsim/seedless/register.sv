// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// One-bit register. Synchronous active-high reset takes priority over enable.
module register (
  input  logic clk,
  input  logic reset,
  input  logic enable,
  input  logic d,
  output logic q
);
  always_ff @(posedge clk) begin
    if (reset) q <= 1'b0;
    else if (enable) q <= d;
  end
endmodule
