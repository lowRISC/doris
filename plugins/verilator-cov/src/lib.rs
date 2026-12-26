// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Functional coverage from Verilator.
//!
//! Verilator ignores covergroups, but it counts concurrent cover properties
//! (`--coverage-user`). So before a build, each bin of a covergroup is
//! written again as a cover property, and after a run the counts of those
//! properties are reported as the covergroups they came from:
//!
//! ```text
//! covergroup cg @(posedge clk iff (G));
//!   cp: coverpoint EXPR iff (C) { bins B = {V}; }
//! ```
//!
//! becomes
//!
//! ```text
//! doris_cov__<module>__cg__cp__B: cover property
//!   (@(posedge clk) (G) && (C) && ((EXPR) inside {V}));
//! ```
//!
//! Only what that form can say is rewritten: covergroups in a module,
//! sampled on a clock edge, with labelled coverpoints and bins that list
//! values. `default` bins are left out, as they are of a covergroup's own
//! coverage. Anything else is listed as unsupported and not counted.
//!
//! The Verilator plugin does the rewriting, in its `instrument` step, and
//! the `doris` coverage reporter plugin reads the counts. This crate is
//! what they share: the names one writes are the names the other reads.

pub mod database;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What `instrument` reads and writes files with: the host's files in a
/// plugin, and the machine's in a test.
pub trait Files {
    fn read_to_string(&self, path: &Path) -> Result<String, String>;
    fn write(&self, path: &Path, text: &str) -> Result<(), String>;
    fn create_dir_all(&self, path: &Path) -> Result<(), String>;
}

/// The coverage of one scope, a module with covergroups, as a coverage
/// reporter's summary has it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoverageScope {
    pub name: String,
    /// The average of the scope's covergroups, in percent.
    pub average: f64,
    /// Bins covered.
    pub covered: u32,
    /// Bins in all.
    pub total: u32,
}

/// Text made safe to put in HTML.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The three count cells of a doris report's tables: covered, total and
/// the rate, shaded from red at 0 % to green at 100 %.
fn rate_cells(covered: u32, total: u32) -> String {
    let rate = if total == 0 {
        "<td class=\"num muted\">-</td>".to_owned()
    } else {
        let rate = f64::from(covered) / f64::from(total);
        format!(
            "<td class=\"num rate\" style=\"--h: {:.0}\">{:.2} %</td>",
            rate * 120.0,
            rate * 100.0
        )
    };
    format!("<td class=\"num\">{covered}</td><td class=\"num\">{total}</td>{rate}")
}

/// What starts the name of every cover property made from a bin.
const PREFIX: &str = "doris_cov";
/// Between the parts of a cover property's name.
const SEP: &str = "__";

pub const SUMMARY: &str = "summary.json";
pub const DETAIL: &str = "detail.txt";
/// The directory of the HTML report, and the page in it.
pub const HTML: &str = "html";
pub const HTML_INDEX: &str = "html/index.html";

