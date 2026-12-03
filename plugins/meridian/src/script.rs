// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The run script: what Meridian is told to do, made from the request.
//!
//! Its stages are those of OpenTitan's `run-cdc.tcl` and `run-rdc.tcl`,
//! with what is OpenTitan's own in those, such as its synchronizer cells,
//! black boxes and the variables its constraints read, taken from the
//! request instead. The run writes its reports in `reports/`, beside the
//! script's log, in the check step's directory.

use std::fmt::Write;

use serde::{Deserialize, Serialize};

use crate::Kind;

/// Where the script writes its reports, in the step's directory.
pub const REPORTS: &str = "reports";

/// The environment file the constraints become.
const SDC_ENV: &str = "env_from_sdc.env";

/// The environment file of the request's own lines.
const OWN_ENV: &str = "doris.env";

/// What the script is made from: the request, less what only the plan
/// needs. It is the callback's data, so it is part of the script step's
/// key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    pub kind: Kind,
    /// Relative to the check step's directory, as the paths in it are.
    pub filelist: String,
    pub top: String,
    pub defines: Vec<String>,
    pub parameters: Vec<(String, String)>,
    pub variables: Vec<(String, String)>,
    pub constraints: Vec<String>,
    pub env_files: Vec<String>,
    pub env_lines: Vec<String>,
    pub config_scripts: Vec<String>,
    pub waivers: Vec<String>,
    pub black_boxes: Vec<String>,
    pub synchronizers: Vec<String>,
    pub reset_synchronizers: Vec<String>,
    pub reset_scenarios: Option<String>,
    pub waves: bool,
}

impl Script {
    /// The report of the policy `policy` in the step's directory, such as
    /// `reports/cdc.new.rpt` for `NEW`.
    pub fn report(kind: Kind, policy: &str) -> String {
        format!("{REPORTS}/{}.{}.rpt", kind.name(), policy.to_lowercase())
    }

