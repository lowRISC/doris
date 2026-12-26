// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// Two-entry FIFO. Accept requests according to space at the start of the cycle.
module fifo(
  input wire clk, reset, push, pop,
  input wire [7:0] data_in,
  output wire [7:0] data_out,
  output wire full, empty
);
  reg [1:0] level;
  reg head;
  reg [7:0] slot0, slot1;
  assign full = level == 2;
  assign empty = level == 0;
  assign data_out = head ? slot1 : slot0;

  wire write_en = push && !full;
  wire read_en = pop && !empty;
  wire write_slot = head ^ level[0];

  always @(posedge clk) begin
    if (reset) begin
      level <= 0;
      head <= 0;
    end else begin
      if (write_en) begin
        if (write_slot) slot1 <= data_in;
        else slot0 <= data_in;
      end
      if (read_en) head <= !head;
      case ({write_en, read_en})
        2'b10: level <= level + 1;
        2'b01: level <= level - 1;
        default: level <= level;
      endcase
    end
  end

  // Reference queue shifts words instead of moving the circular buffer's head.
  // Derive transfers from requests and reference state, independently of the DUT.
  reg started = 0;
  reg first_valid, second_valid;
  reg [7:0] first, second;
  always @(posedge clk) begin
    if (reset) begin
      started <= 1;
      first_valid <= 0;
      second_valid <= 0;
    end else if (!first_valid) begin
      first_valid <= push;
      if (push) first <= data_in;
    end else if (second_valid) begin
      if (pop) begin
        first <= second;
        second_valid <= 0;
      end
    end else if (pop) begin
      first_valid <= push;
      if (push) first <= data_in;
    end else if (push) begin
      second <= data_in;
      second_valid <= 1;
    end
  end

  wire [7:0] back = head ? slot0 : slot1;
  wire active = started && !reset;
  always @(posedge clk) begin
    occupancy: assert (!started ||
        (level == (second_valid ? 2 : first_valid ? 1 : 0)
         && (!second_valid || first_valid)
         && full == second_valid && empty == !first_valid));
    ordering: assert (!started ||
        ((!first_valid || data_out == first) && (!second_valid || back == second)));
    no_overflow: assert (!active || !second_valid || !write_en);
    no_underflow: assert (!active || first_valid || !read_en);

    push_full: cover (active && second_valid && push);
    pop_empty: cover (active && !first_valid && pop);
    exchange: cover (active && first_valid && !second_valid && push && pop);
    distinct_words: cover (active && second_valid && first != second && pop);
  end
endmodule
