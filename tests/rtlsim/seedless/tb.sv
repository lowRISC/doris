// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// Four-sample register exercise. Predictions come from the register contract:
// synchronous active-high reset takes priority over enable. Inputs change on
// falling edges and the settled output is sampled at the next falling edge.
module tb;
  bit clk;
  logic reset, enable, data, q;
  integer checks;
  int unsigned seed;
  string test_name, seed_text;
  bit seeded;

  register dut(.clk, .reset, .enable, .d(data), .q);
  always #5 clk = ~clk;

  task automatic fail(input string reason);
    $display("DORIS FAIL %s", reason);
    $fatal(1);
  endtask

  // Accepts only a decimal value in 1 through 2147483647 without a leading zero.
  function automatic bit parse_seed(input string text, output int unsigned value);
    longint unsigned acc;
    byte c;
    acc = 64'd0;
    value = 0;
    if (text.len() == 0 || text.len() > 10 || text.getc(0) == 8'h30) return 1'b0;
    for (int i = 0; i < text.len(); i++) begin
      c = text.getc(i);
      if (c < 8'h30 || c > 8'h39) return 1'b0;
      acc = acc * 64'd10 + 64'(c - 8'h30);
    end
    if (acc > 64'd2147483647) return 1'b0;
    value = 32'(acc);
    return 1'b1;
  endfunction

  task automatic sample(input integer index, input logic r, input logic e, input logic d,
                        input logic want);
    logic observed;
    reset = r;
    enable = e;
    data = d;
    @(negedge clk);
    observed = q;
    if (test_name == "fault" && index == 3) observed = ~observed;
    if ($isunknown(observed)) fail($sformatf("comparison %0d unknown", index));
    $display("SAMPLE %0d %0d", index, observed);
    if (observed !== want) fail($sformatf("comparison %0d", index));
    checks++;
  endtask

  initial begin
    reset = 1'b0;
    enable = 1'b0;
    data = 1'b0;
    checks = 0;
    seed = 0;
    if (!$value$plusargs("doris_test=%s", test_name)) fail("arguments missing test");
    seeded = $test$plusargs("doris_seed");
    if (test_name == "reset" || test_name == "fault") begin
      if (seeded) fail("arguments unexpected seed");
    end else if (test_name == "traffic") begin
      if (!seeded) fail("arguments seed");
      if (!$value$plusargs("doris_seed=%s", seed_text)) fail("arguments seed");
      if (!parse_seed(seed_text, seed)) fail("arguments seed");
    end else begin
      fail("arguments test");
    end
    @(negedge clk);
    repeat (seed % 32'd3) @(negedge clk);
    sample(1, 1'b1, 1'b1, 1'b1, 1'b0);
    sample(2, 1'b0, 1'b1, 1'b1, 1'b1);
    sample(3, 1'b0, 1'b0, 1'b0, 1'b1);
    sample(4, 1'b0, 1'b1, 1'b0, 1'b0);
    if (test_name == "fault") fail("fault not detected");
    if (checks != 4) fail("count");
    if (seeded) $display("DORIS PASS %s %0d %0d", test_name, seed, checks);
    else $display("DORIS PASS %s none %0d", test_name, checks);
    $finish;
  end

  initial begin
    #1000;
    fail("timeout");
  end
endmodule
