# Copyright lowRISC and contributors.
# Licensed under the Apache License, Version 2.0, see LICENSE for details.
# SPDX-License-Identifier: Apache-2.0

analyze -sv12 ../setup/design.sv
elaborate -top @TOP@
clock @CLOCK@
reset @RESET@
prove -all
report -summary
set out [open results.txt w]
set n 0
foreach prop [get_property_list -include {type {assert cover}}] {
    set info [get_property_info $prop]
    if {[dict get $info status] eq "cex"} {
        visualize -violation -property $prop
        visualize -save -vcd cex-$n.vcd
    }
    incr n
    puts $out "[dict get $info type] $prop [dict get $info status]"
}
puts $out DONE
close $out
exit
