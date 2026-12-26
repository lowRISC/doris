// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The report server: `doris report view`. It serves the reports over HTTP
//! on the loopback interface and makes every page when it is asked for,
//! from the result files in the scratch directory and the results kept in
//! GC roots. Nothing is written, so a page always has this doris's layout,
//! however old the run.
//!
//! ```text
//! /                                      latest results, and the runs
//! /flows/<flow>/report.html              the flow's index of latest results
//! /flows/<flow>/<design>/report.html     a job's latest result
//! /flows/...                             any other file in the scratch directory
//! /runs/<root>/report.html               one past run
//! /runs/<root>/<job>/report.html         a job of that run
//! /runs/<root>/<job>/files/<step>/<output>/...   a step output kept in the cache
//! ```
//!
//! The flow pages have the same relative layout as the files `doris run`
//! writes, so one page works both ways.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use crate::flows::{self, JobResult, crossing, lint, rtlsim, testrig};
use crate::gc::{self, Root};
use crate::metrics::RunMetrics;
use crate::metrics::report as metrics;
use crate::report::{self, escape};

/// What the server reads from.
pub struct Site {
    /// The scratch directory holding each flow's jobs, `scratch/doris`.
    /// `None` outside a repo.
    pub work: Option<PathBuf>,
    /// The cache directory, where the roots are.
    pub cache: PathBuf,
    /// The repo the server was started in. The home page lists its runs, or
    /// every repo's if it was started outside one.
    pub repo: Option<PathBuf>,
}

enum Body {
    Bytes(Vec<u8>),
    File(File, u64),
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: Body,
}

const HTML: &str = "text/html; charset=utf-8";
const TEXT: &str = "text/plain; charset=utf-8";

fn html(page: String) -> Response {
    Response {
        status: "200 OK",
        content_type: HTML,
        body: Body::Bytes(page.into_bytes()),
    }
}

/// The charting library the metrics page loads.
fn plotly() -> Response {
    Response {
        status: "200 OK",
        content_type: "text/javascript; charset=utf-8",
        body: Body::Bytes(metrics::PLOTLY.to_vec()),
    }
}

/// An error page. The message is shown as it is.
fn error(status: &'static str, message: &str) -> Response {
    let body = format!(
        "<div class=\"crumbs\"><a href=\"/\">Reports</a></div>\n<h1>{}</h1>\n<div class=\"message\">{}</div>\n",
        escape(status),
        escape(message)
    );
    Response {
        status,
        content_type: HTML,
        body: Body::Bytes(report::page(status, &body, "").into_bytes()),
    }
}

fn not_found(what: &str) -> Response {
    error("404 Not Found", what)
}

