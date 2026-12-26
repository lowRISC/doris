// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! What a doris tool plugin is written with.
//!
//! A plugin is a WebAssembly component built from `wit/plugin.wit`. It
//! binds its world with `wit_bindgen::generate!`, mapping the shared
//! interfaces to this crate's, so the helpers here work on its types:
//!
//! ```ignore
//! wit_bindgen::generate!({
//!     world: "doris:plugin/linter-plugin",
//!     path: "../../wit",
//!     with: {
//!         "doris:plugin/types@0.1.0": doris_plugin::types,
//!         "doris:plugin/host@0.1.0": doris_plugin::host,
//!     },
//! });
//! ```
//!
//! A plugin never starts a process and never sees the machine. It builds
//! an [`Invocation`] from a request, and doris runs it.

use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;

mod bindings {
    wit_bindgen::generate!({
        world: "doris:plugin/sdk",
        path: "../wit",
        additional_derives: [PartialEq],
    });
}

pub use bindings::doris::plugin::{host, types};
pub use types::{
    Arg, CopyTree, EnvVar, ExitCodes, FilelistFormat, HostEnv, Invocation, LintMessage, NamedPath,
    Outcome, Precheck, PrependDirs, PrependOutput, Program, Resource, Severity, Stage, Symlink,
    Threads, ToolUse, VersionCheck,
};

/// A path in a request or a plan. Paths cross the interface as text.
pub fn path(p: impl AsRef<Path>) -> String {
    p.as_ref().display().to_string()
}

/// `dir` joined with `name`, as text.
pub fn join(dir: &str, name: impl AsRef<Path>) -> String {
    path(Path::new(dir).join(name))
}

impl From<&str> for Arg {
    fn from(v: &str) -> Arg {
        Arg::Lit(v.to_owned())
    }
}

impl From<String> for Arg {
    fn from(v: String) -> Arg {
        Arg::Lit(v)
    }
}

impl From<&String> for Arg {
    fn from(v: &String) -> Arg {
        Arg::Lit(v.clone())
    }
}

impl Arg {
    /// The number of the port named `name`, allocated when the step starts.
    pub fn port(name: &str) -> Arg {
        Arg::Port(name.to_owned())
    }

    /// The number of threads the invocation is given, after `prefix`.
    pub fn threads(prefix: &str) -> Arg {
        Arg::Threads(prefix.to_owned())
    }
}

impl Invocation {
    pub fn new(program: impl Into<String>) -> Invocation {
        Invocation {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            stage: Vec::new(),
            needs: Vec::new(),
            host_env: Vec::new(),
            tools: Vec::new(),
            resources: Vec::new(),
            threads: Threads::Count(1),
            prechecks: Vec::new(),
        }
    }

    pub fn arg(mut self, a: impl Into<Arg>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn args<I, A>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = A>,
        A: Into<Arg>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, name: &str, value: impl Into<Arg>) -> Self {
        self.env.push(EnvVar {
            name: name.to_owned(),
            value: value.into(),
        });
        self
    }

    pub fn cwd(mut self, dir: impl Into<String>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn stage(mut self, s: Stage) -> Self {
        self.stage.push(s);
        self
    }

    /// Programs the command runs itself, such as the compiler a Makefile
    /// calls.
    pub fn needs<I, P>(mut self, programs: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<String>,
    {
        self.needs.extend(programs.into_iter().map(Into::into));
        self
    }

    pub fn host_env(mut self, e: HostEnv) -> Self {
        self.host_env.push(e);
        self
    }

    /// The invocation uses the plugin's own tool: its version is keyed.
    pub fn tool(mut self) -> Self {
        self.tools.push(ToolUse::Tool);
        self
    }

    /// The invocation uses a program that is no capability's tool, such as
    /// a compiler: its version, which `version_args` makes it print, is
    /// keyed.
    pub fn program(mut self, name: &str, version_args: &[&str]) -> Self {
        self.tools.push(ToolUse::Program(Program {
            name: name.to_owned(),
            version_args: version_args.iter().map(|a| (*a).to_owned()).collect(),
        }));
        self
    }

    /// Hold `amount` of the pool `pool` while running, such as a licence.
    pub fn resource(mut self, pool: &str, amount: u64) -> Self {
        self.resources.push(Resource {
            pool: pool.to_owned(),
            amount,
        });
        self
    }

    pub fn threads(mut self, threads: Threads) -> Self {
        self.threads = threads;
        self
    }

    pub fn precheck(mut self, check: Precheck) -> Self {
        self.prechecks.push(check);
        self
    }
}

/// What a tool licensed through FlexNet (FLEXlm) prints when every licence
/// of the feature it asks for is taken: error -4, "Licensed number of
/// users already reached". For a tool's `licensing.no-licence`. Other
/// FlexNet errors, such as a licence server that can't be reached (-15),
/// are not waited out: someone has to look at them.
pub const FLEXNET_NO_LICENCE: &[&str] = &[
    r"Licensed number of users already reached",
    r"(?:FlexNet Licensing|FLEXlm) error: ?-4,",
];

/// The same, as a plugin's `licensing.no-licence` has them.
pub fn flexnet_no_licence() -> Vec<String> {
    FLEXNET_NO_LICENCE.iter().map(|p| (*p).to_owned()).collect()
}

/// A name that is safe to put in the script as it is.
pub fn check_identifier(what: &str, name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(format!("{what} `{name}` is not a simple identifier"))
    }
}

/// A tool's options from their JSON. A tool's `Options` type denies unknown
/// fields, so a table with a mistake in it is an error when config loads.
pub fn options<T: DeserializeOwned>(json: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

/// The options of a tool for one step it is used in.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepOptions {
    /// Extra arguments for the tool's command in the step.
    #[serde(default)]
    pub args: Vec<String>,
}

/// Files, while a step runs. See the `host` interface.
pub mod fs {
    use super::host;

