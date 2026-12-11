// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The live status of a run: how many steps of each name are in each phase,
//! as a table with a progress bar for each name. On a terminal the table
//! stays at the bottom of the output and is redrawn as steps move on.

use std::time::Duration;

use crate::ui::{Style, Ui};

/// Where a step is in a run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Steps it depends on have not finished.
    Queued,
    /// Ready, and held back by the step limit, a resource pool, or another
    /// job running the same step.
    Waiting,
    Running,
    Passed,
    Failed,
    /// A step error or a setup error.
    Error,
    Skipped,
}

impl Phase {
    pub const ALL: [Phase; 7] = [
        Phase::Queued,
        Phase::Waiting,
        Phase::Running,
        Phase::Passed,
        Phase::Failed,
        Phase::Error,
        Phase::Skipped,
    ];

    /// Its name in the control socket's JSON.
    pub fn key(self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Waiting => "waiting",
            Phase::Running => "running",
            Phase::Passed => "passed",
            Phase::Failed => "failed",
            Phase::Error => "error",
            Phase::Skipped => "skipped",
        }
    }

    fn head(self) -> &'static str {
        match self {
            Phase::Queued => "QUEUE",
            Phase::Waiting => "WAIT",
            Phase::Running => "RUN",
            Phase::Passed => "PASS",
            Phase::Failed => "FAIL",
            Phase::Error => "ERR",
            Phase::Skipped => "SKIP",
        }
    }

    fn word(self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Waiting => "waiting",
            Phase::Running => "running",
            Phase::Passed => "passed",
            Phase::Failed => "failed",
            Phase::Error => "in error",
            Phase::Skipped => "skipped",
        }
    }

    fn style(self) -> Style {
        match self {
            Phase::Queued | Phase::Waiting => Style::Dim,
            Phase::Running => Style::Flow,
            Phase::Passed => Style::Good,
            Phase::Failed | Phase::Error => Style::Bad,
            Phase::Skipped => Style::Warn,
        }
    }

    fn ended(self) -> bool {
        !matches!(self, Phase::Queued | Phase::Waiting | Phase::Running)
    }
}

/// The steps of one name, over every job, counted by phase.
#[derive(Default)]
pub struct Tally {
    pub name: String,
    counts: [usize; 7],
    /// The jobs whose step of this name is running.
    running: Vec<String>,
    /// How much of their work the running steps have done, summed: each
    /// that says counts as that share of a step that has ended.
    partly: f64,
}

impl Tally {
    pub fn total(&self) -> usize {
        self.counts.iter().sum()
    }

    pub fn ended(&self) -> usize {
        let ended = Phase::ALL.iter().filter(|p| p.ended());
        ended.map(|p| self.counts[*p as usize]).sum()
    }

    /// The share of its steps' work done: those that ended, and what the
    /// running ones say they have done. 1 for no steps.
    fn done(&self) -> f64 {
        match self.total() {
            0 => 1.0,
            total => (self.ended() as f64 + self.partly) / total as f64,
        }
    }

    /// `16 steps: 14 passed, 2 failed`.
    pub fn sentence(&self) -> String {
        let parts: Vec<String> = Phase::ALL
            .iter()
            .filter(|p| self.counts[**p as usize] > 0)
            .map(|p| format!("{} {}", self.counts[*p as usize], p.word()))
            .collect();
        let total = self.total();
        let steps = if total == 1 { "step" } else { "steps" };
        format!("{total} {steps}: {}", parts.join(", "))
    }
}

/// A run's steps counted by name, in the order the names first come up.
#[derive(Default)]
pub struct Board {
    pub rows: Vec<Tally>,
}

