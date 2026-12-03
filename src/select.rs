// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Choosing jobs: the attributes each planned job has, the `KEY=GLOB`
//! filters that match them, and the designs and job IDs a command line
//! names.
//!
//! Every job of the selected flows is planned first, and the choice is made
//! from the planned jobs, so that a filter sees each job as it will run: in
//! its context, with its tools.
//!
//! - **Patterns** are the bare arguments: designs and job IDs, exact or as
//!   globs. A job is kept if it matches any of them, or if there are none.
//! - **Filters** are `-i KEY=GLOB` and `-x KEY=GLOB`. Includes of one key
//!   are ORed and different keys are ANDed. Excludes are applied last and
//!   always win.
//! - **Nothing is silently dropped.** A pattern or an include that matches
//!   no job is an error, so is a design or job named exactly that the
//!   filters leave out, and so is a choice that keeps no job.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::Deserialize;

/// Why a job is left out that no pattern matches.
pub const NOT_NAMED: &str = "no design or job named matches it";

/// The keys a filter can name. `tool.ROLE` is a key too, for one role.
pub const KEYS: &[&str] = &["flow", "design", "top", "scope", "tool", "tag"];

/// What filters match a job on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub flow: String,
    /// The design's qualified name: `TOP/NAME` for a top's own design.
    pub design: String,
    /// The design as the job's ID names it, `[TOP/]DESIGN`: a shared design
    /// in a top's context has the top's name before it.
    pub name: String,
    /// The top the job belongs to: a top's own, the top a design is its
    /// own design of, or the top whose context a shared design is run in.
    pub top: Option<String>,
    /// `top`, `top-ip` or `shared`.
    pub scope: String,
    /// The tool bound to each role, by role, in the flow's order.
    pub tools: Vec<(String, String)>,
    /// The design file's tags, then the flow config's, each once.
    pub tags: Vec<String>,
}

impl Attrs {
    /// The values a key has for this job. A key with no value, such as the
    /// top of a design that no top uses, matches no filter.
    pub fn values(&self, key: &str) -> Vec<&str> {
        match key {
            "flow" => vec![&self.flow],
            "design" => vec![&self.design],
            "top" => self.top.as_deref().into_iter().collect(),
            "scope" => vec![&self.scope],
            "tool" => self.tools.iter().map(|(_, t)| t.as_str()).collect(),
            "tag" => self.tags.iter().map(String::as_str).collect(),
            _ => match key.strip_prefix("tool.") {
                Some(role) => self
                    .tools
                    .iter()
                    .filter(|(r, _)| r == role)
                    .map(|(_, t)| t.as_str())
                    .collect(),
                None => Vec::new(),
            },
        }
    }
}

/// Tags as a job has them: these, then `more`, each once.
pub fn merge_tags(tags: &[String], more: &[String]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for tag in tags.iter().chain(more) {
        if !all.contains(tag) {
            all.push(tag.clone());
        }
    }
    all
}

/// One `KEY=GLOB` filter.
#[derive(Clone, Debug)]
pub struct Filter {
    pub key: String,
    pattern: glob::Pattern,
    /// As given, for messages.
    text: String,
}

impl std::str::FromStr for Filter {
    type Err = String;

    fn from_str(text: &str) -> Result<Filter, String> {
        let Some((key, glob)) = text.split_once('=') else {
            return Err("expected KEY=GLOB, such as `tag=slow`".to_owned());
        };
        let later = match key {
            "package" => Some("vendored packages"),
            "variant" => Some("variants"),
            _ => None,
        };
        if let Some(what) = later {
            return Err(format!(
                "`{key}` can't be filtered on yet: doris has no {what}"
            ));
        }
        let role = key.strip_prefix("tool.").filter(|r| !r.is_empty());
        if !KEYS.contains(&key) && role.is_none() {
            return Err(format!(
                "no key `{key}`; the keys are {}, and `tool.ROLE` for one role",
                KEYS.join(", ")
            ));
        }
        let pattern = glob::Pattern::new(glob).map_err(|e| format!("bad glob `{glob}`: {e}"))?;
        Ok(Filter {
            key: key.to_owned(),
            pattern,
            text: text.to_owned(),
        })
    }
}

