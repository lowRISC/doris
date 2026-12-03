// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Output for people. Paths under the repo root are shown relative to it,
//! which is shorter and reads the same wherever doris is run from. Paths
//! outside the root are shown as they are. Files written for tools, such as
//! result files, keep absolute paths.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::step::Invocation;

pub struct Ui {
    root: PathBuf,
    /// The root with a trailing separator, as it appears in messages.
    prefix: String,
    /// Whether stdout gets ANSI colours.
    color: bool,
    /// The lines of the status table at the bottom of the terminal, if
    /// stdout is a terminal that can redraw them. Everything printed while
    /// they are there goes above them.
    live: Option<Mutex<Vec<String>>>,
    /// `--strict`: a warning about the project's files is an error.
    strict: bool,
}

/// How a piece of output is styled, when colour is on.
#[derive(Clone, Copy)]
pub enum Style {
    /// A design.
    Design,
    /// A flow a design configures.
    Flow,
    /// Something shown for context: a FuseSoC core, a path, a note.
    Dim,
    /// Something missing.
    Warn,
    /// Something that passed.
    Good,
    /// Something that failed.
    Bad,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Style::Design => "1",
            Style::Flow => "36",
            Style::Dim => "2",
            Style::Warn => "33",
            Style::Good => "32",
            Style::Bad => "31",
        }
    }
}

impl Ui {
    pub fn new(root: &Path) -> Ui {
        Ui {
            root: root.to_owned(),
            prefix: format!("{}/", root.display()),
            color: false,
            live: None,
            strict: false,
        }
    }

    /// With `strict`, a warning about the project's files is an error: see
    /// [`Ui::file_warnings`].
    pub fn with_strict(mut self, strict: bool) -> Ui {
        self.strict = strict;
        self
    }

    /// Turns on colour if stdout is a terminal and `NO_COLOR` is not set
    /// (see <https://no-color.org>).
    pub fn with_auto_color(mut self) -> Ui {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let dumb = std::env::var_os("TERM").is_some_and(|t| t == "dumb");
        self.color = std::io::stdout().is_terminal() && !no_color && !dumb;
        self
    }

    /// Lets a run keep its status table at the bottom of the output, if
    /// stdout is a terminal.
    pub fn with_live_status(mut self) -> Ui {
        let dumb = std::env::var_os("TERM").is_some_and(|t| t == "dumb");
        if std::io::stdout().is_terminal() && !dumb {
            self.live = Some(Mutex::new(Vec::new()));
        }
        self
    }

    /// Whether a status table is redrawn in place. If not, status is
    /// printed as lines of progress.
    pub fn live(&self) -> bool {
        self.live.is_some()
    }