/// A URL path's segments, percent-decoded. `None` if one is empty, `.` or
/// `..`, has a `/` or a NUL in it, or isn't UTF-8: no such segment names
/// anything the server has, and `..` must never reach the file system.
fn segments(path: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for raw in path.split('/').filter(|s| !s.is_empty()) {
        let mut bytes = Vec::new();
        let mut rest = raw.as_bytes();
        while let Some((&b, tail)) = rest.split_first() {
            if b == b'%' {
                let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
                bytes.push(u8::from_str_radix(hex, 16).ok()?);
                rest = &tail[2..];
            } else {
                bytes.push(b);
                rest = tail;
            }
        }
        let seg = String::from_utf8(bytes).ok()?;
        if seg == "." || seg == ".." || seg.contains(['/', '\0']) {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}

/// A path segment as it is written in a URL.
fn encode(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~@".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The media type to serve a file as. Pages and a few formats a browser
/// shows are known by extension. Anything else is text unless it has a NUL
/// in its first block, so logs of any name are shown in the browser.
fn content_type(path: &Path, head: &[u8]) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" | "htm" => HTML,
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ if head.contains(&0) => "application/octet-stream",
        _ => TEXT,
    }
}

/// The file or directory at `rest` under `base`. A link that leads out of
/// `base` is not followed. A text file is shown in the
/// viewer unless `raw` asks for the file itself.
fn file(base: &Path, rest: &[String], url: &str, raw: bool) -> Response {
    let mut path = base.to_owned();
    path.extend(rest);
    let inside = match (
        crate::sys::canonicalize(&path),
        crate::sys::canonicalize(base),
    ) {
        (Ok(p), Ok(b)) => p.starts_with(b),
        _ => false,
    };
    if !inside {
        return not_found("There is no such file.");
    }
    if path.is_dir() {
        return listing(&path, url);
    }
    let Ok(mut f) = File::open(&path) else {
        return not_found("The file can't be read.");
    };
    let mut head = [0; 4096];
    let n = f.read(&mut head).unwrap_or(0);
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let content_type = content_type(&path, &head[..n]);
    if content_type == TEXT && !raw {
        return view(&path, url, len);
    }
    match File::open(&path) {
        Ok(f) => Response {
            status: "200 OK",
            content_type,
            body: Body::File(f, len),
        },
        Err(_) => not_found("The file can't be read."),
    }
}

/// The most of a file the viewer shows. A browser is slow with a page of
/// more lines than this holds; the rest is in the raw file.
const VIEW_LIMIT: u64 = 8 * 1024 * 1024;

/// A text file as a page of numbered lines. Line `n` has the anchor `#Ln`,
/// and its number links to it.
fn view(path: &Path, url: &str, len: u64) -> Response {
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|f| f.take(VIEW_LIMIT).read_to_end(&mut bytes));
    if read.is_err() {
        return not_found("The file can't be read.");
    }
    let cut = len > VIEW_LIMIT;
    if cut {
        // Don't show part of a line as if it were the whole of it.
        let end = bytes.iter().rposition(|&b| b == b'\n').unwrap_or(0);
        bytes.truncate(end);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    let lines = if bytes.is_empty() && !cut {
        0
    } else {
        bytes.iter().filter(|&&b| b == b'\n').count() + 1
    };

    let here = url.trim_end_matches('/');
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(here);
    let mut b = format!(
        "<div class=\"crumbs\"><a href=\"/\">Reports</a></div>\n<h1 class=\"mono\">{}</h1>\n\
         <p class=\"muted\"><span class=\"mono\">{}</span><br>{lines} line{}, {len} byte{}. \
         <a href=\"?raw\">Raw file</a></p>\n",
        escape(name),
        escape(here),
        if lines == 1 { "" } else { "s" },
        if len == 1 { "" } else { "s" },
    );
    if cut {
        let _ = writeln!(
            b,
            "<div class=\"message\">Only the first {lines} lines are shown. \
             The <a href=\"?raw\">raw file</a> has the rest.</div>"
        );
    }
    if lines == 0 {
        b.push_str("<p class=\"muted\">The file is empty.</p>\n");
    } else if let Some(table) = coverage_table(&bytes) {
        b.push_str(&table);
    } else {
        let _ = writeln!(
            b,
            "<div class=\"log\" style=\"--w: {}ch\">",
            lines.to_string().len()
        );
        // A colour set on one line lasts until a later line resets it.
        let mut sgr = Sgr::default();
        for (i, line) in bytes.split(|&b| b == b'\n').enumerate() {
            let n = i + 1;
            let _ = write!(b, "<div id=\"L{n}\"><a href=\"#L{n}\">{n}</a>");
            view_line(&mut b, line, &mut sgr);
            b.push_str("</div>\n");
        }
        b.push_str("</div>\n");
    }
    html(report::page(name, &b, ""))
}

/// A Verilator coverage data file as a table with a row for each point, or
/// `None` if `bytes` isn't one. A point is a line `C '<key>' <hits>`, where
/// the key is fields of `\x01name\x02value`. Each row keeps the number of
/// its line in the file, and the anchor `#Ln`.
fn coverage_table(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.starts_with("# SystemC::Coverage") {
        return None;
    }
    // The fields with a column of their own, then any others a point has.
    const KNOWN: &[(&str, &str)] = &[
        ("t", "Type"),
        ("page", "Page"),
        ("o", "Point"),
        ("h", "Hierarchy"),
    ];
    const SOURCE: &[&str] = &["f", "l", "n"];
    type Point<'a> = (u64, Vec<(&'a str, &'a str)>);
    fn point(line: &str) -> Option<Point<'_>> {
        let (key, hits) = line.strip_prefix("C '")?.rsplit_once("' ")?;
        let fields = key
            .split('\x01')
            .filter_map(|f| f.split_once('\x02'))
            .collect();
        Some((hits.trim().parse().ok()?, fields))
    }
    let rows: Vec<(usize, &str, Option<Point>)> = text
        .lines()
        .enumerate()
        .map(|(i, line)| (i + 1, line, point(line)))
        .collect();
    let mut others: Vec<&str> = Vec::new();
    for (name, _) in rows.iter().filter_map(|r| r.2.as_ref()).flat_map(|p| &p.1) {
        let known = SOURCE.contains(name) || KNOWN.iter().any(|(k, _)| k == name);
        if !known && !others.contains(name) {
            others.push(name);
        }
    }

    let text_cell = |s: &str| {
        let mut out = String::new();
        view_line(&mut out, s.as_bytes(), &mut Sgr::default());
        out
    };
    let points = rows.iter().filter_map(|r| r.2.as_ref());
    let (total, hit) = points.fold((0, 0), |(t, h), p| (t + 1, h + usize::from(p.0 > 0)));
    let mut b = format!(
        "<p>{hit} of {total} points hit.</p>\n<div class=\"scroll\"><table class=\"cov\">\n"
    );
    b.push_str("<tr><th class=\"num\">Line</th><th class=\"num\">Hits</th><th>Source</th>");
    let columns = KNOWN.iter().map(|(k, title)| (*k, *title));
    let columns: Vec<(&str, &str)> = columns.chain(others.iter().map(|k| (*k, *k))).collect();
    for (_, title) in &columns {
        let _ = write!(b, "<th>{}</th>", text_cell(title));
    }
    b.push_str("</tr>\n");
    for (n, line, point) in &rows {
        let number = format!("<td class=\"num\"><a href=\"#L{n}\">{n}</a></td>");
        let Some((hits, fields)) = point else {
            // A line that isn't a point, such as the header, is shown as it is.
            let _ = writeln!(
                b,
                "<tr id=\"L{n}\">{number}<td colspan=\"{}\" class=\"muted\">{}</td></tr>",
                columns.len() + 2,
                text_cell(line)
            );
            continue;
        };
        let field = |name: &str| fields.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
        let source: Vec<&str> = SOURCE.iter().map_while(|k| field(k)).collect();
        let _ = write!(
            b,
            "<tr id=\"L{n}\"{}>{number}<td class=\"num\">{hits}</td><td>{}</td>",
            if *hits == 0 { " class=\"zero\"" } else { "" },
            text_cell(&source.join(":"))
        );
        for (key, _) in &columns {
            // Verilator writes a character a name can't have as `__0XX`.
            let value = demangle(field(key).unwrap_or_default());
            let _ = write!(b, "<td>{}</td>", text_cell(&value));
        }
        b.push_str("</tr>\n");
    }
    b.push_str("</table></div>\n");
    Some(b)
}