/// A source file with its covergroup bins written again as cover properties.
#[derive(Debug, Default, PartialEq)]
pub struct Rewrite {
    /// The source, with the cover properties added. The covergroups are
    /// left in: Verilator skips them.
    pub text: String,
    /// Cover properties added.
    pub bins: usize,
    /// What was not rewritten, and why.
    pub unsupported: Vec<String>,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// `src` with comments turned into spaces and, if `strings` is set, the
/// content of string literals too. Every other byte keeps its place, so an
/// offset into one is an offset into the other.
fn mask(src: &[u8], strings: bool) -> Vec<u8> {
    let mut out = src.to_vec();
    let mut i = 0;
    while i < src.len() {
        match (src[i], src.get(i + 1)) {
            (b'/', Some(b'/')) => {
                while i < src.len() && src[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            (b'/', Some(b'*')) => {
                let end = find(src, i + 2, b"*/").map_or(src.len(), |e| e + 2);
                for b in &mut out[i..end] {
                    if *b != b'\n' {
                        *b = b' ';
                    }
                }
                i = end;
            }
            (b'"', _) => {
                i += 1;
                while i < src.len() && src[i] != b'"' {
                    let escaped = src[i] == b'\\' && i + 1 < src.len();
                    for _ in 0..=usize::from(escaped) {
                        if strings {
                            out[i] = b' ';
                        }
                        i += 1;
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

fn find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Where the whole word `word` next starts in `code`, at or after `from`
/// and before `to`.
fn find_word(code: &[u8], from: usize, to: usize, word: &str) -> Option<usize> {
    let w = word.as_bytes();
    let mut at = from;
    while let Some(p) = find(&code[..to.min(code.len())], at, w) {
        let before = p == 0 || !is_word(code[p - 1]);
        let after = code.get(p + w.len()).is_none_or(|&b| !is_word(b));
        if before && after {
            return Some(p);
        }
        at = p + 1;
    }
    None
}

/// The index just past the bracket that closes the one at `open`.
fn close(code: &[u8], open: usize) -> Option<usize> {
    let (o, c) = match code.get(open)? {
        b'(' => (b'(', b')'),
        b'{' => (b'{', b'}'),
        b'[' => (b'[', b']'),
        _ => return None,
    };
    let mut depth = 0usize;
    for (i, &b) in code.iter().enumerate().skip(open) {
        if b == o {
            depth += 1;
        } else if b == c {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
    }
    None
}

fn skip_space(code: &[u8], mut i: usize) -> usize {
    while code.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
        i += 1;
    }
    i
}

/// The identifier at `i`, and the index just past it.
fn ident(code: &[u8], i: usize) -> Option<(String, usize)> {
    let mut end = i;
    while code.get(end).is_some_and(|&b| is_word(b)) {
        end += 1;
    }
    let first = *code.get(i)?;
    (end > i && !first.is_ascii_digit())
        .then(|| (String::from_utf8_lossy(&code[i..end]).into_owned(), end))
}

/// The word that ends just before `i`, skipping white space.
fn word_before(code: &[u8], mut i: usize) -> &[u8] {
    while i > 0 && code[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let end = i;
    while i > 0 && is_word(code[i - 1]) {
        i -= 1;
    }
    &code[i..end]
}

/// Source text on one line, with runs of white space made one space.
fn squash(text: &[u8]) -> String {
    String::from_utf8_lossy(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The design unit a position is in: its keyword and name, and where its
/// end keyword starts.
struct Unit {
    keyword: &'static str,
    name: String,
    end: usize,
}

const UNITS: [(&str, &str); 5] = [
    ("module", "endmodule"),
    ("interface", "endinterface"),
    ("program", "endprogram"),
    ("class", "endclass"),
    ("package", "endpackage"),
];

/// The innermost design unit that holds `pos`.
fn unit_at(code: &[u8], pos: usize) -> Option<Unit> {
    let mut stack: Vec<(&'static str, &'static str, String)> = Vec::new();
    let mut i = 0;
    while i < pos {
        if !is_word(code[i]) || (i > 0 && is_word(code[i - 1])) {
            i += 1;
            continue;
        }
        let Some((word, end)) = ident(code, i) else {
            i += 1;
            continue;
        };
        if let Some(&(open, shut)) = UNITS.iter().find(|(o, _)| *o == word) {
            // `virtual interface x`, `typedef class x` and `interface class`
            // name a type. They open nothing.
            let before = word_before(code, i);
            let names_a_type = matches!(before, b"virtual" | b"typedef" | b"interface")
                || (open == "class" && before == b"extends");
            if !names_a_type {
                let mut at = skip_space(code, end);
                let mut name = ident(code, at);
                // A lifetime may come between the keyword and the name.
                if let Some((w, e)) = &name {
                    if matches!(w.as_str(), "automatic" | "static") {
                        at = skip_space(code, *e);
                        name = ident(code, at);
                    }
                }
                stack.push((open, shut, name.map(|(n, _)| n).unwrap_or_default()));
            }
        } else if UNITS.iter().any(|(_, s)| *s == word) {
            stack.pop();
        }
        i = end;
    }
    let (keyword, shut, name) = stack.pop()?;
    Some(Unit {
        keyword,
        name,
        end: find_word(code, pos, code.len(), shut)?,
    })
}

/// A cover property's name, or the start of one, as the path of what it
/// was made from: `module.covergroup.coverpoint.bin`.
fn readable(name: &str) -> String {
    name.trim_start_matches(PREFIX)
        .trim_start_matches(SEP)
        .replace(SEP, ".")
}

/// The comma-separated items of a `{...}` value list, without the braces.
fn items(list: &[u8]) -> Vec<String> {
    let inner = &list[1..list.len() - 1];
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0);
    for (i, &b) in inner.iter().enumerate() {
        match b {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            b',' if depth == 0 => {
                out.push(squash(&inner[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(squash(&inner[start..]));
    out
}

/// The cover properties for the bins of one coverpoint's `{...}` block.
#[allow(clippy::too_many_arguments)]
fn bins(
    src: &[u8],
    code: &[u8],
    block: (usize, usize),
    name: &str,
    sample: &str,
    expr: &str,
    out: &mut Vec<String>,
    unsupported: &mut Vec<String>,
) {
    let (mut depth, mut start) = (0i32, block.0 + 1);
    for i in block.0 + 1..block.1 - 1 {
        match code[i] {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            b';' if depth == 0 => {
                bin(src, code, (start, i), name, sample, expr, out, unsupported);
                start = i + 1;
            }
            _ => {}
        }
    }
}

/// The cover property for one `bins` statement, at `stmt` without its `;`.
#[allow(clippy::too_many_arguments)]
fn bin(
    src: &[u8],
    code: &[u8],
    stmt: (usize, usize),
    name: &str,
    sample: &str,
    expr: &str,
    out: &mut Vec<String>,
    unsupported: &mut Vec<String>,
) {
    let mut at = skip_space(code, stmt.0);
    let Some((mut word, mut end)) = ident(code, at) else {
        return;
    };
    let wildcard = word == "wildcard";
    if wildcard {
        at = skip_space(code, end);
        match ident(code, at) {
            Some((w, e)) => (word, end) = (w, e),
            None => return,
        }
    }
    if !matches!(word.as_str(), "bins" | "illegal_bins" | "ignore_bins") {
        // An option, such as `option.weight = 2`.
        return;
    }
    let Some((bin_name, end)) = ident(code, skip_space(code, end)) else {
        return;
    };
    let label = format!("{name}{SEP}{bin_name}");
    let what = format!("{}.{bin_name}", readable(name));
    if word != "bins" {
        unsupported.push(format!("{what}: {word}"));
        return;
    }
    let at = skip_space(code, end);
    let rest = squash(&src[at..stmt.1]);
    let value_at = (code.get(at) == Some(&b'='))
        .then(|| skip_space(code, at + 1))
        .filter(|&v| code.get(v) == Some(&b'{'));
    if rest.trim_start_matches('=').trim() == "default" {
        return;
    }
    let value_end = value_at.and_then(|v| close(code, v).filter(|&e| e <= stmt.1));
    let (Some(value_at), Some(value_end)) = (value_at, value_end) else {
        unsupported.push(format!("{what}: bins `{rest}`"));
        return;
    };
    if skip_space(code, value_end) < stmt.1 || bin_name.contains(SEP) {
        unsupported.push(format!("{what}: bins `{rest}`"));
        return;
    }
    let value = &src[value_at..value_end];
    let hit = if wildcard {
        let items = items(value);
        if items.iter().any(|v| v.starts_with('[')) {
            unsupported.push(format!("{what}: a range in wildcard bins"));
            return;
        }
        items
            .iter()
            .map(|v| format!("(({expr}) ==? {v})"))
            .collect::<Vec<_>>()
            .join(" || ")
    } else {
        format!("(({expr}) inside {})", squash(value))
    };
    out.push(format!("  {label}: cover property ({sample} && ({hit}));"));
}

/// The cover properties for the coverpoints of one covergroup body.
fn coverpoints(
    src: &[u8],
    code: &[u8],
    body: (usize, usize),
    name: &str,
    sample: &str,
    out: &mut Vec<String>,
    unsupported: &mut Vec<String>,
) {
    let group = readable(name);
    if find_word(code, body.0, body.1, "cross").is_some() {
        unsupported.push(format!("{group}: a cross"));
    }
    let mut at = body.0;
    while let Some(kw) = find_word(code, at, body.1, "coverpoint") {
        let mut head = kw + "coverpoint".len();
        at = head;
        // The label, before the `:` in front of the keyword.
        let mut colon = kw;
        while colon > body.0 && code[colon - 1].is_ascii_whitespace() {
            colon -= 1;
        }
        let label = (colon > body.0 && code[colon - 1] == b':')
            .then(|| String::from_utf8_lossy(word_before(code, colon - 1)).into_owned())
            .filter(|l| !l.is_empty() && !l.contains(SEP));
        // The bins block is the first `{...}` that is not part of the
        // sampled expression, such as a concatenation, or its `iff (...)`.
        let mut iff = None;
        let mut expr_end = None;
        let block = loop {
            head = skip_space(code, head);
            match code.get(head) {
                Some(b'{') => {
                    let Some(end) = close(code, head).filter(|&e| e <= body.1) else {
                        break None;
                    };
                    let inner = &code[head + 1..end - 1];
                    let empty = inner.iter().all(|b| b.is_ascii_whitespace());
                    let has_bins = ["bins", "illegal_bins", "ignore_bins", "option"]
                        .iter()
                        .any(|w| find_word(inner, 0, inner.len(), w).is_some());
                    if empty || has_bins {
                        break Some((head, end));
                    }
                    head = end;
                }
                Some(b'(' | b'[') => match close(code, head) {
                    Some(end) => head = end,
                    None => break None,
                },
                Some(b';') | None => break None,
                Some(_) if head >= body.1 => break None,
                Some(_) => {
                    if find_word(code, head, head + 3, "iff") == Some(head) {
                        let open = skip_space(code, head + 3);
                        match close(code, open) {
                            Some(end) if code[open] == b'(' => {
                                expr_end.get_or_insert(head);
                                iff = Some(squash(&src[open..end]));
                                head = end;
                                continue;
                            }
                            _ => break None,
                        }
                    }
                    head += 1;
                }
            }
        };
        let label_or = label.clone().unwrap_or_else(|| "(unlabelled)".into());
        let (Some(label), Some(block)) = (label, block) else {
            unsupported.push(format!(
                "{group}.{label_or}: a coverpoint with no label or no bins"
            ));
            continue;
        };
        at = block.1;
        let expr = squash(&src[kw + "coverpoint".len()..expr_end.unwrap_or(block.0)]);
        let sample = match iff {
            Some(cond) => format!("{sample} && {cond}"),
            None => sample.to_owned(),
        };
        let name = format!("{name}{SEP}{label}");
        bins(src, code, block, &name, &sample, &expr, out, unsupported);
    }
}

/// Write each covergroup bin in `text` again as a cover property. With
/// `scopes`, only the covergroups of those modules.
pub fn rewrite(text: &str, scopes: &[String]) -> Rewrite {
    // `code` is searched: nothing in a comment or a string is found in it.
    // `src` is what properties are made from: it has no comments, which
    // would end a property early, but still has its strings.
    let code = mask(text.as_bytes(), true);
    let src = &mask(text.as_bytes(), false)[..];
    // Where to add cover properties, and which.
    let mut added: Vec<(usize, Vec<String>)> = Vec::new();
    let mut unsupported = Vec::new();
    let mut at = 0;
    while let Some(kw) = find_word(&code, at, code.len(), "covergroup") {
        at = kw + "covergroup".len();
        let Some((group, after_name)) = ident(&code, skip_space(&code, at)) else {
            continue;
        };
        let Some(end) = find_word(&code, after_name, code.len(), "endgroup") else {
            continue;
        };
        at = end;
        let Some(unit) = unit_at(&code, kw) else {
            continue;
        };
        if !scopes.is_empty() && !scopes.contains(&unit.name) {
            continue;
        }
        if unit.keyword == "class" || unit.keyword == "package" {
            unsupported.push(format!("{group}: a covergroup in a {}", unit.keyword));
            continue;
        }
        if group.contains(SEP) || unit.name.contains(SEP) || unit.name.is_empty() {
            unsupported.push(format!("{group}: a name with `{SEP}` in it"));
            continue;
        }
        // The sampling event: `@(posedge clk)` or `@(posedge clk iff (G))`.
        let event_at = skip_space(&code, after_name);
        let open = skip_space(&code, event_at + 1);
        let event = (code.get(event_at) == Some(&b'@') && code.get(open) == Some(&b'('))
            .then(|| close(&code, open))
            .flatten()
            .and_then(|shut| {
                let from = skip_space(&code, open + 1);
                let (edge, e) = ident(&code, from)?;
                let (clock, e) = ident(&code, skip_space(&code, e))?;
                let rest = skip_space(&code, e);
                let guard = if rest == shut - 1 {
                    None
                } else if find_word(&code, rest, rest + 3, "iff") == Some(rest) {
                    Some(squash(&src[rest + 3..shut - 1]))
                } else {
                    return None;
                };
                matches!(edge.as_str(), "posedge" | "negedge").then_some((edge, clock, guard, shut))
            });
        let Some((edge, clock, guard, body_at)) = event else {
            unsupported.push(format!(
                "{group}: not sampled on a clock edge, as `@(posedge clk)`"
            ));
            continue;
        };
        let sample = match guard {
            Some(g) => format!("@({edge} {clock}) ({g})"),
            None => format!("@({edge} {clock}) 1'b1"),
        };
        let name = format!("{PREFIX}{SEP}{}{SEP}{group}", unit.name);
        let mut props = Vec::new();
        coverpoints(
            src,
            &code,
            (body_at, end),
            &name,
            &sample,
            &mut props,
            &mut unsupported,
        );
        match added.iter_mut().find(|(at, _)| *at == unit.end) {
            Some((_, list)) => list.extend(props),
            None => added.push((unit.end, props)),
        }
    }
    added.sort_by_key(|(at, _)| *at);
    let mut out = String::new();
    let mut from = 0;
    let mut count = 0;
    for (at, props) in &added {
        if props.is_empty() {
            continue;
        }
        count += props.len();
        out.push_str(&text[from..*at]);
        out.push_str("// Added by doris: a property for each covergroup bin above.\n");
        for p in props {
            out.push_str(p);
            out.push('\n');
        }
        from = *at;
    }
    out.push_str(&text[from..]);
    Rewrite {
        text: out,
        bins: count,
        unsupported,
    }
}

/// A C++ source to build into a Verilator binary whose testbench runs until
/// it is stopped. On SIGTERM or SIGINT it writes the coverage collected so
/// far to `coverage.dat` in the working directory and exits cleanly.
/// Verilator only writes coverage when asked, and nothing else would ask.
/// Standard output is line buffered, so a log file keeps up with the run.
pub const SUPPORT_CC: &str = r#"// Written by doris. See plugins/verilator-cov/src/lib.rs.
#include <csignal>
#include <cstdio>
#include <pthread.h>
#include <unistd.h>

#include "verilated.h"
#if VM_COVERAGE
#include "verilated_cov.h"
#endif

namespace {

pthread_t main_thread;

// The testbench may never return to the simulation loop: it can block in
// DPI code, waiting for its peer. So the handler does the work itself.
void stop(int sig) {
  // DPI code may run threads of its own. Only the simulation thread has a
  // context, so hand the signal to it.
  if (!pthread_equal(pthread_self(), main_thread)) {
    pthread_kill(main_thread, sig);
    return;
  }
#if VM_COVERAGE
  if (VerilatedContext* ctx = Verilated::threadContextp()) {
    ctx->coveragep()->write("coverage.dat");
  }
#endif
  std::fflush(nullptr);
  _exit(0);
}

struct Install {
  Install() {
    main_thread = pthread_self();
    std::setvbuf(stdout, nullptr, _IOLBF, 0);
    std::signal(SIGTERM, stop);
    std::signal(SIGINT, stop);
  }
} install;

}  // namespace
"#;

/// The hits of one bin: its covergroup's module, covergroup, coverpoint and
/// its own name.
pub type Bin = ([String; 4], u64);

/// Undo Verilator's encoding of a name: `__0XX` is the character `XX`.
pub fn demangle(name: &str) -> String {
    let b = name.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i..].starts_with(b"__0") && i + 5 <= b.len())
            .then(|| std::str::from_utf8(&b[i + 3..i + 5]).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(c) => {
                out.push(c);
                i += 5;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The bins in a Verilator coverage file, in the file's order. A module
/// with several instances has a point for each: their hits are added.
pub fn read_bins(dat: &str) -> Vec<Bin> {
    let mut bins: Vec<Bin> = Vec::new();
    let mut index: HashMap<[String; 4], usize> = HashMap::new();
    for line in dat.lines() {
        // C '<key>' <count>, where the key is fields of `\x01name\x02value`.
        let Some((key, count)) = line.strip_prefix("C '").and_then(|l| l.rsplit_once("' ")) else {
            continue;
        };
        let Ok(count) = count.trim().parse::<u64>() else {
            continue;
        };
        let field = |name: &str| {
            key.split('\x01')
                .filter_map(|f| f.split_once('\x02'))
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v)
        };
        if !field("page").is_some_and(|p| p.starts_with("v_user")) {
            continue;
        }
        let name = demangle(field("o").unwrap_or_default());
        let parts: Vec<&str> = name.split(SEP).collect();
        let [PREFIX, module, group, point, bin] = parts[..] else {
            continue;
        };
        let id = [module, group, point, bin].map(str::to_owned);
        match index.get(&id) {
            Some(&i) => bins[i].1 += count,
            None => {
                index.insert(id.clone(), bins.len());
                bins.push((id, count));
            }
        }
    }
    bins
}

/// `bins` as a tree in their order: module, covergroup, coverpoint, bins.
type Tree<'a> = Vec<(&'a str, Vec<(&'a str, Vec<(&'a str, Vec<(&'a str, u64)>)>)>)>;

fn tree(bins: &[Bin]) -> Tree<'_> {
    let mut modules: Tree = Vec::new();
    for ([module, group, point, bin], hits) in bins {
        let m = match modules.iter().position(|(n, _)| n == module) {
            Some(i) => i,
            None => {
                modules.push((module, Vec::new()));
                modules.len() - 1
            }
        };
        let groups = &mut modules[m].1;
        let g = match groups.iter().position(|(n, _)| n == group) {
            Some(i) => i,
            None => {
                groups.push((group, Vec::new()));
                groups.len() - 1
            }
        };
        let points = &mut groups[g].1;
        let p = match points.iter().position(|(n, _)| n == point) {
            Some(i) => i,
            None => {
                points.push((point, Vec::new()));
                points.len() - 1
            }
        };
        points[p].1.push((bin, *hits));
    }
    modules
}

fn percent(covered: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        100.0 * covered as f64 / total as f64
    }
}

fn covered(bins: &[(&str, u64)]) -> usize {
    bins.iter().filter(|(_, hits)| *hits > 0).count()
}

/// The coverage of each module with covergroups, worked out as IMC does: a
/// coverpoint's coverage is its share of bins hit, a covergroup's the
/// average of its coverpoints, and a module's the average of its
/// covergroups.
pub fn summarise(bins: &[Bin]) -> Vec<CoverageScope> {
    tree(bins)
        .iter()
        .map(|(module, groups)| {
            let mut average = 0.0;
            let (mut hit, mut total) = (0, 0);
            for (_, points) in groups {
                let mut group = 0.0;
                for (_, bins) in points {
                    group += percent(covered(bins), bins.len());
                    hit += covered(bins);
                    total += bins.len();
                }
                average += group / points.len() as f64;
            }
            CoverageScope {
                name: (*module).to_owned(),
                // To two places, as the report shows it.
                average: (100.0 * average / groups.len() as f64).round() / 100.0,
                covered: hit as u32,
                total: total as u32,
            }
        })
        .collect()
}

/// Every bin and its hits, as text.
pub fn detail(bins: &[Bin]) -> String {
    let mut out = String::new();
    for (module, groups) in tree(bins) {
        let _ = writeln!(out, "{module}");
        for (group, points) in groups {
            let hit: usize = points.iter().map(|(_, b)| covered(b)).sum();
            let total: usize = points.iter().map(|(_, b)| b.len()).sum();
            let average = points
                .iter()
                .map(|(_, b)| percent(covered(b), b.len()))
                .sum::<f64>()
                / points.len() as f64;
            let _ = writeln!(
                out,
                "  {group:<38} {average:6.2}%, {:6.2}% ({hit}/{total})",
                percent(hit, total)
            );
            for (point, bins) in points {
                let _ = writeln!(
                    out,
                    "    {point:<36} {:6.2}% ({}/{})",
                    percent(covered(&bins), bins.len()),
                    covered(&bins),
                    bins.len()
                );
                for (bin, hits) in bins {
                    let _ = writeln!(out, "      {bin:<34} {hits}");
                }
            }
        }
    }
    out
}

/// Every module, covergroup, coverpoint and bin, as the body of a page: a
/// table of the modules, then for each covergroup its coverpoints with the
/// bins not hit, and every bin's hits behind a fold.
pub fn html_body(bins: &[Bin]) -> String {
    let scopes = summarise(bins);
    let mut b = String::from("<h1>Functional coverage</h1>\n");
    b.push_str(
        "<p class=\"muted\">The covergroup bins of this run alone, counted by Verilator as \
         cover properties. A bin is covered when it was hit once.</p>\n",
    );
    if scopes.is_empty() {
        b.push_str("<p>The run counted no covergroup bins.</p>\n");
    } else {
        b.push_str(
            "<div class=\"scroll\"><table>\n<tr><th>Scope</th>\
             <th class=\"num\">Covergroup average</th><th class=\"num\">Bins covered</th>\
             <th class=\"num\">Bins</th><th class=\"num\">Covered</th></tr>\n",
        );
        for s in &scopes {
            let name = escape(&s.name);
            let _ = writeln!(
                b,
                "<tr><td class=\"mono\"><a href=\"#{name}\">{name}</a></td>\
                 <td class=\"num\">{:.2} %</td>{}</tr>",
                s.average,
                rate_cells(s.covered, s.total)
            );
        }
        let (hit, total) = scopes
            .iter()
            .fold((0, 0), |(c, n), s| (c + s.covered, n + s.total));
        let _ = writeln!(
            b,
            "<tr class=\"total\"><td colspan=\"2\">Total</td>{}</tr>\n</table></div>",
            rate_cells(hit, total)
        );
    }
    for (module, groups) in tree(bins) {
        let module = escape(module);
        let _ = writeln!(b, "<h2 id=\"{module}\" class=\"mono\">{module}</h2>");
        for (group, points) in groups {
            let average = points
                .iter()
                .map(|(_, b)| percent(covered(b), b.len()))
                .sum::<f64>()
                / points.len() as f64;
            let _ = writeln!(
                b,
                "<h3><span class=\"mono\">{}</span> <span class=\"muted\">average {average:.2} %</span></h3>",
                escape(group)
            );
            b.push_str(
                "<div class=\"scroll\"><table>\n<tr><th>Coverpoint</th>\
                 <th class=\"num\">Bins covered</th><th class=\"num\">Bins</th>\
                 <th class=\"num\">Covered</th><th>Bins not hit</th></tr>\n",
            );
            for (point, bins) in &points {
                let missed: Vec<String> = bins
                    .iter()
                    .filter(|(_, hits)| *hits == 0)
                    .map(|(bin, _)| escape(bin))
                    .collect();
                let missed = if missed.is_empty() {
                    "<span class=\"muted\">none</span>".to_owned()
                } else {
                    format!("<span class=\"mono\">{}</span>", missed.join(" "))
                };
                let _ = writeln!(
                    b,
                    "<tr><td class=\"mono\">{}</td>{}<td>{missed}</td></tr>",
                    escape(point),
                    rate_cells(covered(bins) as u32, bins.len() as u32)
                );
            }
            b.push_str("</table></div>\n<details><summary>Every bin and its hits</summary>\n");
            b.push_str(
                "<div class=\"scroll\"><table>\n<tr><th>Coverpoint</th><th>Bin</th>\
                 <th class=\"num\">Hits</th></tr>\n",
            );
            for (point, bins) in &points {
                for (bin, hits) in bins {
                    let hits = match hits {
                        0 => "<span class=\"badge fail\">not hit</span>".to_owned(),
                        n => n.to_string(),
                    };
                    let _ = writeln!(
                        b,
                        "<tr><td class=\"mono\">{}</td><td class=\"mono\">{}</td>\
                         <td class=\"num\">{hits}</td></tr>",
                        escape(point),
                        escape(bin)
                    );
                }
            }
            b.push_str("</table></div>\n</details>\n");
        }
    }
    b
}

/// The waves a simulation built with them writes, in the run's directory.
pub const WAVES_FILE: &str = "waves.fst";

/// The source that starts the dump in a simulation built with waves: a
/// module bound into the top, so it needs no change to the testbench. The
/// run asks for waves with the `+doris_waves` plusarg.
fn waves_source(top: &str) -> String {
    format!(
        "// Written by doris. See plugins/verilator-cov/src/lib.rs.\n\
         module doris_waves;\n  initial begin\n    if ($test$plusargs(\"doris_waves\")) begin\n      \
         $dumpfile(\"{WAVES_FILE}\");\n      $dumpvars;\n    end\n  end\nendmodule\n\n\
         bind {top} doris_waves doris_waves_i ();\n"
    )
}

/// What `instrument` wrote.
pub struct Instrumented {
    pub filelist: PathBuf,
    pub sources: PathBuf,
    pub support: PathBuf,
    pub unsupported: PathBuf,
}

/// Where `instrument` writes, given its directory.
pub fn instrumented(dir: &Path) -> Instrumented {
    Instrumented {
        filelist: dir.join("filelist.f"),
        sources: dir.join("src"),
        support: dir.join("doris_support.cc"),
        unsupported: dir.join("unsupported.txt"),
    }
}

/// Make the filelist a Verilator build uses from a flattened one: the same
/// list with `SUPPORT_CC` added and, if `coverage` is wanted, with each
/// source that has covergroups replaced by a rewritten copy. With `waves`,
/// the top module's name, a source that dumps waves is added too.
///
/// Paths in a filelist are relative to a step's directory, and step
/// directories are siblings, so they are read and written from `dir` as
/// they are.
pub fn instrument(
    fs: &impl Files,
    dir: &Path,
    filelist: &Path,
    coverage: Option<&[String]>,
    waves: Option<&str>,
) -> Result<(), String> {
    let out = instrumented(dir);
    let text = fs
        .read_to_string(filelist)
        .map_err(|e| format!("reading {}: {e}", filelist.display()))?;
    fs.create_dir_all(&out.sources)?;
    fs.write(&out.support, SUPPORT_CC)?;
    let step = dir.file_name().unwrap_or_default().to_string_lossy();
    let mut list = String::new();
    let mut include_dirs: Vec<String> = Vec::new();
    let mut unsupported = String::new();
    for (n, line) in text.lines().enumerate() {
        let entry = line.trim();
        let is_source =
            [".sv", ".v"].iter().any(|e| entry.ends_with(e)) && !entry.starts_with(['-', '+']);
        let source = (is_source && coverage.is_some())
            .then(|| fs.read_to_string(&dir.join(entry)).ok())
            .flatten()
            .filter(|s| s.contains("covergroup"));
        let rewritten = source
            .map(|s| rewrite(&s, coverage.unwrap_or_default()))
            .filter(|r| r.bins > 0 || !r.unsupported.is_empty());
        let Some(rewritten) = rewritten else {
            list.push_str(line);
            list.push('\n');
            continue;
        };
        for u in &rewritten.unsupported {
            let _ = writeln!(unsupported, "{entry}: {u}");
        }
        let path = Path::new(entry);
        let name = format!(
            "{n}-{}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        fs.write(&out.sources.join(&name), &rewritten.text)?;
        let _ = writeln!(list, "../{step}/src/{name}");
        // The copy is in another directory, so say where the original was
        // for the files it includes from beside itself.
        if let Some(parent) = path.parent().map(|p| p.display().to_string()) {
            if !include_dirs.contains(&parent) {
                include_dirs.push(parent);
            }
        }
    }
    for d in include_dirs {
        let _ = writeln!(list, "+incdir+{d}");
    }
    if let Some(top) = waves {
        fs.write(&out.sources.join("doris_waves.sv"), &waves_source(top))?;
        let _ = writeln!(list, "../{step}/src/doris_waves.sv");
    }
    let _ = writeln!(list, "../{step}/doris_support.cc");
    fs.write(&out.filelist, &list)?;
    fs.write(&out.unsupported, &unsupported)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The machine's files.
    struct Disk;

    impl Files for Disk {
        fn read_to_string(&self, path: &Path) -> Result<String, String> {
            fs::read_to_string(path).map_err(|e| e.to_string())
        }

        fn write(&self, path: &Path, text: &str) -> Result<(), String> {
            fs::write(path, text).map_err(|e| e.to_string())
        }

        fn create_dir_all(&self, path: &Path) -> Result<(), String> {
            fs::create_dir_all(path).map_err(|e| e.to_string())
        }
    }

    const SOURCE: &str = r#"module isa_coverage (input logic clk_i, input logic rst_ni);
  // covergroup in_a_comment @(posedge clk_i);
  covergroup cg_itype @(posedge clk_i iff (valid && rst_ni));
    option.per_instance = 1;
    option.comment = "bins; of { all sorts";
    // R-type
    cp_r_type: coverpoint {funct7, funct3} iff (opcode == 7'b0110011) {
      bins ADD = {10'b0000000_000};
      bins SUB = {10'b0100000_000, 10'h3};
      bins ERR = default;
    }
    cp_lui: coverpoint opcode {
      wildcard bins LUI = {7'b01101??, 7'b1??0000};
      bins RANGE[] = {[0:3]};
      illegal_bins BAD = {7'h7f};
    }
    cp_ymodesw: coverpoint funct3 iff (
        rs2 == 5'b00000  &&  // rs2=x0
        rd  != 5'b00000
    ) {
      bins ONE = {[1:2]};
    }
    cx: cross cp_lui, cp_r_type;
  endgroup

  covergroup cg_event @(some_event);
    cp: coverpoint x { bins A = {1}; }
  endgroup

  cg_itype cg = new();
endmodule

module other;
  covergroup cg_plain @(negedge clk);
    cp: coverpoint x { bins A = {1}; }
  endgroup
endmodule
"#;

    #[test]
    fn rewrites_bins_as_cover_properties() {
        let r = rewrite(SOURCE, &[]);
        let props: Vec<&str> = r
            .text
            .lines()
            .filter(|l| l.contains("cover property"))
            .map(str::trim)
            .collect();
        let sample = "@(posedge clk_i) ((valid && rst_ni))";
        assert_eq!(
            props,
            [
                &format!(
                    "doris_cov__isa_coverage__cg_itype__cp_r_type__ADD: cover property ({sample} \
                     && (opcode == 7'b0110011) && ((({{funct7, funct3}}) inside {{10'b0000000_000}})));"
                ),
                &format!(
                    "doris_cov__isa_coverage__cg_itype__cp_r_type__SUB: cover property ({sample} \
                     && (opcode == 7'b0110011) && ((({{funct7, funct3}}) inside {{10'b0100000_000, 10'h3}})));"
                ),
                &format!(
                    "doris_cov__isa_coverage__cg_itype__cp_lui__LUI: cover property ({sample} \
                     && (((opcode) ==? 7'b01101??) || ((opcode) ==? 7'b1??0000)));"
                ),
                &format!(
                    "doris_cov__isa_coverage__cg_itype__cp_ymodesw__ONE: cover property ({sample} \
                     && ( rs2 == 5'b00000 && rd != 5'b00000 ) && (((funct3) inside {{[1:2]}})));"
                ),
                "doris_cov__other__cg_plain__cp__A: cover property (@(negedge clk) 1'b1 \
                 && (((x) inside {1})));",
            ]
        );
        assert_eq!(r.bins, 5);
        assert_eq!(
            r.unsupported,
            [
                "isa_coverage.cg_itype: a cross",
                "isa_coverage.cg_itype.cp_lui.RANGE: bins `[] = {[0:3]}`",
                "isa_coverage.cg_itype.cp_lui.BAD: illegal_bins",
                "cg_event: not sampled on a clock edge, as `@(posedge clk)`",
            ]
        );
        // The properties are in the module of their covergroup, before its
        // end, and the source is otherwise as it was.
        let first = r.text.find("// Added by doris").unwrap();
        assert!(r.text[..first].ends_with("cg_itype cg = new();\n"));
        let without: String = r
            .text
            .lines()
            .filter(|l| !l.contains("cover property") && !l.starts_with("// Added by doris"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(without, SOURCE);
    }

    #[test]
    fn rewrites_only_the_scopes_asked_for() {
        let r = rewrite(SOURCE, &["other".to_owned()]);
        assert_eq!(r.bins, 1);
        assert!(r.unsupported.is_empty());
        assert!(r.text.contains("doris_cov__other__cg_plain__cp__A"));
    }

    #[test]
    fn leaves_a_covergroup_in_a_class_alone() {
        let text = "package p;\n  class c;\n    covergroup cg @(posedge clk);\n      \
                    cp: coverpoint x { bins A = {1}; }\n    endgroup\n  endclass\nendpackage\n";
        let r = rewrite(text, &[]);
        assert_eq!(r.text, text);
        assert_eq!(r.unsupported, ["cg: a covergroup in a class"]);
    }

    fn point(name: &str, count: u64) -> String {
        // As Verilator writes a name: the second `_` of each `__` encoded.
        let name = name.replace("__", "___05F");
        format!(
            "C '\x01f\x02x.sv\x01l\x023\x01t\x02user\x01page\x02v_user/m__Cz1\x01o\x02{name}\x01h\x02top.m' {count}\n"
        )
    }

    #[test]
    fn summarises_a_coverage_file_like_imc() {
        let mut dat = String::from("# SystemC::Coverage-3\n");
        dat.push_str("C '\x01f\x02x.sv\x01page\x02v_line/m\x01o\x02block' 9\n");
        for (name, count) in [
            ("doris_cov__alu__cg_a__cp_x__ADD", 3),
            ("doris_cov__alu__cg_a__cp_x__SUB", 0),
            ("doris_cov__alu__cg_a__cp_y__SLL", 0),
            ("doris_cov__alu__cg_b__cp_z__EQ", 1),
            // A second instance of the module.
            ("doris_cov__alu__cg_a__cp_x__SUB", 2),
            ("doris_cov__isa__cg__cp__ONLY", 0),
            ("someone_elses_cover", 4),
        ] {
            dat.push_str(&point(name, count));
        }
        let bins = read_bins(&dat);
        assert_eq!(
            summarise(&bins),
            [
                CoverageScope {
                    name: "alu".into(),
                    // cg_a: (100 + 0) / 2, cg_b: 100.
                    average: 75.0,
                    covered: 3,
                    total: 4,
                },
                CoverageScope {
                    name: "isa".into(),
                    average: 0.0,
                    covered: 0,
                    total: 1,
                },
            ]
        );
        let text = detail(&bins);
        assert!(text.contains("  cg_a                                    50.00%,  66.67% (2/3)\n"));
        assert!(text.contains("      SUB                                2\n"));
        let page = html_body(&bins);
        assert!(page.contains("<h2 id=\"alu\" class=\"mono\">alu</h2>"));
        assert!(page.contains("<a href=\"#alu\">alu</a></td><td class=\"num\">75.00 %</td>"));
        // cp_y's one bin was not hit, and is named as missing.
        assert!(page.contains("<td><span class=\"mono\">SLL</span></td>"));
        assert!(page.contains("<td class=\"mono\">SUB</td><td class=\"num\">2</td>"));
        assert!(page.contains("<td class=\"num\"><span class=\"badge fail\">not hit</span></td>"));
        assert!(html_body(&[]).contains("The run counted no covergroup bins."));
    }

    #[test]
    fn instruments_a_filelist() {
        let job = std::env::temp_dir().join(format!("doris-vcov-{}", std::process::id()));
        let _ = fs::remove_dir_all(&job);
        let src = job.join("filelist/work/src");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(job.join("flatten")).unwrap();
        fs::write(src.join("cov.sv"), SOURCE).unwrap();
        fs::write(src.join("rtl.sv"), "module rtl; endmodule\n").unwrap();
        let list = "+define+X\n../filelist/work/src/rtl.sv\n../filelist/work/src/cov.sv\n";
        fs::write(job.join("flatten/filelist.f"), list).unwrap();
        let dir = job.join("instrument");
        fs::create_dir_all(&dir).unwrap();

        instrument(
            &Disk,
            &dir,
            &job.join("flatten/filelist.f"),
            Some(&[]),
            None,
        )
        .unwrap();
        let out = instrumented(&dir);
        assert_eq!(
            fs::read_to_string(&out.filelist).unwrap(),
            "+define+X\n../filelist/work/src/rtl.sv\n../instrument/src/2-cov.sv\n\
             +incdir+../filelist/work/src\n../instrument/doris_support.cc\n"
        );
        assert!(
            fs::read_to_string(out.sources.join("2-cov.sv"))
                .unwrap()
                .contains("cover property")
        );
        assert!(
            fs::read_to_string(&out.unsupported)
                .unwrap()
                .starts_with("../filelist/work/src/cov.sv: isa_coverage.cg_itype: a cross\n")
        );

        // Without coverage, only the support source is added.
        instrument(&Disk, &dir, &job.join("flatten/filelist.f"), None, None).unwrap();
        assert_eq!(
            fs::read_to_string(&out.filelist).unwrap(),
            format!("{list}../instrument/doris_support.cc\n")
        );
        // With waves, a module bound into the top starts the dump.
        instrument(
            &Disk,
            &dir,
            &job.join("flatten/filelist.f"),
            None,
            Some("tb"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&out.filelist).unwrap(),
            format!("{list}../instrument/src/doris_waves.sv\n../instrument/doris_support.cc\n")
        );
        let waves = fs::read_to_string(out.sources.join("doris_waves.sv")).unwrap();
        assert!(waves.contains("$dumpfile(\"waves.fst\");"), "{waves}");
        assert!(
            waves.ends_with("bind tb doris_waves doris_waves_i ();\n"),
            "{waves}"
        );
        fs::remove_dir_all(job).unwrap();
    }
}
