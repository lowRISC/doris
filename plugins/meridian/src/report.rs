// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! What Meridian CDC and RDC report: the violations in the report of a
//! policy, and the errors and warnings in the log.
//!
//! Ported from OpenTitan's `util/dvsim/meridianrdc-report-parser.py`, and
//! checked against the reports of Meridian CDC 2022.A.P24.3. Where this
//! differs from that parser, the difference is named where it is made.
//!
//! The report of a policy, such as `NEW`, starts with a summary table,
//! between `Summary of Policy: NEW` and `Rule Details of Policy: NEW`. Its
//! groups name a category, such as `SDC_ENV_LINT` or `MRDC_SETUP_CHECKS`,
//! and within it a severity, such as `ERROR`; each `INSTANCE` row is a rule
//! of that category and severity, with its counts:
//!
//! ```text
//! POLICY  NEW  12
//!  GROUP  MRDC_ANALYSIS_CHECKS
//!  GROUP  ERROR
//!   INSTANCE  E_RST_METASTABILITY  10  8  2
//! ```
//!
//! The details then have rows that start with the rule and the violation's
//! `RuleDataId`: `E_RST_METASTABILITY:   3   ...`. Only the summary says
//! what severity a rule has, so it is read first.

use std::collections::{BTreeMap, BTreeSet};

/// What a message is about: a group of rules in the summary, or the run
/// itself, for what the log says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Category {
    /// The run: reading the design and the script, and licensing.
    Flow,
    /// The constraints, `SDC_ENV_LINT`.
    Sdc,
    /// The setup checks, `MCDC_SETUP_CHECKS` or `MRDC_SETUP_CHECKS`.
    Setup,
    /// The crossings themselves, `MCDC_ANALYSIS_CHECKS`.
    Cdc,
    /// The crossings themselves, `MRDC_ANALYSIS_CHECKS`.
    Rdc,
    /// A section of checks this parser does not know, by its name, such as
    /// `MRDC_POWER_CHECKS`: a group whose name ends in `_CHECKS` or `_LINT`.
    Other(String),
}

impl Category {
    /// The category a group of the summary names: a section of checks, as
    /// the report's "Recommended Order of Review" lists them. `None` for a
    /// group that names a severity, or one within a severity that holds the
    /// parts of one rule, such as RDC's `E_RST_METASTABILITY`, whose rules
    /// are its reset scenarios: they keep the category they are in.
    fn of_group(name: &str) -> Option<Category> {
        Some(match name {
            "SDC_ENV_LINT" => Category::Sdc,
            "MCDC_SETUP_CHECKS" | "MRDC_SETUP_CHECKS" => Category::Setup,
            "MCDC_ANALYSIS_CHECKS" => Category::Cdc,
            "MRDC_ANALYSIS_CHECKS" => Category::Rdc,
            other if other.ends_with("_CHECKS") || other.ends_with("_LINT") => {
                Category::Other(other.to_owned())
            }
            _ => return None,
        })
    }

    /// Its name in a result: `flow`, `sdc`, `setup`, `cdc` or `rdc`, or the
    /// group's own name.
    pub fn label(&self) -> &str {
        match self {
            Category::Flow => "flow",
            Category::Sdc => "sdc",
            Category::Setup => "setup",
            Category::Cdc => "cdc",
            Category::Rdc => "rdc",
            Category::Other(name) => name,
        }
    }
}

/// Meridian's severities. A review is a finding a person must look at:
/// OpenTitan counts it as a warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Review,
    Warning,
    Error,
}

impl Level {
    fn of_group(name: &str) -> Option<Level> {
        Some(match name {
            "INFO" => Level::Info,
            "REVIEW" => Level::Review,
            "WARNING" => Level::Warning,
            "ERROR" => Level::Error,
            _ => return None,
        })
    }
}

/// A rule of the summary, with its counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub category: Category,
    pub level: Level,
    /// Every violation of the rule.
    pub total: u64,
    /// Those in the policy the report is of, such as `NEW`.
    pub new: u64,
    /// Those a waiver matched. The summary leaves the column out when it
    /// is zero.
    pub waived: u64,
}

/// A violation in the report, or an error or warning in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub category: Category,
    pub level: Level,
    /// The rule, for a violation; `None` for what the log says.
    pub rule: Option<String>,
    pub text: String,
}