    /// The script's text.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "# The run script of a doris {} job, made by its {} plugin.\n",
            self.kind.name(),
            self.kind.tool()
        );
        // As OpenTitan's scripts do, so that waivers can name the files
        // beside them. A variable of the request's own can set it again.
        if let Some(first) = self.waivers.first() {
            let _ = writeln!(
                s,
                "set {}_WAIVER_DIR [file dirname {}]",
                self.kind.name().to_uppercase(),
                word(first)
            );
        }
        for (name, value) in &self.variables {
            let _ = writeln!(s, "set {name} {}", word(value));
        }
        if self.waves {
            // A waveform of each reset scenario's violations.
            s.push_str("set ri_max_number_of_reset_scenario_vcds all\n");
            s.push_str("set ri_write_all_nodes_in_vcd_for_reset_scenario true\n");
        }
        s.push_str(&format!("file mkdir {REPORTS}\n\n"));

        // The design.
        let defines: String = self
            .defines
            .iter()
            .map(|d| format!(" {}", word(&format!("+define+{d}"))))
            .collect();
        let _ = writeln!(s, "analyze -sverilog{defines} -f {}", word(&self.filelist));
        let mut elaborate = String::from("elaborate");
        if !self.parameters.is_empty() {
            let params: Vec<String> = self
                .parameters
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let _ = write!(elaborate, " -params {}", word(&params.join(" ")));
        }
        if !self.black_boxes.is_empty() {
            let _ = write!(elaborate, " -black_box {}", list(&self.black_boxes));
        }
        let _ = writeln!(s, "{elaborate} {}\n", word(&self.top));

        // The cells that synchronise.
        match self.kind {
            Kind::Cdc => {
                for (i, cell) in self.synchronizers.iter().enumerate() {
                    let _ = writeln!(
                        s,
                        "set_user_cntl_synchronizer -name doris_sync_{i} {}",
                        word(cell)
                    );
                }
                for (i, cell) in self.reset_synchronizers.iter().enumerate() {
                    let _ = writeln!(
                        s,
                        "set_user_reset_synchronizer -name doris_reset_sync_{i} {}",
                        word(cell)
                    );
                }
            }
            Kind::Rdc => {
                for cell in self.synchronizers.iter().chain(&self.reset_synchronizers) {
                    let _ = writeln!(
                        s,
                        "set_rdc_user_defined_sync_cell -force {} -comment {}",
                        word(cell),
                        word("a synchronizer, as the doris config says")
                    );
                }
            }
        }

        // The intent: the clocks from the constraints, then the
        // environment files.
        s.push_str("\ncreate_scenario { sdc env }\n");
        let mut envs: Vec<String> = Vec::new();
        if !self.constraints.is_empty() {
            let _ = writeln!(
                s,
                "read_sdc -scenario sdc -output_env {SDC_ENV} {}",
                list(&self.constraints)
            );
            envs.push(SDC_ENV.to_owned());
        }
        s.push_str("current_scenario env\n");
        if !self.env_lines.is_empty() {
            let _ = writeln!(s, "set doris_env [open {OWN_ENV} w]");
            for line in &self.env_lines {
                let _ = writeln!(s, "puts $doris_env {}", word(line));
            }
            s.push_str("close $doris_env\n");
            envs.push(OWN_ENV.to_owned());
        }
        envs.extend(self.env_files.iter().cloned());
        for env in &envs {
            let _ = writeln!(s, "read_env {}", word(env));
        }
        s.push_str("analyze_intent\n");
        for script in &self.config_scripts {
            let _ = writeln!(s, "source {}", word(script));
        }

        let report = |s: &mut String, policy: &str| {
            let _ = writeln!(
                s,
                "report_policy -verbose -skip_empty_summary_status -compat -output {} {policy}",
                word(&Script::report(self.kind, policy))
            );
        };
        match self.kind {
            Kind::Cdc => {
                let _ = writeln!(
                    s,
                    "report_policy {{ALL}} -scenario {{sdc env}} -verbose -output {REPORTS}/setup_checks.rpt\n"
                );
                s.push_str("verify_cdc\n");
            }
            Kind::Rdc => {
                let _ = writeln!(
                    s,
                    "\ncreate_set_reset_scenario_script -output {REPORTS}/reset_scenarios.tcl -primary"
                );
                match &self.reset_scenarios {
                    Some(file) => {
                        let _ = writeln!(s, "source {}", word(file));
                    }
                    None => {
                        let _ = writeln!(s, "source {REPORTS}/reset_scenarios.tcl");
                    }
                }
                s.push_str("verify_rdc\n");
            }
        }
        for waiver in &self.waivers {
            let _ = writeln!(s, "source {}", word(waiver));
        }
        s.push('\n');
        for policy in ["ALL", "NEW", "WAIVED"] {
            report(&mut s, policy);
        }
        if self.kind == Kind::Cdc {
            let _ = writeln!(
                s,
                "report_clock_domains -flops -output {REPORTS}/clocks.flops.rpt"
            );
            let _ = writeln!(s, "report_clock_matrix -output {REPORTS}/clocks.matrix.rpt");
        }
        s.push_str("exit\n");
        s
    }
}