/// Undo Verilator's encoding of a name in a coverage file: `__0XX` is the
/// character `XX`.
fn demangle(name: &str) -> String {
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

/// One of the 16 colours a terminal names, or any other.
#[derive(Clone, Copy, PartialEq)]
enum Colour {
    Named(u8),
    Rgb(u8, u8, u8),
}

impl Colour {
    /// A colour of the 256-colour palette: the 16 named ones, a 6x6x6
    /// cube, then 24 greys.
    fn indexed(n: u8) -> Colour {
        let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
        match n {
            0..=15 => Colour::Named(n),
            16..=231 => {
                let n = n - 16;
                Colour::Rgb(level(n / 36), level(n / 6 % 6), level(n % 6))
            }
            _ => {
                let grey = 8 + 10 * (n - 232);
                Colour::Rgb(grey, grey, grey)
            }
        }
    }

    fn css(self) -> String {
        match self {
            Colour::Named(n) => format!("var(--a{n})"),
            Colour::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

/// How a terminal would draw text: what the SGR escape sequences so far
/// have set.
#[derive(Default, PartialEq)]
struct Sgr {
    fg: Option<Colour>,
    bg: Option<Colour>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
}

impl Sgr {
    /// Apply the parameters of one `ESC [ ... m`. One that isn't known is
    /// passed over.
    fn apply(&mut self, params: &str) {
        let mut codes = params
            .split([';', ':'])
            .map(|p| p.parse::<u8>().unwrap_or(0));
        while let Some(code) = codes.next() {
            match code {
                0 => *self = Sgr::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                22 => (self.bold, self.dim) = (false, false),
                23 => self.italic = false,
                24 => self.underline = false,
                30..=37 => self.fg = Some(Colour::Named(code - 30)),
                90..=97 => self.fg = Some(Colour::Named(code - 90 + 8)),
                39 => self.fg = None,
                40..=47 => self.bg = Some(Colour::Named(code - 40)),
                100..=107 => self.bg = Some(Colour::Named(code - 100 + 8)),
                49 => self.bg = None,
                38 | 48 => {
                    // 5;N is a palette colour, and 2;R;G;B any colour.
                    let colour = match codes.next() {
                        Some(5) => codes.next().map(Colour::indexed),
                        Some(2) => {
                            let mut part = || codes.next().unwrap_or(0);
                            Some(Colour::Rgb(part(), part(), part()))
                        }
                        _ => None,
                    };
                    if code == 38 {
                        self.fg = colour;
                    } else {
                        self.bg = colour;
                    }
                }
                _ => {}
            }
        }
    }

    /// The opening tag of text drawn this way, or `None` for plain text.
    fn open(&self) -> Option<String> {
        if *self == Sgr::default() {
            return None;
        }
        let mut style = String::new();
        if let Some(c) = self.fg {
            let _ = write!(style, "color:{};", c.css());
        }
        if let Some(c) = self.bg {
            let _ = write!(style, "background:{};", c.css());
        }
        for (set, css) in [
            (self.bold, "font-weight:700;"),
            (self.dim, "opacity:.65;"),
            (self.italic, "font-style:italic;"),
            (self.underline, "text-decoration:underline;"),
        ] {
            if set {
                style.push_str(css);
            }
        }
        Some(format!("<span style=\"{style}\">"))
    }
}

/// One line of a file, as HTML. What a browser would show as nothing or as
/// a box is made visible: a control character is shown as its control
/// picture, and a byte that isn't UTF-8 as `\xNN`. The end of a CRLF line
/// is left out. Of the terminal escape sequences, the ones that set colours
/// and weight change `sgr` and the text is drawn as it says; the others are
/// left out.
fn view_line(out: &mut String, line: &[u8], sgr: &mut Sgr) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut open = false;
    let mut restyle = |out: &mut String, sgr: &Sgr| {
        if open {
            out.push_str("</span>");
        }
        let tag = sgr.open();
        open = tag.is_some();
        out.push_str(&tag.unwrap_or_default());
    };
    restyle(out, sgr);
    let mark = |out: &mut String, text: std::fmt::Arguments| {
        let _ = write!(out, "<span class=\"ctl\">{text}</span>");
    };
    // The escape sequence `s` starts with, if it is a whole one: ESC [,
    // parameter and intermediate bytes, then a final byte. Its parameters,
    // its final byte and what follows it.
    fn escape_sequence(s: &str) -> Option<(&str, u8, &str)> {
        let body = s.strip_prefix("\x1b[")?;
        let end = body.find(|c: char| !matches!(c, ' '..='?'))?;
        let last = body.as_bytes()[end];
        matches!(last, b'@'..=b'~').then(|| (&body[..end], last, &body[end + 1..]))
    }
    for chunk in line.utf8_chunks() {
        let mut rest = chunk.valid();
        while let Some(c) = rest.chars().next() {
            if let Some((params, last, after)) = escape_sequence(rest) {
                if last == b'm' {
                    sgr.apply(params);
                    restyle(out, sgr);
                }
                rest = after;
                continue;
            }
            rest = &rest[c.len_utf8()..];
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '\t' => out.push(c),
                '\0'..='\x1f' => {
                    let picture = char::from_u32(0x2400 + c as u32).unwrap_or(c);
                    mark(out, format_args!("{picture}"));
                }
                '\x7f' => mark(out, format_args!("\u{2421}")),
                c if c.is_control() => mark(out, format_args!("U+{:04X}", c as u32)),
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            mark(out, format_args!("\\x{byte:02X}"));
        }
    }
    if open {
        out.push_str("</span>");
    }
}

/// A directory's entries, as links.
fn listing(dir: &Path, url: &str) -> Response {
    let mut names: Vec<(String, bool)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path().is_dir())))
        .collect();
    names.sort();
    let here = url.trim_end_matches('/');
    let mut b = format!(
        "<div class=\"crumbs\"><a href=\"/\">Reports</a></div>\n<h1 class=\"mono\">{}</h1>\n<ul>\n",
        escape(here)
    );
    for (name, is_dir) in &names {
        let _ = writeln!(
            b,
            "<li class=\"mono\"><a href=\"{here}/{}\">{}{}</a></li>",
            encode(name),
            escape(name),
            if *is_dir { "/" } else { "" }
        );
    }
    if names.is_empty() {
        b.push_str("<li class=\"muted\">Empty.</li>\n");
    }
    b.push_str("</ul>\n");
    html(report::page(here, &b, ""))
}

/// A flow's pages of latest results, made from the result files in its
/// directory of the scratch directory.
struct Flow {
    /// The flow's directory, and its name in a URL.
    dir: &'static str,
    title: &'static str,
    /// The index page, and a message for each result file left out of it.
    latest_index: fn(&Path) -> Result<report::Index>,
    latest_job: fn(&Path) -> Result<String>,
}

const FLOWS: &[Flow] = &[
    Flow {
        dir: "testrig",
        title: "TestRIG",
        latest_index: testrig::report::latest_index,
        latest_job: testrig::report::latest_job,
    },
    Flow {
        dir: rtlsim::NAME,
        title: "RTL simulation",
        latest_index: rtlsim::report::latest_index,
        latest_job: rtlsim::report::latest_job,
    },
    Flow {
        dir: "lint",
        title: "Lint",
        latest_index: lint::report::latest_index,
        latest_job: lint::report::latest_job,
    },
    Flow {
        dir: "cdc",
        title: "CDC",
        latest_index: crossing::report::latest_cdc_index,
        latest_job: crossing::report::latest_job,
    },
    Flow {
        dir: "rdc",
        title: "RDC",
        latest_index: crossing::report::latest_rdc_index,
        latest_job: crossing::report::latest_job,
    },
];

/// A root's jobs that have a result this doris can report on.
fn results(root: &Root) -> Vec<JobResult> {
    root.jobs
        .iter()
        .filter_map(|j| j.result.as_ref())
        .filter_map(|v| serde_json::to_vec(v).ok())
        .filter_map(|json| JobResult::parse(&json).ok())
        .collect()
}

/// The cells that sum up a run's jobs on the home page: how many there were
/// and the pass rate, then how many failed, had an error, or were skipped or
/// had another outcome. A count's cell has its outcomes on hover. A run can
/// have tens of thousands of jobs, so they are counted rather than listed;
/// the run's own page has each of them.
fn job_summary<'a>(outcomes: impl IntoIterator<Item = &'a str>) -> String {
    let mut counts: Vec<(&str, u32)> = Vec::new();
    for outcome in outcomes {
        match counts.iter_mut().find(|(o, _)| *o == outcome) {
            Some((_, n)) => *n += 1,
            None => counts.push((outcome, 1)),
        }
    }
    let total = counts.iter().map(|(_, n)| n).sum();
    let passed = counts
        .iter()
        .find(|(o, _)| *o == "passed")
        .map_or(0, |(_, n)| *n);
    // The most common outcome first on hover.
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let count = |class: &str| {
        let of_class: Vec<&(&str, u32)> = counts
            .iter()
            .filter(|(o, _)| report::outcome_class(o) == class)
            .collect();
        let n: u32 = of_class.iter().map(|(_, n)| n).sum();
        if n == 0 {
            return "<td class=\"num muted\">0</td>".to_owned();
        }
        let title: Vec<String> = of_class.iter().map(|(o, n)| format!("{n} {o}")).collect();
        format!(
            "<td class=\"num count {class}\" title=\"{}\">{n}</td>",
            escape(&title.join(", "))
        )
    };
    format!(
        "<td class=\"num\">{total}</td>{}{}{}{}",
        report::rate_cell(passed, total),
        count("fail"),
        count("error"),
        count("skip")
    )
}

