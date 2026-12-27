// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Tool plugins: WebAssembly components, each of which knows one tool.
//!
//! doris embeds a plugin for each tool it ships with, and loads more from
//! the directories the `plugins.path` setting names. Both go through the
//! same path. A plugin exports the `tool` interface of `wit/plugin.wit` and
//! one interface for each capability it provides; which, doris finds out
//! from what it exports.
//!
//! A plugin is instantiated afresh for every call, so calls share nothing
//! and can be made from any thread. It has no WASI: all it can do beyond
//! computing is what the `host` interface allows, and that only while a
//! step runs (see [`Scope`]).
//!
//! Compiling a component to machine code takes a while, so the compiled
//! code is kept in the per-user cache directory, keyed by the component's
//! hash and the engine's settings.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component as PathPart, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use wasmtime::component::{Component, HasSelf, Instance, InstancePre, Linker};
use wasmtime::{Config, Engine, Store};

use crate::tools::Capability;

wasmtime::component::bindgen!({
    world: "doris:plugin/doris",
    path: "wit",
});

pub use doris::plugin::types;
pub use exports::doris::plugin::{
    coverage_reporter, crossing_checker, formal_prover, linter, reference_model, simulator,
    sources, tool,
};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

/// Where a plugin came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Built into doris.
    Embedded,
    /// A file in one of the `plugins.path` directories.
    File(PathBuf),
}

impl Origin {
    pub fn label(&self) -> String {
        match self {
            Origin::Embedded => "built in".to_owned(),
            Origin::File(path) => path.display().to_string(),
        }
    }
}

/// What a plugin may touch while one of its callbacks runs: files in the
/// job's directory, to read, and in the step's, to write. A relative path is
/// relative to the step's directory. Outside a callback a plugin has no
/// scope, and no files.
#[derive(Clone, Debug)]
pub struct Scope {
    pub step: PathBuf,
    pub job: PathBuf,
}

impl Scope {
    /// The scope of a step in `dir`. Steps' directories are the children of
    /// their job's.
    pub fn of_step(dir: &Path) -> Scope {
        Scope {
            step: dir.to_owned(),
            job: dir.parent().unwrap_or(dir).to_owned(),
        }
    }

    /// `path`, made absolute and without `.` or `..`, if it is in `within`.
    fn resolve(&self, path: &str, within: &Path, what: &str) -> Result<PathBuf, String> {
        let mut out = PathBuf::new();
        for part in self.step.join(path).components() {
            match part {
                PathPart::ParentDir => {
                    out.pop();
                }
                PathPart::CurDir => {}
                other => out.push(other),
            }
        }
        if out.starts_with(within) {
            Ok(out)
        } else {
            Err(format!(
                "a plugin can only {what} files in {}, not {}",
                within.display(),
                out.display()
            ))
        }
    }
}

/// What a plugin's store holds: its scope, if a callback is running.
pub struct State {
    scope: Option<Scope>,
}

impl State {
    fn scope(&self) -> Result<&Scope, String> {
        self.scope
            .as_ref()
            .ok_or_else(|| "a plugin can only read and write files while a step runs".to_owned())
    }
}

impl doris::plugin::types::Host for State {}

impl doris::plugin::host::Host for State {
    fn read_file(&mut self, path: String) -> Result<Vec<u8>, String> {
        let scope = self.scope()?;
        let path = scope.resolve(&path, &scope.job, "read")?;
        fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))
    }

    fn list_dir(&mut self, path: String) -> Result<Vec<String>, String> {
        let scope = self.scope()?;
        let path = scope.resolve(&path, &scope.job, "read")?;
        let entries =
            fs::read_dir(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("reading {}: {e}", path.display()))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    fn exists(&mut self, path: String) -> Result<bool, String> {
        let scope = self.scope()?;
        let path = scope.resolve(&path, &scope.job, "read")?;
        Ok(path.exists())
    }

    fn write_file(&mut self, path: String, data: Vec<u8>) -> Result<(), String> {
        let scope = self.scope()?;
        let path = scope.resolve(&path, &scope.step, "write")?;
        fs::write(&path, data).map_err(|e| format!("writing {}: {e}", path.display()))
    }

    fn create_dir(&mut self, path: String) -> Result<(), String> {
        let scope = self.scope()?;
        let path = scope.resolve(&path, &scope.step, "make")?;
        fs::create_dir_all(&path).map_err(|e| format!("making {}: {e}", path.display()))
    }

    fn page(&mut self, title: String, body: String) -> String {
        crate::report::page(
            &title,
            &body,
            &format!("Report made by doris {}.", env!("CARGO_PKG_VERSION")),
        )
    }
}