/// `text` as one Tcl word: in braces if it can be, else quoted.
fn word(text: &str) -> String {
    let plain = !text.is_empty()
        && !text.contains(['{', '}', '\\'])
        && !text.ends_with(char::is_whitespace);
    if plain && !text.contains(char::is_whitespace) && !text.contains(['$', '[', '"', ';']) {
        return text.to_owned();
    }
    if plain {
        return format!("{{{text}}}");
    }
    let mut quoted = String::from("\"");
    for c in text.chars() {
        if matches!(c, '\\' | '"' | '$' | '[' | ']' | '{' | '}') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// `items` as a Tcl list.
fn list(items: &[String]) -> String {
    let words: Vec<String> = items.iter().map(|i| word(i)).collect();
    format!("[list {}]", words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(kind: Kind) -> Script {
        Script {
            kind,
            filelist: "../flatten/filelist.f".into(),
            top: "chip_earlgrey_asic".into(),
            defines: vec!["AST_BYPASS_CLK".into()],
            parameters: vec![],
            variables: vec![("IS_CDC_RUN".into(), "1".into())],
            constraints: vec!["/r/syn/setup.tcl".into(), "/r/syn/chip.sdc".into()],
            env_files: vec!["/r/cdc/intent.env".into()],
            env_lines: vec![
                "set_data_clock_domain rdata_o -module prim_fifo_async -derived_from rvalid_o"
                    .into(),
            ],
            config_scripts: vec!["/r/cdc/config.tcl".into()],
            waivers: vec!["/r/cdc/waivers.tcl".into()],
            black_boxes: vec!["prim_clock_div".into(), "prim_flash".into()],
            synchronizers: vec!["prim_flop_2sync".into()],
            reset_synchronizers: vec!["prim_rst_sync".into()],
            reset_scenarios: None,
            waves: false,
        }
    }

    #[test]
    fn a_cdc_script_has_the_stages_of_opentitans() {
        let s = script(Kind::Cdc).render();
        let order = [
            "set CDC_WAIVER_DIR [file dirname /r/cdc/waivers.tcl]",
            "set IS_CDC_RUN 1",
            "analyze -sverilog +define+AST_BYPASS_CLK -f ../flatten/filelist.f",
            "elaborate -black_box [list prim_clock_div prim_flash] chip_earlgrey_asic",
            "set_user_cntl_synchronizer -name doris_sync_0 prim_flop_2sync",
            "set_user_reset_synchronizer -name doris_reset_sync_0 prim_rst_sync",
            "read_sdc -scenario sdc -output_env env_from_sdc.env [list /r/syn/setup.tcl /r/syn/chip.sdc]",
            "current_scenario env",
            "puts $doris_env {set_data_clock_domain rdata_o -module prim_fifo_async -derived_from rvalid_o}",
            "read_env env_from_sdc.env",
            "read_env doris.env",
            "read_env /r/cdc/intent.env",
            "analyze_intent",
            "source /r/cdc/config.tcl",
            "verify_cdc",
            "source /r/cdc/waivers.tcl",
            "-output reports/cdc.all.rpt ALL",
            "-output reports/cdc.new.rpt NEW",
            "-output reports/cdc.waived.rpt WAIVED",
            "report_clock_matrix",
            "exit",
        ];
        let mut at = 0;
        for line in order {
            let found = s[at..]
                .find(line)
                .unwrap_or_else(|| panic!("`{line}` is not after {at} in\n{s}"));
            at += found + line.len();
        }
        assert!(!s.contains("verify_rdc"));
    }

    #[test]
    fn an_rdc_script_checks_reset_scenarios() {
        let mut rdc = script(Kind::Rdc);
        let s = rdc.render();
        assert!(s.contains(
            "set_rdc_user_defined_sync_cell -force prim_flop_2sync -comment {a synchronizer, as \
             the doris config says}"
        ));
        assert!(s.contains("set_rdc_user_defined_sync_cell -force prim_rst_sync"));
        assert!(s.contains("create_set_reset_scenario_script -output reports/reset_scenarios.tcl"));
        assert!(s.contains("source reports/reset_scenarios.tcl\nverify_rdc\n"));
        assert!(s.contains("-output reports/rdc.new.rpt NEW"));
        assert!(!s.contains("verify_cdc") && !s.contains("report_clock_matrix"));
        assert!(!s.contains("vcd"));

        rdc.reset_scenarios = Some("/r/rdc/scenarios.tcl".into());
        rdc.waves = true;
        let s = rdc.render();
        assert!(s.contains("source /r/rdc/scenarios.tcl\nverify_rdc\n"));
        assert!(s.contains("set ri_max_number_of_reset_scenario_vcds all"));
    }

    #[test]
    fn what_is_left_out_is_not_in_the_script() {
        let bare = Script {
            defines: vec![],
            variables: vec![],
            constraints: vec![],
            env_files: vec![],
            env_lines: vec![],
            config_scripts: vec![],
            waivers: vec![],
            black_boxes: vec![],
            synchronizers: vec![],
            reset_synchronizers: vec![],
            parameters: vec![("Width".into(), "8".into()), ("Depth".into(), "4".into())],
            ..script(Kind::Cdc)
        };
        let s = bare.render();
        assert!(s.contains("analyze -sverilog -f ../flatten/filelist.f\n"));
        assert!(s.contains("elaborate -params {Width=8 Depth=4} chip_earlgrey_asic\n"));
        for absent in [
            "read_sdc",
            "read_env",
            "source",
            "synchronizer",
            "black_box",
        ] {
            assert!(!s.contains(absent), "{absent} in\n{s}");
        }
    }

    #[test]
    fn words_are_quoted_for_tcl() {
        assert_eq!(word("prim_flop_2sync"), "prim_flop_2sync");
        assert_eq!(word("a b"), "{a b}");
        assert_eq!(word("$x"), "{$x}");
        assert_eq!(word(""), "\"\"");
        assert_eq!(word("a{b"), "\"a\\{b\"");
        assert_eq!(word("c:\\d"), "\"c:\\\\d\"");
    }
}