    pub fn read(path: &str) -> Result<Vec<u8>, String> {
        host::read_file(path)
    }

    /// A file's content as text, with anything that is not UTF-8 replaced.
    pub fn read_to_string(path: &str) -> Result<String, String> {
        read(path).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    pub fn write(path: &str, data: impl AsRef<[u8]>) -> Result<(), String> {
        host::write_file(path, data.as_ref())
    }

    pub fn create_dir_all(path: &str) -> Result<(), String> {
        host::create_dir(path)
    }

    /// The names of the entries of a directory, sorted.
    pub fn read_dir(path: &str) -> Result<Vec<String>, String> {
        host::list_dir(path)
    }

    /// Whether a path exists. An error for one outside the job's directory.
    pub fn exists(path: &str) -> Result<bool, String> {
        host::exists(path)
    }
}

/// What most linters share.
pub mod lint {
    use super::{LintMessage, Outcome, Severity};

    /// A place in the source: its file, line and column, if it has one.
    pub type Place = (String, u32, Option<u32>);

    /// Errors and warnings in `messages`.
    pub fn counts(messages: &[LintMessage]) -> (usize, usize) {
        let errors = messages
            .iter()
            .filter(|m| m.severity == Severity::Error)
            .count();
        (errors, messages.len() - errors)
    }

    /// The outcome of a linter that ran to the end with exit code `code`.
    /// Any message fails the design: a warning is a finding. A linter that
    /// exits non-zero having reported nothing did not do its job.
    pub fn verdict(messages: &[LintMessage], code: i32, log: &str) -> Outcome {
        let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        match counts(messages) {
            (0, 0) if code == 0 => Outcome::Passed,
            (0, 0) => Outcome::StepError(format!(
                "exited with code {code} without reporting an error or warning; see {log}"
            )),
            (errors, warnings) => Outcome::Failed(format!(
                "{}, {}; see {log}",
                plural(errors, "lint error"),
                plural(warnings, "lint warning"),
            )),
        }
    }

    /// `FILE:LINE[:COLUMN]`, the place in the source most tools start a
    /// message with.
    pub fn source_place(place: &str) -> Option<Place> {
        let (head, last) = place.rsplit_once(':')?;
        let last: u32 = last.parse().ok()?;
        let with_column = head
            .rsplit_once(':')
            .and_then(|(file, line)| Some((file, line.parse::<u32>().ok()?)));
        match with_column {
            Some((file, line)) if !file.is_empty() => Some((file.to_owned(), line, Some(last))),
            _ if !head.is_empty() => Some((head.to_owned(), last, None)),
            _ => None,
        }
    }

    /// A message at a place, or at none.
    pub fn message(
        severity: Severity,
        rule: Option<String>,
        place: Option<Place>,
        text: &str,
    ) -> LintMessage {
        let (file, line, column) = match place {
            Some((f, l, c)) => (Some(f), Some(l), c),
            None => (None, None, None),
        };
        LintMessage {
            severity,
            rule,
            file,
            line,
            column,
            text: text.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::lint::*;
    use super::*;

    #[test]
    fn reads_a_place_with_and_without_a_column() {
        assert_eq!(
            source_place("rtl/a.sv:7:3"),
            Some(("rtl/a.sv".into(), 7, Some(3)))
        );
        assert_eq!(
            source_place("rtl/a.sv:7"),
            Some(("rtl/a.sv".into(), 7, None))
        );
        assert_eq!(source_place(":7"), None);
        assert_eq!(source_place("text"), None);
    }

    #[test]
    fn any_message_fails_and_a_silent_failure_is_a_step_error() {
        assert_eq!(verdict(&[], 0, "log"), Outcome::Passed);
        assert!(matches!(verdict(&[], 1, "log"), Outcome::StepError(_)));
        let warning = message(Severity::Warning, Some("W".into()), None, "w");
        assert_eq!(
            verdict(&[warning], 0, "a.log"),
            Outcome::Failed("0 lint errors, 1 lint warning; see a.log".into())
        );
    }

    #[test]
    fn builds_an_invocation() {
        let inv = Invocation::new("xrun")
            .tool()
            .resource("xcelium", 1)
            .args(["-64bit", "-sv"])
            .arg(Arg::port("p"))
            .env("A", "b")
            .cwd("/w");
        assert_eq!(inv.args.len(), 3);
        assert_eq!(inv.tools, [ToolUse::Tool]);
        assert_eq!(inv.cwd.as_deref(), Some("/w"));
        assert_eq!(join("/w/build", "obj_dir"), "/w/build/obj_dir");
    }
}