/// Copies a run's command when its button is clicked. The clipboard API needs
/// a secure context, which a page served from another host is not, so the
/// older way is the fallback.
const COPY_SCRIPT: &str = "<script>
document.addEventListener('click', async (e) => {
  const b = e.target.closest('button.copy');
  if (!b) return;
  const text = b.dataset.cmd;
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const t = document.createElement('textarea');
    t.value = text;
    document.body.append(t);
    t.select();
    document.execCommand('copy');
    t.remove();
  }
  b.textContent = 'Copied';
  setTimeout(() => { b.textContent = 'Copy'; }, 1500);
});
</script>
";

/// A command line as it would be typed: each argument that a shell would
/// split or expand is put in single quotes.
fn shell_line(args: &[String]) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c);
    args.iter()
        .map(|a| match !a.is_empty() && a.chars().all(safe) {
            true => a.clone(),
            false => format!("'{}'", a.replace('\'', r"'\''")),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A root's commit, shortened, with its dirty mark.
fn commit(root: &Root) -> String {
    match &root.commit {
        Some(c) if root.dirty => report::revision(&format!("{c} (dirty)")),
        Some(c) => report::revision(c),
        None => "<span class=\"muted\">-</span>".to_owned(),
    }
}

impl Site {
    /// The answer to a request for `url`. The query may have `raw`, for a
    /// file itself rather than the viewer, and on the home page `flow=NAME`,
    /// for that flow's results and runs only.
    fn route(&self, url: &str, query: &str) -> Response {
        let Some(segs) = segments(url) else {
            return not_found("There is no such page.");
        };
        let raw = query.split('&').any(|q| q == "raw");
        let flow = query.split('&').find_map(|q| q.strip_prefix("flow="));
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        let rendered = |page: Result<String>| match page {
            Ok(p) => html(p),
            Err(e) => not_found(&format!("{e:#}")),
        };
        match segs.as_slice() {
            [] => match flow.map(|name| FLOWS.iter().find(|f| f.dir == name).ok_or(name)) {
                None => html(self.home(None)),
                Some(Ok(f)) => html(self.home(Some(f))),
                Some(Err(name)) => {
                    let names: Vec<&str> = FLOWS.iter().map(|f| f.dir).collect();
                    not_found(&format!(
                        "There is no flow `{name}`; the flows are {}.",
                        names.join(", ")
                    ))
                }
            },
            ["flows", ..] if self.work.is_none() => {
                not_found("The server was started outside a repo, so it has no scratch directory.")
            }
            ["flows", rest @ ..] => {
                let work = self.work.as_deref().expect("checked above");
                // A flow's pages are made here; anything else is a file.
                let flow = rest
                    .first()
                    .and_then(|name| FLOWS.iter().find(|f| f.dir == *name));
                match (flow, &rest[rest.len().min(1)..]) {
                    (Some(f), ["report.html"]) => {
                        rendered((f.latest_index)(&work.join(f.dir)).map(|(page, _)| page))
                    }
                    // What the metrics page loads is in doris, so the
                    // page works before a run has written it out.
                    (Some(_), [metrics::ASSETS, metrics::PLOTLY_FILE]) => plotly(),
                    (Some(f), ["metrics.html"]) => {
                        let dir = work.join(f.dir);
                        let file = dir.join(crate::metrics::FILE);
                        rendered(RunMetrics::read(&file).map(|m| m.latest_page(&dir)))
                    }
                    (Some(f), [design, "report.html"]) => {
                        rendered((f.latest_job)(&work.join(f.dir).join(design)))
                    }
                    _ => {
                        let rest: Vec<String> = rest.iter().map(|s| s.to_string()).collect();
                        file(work, &rest, url, raw)
                    }
                }
            }
            ["runs", spec, rest @ ..] => match gc::find(&self.cache, spec) {
                Ok(root) => self.run(&root, rest, url, raw),
                Err(e) => not_found(&format!("{e:#}")),
            },
            _ => not_found("There is no such page."),
        }
    }

    /// The pages of one past run.
    fn run(&self, root: &Root, rest: &[&str], url: &str, raw: bool) -> Response {
        let results = results(root);
        let job = |dir: &str| results.iter().find(|r| report::dir_name(r.job()) == dir);
        match rest {
            ["report.html"] => {
                let mut about = vec![
                    ("Started", escape(&format!("{} ago", gc::age(root.time)))),
                    ("Commit", commit(root)),
                ];
                if let Some(b) = &root.branch {
                    about.insert(1, ("Branch", escape(b)));
                }
                if !root.command.is_empty() {
                    let cmd = format!("<code>{}</code>", escape(&root.command.join(" ")));
                    about.push(("Command", cmd));
                }
                if let Some(name) = &root.pin_name {
                    about.push(("Pinned as", escape(name)));
                } else if root.pinned {
                    about.push(("Pinned", "yes".to_owned()));
                }
                if root.metrics.is_some() {
                    about.push((
                        "Metrics",
                        "<a href=\"metrics.html\">of this run</a>".to_owned(),
                    ));
                }
                let title = format!("Run {}", root.id);
                let Some(page) = flows::run_index(&title, &about, &results) else {
                    return not_found("The run kept no result this doris can report on.");
                };
                // The index has no way up of its own.
                html(page.replacen(
                    "<h1>",
                    "<div class=\"crumbs\"><a href=\"/\">Reports</a></div>\n<h1>",
                    1,
                ))
            }
            [metrics::ASSETS, metrics::PLOTLY_FILE] => plotly(),
            ["metrics.html"] => {
                let metrics = root
                    .metrics
                    .clone()
                    .map(serde_json::from_value::<RunMetrics>);
                let Some(Ok(metrics)) = metrics else {
                    return not_found("The run kept no metrics this doris can report on.");
                };
                // A job has a page if the run kept its result.
                let href = |id: &str| {
                    let dir = report::dir_name(id);
                    job(&dir).map(|_| format!("{dir}/report.html"))
                };
                let index = format!("Run {}", root.id);
                html(metrics.page(Some(("report.html", &index)), &href))
            }
            [dir, "report.html"] => {
                let Some(r) = job(dir) else {
                    return not_found("The run has no result for such a job.");
                };
                // Link each step to what the cache kept of it.
                let step_files = r
                    .steps()
                    .iter()
                    .map(|s| {
                        let files = gc::stored_outputs(&self.cache, root, r.job(), &s.name)
                            .into_iter()
                            .map(|(name, _)| {
                                let href = format!("files/{}/{}", encode(&s.name), encode(&name));
                                (name, href)
                            })
                            .collect();
                        (s.name.clone(), files)
                    })
                    .collect();
                let links = report::Links {
                    index: Some("../report.html"),
                    job_dir: None,
                    step_files,
                };
                html(r.page(&links))
            }
            [dir, "files", step, output, sub @ ..] => {
                let Some(r) = job(dir) else {
                    return not_found("The run has no result for such a job.");
                };
                let stored = gc::stored_outputs(&self.cache, root, r.job(), step);
                let Some((_, path)) = stored.iter().find(|(name, _)| name == output) else {
                    return not_found("The cache holds no such output for the step.");
                };
                let sub: Vec<String> = sub.iter().map(|s| s.to_string()).collect();
                file(path, &sub, url, raw)
            }
            _ => not_found("There is no such page."),
        }
    }

    /// The home page: each flow's latest results, and the runs of this repo,
    /// or of every repo outside one. With `only`, that flow's alone, and a
    /// run's jobs of other flows are not counted.
    fn home(&self, only: Option<&Flow>) -> String {
        let wanted = |name: &str| only.is_none_or(|f| f.dir == name);
        let mut b = String::from("<h1>Reports</h1>\n");
        b.push_str(&flow_filter(only));
        if let Some(work) = &self.work {
            b.push_str("<h2>Latest results</h2>\n");
            let flows: Vec<&Flow> = FLOWS
                .iter()
                .filter(|f| wanted(f.dir) && (f.latest_index)(&work.join(f.dir)).is_ok())
                .collect();
            if flows.is_empty() {
                let flow = only.map_or("No flow has a".to_owned(), |f| {
                    format!("{} has no", f.title)
                });
                let _ = writeln!(
                    b,
                    "<p class=\"muted\">{flow} result in the scratch directory.</p>"
                );
            } else {
                b.push_str("<ul>\n");
                for f in flows {
                    let _ = writeln!(
                        b,
                        "<li><a href=\"/flows/{}/report.html\">{}</a>: \
                         the latest result of each job, from the scratch directory</li>",
                        f.dir, f.title
                    );
                }
                b.push_str("</ul>\n");
            }
        }

        b.push_str("<h2>Runs</h2>\n");
        // Each run with its number and its results of the flows asked for.
        // Runs are numbered from the oldest before the flow filter, so a
        // run keeps its number whichever flow is shown. A run that kept no
        // result is listed only when every flow is.
        let mut runs: Vec<(usize, Root, Vec<JobResult>)> =
            gc::list(&self.cache, &gc::Settings::default())
                .into_iter()
                .map(|l| l.root)
                .filter(|r| self.repo.as_ref().is_none_or(|repo| r.repo == *repo))
                .enumerate()
                .map(|(i, r)| {
                    let mut results = results(&r);
                    results.retain(|j| wanted(j.flow()));
                    (i + 1, r, results)
                })
                .filter(|(_, _, results)| only.is_none() || !results.is_empty())
                .collect();
        runs.reverse();
        if runs.is_empty() {
            let flow = only.map_or(String::new(), |f| format!("{} ", f.title));
            let of = if self.repo.is_some() {
                " of this repo"
            } else {
                ""
            };
            let _ = writeln!(
                b,
                "<p class=\"muted\">No {flow}run{of} is kept in the cache.</p>"
            );
            return report::page("Reports", &b, &self.footer());
        }
        let repo_head = if self.repo.is_none() {
            "<th>Repo</th>"
        } else {
            ""
        };
        let _ = writeln!(
            b,
            "<div class=\"scroll\"><table class=\"runs\">\n<tr><th>Run</th><th>Flow</th>\
             <th>Started</th>{repo_head}<th>Branch</th><th>Commit</th><th class=\"num\">Jobs</th>\
             <th class=\"num\">Pass rate</th><th class=\"num\">Failed</th>\
             <th class=\"num\">Errors</th><th class=\"num\">Skipped</th><th>Command</th></tr>",
        );
        for (number, root, results) in &runs {
            let flows: Vec<&str> = FLOWS
                .iter()
                .filter(|f| results.iter().any(|r| r.flow() == f.dir))
                .map(|f| f.title)
                .collect();
            let flows = if flows.is_empty() {
                "<span class=\"muted\">-</span>".to_owned()
            } else {
                escape(&flows.join(", "))
            };
            // The path is long, so only the repo's directory name is shown,
            // and the whole path on hover.
            let repo = match self.repo {
                None => {
                    let path = escape(&root.repo.display().to_string());
                    let name = root
                        .repo
                        .file_name()
                        .map_or_else(|| path.clone(), |n| escape(&n.to_string_lossy()));
                    format!("<td class=\"mono\" title=\"{path}\">{name}</td>")
                }
                Some(_) => String::new(),
            };
            // A pinned run has a pin before its ID, with its pin name on
            // hover.
            let pin = match (&root.pin_name, root.pinned) {
                (Some(name), _) => format!(
                    "<span class=\"pin\" title=\"Pinned as {}\">📌</span>",
                    escape(name)
                ),
                (None, true) => "<span class=\"pin\" title=\"Pinned\">📌</span>".to_owned(),
                (None, false) => String::new(),
            };
            // The ID is long, so the run is shown by its number, and its ID
            // on hover.
            let id = escape(&root.id);
            let run = if results.is_empty() {
                format!("{pin}<span title=\"{id}\">#{number}</span>")
            } else {
                format!(
                    "{pin}<a title=\"{id}\" href=\"/runs/{}/report.html\">#{number}</a>",
                    encode(&root.id),
                )
            };
            let jobs = if results.is_empty() {
                "<td colspan=\"5\"><span class=\"muted\">no result kept</span></td>".to_owned()
            } else {
                job_summary(results.iter().map(JobResult::outcome))
            };
            // The command is long, so it is shown on hover and copied on
            // a click, ready to paste into a shell.
            let command = if root.command.is_empty() {
                "<span class=\"muted\">-</span>".to_owned()
            } else {
                let cmd = escape(&shell_line(&root.command));
                format!("<button class=\"copy\" title=\"{cmd}\" data-cmd=\"{cmd}\">Copy</button>")
            };
            let _ = writeln!(
                b,
                "<tr><td>{run}</td><td>{flows}</td><td>{} ago</td>{repo}<td>{}</td><td>{}</td>{jobs}<td>{command}</td></tr>",
                escape(&gc::age(root.time)),
                escape(root.branch.as_deref().unwrap_or("-")),
                commit(root),
            );
        }
        b.push_str(
            "</table></div>\n<p class=\"muted\">A run is listed for as long as the cache keeps its \
             root. <code>doris gc pin</code> keeps one from being collected.</p>\n",
        );
        b.push_str(COPY_SCRIPT);
        report::page("Reports", &b, &self.footer())
    }

    fn footer(&self) -> String {
        let repo = match &self.repo {
            Some(repo) => repo.display().to_string(),
            None => "every repo in the cache".to_owned(),
        };
        format!("Served by doris {} for {repo}.", env!("CARGO_PKG_VERSION"))
    }
}

/// The links that pick the flow the home page shows, the one shown not a
/// link.
fn flow_filter(only: Option<&Flow>) -> String {
    let all = std::iter::once((None, "All"))
        .chain(FLOWS.iter().map(|f| (Some(f.dir), f.title)))
        .map(|(dir, title)| match (dir == only.map(|f| f.dir), dir) {
            (true, _) => format!("<strong>{title}</strong>"),
            (false, None) => format!("<a href=\"/\">{title}</a>"),
            (false, Some(dir)) => format!("<a href=\"/?flow={dir}\">{title}</a>"),
        })
        .collect::<Vec<_>>()
        .join(" · ");
    format!("<p class=\"filter\">Flow: {all}</p>\n")
}

/// Require exactly one Host header naming this loopback listener before serving reports.
fn local_host(headers: &mut impl BufRead, port: u16) -> io::Result<bool> {
    let mut seen = false;
    let mut line = String::new();
    loop {
        line.clear();
        headers.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" {
            return Ok(seen);
        }
        let Some((name, value)) = line.split_once(':') else {
            return Ok(false);
        };
        if !line.ends_with('\n') || name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Ok(false);
        }
        if name.eq_ignore_ascii_case("host") {
            let authority = value
                .trim_end_matches(['\n', '\r'])
                .trim_matches([' ', '\t']);
            let allowed = ["127.0.0.1", "localhost"].iter().any(|host| {
                authority.eq_ignore_ascii_case(&format!("{host}:{port}"))
                    || (port == 80 && authority.eq_ignore_ascii_case(host))
            });
            if seen || !allowed {
                return Ok(false);
            }
            seen = true;
        }
    }
}

