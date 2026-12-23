// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// Probe the simulator RNG independently of the testbench seed. Never reseed
// the RNG from a plusarg. The harness compares the entire sequence on replay.
module random_stream;
  integer seed;
  initial begin
    if (!$value$plusargs("doris_seed=%d", seed)) $fatal(1, "DORIS FAIL arguments");
    repeat (8) $display("SAMPLE %08x", $urandom());
    $display("DORIS PASS stream %0d 8", seed);
    $finish;
  end
endmodule