impl Board {
    /// Count the step called `name` of `job`. A running step may say what
    /// share of its work it has `done`, from 0 to 1.
    pub fn add(&mut self, name: &str, phase: Phase, job: &str, done: Option<f64>) {
        let row = match self.rows.iter().position(|r| r.name == name) {
            Some(i) => &mut self.rows[i],
            None => {
                self.rows.push(Tally {
                    name: name.to_owned(),
                    ..Tally::default()
                });
                self.rows.last_mut().expect("just pushed")
            }
        };
        row.counts[phase as usize] += 1;
        if phase == Phase::Running {
            row.running.push(job.to_owned());
            // Short of all of it: a step that has done all its work still
            // has to end, and a full bar means every step has.
            row.partly += done.unwrap_or(0.0).clamp(0.0, 0.99);
        }
    }

    /// The table, no line wider than `width`. With more than one name, a
    /// last row counts every step.
    pub fn render(&self, elapsed: Duration, width: usize, ui: &Ui) -> Vec<String> {
        let mut all = Tally {
            name: "all".to_owned(),
            ..Tally::default()
        };
        for row in &self.rows {
            for (sum, n) in all.counts.iter_mut().zip(row.counts) {
                *sum += n;
            }
            all.partly += row.partly;
        }
        let mut rows: Vec<&Tally> = self.rows.iter().collect();
        if rows.len() > 1 {
            rows.push(&all);
        }
        let name_width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0).max(4);
        let count_width = all.total().to_string().len().max(5);

        let mut head: Vec<Span> = vec![(
            format!("{:<name_width$}  {:<BAR$}     ", "STEP", "PROGRESS"),
            None,
        )];
        for phase in Phase::ALL {
            head.push((format!(" {:>count_width$}", phase.head()), None));
        }
        let secs = elapsed.as_secs();
        let clock = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
        head.push((
            format!(" {:>count_width$}  RUNNING, {clock} in", "TOTAL"),
            None,
        ));

        let mut lines = vec![fit(&head, width, ui)];
        for row in rows {
            let total = row.total();
            let mut spans: Vec<Span> = vec![(format!("{:<name_width$}  ", row.name), None)];
            spans.extend(bar(row));
            // Rounded down, so 100% is only when every step has ended.
            let percent = (row.done() * 100.0) as usize;
            spans.push((format!(" {percent:>3}%"), None));
            for phase in Phase::ALL {
                let n = row.counts[phase as usize];
                let style = if n > 0 { phase.style() } else { Style::Dim };
                spans.push((format!(" {n:>count_width$}"), Some(style)));
            }
            spans.push((format!(" {total:>count_width$}"), None));
            if !row.running.is_empty() {
                spans.push((format!("  {}", row.running.join(", ")), Some(Style::Dim)));
            }
            lines.push(fit(&spans, width, ui));
        }
        lines
    }
}

/// A piece of a line, and how it is styled.
type Span = (String, Option<Style>);

/// The width of a progress bar, in characters.
const BAR: usize = 20;

/// A bar of a name's steps: those that passed, failed, were skipped and are
/// running, each in its colour, and then those still to go. Of the running
/// ones, the share of their work they say is done is solid.
fn bar(row: &Tally) -> Vec<Span> {
    let total = row.total().max(1) as f64;
    let count = |p: Phase| row.counts[p as usize] as f64;
    let running = Phase::Running.style();
    let parts = [
        (count(Phase::Passed), '█', Phase::Passed.style()),
        (
            count(Phase::Failed) + count(Phase::Error),
            '█',
            Phase::Failed.style(),
        ),
        (count(Phase::Skipped), '█', Phase::Skipped.style()),
        (row.partly, '█', running),
        (count(Phase::Running) - row.partly, '▒', running),
        (
            count(Phase::Queued) + count(Phase::Waiting),
            '░',
            Style::Dim,
        ),
    ];
    let mut spans = Vec::new();
    let (mut steps, mut cells) = (0.0, 0);
    for (n, cell, style) in parts {
        steps += n;
        // Rounded down, so the bar is full only when every step has ended.
        // The small margin keeps a sum like 0.1 + 0.2 from falling short.
        let upto = ((steps * BAR as f64 / total) + 1e-9).floor() as usize;
        let upto = upto.min(BAR);
        if upto > cells {
            let text = std::iter::repeat_n(cell, upto - cells).collect();
            spans.push((text, Some(style)));
            cells = upto;
        }
    }
    spans
}