/// Answer one request. Only `GET` and `HEAD` are served.
fn handle(mut stream: TcpStream, site: &Site) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?).take(16 * 1024);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let local = local_host(&mut reader, stream.local_addr()?.port())?;
    let mut parts = request.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let head = method == "HEAD";
    let response = if !local {
        error(
            "400 Bad Request",
            "Expected the local report server in the Host header.",
        )
    } else if method != "GET" && !head {
        error("405 Method Not Allowed", "Only GET is served.")
    } else {
        let target = target.split('#').next().unwrap_or("");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        site.route(path, query)
    };
    let len = match &response.body {
        Body::Bytes(b) => b.len() as u64,
        Body::File(_, len) => *len,
    };
    write!(
        stream,
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {len}\r\n\
         X-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        response.status, response.content_type
    )?;
    if !head {
        match response.body {
            Body::Bytes(b) => stream.write_all(&b)?,
            Body::File(f, len) => {
                io::copy(&mut f.take(len), &mut stream)?;
            }
        }
    }
    stream.flush()
}

/// Open `url` in the user's browser. Whether one opened can't be known, so
/// the URL is always printed as well.
fn open_browser(url: &str) {
    // On Windows not `start`, which `cmd` would run, splitting the URL at
    // each `&`.
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else {
        ("xdg-open", &[])
    };
    let _ = Command::new(program)
        .args(args)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// The page to start on: a run's, or the home page.
pub fn start_path(cache: &Path, run: Option<&str>) -> Result<String> {
    match run {
        None => Ok("/".to_owned()),
        Some(spec) => {
            let root = gc::find(cache, spec)?;
            if results(&root).is_empty() {
                return Err(anyhow!(
                    "run {} has no result to report on: it kept none, or was made by another doris",
                    root.id
                ));
            }
            Ok(format!("/runs/{}/report.html", encode(&root.id)))
        }
    }
}

/// Serve the reports on the loopback interface until interrupted. `port` 0
/// takes any free port. With `open`, the browser is sent to `path`.
pub fn serve(site: Site, port: u16, path: &str, open: bool) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .with_context(|| format!("listening on 127.0.0.1:{port}"))?;
    let url = format!("http://{}{path}", listener.local_addr()?);
    println!("serving reports at {url}");
    println!("press Ctrl-C to stop");
    if open {
        open_browser(&url);
    }
    let site = std::sync::Arc::new(site);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let site = site.clone();
        std::thread::spawn(move || {
            // A client that goes away mid-answer is not worth reporting.
            let _ = handle(stream, &site);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listening_host_and_port_are_accepted() {
        let accepts = |headers: &str, port| local_host(&mut headers.as_bytes(), port).unwrap();
        assert!(accepts("Host: 127.0.0.1:4321\r\n\r\n", 4321));
        assert!(accepts("hOsT: LOCALHOST\r\nAccept: */*\r\n\r\n", 80));
        for headers in [
            "\r\n",
            "Host: elsewhere:4321\r\n\r\n",
            "Host: localhost:1234\r\n\r\n",
            "Host: localhost\r\n\r\n",
            "Host: localhost:4321\r\nHost: localhost:4321\r\n\r\n",
            "Host: localhost:4321\r\n extra\r\n\r\n",
            "Host: localhost:4321\r\n",
        ] {
            assert!(!accepts(headers, 4321));
        }
    }

    #[test]
    fn url_paths_decode_and_never_climb() {
        assert_eq!(
            segments("/runs/a%20b//x.log").unwrap(),
            ["runs", "a b", "x.log"]
        );
        assert!(segments("/flows/../../etc/passwd").is_none());
        assert!(segments("/flows/%2e%2e/x").is_none());
        assert!(segments("/flows/a%2Fb").is_none());
        assert!(segments("/flows/%zz").is_none());
        assert_eq!(encode("a b/c@d"), "a%20b%2Fc@d");
    }

    #[test]
    fn copied_commands_paste_into_a_shell() {
        let args = ["doris", "run", "lint", "a b", "it's", "", "--seed=1"].map(String::from);
        assert_eq!(
            shell_line(&args),
            r"doris run lint 'a b' 'it'\''s' '' --seed=1"
        );
    }

    #[test]
    fn runs_are_summed_up_not_listed() {
        let mut outcomes = vec!["passed"; 44_000];
        outcomes.extend(["failed"; 900]);
        outcomes.extend(["step error"; 100]);
        outcomes.extend(["setup error"; 20]);
        outcomes.extend(["skipped"; 5]);
        let cells = job_summary(outcomes);
        assert!(cells.starts_with("<td class=\"num\">45025</td>"));
        assert!(cells.contains("97.72 %"));
        assert!(cells.ends_with(
            "<td class=\"num count fail\" title=\"900 failed\">900</td>\
             <td class=\"num count error\" title=\"100 step error, 20 setup error\">120</td>\
             <td class=\"num count skip\" title=\"5 skipped\">5</td>"
        ));
        // A run where everything passed has no count of anything else.
        assert!(job_summary(["passed"; 3]).ends_with(&"<td class=\"num muted\">0</td>".repeat(3)));
    }

    #[test]
    fn viewer_shows_what_a_browser_would_not() {
        let line = |bytes: &[u8]| {
            let mut out = String::new();
            view_line(&mut out, bytes, &mut Sgr::default());
            out
        };
        let ctl = |s: &str| format!("<span class=\"ctl\">{s}</span>");
        assert_eq!(line(b"a <b> & c\tx"), "a &lt;b&gt; &amp; c\tx");
        assert_eq!(
            line(b"C '\x01f\x02x.sv'"),
            format!("C '{}f{}x.sv'", ctl("\u{2401}"), ctl("\u{2402}"))
        );
        assert_eq!(line(b"\x7f\xc2\x85"), ctl("\u{2421}") + &ctl("U+0085"));
        assert_eq!(
            line(b"caf\xc3\xa9 \xff\xfe"),
            format!("caf\u{e9} {}{}", ctl("\\xFF"), ctl("\\xFE"))
        );
        // A CRLF line end and an escape that sets no colour are left out.
        assert_eq!(line(b"\x1b[2Kdone\x1b[K\r"), "done");
        assert_eq!(
            line(b"a\rb\x1b"),
            format!("a{}b{}", ctl("\u{240d}"), ctl("\u{241b}"))
        );
    }

    #[test]
    fn viewer_draws_terminal_colours() {
        let mut sgr = Sgr::default();
        let mut line = |bytes: &[u8]| {
            let mut out = String::new();
            view_line(&mut out, bytes, &mut sgr);
            out
        };
        assert_eq!(
            line(b"\x1b[1;31mError\x1b[0m: <x>"),
            "<span style=\"color:var(--a1);font-weight:700;\">Error</span>: &lt;x&gt;"
        );
        // A colour lasts over the end of a line, until it is reset.
        assert_eq!(
            line(b"a\x1b[92;44mb"),
            "a<span style=\"color:var(--a10);background:var(--a4);\">b</span>"
        );
        assert_eq!(
            line(b"c\x1b[39;49md\x1b[m"),
            "<span style=\"color:var(--a10);background:var(--a4);\">c</span>d"
        );
        // The 256-colour palette and 24-bit colours.
        assert_eq!(
            line(b"\x1b[38;5;196mr\x1b[48;2;1;2;255;4mb\x1b[0m"),
            "<span style=\"color:#ff0000;\">r</span>\
             <span style=\"color:#ff0000;background:#0102ff;text-decoration:underline;\">b</span>"
        );
        assert_eq!(
            line(b"\x1b[38;5;3my\x1b[0m"),
            "<span style=\"color:var(--a3);\">y</span>"
        );
    }

    #[test]
    fn coverage_data_is_shown_as_a_table() {
        assert!(coverage_table(b"C 'not coverage' 1").is_none());
        let dat = "# SystemC::Coverage-3\n\
                   C '\x01f\x02a.sv\x01l\x027\x01n\x023\x01page\x02v_user/m\x01o\x02cg___05Fb\x01h\x02top.u\x01x\x02<y>' 12\n\
                   C '\x01f\x02a.sv\x01l\x029\x01page\x02v_line/m\x01h\x02top.u' 0\n";
        let table = coverage_table(dat.as_bytes()).unwrap();
        assert!(table.contains("1 of 2 points hit."));
        assert!(table.contains("<th>Hierarchy</th><th>x</th></tr>"));
        assert!(table.contains(
            "<tr id=\"L1\"><td class=\"num\"><a href=\"#L1\">1</a></td><td colspan=\"7\""
        ));
        assert!(table.contains(
            "<tr id=\"L2\"><td class=\"num\"><a href=\"#L2\">2</a></td><td class=\"num\">12</td>\
             <td>a.sv:7:3</td><td></td><td>v_user/m</td><td>cg__b</td><td>top.u</td><td>&lt;y&gt;</td></tr>"
        ));
        assert!(table.contains("<tr id=\"L3\" class=\"zero\">"));
        assert!(table.contains("<td>a.sv:9</td>"));
    }

    #[test]
    fn serves_scratch_files_but_nothing_outside() {
        let d = std::env::temp_dir().join(format!("doris-serve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let work = d.join("work");
        fs::create_dir_all(work.join("testrig/core/run")).unwrap();
        fs::write(work.join("testrig/core/run/stdout.log"), "hello\n").unwrap();
        fs::write(d.join("secret"), "no").unwrap();
        // Windows makes a symlink only with Developer Mode on; without one,
        // there is nothing to leak.
        if let Err(e) = crate::sys::symlink(&d.join("secret"), &work.join("leak")) {
            if !cfg!(windows) {
                panic!("{e}");
            }
        }
        let site = Site {
            work: Some(work),
            cache: d.join("cache"),
            repo: Some(d.clone()),
        };
        let get = |url: &str| get(&site, url);
        assert_eq!(
            get("/flows/testrig/core/run/stdout.log?raw"),
            ("200 OK", TEXT, "hello\n".to_owned())
        );
        // Without `?raw`, a text file is shown in the viewer.
        let (status, kind, body) = get("/flows/testrig/core/run/stdout.log");
        assert_eq!((status, kind), ("200 OK", HTML));
        assert!(body.contains("<div id=\"L1\"><a href=\"#L1\">1</a>hello</div>"));
        assert!(!body.contains("id=\"L2\""));
        assert!(body.contains("1 line, 6 bytes."));
        let (status, _, body) = get("/flows/testrig/core/run");
        assert_eq!(status, "200 OK");
        assert!(body.contains("href=\"/flows/testrig/core/run/stdout.log\""));
        assert_eq!(get("/flows/leak").0, "404 Not Found");
        assert_eq!(get("/flows/testrig/core/report.html").0, "404 Not Found");
        assert_eq!(get("/nothing").0, "404 Not Found");
        assert!(get("/").2.contains("No run of this repo"));
        assert!(get("/").2.contains("No flow has a result"));

        // Each flow's pages are made from the result files in its directory.
        let result = r#"{"schema": "dv/lint-result/1", "dut": "top", "produced_by": "doris 0.1.0",
            "tool": {"linter": "verilator"}, "timestamp": "2026-11-18T18:19:17Z",
            "job": "lint/top@verilator", "outcome": "passed", "linted": true,
            "errors": 0, "warnings": 0, "messages": [], "steps": []}"#;
        let work = site.work.as_ref().unwrap();
        fs::create_dir_all(work.join("lint/top")).unwrap();
        fs::write(work.join("lint/top/result.json"), result).unwrap();
        let (status, _, body) = get("/flows/lint/report.html");
        assert_eq!(status, "200 OK");
        assert!(body.contains("<a href=\"top/report.html\">top</a>"));
        let (status, _, body) = get("/flows/lint/top/report.html");
        assert_eq!(status, "200 OK");
        assert!(body.contains("Lint results: top"));
        // The result is one of lint's, not TestRIG's.
        assert_eq!(get("/flows/testrig/report.html").0, "404 Not Found");
        let home = get("/").2;
        assert!(home.contains("href=\"/flows/lint/report.html\""));
        assert!(!home.contains("href=\"/flows/testrig/report.html\""));
        // Filtered to TestRIG, the lint results are left out.
        let home = get("/?flow=testrig").2;
        assert!(!home.contains("href=\"/flows/lint/report.html\""));
        assert!(home.contains("TestRIG has no result in the scratch directory"));
        fs::remove_dir_all(d).unwrap();
    }

    /// A page's status, type and body.
    fn get(site: &Site, url: &str) -> (&'static str, &'static str, String) {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let r = site.route(path, query);
        let body = match r.body {
            Body::Bytes(b) => b,
            Body::File(mut f, _) => {
                let mut b = Vec::new();
                f.read_to_end(&mut b).unwrap();
                b
            }
        };
        (r.status, r.content_type, String::from_utf8(body).unwrap())
    }

    /// Write a root to the cache at `cache` with a job of each result.
    fn write_root(cache: &Path, id: &str, time: u64, repo: &Path, results: &[&str]) {
        let jobs: Vec<String> = results
            .iter()
            .enumerate()
            .map(|(i, r)| format!(r#"{{"id": "job{i}", "keys": [], "result": {r}}}"#))
            .collect();
        let root = format!(
            r#"{{"schema": "doris/gc-root/1", "id": "{id}", "time": {time},
                "repo": {}, "branch": "main", "commit": null, "dirty": false,
                "command": [], "jobs": [{}]}}"#,
            serde_json::to_string(repo).unwrap(),
            jobs.join(", ")
        );
        fs::create_dir_all(cache.join("roots")).unwrap();
        fs::write(cache.join(format!("roots/{id}.json")), root).unwrap();
    }

    #[test]
    fn lists_runs_by_flow_and_of_every_repo_outside_one() {
        let d = std::env::temp_dir().join(format!("doris-serve-runs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let cache = d.join("cache");
        let (here, there) = (d.join("here"), d.join("there"));
        let lint = r#"{"schema": "dv/lint-result/1", "dut": "top", "produced_by": "doris 0.1.0",
            "tool": {"linter": "verilator"}, "timestamp": "2026-11-18T18:19:17Z",
            "job": "lint/top@verilator", "outcome": "failed", "linted": true,
            "errors": 1, "warnings": 0, "messages": [], "steps": []}"#;
        let testrig = r#"{"schema": "dv/testrig-result/1", "dut": "core", "produced_by": "doris 0.1.0",
            "tool": {"dut": "verilator", "reference": "sail", "engine": "QCVEngine"},
            "timestamp": "2026-11-18T18:19:17Z", "job": "testrig/core@verilator",
            "mode": "generate", "tests_requested": 1, "seed": 7, "outcome": "passed",
            "tests": [], "counterexamples": [], "steps": []}"#;
        write_root(&cache, "20261118-000001-lint", 1, &here, &[lint]);
        write_root(&cache, "20261118-000002-both", 2, &here, &[lint, testrig]);
        write_root(&cache, "20261118-000003-there", 3, &there, &[testrig]);
        fs::write(cache.join("roots/20261118-000002-both.pin"), "signoff\n").unwrap();

        let site = Site {
            work: Some(here.join("scratch/doris")),
            cache: cache.clone(),
            repo: Some(here.clone()),
        };
        let home = get(&site, "/").2;
        assert!(home.contains("<a href=\"/?flow=lint\">Lint</a>"));
        assert!(home.contains("000001-lint") && home.contains("000002-both"));
        assert!(!home.contains("000003-there"));
        assert!(home.contains("<td>TestRIG, Lint</td>"));
        assert!(home.contains(
            "<td><span class=\"pin\" title=\"Pinned as signoff\">📌</span>\
             <a title=\"20261118-000002-both\" href=\"/runs/20261118-000002-both/report.html\">#2</a>"
        ));
        assert!(home.contains(">#1</a>"));
        assert_eq!(home.matches("class=\"pin\"").count(), 1);
        // Filtered, a run is listed if it has a job of the flow, and only
        // those jobs are counted. It keeps its number.
        let home = get(&site, "/?flow=testrig").2;
        assert!(home.contains("<strong>TestRIG</strong>"));
        assert!(!home.contains("000001-lint") && home.contains("000002-both"));
        assert!(home.contains(">#2</a>") && !home.contains(">#1</a>"));
        assert!(home.contains(
            "<td class=\"num\">1</td><td class=\"num rate\" style=\"--h: 120\">100.00 %</td>"
        ));
        assert!(
            !home.contains("count fail"),
            "the failed lint job is not counted"
        );
        assert_eq!(get(&site, "/?flow=lint").0, "200 OK");
        assert!(
            get(&site, "/?flow=nope")
                .2
                .contains("There is no flow `nope`")
        );

        // Outside a repo, every repo's runs, and no scratch directory.
        let site = Site {
            work: None,
            cache,
            repo: None,
        };
        let home = get(&site, "/").2;
        assert!(home.contains("000001-lint") && home.contains("000003-there"));
        assert!(home.contains("<th>Repo</th>"));
        let there_path = escape(&there.display().to_string());
        assert!(home.contains(&format!(
            "<td class=\"mono\" title=\"{there_path}\">there</td>"
        )));
        assert!(!home.contains("Latest results"));
        assert!(home.contains("for every repo in the cache"));
        let (status, _, body) = get(&site, "/flows/lint/report.html");
        assert_eq!(status, "404 Not Found");
        assert!(body.contains("started outside a repo"));
        let home = get(&site, "/?flow=lint").2;
        assert!(home.contains("000001-lint") && !home.contains("000003-there"));
        let empty = Site {
            work: None,
            cache: d.join("empty"),
            repo: None,
        };
        assert!(
            get(&empty, "/?flow=lint")
                .2
                .contains("No Lint run is kept in the cache.")
        );
        fs::remove_dir_all(d).unwrap();
    }
}
