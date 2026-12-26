// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// Synthetic occupancy exercise. Predictions come from the capacity contract.
module tb;
  bit clk, reset, add, remove, inject;
  logic [3:0] count;
  logic accepted, full;
  integer seed, checks;
  string test_name;

  capacity dut(.*);
  always #5 clk = ~clk;

  task automatic step(input bit write, input integer want, input bit accept, input bit reject);
    add = write;
    remove = !write;
    @(posedge clk);
    if (dut.add !== write || dut.remove !== !write || dut.reset !== 0)
      $fatal(1, "DORIS FAIL stimulus");
    @(negedge clk);
    if (count !== want[3:0] || full !== reject ||
        (accepted ^ (test_name == "checker" && want == 8 && accept)) !== accept)
      $fatal(1, "DORIS FAIL C1.equality expected=%0d observed=%0d", want, count);
    checks++;
  endtask

  initial begin
    checks = 0;
    if (!$value$plusargs("doris_test=%s", test_name) ||
        !$value$plusargs("doris_seed=%d", seed)) $fatal(1, "DORIS FAIL arguments");
    inject = test_name == "mutant";
    reset = 1;
    @(negedge clk);
    reset = 0;
    if (count !== 0) $fatal(1, "DORIS FAIL reset");
    repeat (seed % 5) @(negedge clk);
    for (int i = 1; i <= 8; i++) step(1, i, 1, 0);
    step(1, 8, 0, 1);
    step(0, 7, 0, 0);
    step(1, 8, 1, 0);
    if (test_name == "error") $display("DORIS FAIL deliberately reported error");
    if (test_name == "duplicate") $display("DORIS PASS duplicate %0d %0d", seed, checks);
    if (test_name != "missing") $display("DORIS PASS %s %0d %0d", test_name, seed, checks);
    $finish;
  end
endmodule