/// The spans as one line of at most `width` characters, cut short with `…`.
fn fit(spans: &[Span], width: usize, ui: &Ui) -> String {
    let long: usize = spans.iter().map(|s| s.0.chars().count()).sum();
    let mut room = if long > width {
        width.saturating_sub(1)
    } else {
        width
    };
    let mut line = String::new();
    for (text, style) in spans {
        let cut: String = text.chars().take(room).collect();
        room -= cut.chars().count();
        line.push_str(&match style {
            Some(style) => ui.style(*style, &cut),
            None => cut,
        });
    }
    if long > width && width > 0 {
        line.push('…');
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn steps_are_counted_by_name_and_phase() {
        let mut board = Board::default();
        for (name, phase, job) in [
            ("filelist", Phase::Passed, "a"),
            ("filelist", Phase::Passed, "b"),
            ("filelist", Phase::Passed, "c"),
            ("filelist", Phase::Failed, "d"),
            ("lint", Phase::Passed, "a"),
            ("lint", Phase::Running, "lint/top/uart@slang"),
            ("lint", Phase::Waiting, "c"),
            ("lint", Phase::Skipped, "d"),
        ] {
            board.add(name, phase, job, None);
        }
        let ui = Ui::new(Path::new("/repo"));
        let lines = board.render(Duration::from_secs(3725), 200, &ui);
        assert_eq!(
            lines,
            [
                "STEP      PROGRESS                  QUEUE  WAIT   RUN  PASS  FAIL   ERR  SKIP TOTAL  RUNNING, 01:02:05 in",
                "filelist  ████████████████████ 100%     0     0     0     3     1     0     0     4",
                "lint      ██████████▒▒▒▒▒░░░░░  50%     0     1     1     1     0     0     1     4  lint/top/uart@slang",
                "all       ███████████████▒▒░░░  75%     0     1     1     4     1     0     1     8",
            ]
        );
        assert_eq!(board.rows[0].sentence(), "4 steps: 3 passed, 1 failed");

        // A line never wraps, or the table could not be redrawn in place.
        let narrow = board.render(Duration::ZERO, 40, &ui);
        assert!(narrow.iter().all(|l| l.chars().count() <= 40));
        assert_eq!(narrow[2], "lint      ██████████▒▒▒▒▒░░░░░  50%    …");
    }

    #[test]
    fn a_running_step_fills_its_bar_as_it_says() {
        let mut board = Board::default();
        board.add("build", Phase::Passed, "a", None);
        board.add(
            "run",
            Phase::Running,
            "a (groups: 21 of 42 (50%))",
            Some(0.5),
        );
        board.add("run", Phase::Running, "b", None);
        let ui = Ui::new(Path::new("/repo"));
        let lines = board.render(Duration::ZERO, 200, &ui);
        // Half of one of two steps: a quarter solid, the rest running.
        assert!(
            lines[2].starts_with("run    █████▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒  25%"),
            "{}",
            lines[2]
        );
        assert!(
            lines[2].ends_with("a (groups: 21 of 42 (50%)), b"),
            "{}",
            lines[2]
        );
        // Over every step: one ended, and half of another.
        assert!(
            lines[3].starts_with("all    ██████████▒▒▒▒▒▒▒▒▒▒  50%"),
            "{}",
            lines[3]
        );
        // A running step is never shown as done, whatever it says.
        let mut over = Board::default();
        over.add("run", Phase::Running, "a", Some(3.0));
        let lines = over.render(Duration::ZERO, 200, &ui);
        assert!(
            lines[1].starts_with("run   ███████████████████▒  99%"),
            "{}",
            lines[1]
        );
    }
}