impl std::fmt::Display for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Filter {
    /// A filter of `key` for a shorthand such as `--top T`.
    pub fn of(key: &str, glob: &str) -> Result<Filter> {
        format!("{key}={glob}")
            .parse()
            .map_err(|e: String| anyhow::anyhow!(e))
    }

    pub fn matches(&self, attrs: &Attrs) -> bool {
        attrs
            .values(&self.key)
            .iter()
            .any(|v| self.pattern.matches(v))
    }
}

/// Includes and excludes, from the command line, its shorthands and named
/// filter sets.
#[derive(Clone, Debug, Default)]
pub struct Filters {
    pub include: Vec<Filter>,
    pub exclude: Vec<Filter>,
}

impl Filters {
    pub fn extend(&mut self, other: &Filters) {
        self.include.extend(other.include.iter().cloned());
        self.exclude.extend(other.exclude.iter().cloned());
    }

    /// Why a job is left out, or `None` if it is kept: for each key with
    /// includes, one of them matches, and no exclude does.
    pub fn leaves_out(&self, attrs: &Attrs) -> Option<String> {
        if let Some(f) = self.exclude.iter().find(|f| f.matches(attrs)) {
            return Some(format!("-x {f}"));
        }
        let mut by_key: BTreeMap<&str, Vec<&Filter>> = BTreeMap::new();
        for f in &self.include {
            by_key.entry(&f.key).or_default().push(f);
        }
        for filters in by_key.values() {
            if !filters.iter().any(|f| f.matches(attrs)) {
                let all: Vec<String> = filters.iter().map(|f| format!("-i {f}")).collect();
                return Some(format!("it matches none of {}", all.join(", ")));
            }
        }
        None
    }
}

/// A named filter set in the project file's `filters`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterSet {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

impl FilterSet {
    pub fn parse(&self) -> Result<Filters> {
        let parse = |list: &[String]| -> Result<Vec<Filter>> {
            list.iter()
                .map(|f| f.parse().map_err(|e: String| anyhow::anyhow!("`{f}`: {e}")))
                .collect()
        };
        Ok(Filters {
            include: parse(&self.include)?,
            exclude: parse(&self.exclude)?,
        })
    }
}

/// A bare argument: a design or a job, exactly or as a glob.
#[derive(Clone, Debug)]
pub enum Pattern {
    /// One design, as `Repo::find` resolved it, and the top it asked for a
    /// shared design to be run in the context of.
    Design {
        text: String,
        design: String,
        context: Option<String>,
    },
    /// A glob on the design's qualified name, or on the `[TOP/]DESIGN` the
    /// job's ID names it by.
    DesignGlob { text: String, glob: glob::Pattern },
    /// A job ID, or a glob on job IDs.
    Job {
        text: String,
        glob: glob::Pattern,
        exact: bool,
    },
}