/// One plugin, compiled and linked, ready to instantiate.
pub struct Plugin {
    /// The name of its tool.
    pub name: String,
    /// The SHA-256 of the component: what the plugin is, in a cache key.
    pub hash: String,
    pub origin: Origin,
    /// Resource pools its tool's commands hold, such as licences.
    pub licence_pools: Vec<String>,
    /// How its tool says it got no licence, if it needs one.
    pub licensing: Option<crate::tools::Licensing>,
    pre: InstancePre<State>,
    tool: tool::GuestIndices,
    linter: Option<linter::GuestIndices>,
    simulator: Option<simulator::GuestIndices>,
    coverage_reporter: Option<coverage_reporter::GuestIndices>,
    reference_model: Option<reference_model::GuestIndices>,
    sources: Option<sources::GuestIndices>,
    formal_prover: Option<formal_prover::GuestIndices>,
    crossing_checker: Option<crossing_checker::GuestIndices>,
    /// What its crossing checker checks, if it has one.
    crossing: Option<crossing_checker::CrossingKind>,
}

/// A plugin, instantiated for one call.
pub struct Call<'a> {
    plugin: &'a Plugin,
    store: Store<State>,
    instance: Instance,
}

/// A wasmtime result as one of doris's.
trait Anyhow<T> {
    fn ah(self) -> Result<T>;
}

impl<T> Anyhow<T> for wasmtime::Result<T> {
    fn ah(self) -> Result<T> {
        self.map_err(anyhow::Error::from)
    }
}

/// An error that the plugin lacks a capability.
fn lacks(plugin: &Plugin, what: &str) -> wasmtime::Error {
    wasmtime::Error::msg(format!("plugin `{}` is no {what}", plugin.name))
}