/// The report of a policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The summary's rules, in its order.
    pub rules: Vec<Rule>,
    /// The violations, in the order of the details.
    pub messages: Vec<Message>,
}

impl Report {
    /// The rules whose count in the summary is not the number of their
    /// violations in the details: the rule, the count, and the number
    /// found. A rule whose violations take more than one line, or none,
    /// shows here, so this is how the parser is checked against a run.
    pub fn mismatches(&self) -> Vec<(&str, u64, usize)> {
        self.rules
            .iter()
            .filter_map(|r| {
                let found = self
                    .messages
                    .iter()
                    .filter(|m| m.rule.as_deref() == Some(r.name.as_str()))
                    .count();
                (found as u64 != r.new).then_some((r.name.as_str(), r.new, found))
            })
            .collect()
    }
}

const SUMMARY: &str = "Summary of Policy: ";
const DETAILS: &str = "Rule Details of Policy: ";

/// The report of the policy `policy`, such as `NEW`, from its text.
///
/// A report with no summary of the policy is an error. OpenTitan's parser
/// finds no rules in it, and so no violations, and passes: a report cut
/// short, or of another policy, would pass the design.
pub fn parse_report(text: &str, policy: &str) -> Result<Report, String> {
    let summary_head = format!("{SUMMARY}{policy}");
    let details_head = format!("{DETAILS}{policy}");
    let mut lines = text.lines();
    if !lines.by_ref().any(|l| l.starts_with(&summary_head)) {
        return Err(format!("the report has no `{summary_head}`"));
    }
    let mut table = Vec::new();
    let mut ended = false;
    for line in lines.by_ref() {
        if line.starts_with(&details_head) {
            ended = true;
            break;
        }
        table.push(line);
    }
    if !ended {
        return Err(format!(
            "the report's summary has no `{details_head}` after it"
        ));
    }
    let rules = summary(&table)?;

    // The details: a line that starts with a rule of the summary and a
    // colon is a row of one of its violations. A row's first column is the
    // violation's `RuleDataId`, and a violation can have several rows, such
    // as a reset that reaches many flops: the summary counts it once, and
    // so is it here, with its first row's columns as its text. A row with
    // no number first is a violation of its own.
    let by_name: BTreeMap<&str, &Rule> = rules.iter().map(|r| (r.name.as_str(), r)).collect();
    let mut seen: BTreeSet<(&str, u64)> = BTreeSet::new();
    let mut messages = Vec::new();
    for line in lines {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(rule) = by_name.get(name) else {
            continue;
        };
        let rest = rest.trim();
        let (id, columns) = match rest.split_once(char::is_whitespace) {
            Some((first, after)) => match first.parse::<u64>() {
                Ok(id) => (Some(id), after.trim()),
                Err(_) => (None, rest),
            },
            None => (rest.parse::<u64>().ok(), ""),
        };
        if let Some(id) = id {
            if !seen.insert((rule.name.as_str(), id)) {
                continue;
            }
        }
        messages.push(Message {
            category: rule.category.clone(),
            level: rule.level,
            rule: Some(rule.name.clone()),
            text: columns_text(columns),
        });
    }
    Ok(Report { rules, messages })
}

/// A row's columns, which are padded to line up, as one text: a gap of
/// two spaces or more between them is ` | `.
fn columns_text(row: &str) -> String {
    let mut out = String::new();
    let mut gap = 0;
    for c in row.trim().chars() {
        if c == ' ' {
            gap += 1;
            continue;
        }
        match gap {
            0 => {}
            1 => out.push(' '),
            _ => out.push_str(" | "),
        }
        gap = 0;
        out.push(c);
    }
    out
}

