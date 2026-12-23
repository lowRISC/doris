// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// Occupancy only. The testbench controls a deliberate comparator fault.
module capacity (
    input logic clk, reset, add, remove, inject,
    output logic [3:0] count,
    output logic accepted, full
);
  always_ff @(posedge clk) begin
    accepted <= 0;
    full <= 0;
    if (reset) count <= 0;
    else if (add) begin
      if (count < (inject ? 7 : 8)) begin
        count <= count + 1'b1;
        accepted <= 1;
      end else full <= 1;
    end else if (remove && count != 0) count <= count - 1'b1;
  end
endmodule