impl Call<'_> {
    pub fn tool(&mut self) -> wasmtime::Result<(tool::Guest, &mut Store<State>)> {
        let guest = self.plugin.tool.load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn linter(&mut self) -> wasmtime::Result<(linter::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .linter
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "linter"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn simulator(&mut self) -> wasmtime::Result<(simulator::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .simulator
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "simulator"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn coverage_reporter(
        &mut self,
    ) -> wasmtime::Result<(coverage_reporter::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .coverage_reporter
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "coverage reporter"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn reference_model(
        &mut self,
    ) -> wasmtime::Result<(reference_model::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .reference_model
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "reference model"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn sources(&mut self) -> wasmtime::Result<(sources::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .sources
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "source manager"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn formal_prover(&mut self) -> wasmtime::Result<(formal_prover::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .formal_prover
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "formal prover"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }

    pub fn crossing_checker(
        &mut self,
    ) -> wasmtime::Result<(crossing_checker::Guest, &mut Store<State>)> {
        let guest = self
            .plugin
            .crossing_checker
            .as_ref()
            .ok_or_else(|| lacks(self.plugin, "crossing checker"))?
            .load(&mut self.store, &self.instance)?;
        Ok((guest, &mut self.store))
    }
}

impl Plugin {
    /// The capabilities the plugin provides, by what it exports.
    pub fn capabilities(&self) -> Vec<Capability> {
        [
            (Capability::Simulator, self.simulator.is_some()),
            (Capability::ReferenceModel, self.reference_model.is_some()),
            (
                Capability::CoverageReporter,
                self.coverage_reporter.is_some(),
            ),
            (Capability::FormalProver, self.formal_prover.is_some()),
            (Capability::Linter, self.linter.is_some()),
            (Capability::Sources, self.sources.is_some()),
            (
                Capability::CdcChecker,
                self.crossing == Some(crossing_checker::CrossingKind::Cdc),
            ),
            (
                Capability::RdcChecker,
                self.crossing == Some(crossing_checker::CrossingKind::Rdc),
            ),
        ]
        .into_iter()
        .filter_map(|(c, has)| has.then_some(c))
        .collect()
    }

    /// The plugin, instantiated for one call. With a scope, it can read
    /// and write files in it.
    pub fn instantiate(&self, scope: Option<Scope>) -> Result<Call<'_>> {
        let mut store = Store::new(self.pre.engine(), State { scope });
        let instance = self
            .pre
            .instantiate(&mut store)
            .ah()
            .with_context(|| format!("instantiating plugin `{}`", self.name))?;
        Ok(Call {
            plugin: self,
            store,
            instance,
        })
    }

    /// Run `f` on a fresh instance, naming the plugin in its error.
    pub fn call<R>(
        &self,
        scope: Option<Scope>,
        f: impl FnOnce(&mut Call<'_>) -> wasmtime::Result<R>,
    ) -> Result<R> {
        let mut call = self.instantiate(scope)?;
        f(&mut call)
            .ah()
            .with_context(|| format!("plugin `{}`", self.name))
    }

    /// Compile `bytes` and link it, and ask it what it is.
    fn load(engine: &Engine, linker: &Linker<State>, bytes: &[u8], origin: Origin) -> Result<Self> {
        let hash = hex(&Sha256::digest(bytes));
        let component = compile(engine, bytes, &hash)?;
        let pre = linker
            .instantiate_pre(&component)
            .ah()
            .context("it is not a doris plugin: it needs what doris does not provide")?;
        let tool = tool::GuestIndices::new(&pre)
            .ah()
            .context("it is not a doris plugin: it does not export the `tool` interface")?;
        let mut plugin = Plugin {
            name: String::new(),
            hash,
            origin,
            licence_pools: Vec::new(),
            licensing: None,
            linter: linter::GuestIndices::new(&pre).ok(),
            simulator: simulator::GuestIndices::new(&pre).ok(),
            coverage_reporter: coverage_reporter::GuestIndices::new(&pre).ok(),
            reference_model: reference_model::GuestIndices::new(&pre).ok(),
            sources: sources::GuestIndices::new(&pre).ok(),
            formal_prover: formal_prover::GuestIndices::new(&pre).ok(),
            crossing_checker: crossing_checker::GuestIndices::new(&pre).ok(),
            crossing: None,
            tool,
            pre,
        };
        let info = plugin.call(None, |c| {
            let (t, store) = c.tool()?;
            t.call_describe(store)
        })?;
        if plugin.crossing_checker.is_some() {
            plugin.crossing = Some(plugin.call(None, |c| {
                let (x, store) = c.crossing_checker()?;
                x.call_kind(store)
            })?);
        }
        if info.name.is_empty() || info.name.contains(|c: char| c.is_whitespace() || c == '/') {
            bail!(
                "its tool's name, `{}`, is not one config can bind",
                info.name
            );
        }
        plugin.name = info.name;
        plugin.licence_pools = info.licence_pools;
        plugin.licensing = info
            .licensing
            .map(|l| crate::tools::Licensing::new(l.queue_args, &l.no_licence, l.logs))
            .transpose()
            .with_context(|| format!("plugin `{}`", plugin.name))?;
        if plugin.capabilities().is_empty() {
            bail!("plugin `{}` provides no capability", plugin.name);
        }
        Ok(plugin)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The engine every plugin is compiled for.
fn engine() -> Result<&'static Engine> {
    static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let mut config = Config::new();
            config.wasm_component_model(true);
            Engine::new(&config).map_err(|e| format!("{:#}", anyhow::Error::from(e)))
        })
        .as_ref()
        .map_err(|e| anyhow!("starting the plugin engine: {e}"))
}

/// The component `bytes`, compiled: from the cache of compiled plugins if
/// it is there, and put there if not. A cache that can't be used only
/// costs the compile.
fn compile(engine: &Engine, bytes: &[u8], hash: &str) -> Result<Component> {
    let file = crate::cache::default_dir().ok().map(|dir| {
        let mut key = Sha256::new();
        key.update(hash);
        std::hash::Hash::hash(
            &engine.precompile_compatibility_hash(),
            &mut HashWriter(&mut key),
        );
        dir.join("plugins")
            .join(format!("{}.cwasm", hex(&key.finalize())))
    });
    if let Some(file) = file.as_ref().filter(|f| f.is_file()) {
        // SAFETY: the file is one doris wrote to the user's own cache, for
        // this engine: its name holds the hash of the engine's settings.
        // wasmtime checks that it was compiled with them before using it.
        if let Ok(component) = unsafe { Component::deserialize_file(engine, file) } {
            return Ok(component);
        }
    }
    let compiled = engine.precompile_component(bytes).ah()?;
    if let Some(file) = &file {
        // Written to a temporary file then renamed, so a reader never sees
        // half of one.
        let tmp = file.with_extension(format!("tmp{}", std::process::id()));
        let written = file
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&tmp, &compiled))
            .and_then(|()| fs::rename(&tmp, file));
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
    // SAFETY: `compiled` was made by this engine just now.
    unsafe { Component::deserialize(engine, &compiled) }.ah()
}

/// Feeds a `Hash` into a SHA-256.
struct HashWriter<'a>(&'a mut Sha256);

impl std::hash::Hasher for HashWriter<'_> {
    fn finish(&self) -> u64 {
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

/// Every plugin doris has: the embedded ones, then those in the plugin
/// directories.
pub struct Registry {
    plugins: Vec<Arc<Plugin>>,
}

impl Registry {
    pub fn plugins(&self) -> &[Arc<Plugin>] {
        &self.plugins
    }

    /// The plugin of the tool `name`.
    pub fn get(&self, name: &str) -> Option<&Arc<Plugin>> {
        self.plugins.iter().find(|p| p.name == name)
    }

    /// The embedded plugins, then each `.wasm` file in `dirs`, in the order
    /// of the directories and then of their names. A file whose tool has
    /// the name of an embedded one replaces it, so a site can ship a newer
    /// one; two files for one tool are an error.
    pub fn load(dirs: &[PathBuf]) -> Result<Registry> {
        let engine = engine()?;
        let mut linker = Linker::new(engine);
        Doris::add_to_linker::<_, HasSelf<State>>(&mut linker, |s| s).ah()?;

        let mut sources: Vec<(Origin, Vec<u8>)> = embedded::EMBEDDED
            .iter()
            .map(|(_, bytes)| (Origin::Embedded, bytes.to_vec()))
            .collect();
        for dir in dirs {
            let entries = fs::read_dir(dir)
                .with_context(|| format!("plugins.path: reading {}", dir.display()))?;
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "wasm") && p.is_file())
                .collect();
            files.sort();
            for file in files {
                let bytes =
                    fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
                sources.push((Origin::File(file), bytes));
            }
        }

        // Compiling is the slow part, and each plugin is compiled alone.
        let loaded: Vec<Result<Plugin>> = std::thread::scope(|s| {
            let handles: Vec<_> = sources
                .iter()
                .map(|(origin, bytes)| {
                    let linker = &linker;
                    s.spawn(move || {
                        Plugin::load(engine, linker, bytes, origin.clone())
                            .with_context(|| format!("loading plugin {}", origin.label()))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow!("loading a plugin panicked")))
                })
                .collect()
        });

        let mut plugins: Vec<Arc<Plugin>> = Vec::new();
        let mut from_files: BTreeMap<String, PathBuf> = BTreeMap::new();
        for plugin in loaded {
            let plugin = plugin?;
            if let Origin::File(file) = &plugin.origin {
                if let Some(other) = from_files.insert(plugin.name.clone(), file.clone()) {
                    bail!(
                        "plugins {} and {} are both for the tool `{}`",
                        other.display(),
                        file.display(),
                        plugin.name
                    );
                }
            }
            match plugins.iter().position(|p| p.name == plugin.name) {
                Some(i) => plugins[i] = Arc::new(plugin),
                None => plugins.push(Arc::new(plugin)),
            }
        }
        Ok(Registry { plugins })
    }
}

/// The directories the `plugins.path` setting names. Only the first call
/// counts: settings are read once per command.
pub fn set_dirs(dirs: Vec<PathBuf>) {
    let _ = DIRS.set(dirs);
}

static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// The plugins, loaded the first time they are asked for.
pub fn registry() -> Result<&'static Registry> {
    static REGISTRY: OnceLock<Result<Registry, String>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| {
            Registry::load(DIRS.get().map_or(&[][..], Vec::as_slice)).map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_reads_in_its_job_and_writes_in_its_step() {
        let scope = Scope::of_step(Path::new("/w/job/instrument"));
        assert_eq!(
            scope.resolve("../filelist/a.sv", &scope.job, "read"),
            Ok(PathBuf::from("/w/job/filelist/a.sv"))
        );
        assert_eq!(
            scope.resolve("src/x.sv", &scope.step, "write"),
            Ok(PathBuf::from("/w/job/instrument/src/x.sv"))
        );
        assert!(scope.resolve("../../other/x", &scope.job, "read").is_err());
        assert!(scope.resolve("/etc/passwd", &scope.job, "read").is_err());
        assert!(
            scope
                .resolve("../filelist/a.sv", &scope.step, "write")
                .is_err()
        );
        let mut state = State { scope: None };
        use doris::plugin::host::Host;
        assert!(
            state
                .read_file("/w/job/x".into())
                .unwrap_err()
                .contains("only read and write files while a step runs")
        );
    }

    #[test]
    fn every_embedded_plugin_loads_and_says_what_it_is() {
        let registry = registry().unwrap();
        let names: Vec<&str> = registry.plugins().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "xcelium",
                "verilator",
                "verible",
                "slang",
                "ascentlint",
                "meridiancdc",
                "meridianrdc",
                "imc",
                "doris",
                "sail",
                "fusesoc",
                "sby",
                "jaspergold"
            ]
        );
        let verilator = registry.get("verilator").unwrap();
        assert_eq!(
            verilator.capabilities(),
            [Capability::Simulator, Capability::Linter]
        );
        assert_eq!(verilator.origin, Origin::Embedded);
        assert_eq!(verilator.hash.len(), 64);
        assert_eq!(registry.get("xcelium").unwrap().licence_pools, ["xcelium"]);
        // A licensed tool says how it queues for a licence and how it says
        // it got none; one that needs none says nothing.
        let queue = |tool: &str| {
            let plugin = registry.get(tool).unwrap();
            plugin.licensing.as_ref().map(|l| l.queue_args.clone())
        };
        assert_eq!(queue("xcelium").unwrap(), ["-licqueue"]);
        assert_eq!(queue("imc").unwrap(), ["-licqueue"]);
        assert_eq!(queue("ascentlint").unwrap(), ["-wait_license"]);
        assert_eq!(queue("meridiancdc").unwrap(), Vec::<String>::new());
        assert_eq!(queue("verilator"), None);
        let xcelium = registry.get("xcelium").unwrap().licensing.clone().unwrap();
        let said = "Licensed number of users already reached.\nFeature: xcelium_single\n\
                    FlexNet Licensing error:-4,132";
        assert!(xcelium.no_licence.iter().all(|re| re.is_match(said)));
        let down = "FlexNet Licensing error:-15,10. System Error: 111";
        assert!(!xcelium.no_licence.iter().any(|re| re.is_match(down)));
        // A crossing checker's capability is the kind it says it checks.
        assert_eq!(
            registry.get("meridiancdc").unwrap().capabilities(),
            [Capability::CdcChecker]
        );
        assert_eq!(
            registry.get("meridianrdc").unwrap().capabilities(),
            [Capability::RdcChecker]
        );
    }

    #[test]
    fn a_plugin_in_a_directory_replaces_the_built_in_one_for_its_tool() {
        let dir = std::env::temp_dir().join(format!("doris-plugins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let slang = embedded::EMBEDDED
            .iter()
            .find(|(name, _)| *name == "slang")
            .unwrap()
            .1;
        fs::write(dir.join("slang.wasm"), slang).unwrap();
        // Only `.wasm` files are plugins.
        fs::write(dir.join("README"), "not a plugin").unwrap();
        let registry = Registry::load(std::slice::from_ref(&dir)).unwrap();
        let names: Vec<&str> = registry.plugins().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names[..4], ["xcelium", "verilator", "verible", "slang"]);
        assert_eq!(names.len(), embedded::EMBEDDED.len());
        assert_eq!(
            registry.get("slang").unwrap().origin,
            Origin::File(dir.join("slang.wasm"))
        );

        fs::write(dir.join("slang-again.wasm"), slang).unwrap();
        let err = format!(
            "{:#}",
            Registry::load(std::slice::from_ref(&dir)).err().unwrap()
        );
        assert!(err.contains("are both for the tool `slang`"), "{err}");
        fs::remove_file(dir.join("slang-again.wasm")).unwrap();

        fs::write(dir.join("broken.wasm"), "not wasm").unwrap();
        let err = format!(
            "{:#}",
            Registry::load(std::slice::from_ref(&dir)).err().unwrap()
        );
        assert!(err.starts_with(&format!(
            "loading plugin {}",
            dir.join("broken.wasm").display()
        )));
        fs::remove_dir_all(dir).unwrap();
    }
}