/// The rules of the summary table, from its lines.
///
/// A few rules are listed under more than one severity. As OpenTitan's
/// parser does, a rule keeps the first, which is the higher: the table
/// lists errors first. Unlike it, the counts of each listing are added, so
/// that `new` is every violation of the rule in the details.
fn summary(table: &[&str]) -> Result<Vec<Rule>, String> {
    let mut rules: Vec<Rule> = Vec::new();
    let mut category: Option<Category> = None;
    let mut level: Option<Level> = None;
    for line in table {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("GROUP") => {
                let name = words.next().ok_or("a GROUP of the summary has no name")?;
                if let Some(l) = Level::of_group(name) {
                    level = Some(l);
                } else if let Some(c) = Category::of_group(name) {
                    // A new section: its severities are its own.
                    category = Some(c);
                    level = None;
                }
            }
            Some("INSTANCE") => {
                let name = words
                    .next()
                    .ok_or("an INSTANCE of the summary has no rule")?;
                let (Some(category), Some(level)) = (&category, level) else {
                    return Err(format!(
                        "the rule {name} of the summary is not in a group of a category and a \
                         severity"
                    ));
                };
                let count = |word: Option<&str>| -> Result<u64, String> {
                    match word {
                        None => Ok(0),
                        // OpenTitan's parser allows a `_` in a count.
                        Some(w) => w.replace('_', "").parse().map_err(|_| {
                            format!("the rule {name} of the summary has a count `{w}`")
                        }),
                    }
                };
                let (total, new) = match (words.next(), words.next()) {
                    (Some(t), Some(n)) => (count(Some(t))?, count(Some(n))?),
                    _ => return Err(format!("the rule {name} of the summary has no counts")),
                };
                let waived = count(words.next())?;
                match rules.iter_mut().find(|r| r.name == name) {
                    Some(r) => {
                        r.total += total;
                        r.new += new;
                        r.waived += waived;
                    }
                    None => rules.push(Rule {
                        name: name.to_owned(),
                        category: category.clone(),
                        level,
                        total,
                        new,
                        waived,
                    }),
                }
            }
            // `POLICY`, the table's head and blank lines.
            _ => {}
        }
    }
    Ok(rules)
}

/// How the log starts a line that says no licence could be had.
pub const LICENCE_ERROR: &str = "FlexNet Licensing error";

/// The log warnings OpenTitan's parser leaves out, by number: unused
/// signals and ports, constants, parameters that become local, a repeat
/// that is not positive, and a parameter in a package.
pub const IGNORED_WARNINGS: &[&str] = &[
    "25010", "25011", "25012", "25013", "26038", "39035", "39122", "39491",
];

/// The errors and warnings in the log, leaving out the warnings numbered in
/// `ignored`, such as `25010` for `  WARN [#25010] ...`. Its infos are not
/// findings: it has one for every file it reads.
///
/// Meridian puts a numbered message on two lines or more: where, then what,
/// on lines that start with spaces and a colon. They are one message:
/// `[#95046] Module "x" ... not found (on line 9 in file run.tcl)`.
pub fn parse_log(log: &str, ignored: &[&str]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    // Whether the last line was a message, which a continuation is part of.
    let mut open = false;
    for line in log.lines() {
        if let Some(more) = continuation(line) {
            if let (true, Some(m)) = (open, out.last_mut()) {
                m.text = joined(&m.text, more);
            }
            continue;
        }
        let m = log_line(line, ignored);
        open = m.is_some();
        out.extend(m);
    }
    out
}