/// Whether `text` has glob characters.
pub fn is_glob(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

impl Pattern {
    pub fn design_glob(text: &str) -> Result<Pattern> {
        Ok(Pattern::DesignGlob {
            text: text.to_owned(),
            glob: glob::Pattern::new(text).map_err(|e| anyhow::anyhow!("`{text}`: {e}"))?,
        })
    }

    pub fn job(text: &str) -> Result<Pattern> {
        let exact = !is_glob(text);
        let glob = match exact {
            true => glob::Pattern::new(&glob::Pattern::escape(text)),
            false => glob::Pattern::new(text),
        }
        .map_err(|e| anyhow::anyhow!("`{text}`: {e}"))?;
        Ok(Pattern::Job {
            text: text.to_owned(),
            glob,
            exact,
        })
    }

    /// One job from a list, such as the jobs that failed last time: matched
    /// exactly, but a narrowing, so filters may leave it out.
    pub fn listed(id: &str) -> Result<Pattern> {
        Ok(Pattern::Job {
            text: id.to_owned(),
            glob: glob::Pattern::new(&glob::Pattern::escape(id))
                .map_err(|e| anyhow::anyhow!("`{id}`: {e}"))?,
            exact: false,
        })
    }

    pub fn text(&self) -> &str {
        match self {
            Pattern::Design { text, .. }
            | Pattern::DesignGlob { text, .. }
            | Pattern::Job { text, .. } => text,
        }
    }

    /// Whether the pattern names one design or job, so that it being left
    /// out by the filters is a mistake, not a narrowing.
    fn exact(&self) -> bool {
        match self {
            Pattern::Design { .. } => true,
            Pattern::DesignGlob { .. } => false,
            Pattern::Job { exact, .. } => *exact,
        }
    }

    pub fn matches(&self, id: &str, attrs: &Attrs) -> bool {
        match self {
            Pattern::Design {
                design, context, ..
            } => {
                attrs.design == *design
                    && context
                        .as_ref()
                        .is_none_or(|c| attrs.top.as_deref() == Some(c))
            }
            Pattern::DesignGlob { glob, .. } => {
                glob.matches(&attrs.design) || glob.matches(&attrs.name)
            }
            Pattern::Job { glob, .. } => glob.matches(id),
        }
    }
}

/// A planned job, as the choice sees it.
pub struct Candidate<'a> {
    pub id: &'a str,
    pub attrs: &'a Attrs,
}

/// The jobs chosen, by index into the candidates, and each other job with
/// why it was left out.
#[derive(Debug, Default)]
pub struct Choice {
    pub kept: Vec<usize>,
    pub left_out: Vec<(usize, String)>,
}