    /// How many characters fit on a line of the terminal.
    pub fn width(&self) -> usize {
        // SAFETY: `ioctl` with `TIOCGWINSZ` only writes to the `winsize` it
        // is given, which is valid for the call.
        let cols = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            match libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) {
                0 => size.ws_col as usize,
                _ => 0,
            }
        };
        if cols == 0 { 80 } else { cols }
    }

    /// Print with `print`, above the status table if there is one.
    fn above(&self, print: impl FnOnce()) {
        let Some(live) = &self.live else {
            return print();
        };
        let lines = live.lock().unwrap_or_else(|e| e.into_inner());
        erase(lines.len());
        print();
        draw(&lines);
    }

    /// Put `lines` at the bottom of the terminal as the status table, in
    /// place of the one there. No line may be wider than the terminal.
    pub fn status(&self, lines: Vec<String>) {
        if let Some(live) = &self.live {
            let mut shown = live.lock().unwrap_or_else(|e| e.into_inner());
            erase(shown.len());
            draw(&lines);
            *shown = lines;
        }
    }

    /// Leave the status table where it is, as output like any other: what
    /// is printed next goes below it.
    pub fn status_done(&self) {
        if let Some(live) = &self.live {
            live.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    /// A line of output.
    pub fn line(&self, line: &str) {
        self.above(|| println!("{line}"));
    }

    /// `text` in `style`, or as it is if colour is off.
    pub fn style(&self, style: Style, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("\x1b[{}m{text}\x1b[0m", style.code())
        } else {
            text.to_owned()
        }
    }

    /// `p` relative to the root, `.` for the root itself.
    pub fn path(&self, p: &Path) -> String {
        match p.strip_prefix(&self.root) {
            Ok(r) if r.as_os_str().is_empty() => ".".to_string(),
            Ok(r) => r.display().to_string(),
            Err(_) => p.display().to_string(),
        }
    }

    /// `text` with every path under the root made relative. Messages are
    /// built with absolute paths, since they also go into result files, and
    /// are shortened here as they are printed.
    pub fn text(&self, text: &str) -> String {
        text.replace(&self.prefix, "")
    }

    /// A command line. Commands run in their own directories, so a bare
    /// relative path would be misleading: the root is written `<root>`.
    pub fn command(&self, inv: &Invocation) -> String {
        inv.to_string().replace(&self.prefix, "<root>/")
    }

    /// A line of run progress, prefixed with the local time of day so a log
    /// shows when each step started and ended.
    pub fn progress(&self, line: &str) {
        self.above(|| println!("{} {line}", clock()));
    }

    pub fn error(&self, e: &anyhow::Error) {
        self.above(|| eprintln!("error: {}", self.text(&format!("{e:#}"))));
    }

    pub fn warning(&self, w: &str) {
        self.above(|| eprintln!("warning: {}", self.text(w)));
    }

    /// Whether `--strict` makes a warning about the project's files an error.
    pub fn strict(&self) -> bool {
        self.strict
    }

    /// Report warnings about the project's files: its config files and its
    /// core files. With `--strict` each is printed as an error, and this
    /// fails if there are any.
    pub fn file_warnings(&self, warnings: &[String]) -> anyhow::Result<()> {
        let label = if self.strict { "error" } else { "warning" };
        for w in warnings {
            self.above(|| eprintln!("{label}: {}", self.text(w)));
        }
        match warnings.len() {
            n if n > 0 && self.strict => {
                anyhow::bail!(
                    "{n} warning(s) about the project's files, which --strict makes errors"
                )
            }
            _ => Ok(()),
        }
    }
}

/// Take the last `lines` lines off the terminal, leaving the cursor where
/// the first of them started.
fn erase(lines: usize) {
    if lines > 0 {
        print!("\r\x1b[{lines}A\x1b[J");
    }
    let _ = std::io::stdout().flush();
}

fn draw(lines: &[String]) {
    let mut out = std::io::stdout().lock();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
    let _ = out.flush();
}

/// The local time of day, as `HH:MM:SS`.
fn clock() -> String {
    // SAFETY: `time` accepts a null pointer, and `localtime_r` only writes to
    // the `tm` it is given, which is valid for the call.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_makes_file_warnings_fail() {
        let warned = ["config pattern `x` matches no files".to_owned()];
        let ui = Ui::new(Path::new("/repo"));
        assert!(ui.file_warnings(&warned).is_ok());
        let strict = Ui::new(Path::new("/repo")).with_strict(true);
        assert!(strict.file_warnings(&[]).is_ok());
        let e = strict.file_warnings(&warned).unwrap_err();
        assert!(e.to_string().contains("--strict"), "{e}");
    }

    #[test]
    fn shortens_paths_under_the_root() {
        let ui = Ui::new(Path::new("/repo"));
        assert_eq!(ui.path(Path::new("/repo")), ".");
        assert_eq!(ui.path(Path::new("/repo/ip/aes")), "ip/aes");
        assert_eq!(ui.path(Path::new("/other/x")), "/other/x");
        assert_eq!(
            ui.text("/repo/a.hjson: bad; see /repo/b/log and /repository/c"),
            "a.hjson: bad; see b/log and /repository/c"
        );
    }
}