/// The text of a line that goes on with the message above it: spaces, then
/// `: ` and the text.
fn continuation(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(' ')?.trim_start();
    rest.strip_prefix(':')
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// A message `[#N] : WHERE` and what goes on with it, as `[#N] WHAT
/// (WHERE)`. A message of any other shape has the rest after it.
fn joined(first: &str, more: &str) -> String {
    match first.split_once("] : ") {
        Some((number, place)) if number.starts_with("[#") && !place.contains(" (") => {
            format!("{number}] {more} ({place})")
        }
        _ => format!("{first} {more}"),
    }
}

/// A licensing error in `messages`: the step did not run, so it says
/// nothing about the design.
pub fn licence_error(messages: &[Message]) -> Option<&Message> {
    messages
        .iter()
        .find(|m| m.category == Category::Flow && m.text.starts_with(LICENCE_ERROR))
}

fn log_line(line: &str, ignored: &[&str]) -> Option<Message> {
    let flow = |level: Level, text: &str| {
        Some(Message {
            category: Category::Flow,
            level,
            rule: None,
            text: text.trim_start_matches(':').trim().to_owned(),
        })
    };
    if line.starts_with(LICENCE_ERROR) {
        return flow(Level::Error, line);
    }
    // In OpenTitan's parser's order: the first that matches wins.
    if let Some(text) = line.strip_prefix("Error: ") {
        return flow(Level::Error, text);
    }
    if line.starts_with("ERROR") {
        return flow(Level::Error, line);
    }
    if let Some(text) = line.strip_prefix("  ERR ") {
        return flow(Level::Error, text);
    }
    if let Some(text) = line.strip_prefix("Warning: ") {
        return flow(Level::Warning, text);
    }
    if let Some(text) = line.strip_prefix("  WARN ") {
        let number = text
            .strip_prefix("[#")
            .and_then(|t| t.split_once(']'))
            .map(|(n, _)| n);
        if number.is_some_and(|n| ignored.contains(&n)) {
            return None;
        }
        return flow(Level::Warning, text);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report laid out as OpenTitan's parser reads one: made from its
    /// patterns, not from a run.
    const REPORT: &str = "\
Meridian RDC report

Summary of Policy: NEW

POLICY  NEW  13
 GROUP  SDC_ENV_LINT
 GROUP  WARNING
  INSTANCE  S_GENCLK             2  1  1
 GROUP  MRDC_SETUP_CHECKS
 GROUP  REVIEW
  INSTANCE  S_CONF_ENV           1  1
 GROUP  MRDC_ANALYSIS_CHECKS
 GROUP  ERROR
  INSTANCE  E_RST_METASTABILITY  9  3  6
 GROUP  WARNING
  INSTANCE  E_RST_METASTABILITY  2  1
 GROUP  INFO
  INSTANCE  I_RST_INFO           1  1

Rule Details of Policy: NEW

S_GENCLK: Generated clock IOC6 has no create_generated_clock
S_CONF_ENV: Conflicting constraints on scanmode
E_RST_METASTABILITY: top_earlgrey.u_a.q -> top_earlgrey.u_b.q in ScnPOR
E_RST_METASTABILITY: top_earlgrey.u_c.q -> top_earlgrey.u_d.q in ScnPOR
E_RST_METASTABILITY: top_earlgrey.u_e.q -> top_earlgrey.u_f.q in RstMgrSwRst
  E_RST_METASTABILITY: indented, so not a violation
E_RST_METASTABILITY: top_earlgrey.u_g.q -> top_earlgrey.u_h.q in ScnPOR
I_RST_INFO: 3 reset scenarios analysed
NOT_A_RULE: a line the summary does not name
";

    #[test]
    fn reads_rules_and_their_violations() {
        let report = parse_report(REPORT, "NEW").unwrap();
        let rules: Vec<_> = report
            .rules
            .iter()
            .map(|r| {
                (
                    r.name.as_str(),
                    &r.category,
                    r.level,
                    r.total,
                    r.new,
                    r.waived,
                )
            })
            .collect();
        assert_eq!(
            rules,
            [
                ("S_GENCLK", &Category::Sdc, Level::Warning, 2, 1, 1),
                ("S_CONF_ENV", &Category::Setup, Level::Review, 1, 1, 0),
                // Listed as an error and as a warning: it is an error, with
                // both listings' counts.
                (
                    "E_RST_METASTABILITY",
                    &Category::Rdc,
                    Level::Error,
                    11,
                    4,
                    6
                ),
                ("I_RST_INFO", &Category::Rdc, Level::Info, 1, 1, 0),
            ]
        );
        assert_eq!(report.messages.len(), 7);
        assert_eq!(report.messages[0].rule.as_deref(), Some("S_GENCLK"));
        assert_eq!(
            report.messages[0].text,
            "Generated clock IOC6 has no create_generated_clock"
        );
        assert_eq!(report.messages[2].level, Level::Error);
        assert_eq!(report.messages[2].category, Category::Rdc);
        assert!(report.mismatches().is_empty(), "{:?}", report.mismatches());
    }

    #[test]
    fn a_violation_has_its_rules_level_and_category() {
        let report = parse_report(REPORT, "NEW").unwrap();
        let got: Vec<_> = report
            .messages
            .iter()
            .map(|m| (m.level, m.category.label(), m.rule.as_deref().unwrap()))
            .collect();
        assert_eq!(got[1], (Level::Review, "setup", "S_CONF_ENV"));
        assert_eq!(got[2], (Level::Error, "rdc", "E_RST_METASTABILITY"));
        assert_eq!(got[6], (Level::Info, "rdc", "I_RST_INFO"));
    }

    #[test]
    fn a_violation_on_several_rows_is_one() {
        // Laid out as Meridian CDC 2022.A writes its report, with `-compat`:
        // violation 2 has a row for each flop the reset reaches.
        let report = "\
Summary of Policy: NEW
=============================================================
Type           Name                                      Total       New         
------------   ---------------------------------------   ---------   ---------
POLICY         NEW                                       3           3           
------------   ---------------------------------------   ---------   ---------
 GROUP         MCDC_ANALYSIS_CHECKS                      3           3           
------------   ---------------------------------------   ---------   ---------
 GROUP         ERROR                                     2           2           
------------   ---------------------------------------   ---------   ---------
  INSTANCE     W_ASYNC_RST_FLOPS                         2           2           
 GROUP         REVIEW                                    1           1           
  INSTANCE     CLK_GROUPS                                1           1           

=============================================================
Rule Details of Policy: NEW
=============================================================
W_ASYNC_RST_FLOPS - Reports flops receiving a reset from an asynchronous clock domain. (Total: 2   ; New: 2   )
RuleInstance: NEW/MCDC_ANALYSIS_CHECKS/ERROR/W_ASYNC_RST_FLOPS
Type                 RuleDataId   DrivingSignal   ReceivingFlop
------------------   ----------   -------------   -------------

W_ASYNC_RST_FLOPS:   1            u_a.q_o[0]      u_b.q   

W_ASYNC_RST_FLOPS:   2            u_c.q_o[0]      u_d.q   

W_ASYNC_RST_FLOPS:   2            u_c.q_o[0]      u_e.q   

CLK_GROUPS: CLK and AON_CLK are asynchronous
";
        let r = parse_report(report, "NEW").unwrap();
        assert_eq!(r.rules.len(), 2);
        let got: Vec<_> = r.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            got,
            [
                "u_a.q_o[0] | u_b.q",
                "u_c.q_o[0] | u_d.q",
                "CLK and AON_CLK are asynchronous"
            ]
        );
        assert!(r.mismatches().is_empty(), "{:?}", r.mismatches());
    }

    #[test]
    fn reads_cdc_groups() {
        let report = parse_report(
            "Summary of Policy: NEW\n GROUP MCDC_ANALYSIS_CHECKS\n GROUP ERROR\n  INSTANCE \
             W_MASYNC 1 1\n GROUP MCDC_SETUP_CHECKS\n GROUP WARNING\n  INSTANCE S_NOCLK 1 1\nRule \
             Details of Policy: NEW\nW_MASYNC: a\nS_NOCLK: b\n",
            "NEW",
        )
        .unwrap();
        assert_eq!(report.rules[0].category, Category::Cdc);
        assert_eq!(report.rules[1].category, Category::Setup);
    }

    #[test]
    fn a_group_within_a_severity_holds_the_parts_of_a_rule() {
        // As Meridian RDC 2022.A writes its summary: each reset scenario of
        // E_RST_METASTABILITY is a rule of its own.
        let report = "Summary of Policy: NEW\n GROUP MRDC_ANALYSIS_CHECKS 3 3\n GROUP ERROR 2 2\n GROUP E_RST_METASTABILITY 2 2\n  INSTANCE ERST_Scenario0 1 1\n  INSTANCE ERST_Scenario1 1 1\n GROUP WARNING 1 1\n  INSTANCE W_RST_COMBO_LOGIC 1 1\nRule Details of Policy: NEW\n";
        let r = parse_report(report, "NEW").unwrap();
        let got: Vec<_> = r
            .rules
            .iter()
            .map(|r| (r.name.as_str(), r.category.label(), r.level))
            .collect();
        assert_eq!(
            got,
            [
                ("ERST_Scenario0", "rdc", Level::Error),
                ("ERST_Scenario1", "rdc", Level::Error),
                ("W_RST_COMBO_LOGIC", "rdc", Level::Warning),
            ]
        );
    }

    #[test]
    fn an_unknown_group_is_kept_by_its_name() {
        let report = parse_report(
            "Summary of Policy: NEW\n GROUP MRDC_NEW_CHECKS\n GROUP ERROR\n  INSTANCE R 1 \
             1\nRule Details of Policy: NEW\nR: a\n",
            "NEW",
        )
        .unwrap();
        assert_eq!(
            report.rules[0].category,
            Category::Other("MRDC_NEW_CHECKS".into())
        );
    }

    #[test]
    fn a_report_without_the_summary_is_an_error() {
        let err = parse_report("E_RST_METASTABILITY: a\n", "NEW").unwrap_err();
        assert!(err.contains("Summary of Policy: NEW"), "{err}");
        let err = parse_report(REPORT, "WAIVED").unwrap_err();
        assert!(err.contains("Summary of Policy: WAIVED"), "{err}");
        let cut = &REPORT[..REPORT.find("Rule Details").unwrap()];
        let err = parse_report(cut, "NEW").unwrap_err();
        assert!(err.contains("Rule Details of Policy: NEW"), "{err}");
    }

    #[test]
    fn a_rule_outside_a_group_or_without_counts_is_an_error() {
        let err = parse_report(
            "Summary of Policy: NEW\n GROUP ERROR\n  INSTANCE R 1 1\nRule Details of Policy: NEW\n",
            "NEW",
        )
        .unwrap_err();
        assert!(err.contains("not in a group"), "{err}");
        let err = parse_report(
            "Summary of Policy: NEW\n GROUP SDC_ENV_LINT\n GROUP ERROR\n  INSTANCE R\nRule \
             Details of Policy: NEW\n",
            "NEW",
        )
        .unwrap_err();
        assert!(err.contains("no counts"), "{err}");
    }

    #[test]
    fn a_clean_report_has_no_violations() {
        let report = parse_report(
            "Summary of Policy: NEW\nPOLICY NEW 0\nRule Details of Policy: NEW\n",
            "NEW",
        )
        .unwrap();
        assert_eq!(report, Report::default());
    }

    #[test]
    fn mismatches_name_rules_whose_count_is_not_what_was_found() {
        let report = parse_report(
            "Summary of Policy: NEW\n GROUP SDC_ENV_LINT\n GROUP ERROR\n  INSTANCE R 3 2\nRule \
             Details of Policy: NEW\nR: a\n",
            "NEW",
        )
        .unwrap();
        assert_eq!(report.mismatches(), [("R", 2, 1)]);
    }

    #[test]
    fn reads_the_log() {
        let log = "\
FlexNet Licensing error:-15,10. System Error: 111
Error: cannot open file 'b.sv'
ERROR: elaboration failed
  ERR [#40001] could not resolve 'foo'
Warning: something about the run
  WARN [#25010] signal 'spare' is not used
  WARN [#39024] a construct is not supported
  INFO [#10001] analysing
Info: done
";
        let got = parse_log(log, IGNORED_WARNINGS);
        let got: Vec<_> = got.iter().map(|m| (m.level, m.text.as_str())).collect();
        assert_eq!(
            got,
            [
                (
                    Level::Error,
                    "FlexNet Licensing error:-15,10. System Error: 111"
                ),
                (Level::Error, "cannot open file 'b.sv'"),
                (Level::Error, "ERROR: elaboration failed"),
                (Level::Error, "[#40001] could not resolve 'foo'"),
                (Level::Warning, "something about the run"),
                (Level::Warning, "[#39024] a construct is not supported"),
            ]
        );
        let all = parse_log(log, &[]);
        assert!(all.iter().any(|m| m.text.contains("#25010")));
    }

    #[test]
    fn a_message_on_two_lines_is_one() {
        // As Meridian CDC 2022.A writes them: where, then what.
        let log = "\
**> set_user_reset_synchronizer -name s prim_rst_sync
  WARN [#95046] : on line 9 in file /w/script/run.tcl
                : Module \"prim_rst_sync\" specified for \"set_user_reset_synchronizer\" command not found in the design
  ERR  [#96033] : on line 9 in file /w/script/run.tcl
                : Empty module list provided in the \"set_user_reset_synchronizer\" command
  WARN [#25010] : on line 3 in file a.sv
                : Signal \"spare\" is unused
  INFO [#19001] : Analyzing file \"a.sv\".
                : more about it
";
        let got = parse_log(log, IGNORED_WARNINGS);
        let got: Vec<_> = got.iter().map(|m| (m.level, m.text.as_str())).collect();
        assert_eq!(
            got,
            [
                (
                    Level::Warning,
                    "[#95046] Module \"prim_rst_sync\" specified for \"set_user_reset_synchronizer\" command not found in the design (on line 9 in file /w/script/run.tcl)"
                ),
                (
                    Level::Error,
                    "[#96033] Empty module list provided in the \"set_user_reset_synchronizer\" command (on line 9 in file /w/script/run.tcl)"
                ),
            ]
        );
    }

    #[test]
    fn finds_a_licensing_error() {
        let log = parse_log("Error: x\nFlexNet Licensing error:-15,10.\n", &[]);
        assert_eq!(
            licence_error(&log).map(|m| m.text.as_str()),
            Some("FlexNet Licensing error:-15,10.")
        );
        assert!(licence_error(&parse_log("Error: x\n", &[])).is_none());
    }
}