/// Choose from the planned jobs. `roles` are the role names of the flows
/// the jobs are of, for checking `tool.ROLE` filters.
pub fn choose(
    jobs: &[Candidate],
    patterns: &[Pattern],
    filters: &Filters,
    roles: &[&str],
) -> Result<Choice> {
    for f in filters.include.iter().chain(&filters.exclude) {
        let role = f.key.strip_prefix("tool.");
        if let Some(role) = role.filter(|r| !roles.contains(r)) {
            bail!(
                "{f}: the selected flows have no role `{role}`; their roles are {}",
                roles.join(", ")
            );
        }
    }
    for p in patterns {
        if !jobs.iter().any(|j| p.matches(j.id, j.attrs)) {
            bail!(
                "`{}` matches no job of the selected flows; `doris plan --ids` lists them",
                p.text()
            );
        }
    }
    for f in &filters.include {
        if !jobs.iter().any(|j| f.matches(j.attrs)) {
            let values: BTreeSet<&str> = jobs.iter().flat_map(|j| j.attrs.values(&f.key)).collect();
            let values = match values.is_empty() {
                true => format!("no job has a `{}`", f.key),
                false => format!(
                    "the values of `{}` are {}",
                    f.key,
                    values.into_iter().collect::<Vec<_>>().join(", ")
                ),
            };
            bail!("-i {f} matches no job of the selected flows; {values}");
        }
    }

    let mut choice = Choice::default();
    // Of each exact pattern, whether the filters kept a job it matches,
    // and why they left one out.
    let mut exact: Vec<(&Pattern, bool, Option<String>)> = patterns
        .iter()
        .filter(|p| p.exact())
        .map(|p| (p, false, None))
        .collect();
    for (i, job) in jobs.iter().enumerate() {
        let named = patterns.is_empty() || patterns.iter().any(|p| p.matches(job.id, job.attrs));
        if !named {
            choice.left_out.push((i, NOT_NAMED.to_owned()));
            continue;
        }
        let why = filters.leaves_out(job.attrs);
        for (p, kept, first_why) in exact.iter_mut() {
            if p.matches(job.id, job.attrs) {
                match &why {
                    None => *kept = true,
                    Some(w) => {
                        first_why.get_or_insert_with(|| w.clone());
                    }
                }
            }
        }
        match why {
            None => choice.kept.push(i),
            Some(why) => choice.left_out.push((i, why)),
        }
    }
    for (p, kept, why) in &exact {
        if !kept {
            bail!(
                "`{}` is left out by the filters: {}",
                p.text(),
                why.as_deref().unwrap_or("no job")
            );
        }
    }
    if choice.kept.is_empty() {
        bail!("the filters leave out every job of the selected flows");
    }
    Ok(choice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(
        design: &str,
        top: Option<&str>,
        scope: &str,
        tools: &[(&str, &str)],
        tags: &[&str],
    ) -> Attrs {
        Attrs {
            flow: "lint".into(),
            design: design.into(),
            name: match (top, scope) {
                (Some(t), "shared") => format!("{t}/{design}"),
                _ => design.into(),
            },
            top: top.map(str::to_owned),
            scope: scope.into(),
            tools: tools
                .iter()
                .map(|(r, t)| (r.to_string(), t.to_string()))
                .collect(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    /// Jobs as a lint run of two tops and a shared block plans them.
    fn jobs() -> Vec<(String, Attrs)> {
        let mut jobs = Vec::new();
        for linter in ["verilator", "verible"] {
            let l = [("linter", linter)];
            jobs.push((
                format!("lint/eg@{linter}"),
                attrs("eg", Some("eg"), "top", &l, &[]),
            ));
            jobs.push((
                format!("lint/eg/aes@{linter}"),
                attrs("eg/aes", Some("eg"), "top-ip", &l, &["slow"]),
            ));
            jobs.push((
                format!("lint/eg/aes_dv@{linter}"),
                attrs("eg/aes_dv", Some("eg"), "top-ip", &l, &["dv"]),
            ));
            jobs.push((
                format!("lint/eg/uart@{linter}"),
                attrs("uart", Some("eg"), "shared", &l, &[]),
            ));
            jobs.push((
                format!("lint/dj/uart@{linter}"),
                attrs("uart", Some("dj"), "shared", &l, &[]),
            ));
        }
        jobs
    }

    fn filters(include: &[&str], exclude: &[&str]) -> Filters {
        let parse = |fs: &[&str]| fs.iter().map(|f| f.parse().unwrap()).collect();
        Filters {
            include: parse(include),
            exclude: parse(exclude),
        }
    }

    fn run(patterns: &[Pattern], f: &Filters) -> Result<Vec<String>, String> {
        let jobs = jobs();
        let candidates: Vec<Candidate> = jobs
            .iter()
            .map(|(id, attrs)| Candidate { id, attrs })
            .collect();
        choose(&candidates, patterns, f, &["linter"])
            .map(|c| c.kept.iter().map(|&i| jobs[i].0.clone()).collect())
            .map_err(|e| format!("{e:#}"))
    }

    fn ids(f: &Filters) -> Vec<String> {
        run(&[], f).unwrap()
    }

    #[test]
    fn includes_of_a_key_are_ored_and_keys_anded() {
        let f = filters(&["top=dj", "tag=dv", "tag=slow"], &[]);
        assert!(run(&[], &f).unwrap_err().contains("leave out every job"));
        let f = filters(&["top=eg", "tag=dv", "tag=slow"], &["tool=verible"]);
        assert_eq!(
            ids(&f),
            ["lint/eg/aes@verilator", "lint/eg/aes_dv@verilator"]
        );
        // A shared design is in each top's context it is run in.
        let f = filters(&["design=uart", "top=dj"], &[]);
        assert_eq!(ids(&f), ["lint/dj/uart@verilator", "lint/dj/uart@verible"]);
        let f = filters(&["scope=top-ip", "tool.linter=verilator"], &["tag=*"]);
        assert!(run(&[], &f).unwrap_err().contains("leave out every job"));
        let f = filters(&["scope=top"], &[]);
        assert_eq!(ids(&f), ["lint/eg@verilator", "lint/eg@verible"]);
    }

    #[test]
    fn patterns_name_designs_and_jobs() {
        let none = Filters::default();
        let design = |d: &str, c: Option<&str>| Pattern::Design {
            text: d.into(),
            design: d.into(),
            context: c.map(str::to_owned),
        };
        assert_eq!(
            run(&[design("uart", Some("dj"))], &none).unwrap(),
            ["lint/dj/uart@verilator", "lint/dj/uart@verible"]
        );
        // A glob matches the design, and the name the job's ID gives it.
        let glob = Pattern::design_glob("eg/*").unwrap();
        assert_eq!(
            run(&[glob], &filters(&["tool=verible"], &[]))
                .unwrap()
                .len(),
            3
        );
        let job = Pattern::job("lint/eg/aes@verible").unwrap();
        assert_eq!(run(&[job], &none).unwrap(), ["lint/eg/aes@verible"]);
        let jobs = Pattern::job("lint/*@verible").unwrap();
        assert_eq!(run(&[jobs], &none).unwrap().len(), 5);

        let err = run(&[Pattern::job("lint/x@y").unwrap()], &none).unwrap_err();
        assert!(err.contains("`lint/x@y` matches no job"), "{err}");
        // A job named exactly that the filters leave out says why.
        let job = Pattern::job("lint/eg/aes@verible").unwrap();
        let err = run(&[job], &filters(&[], &["tag=slow"])).unwrap_err();
        assert!(
            err.contains("`lint/eg/aes@verible` is left out by the filters: -x tag=slow"),
            "{err}"
        );
        let err = run(&[design("eg/aes", None)], &filters(&["tag=dv"], &[])).unwrap_err();
        assert!(err.contains("it matches none of -i tag=dv"), "{err}");
        // A glob is a narrowing: what the filters leave out of it is fine.
        let glob = Pattern::design_glob("eg/*").unwrap();
        assert_eq!(run(&[glob], &filters(&["tag=dv"], &[])).unwrap().len(), 2);
    }

    #[test]
    fn an_include_that_matches_nothing_is_an_error() {
        let err = run(&[], &filters(&["tag=dvv"], &[])).unwrap_err();
        assert!(err.contains("-i tag=dvv matches no job"), "{err}");
        assert!(err.contains("the values of `tag` are dv, slow"), "{err}");
        let err = run(&[], &filters(&["tool.dut=x"], &[])).unwrap_err();
        assert!(
            err.contains("no role `dut`; their roles are linter"),
            "{err}"
        );
        // An exclude that matches nothing is fine.
        assert_eq!(ids(&filters(&[], &["tag=none"])).len(), 10);
    }

    #[test]
    fn left_out_jobs_say_why() {
        let jobs = jobs();
        let candidates: Vec<Candidate> = jobs
            .iter()
            .map(|(id, attrs)| Candidate { id, attrs })
            .collect();
        let glob = Pattern::design_glob("eg/*").unwrap();
        let c = choose(
            &candidates,
            &[glob],
            &filters(&[], &["tag=dv"]),
            &["linter"],
        )
        .unwrap();
        let why: BTreeMap<&str, &str> = c
            .left_out
            .iter()
            .map(|(i, w)| (jobs[*i].0.as_str(), w.as_str()))
            .collect();
        assert_eq!(why["lint/eg/aes_dv@verible"], "-x tag=dv");
        assert_eq!(why["lint/eg@verible"], NOT_NAMED);
    }

    #[test]
    fn a_filter_names_a_key_it_can_match() {
        for ok in [
            "tag=slow",
            "tool.linter=v*",
            "flow=lint",
            "design=eg/*",
            "scope=shared",
            "top=eg",
        ] {
            assert!(ok.parse::<Filter>().is_ok(), "{ok}");
        }
        let err = |f: &str| f.parse::<Filter>().unwrap_err();
        assert!(err("colour=red").contains("no key `colour`"));
        assert!(err("package=x").contains("no vendored packages"));
        assert!(err("variant=gtech").contains("no variants"));
        assert!(err("slow").contains("expected KEY=GLOB"));
        assert!(err("tag=[").contains("bad glob"));
        assert!(err("tool.=x").contains("no key `tool.`"));
    }
}
