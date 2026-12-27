// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Builds the plugins in `plugins/` and embeds them in doris.
//!
//! Each plugin crate is compiled for `wasm32-unknown-unknown`, as a
//! `cdylib`, and made a WebAssembly component from the WIT that
//! `wit-bindgen` put in it. There is no WASI: a plugin can do only what the
//! `host` interface lets it. doris loads the components through the same
//! path as a plugin a site installs.
//!
//! The crate published to crates.io has no `sdk/` or `plugins/`: cargo
//! leaves nested packages out of a package. It carries the components
//! instead, in `prebuilt/`, which `scripts/prebuild-plugins.sh` fills before
//! `cargo publish`. Setting `DORIS_EXPORT_PLUGINS` to a directory has this
//! script copy the components it builds there.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The plugins built into doris: each tool's name and its crate, in the
/// order the tools are listed.
const PLUGINS: &[(&str, &str)] = &[
    ("xcelium", "plugin-xcelium"),
    ("verilator", "plugin-verilator"),
    ("verible", "plugin-verible"),
    ("slang", "plugin-slang"),
    ("ascentlint", "plugin-ascentlint"),
    ("meridiancdc", "plugin-meridiancdc"),
    ("meridianrdc", "plugin-meridianrdc"),
    ("imc", "plugin-imc"),
    ("doris", "plugin-doris-cov"),
    ("sail", "plugin-sail"),
    ("fusesoc", "plugin-fusesoc"),
    ("sby", "plugin-sby"),
    ("jaspergold", "plugin-jaspergold"),
];

const TARGET: &str = "wasm32-unknown-unknown";
const PROFILE: &str = "plugin";

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo"));
    let prebuilt = root.join("prebuilt");
    // A checkout has the plugins' sources; the published crate has only
    // their components.
    let from_source = root.join("sdk").join("Cargo.toml").exists();
    if from_source {
        for dir in ["wit", "sdk", "plugins", "Cargo.lock"] {
            println!("cargo:rerun-if-changed={dir}");
        }
    } else {
        println!("cargo:rerun-if-changed=prebuilt");
    }
    println!("cargo:rerun-if-env-changed=DORIS_EXPORT_PLUGINS");
    let export = env::var_os("DORIS_EXPORT_PLUGINS").map(PathBuf::from);
    if let Some(dir) = &export {
        // Run again if the copies are removed, though nothing else changed.
        println!("cargo:rerun-if-changed={}", dir.display());
        fs::create_dir_all(dir).unwrap_or_else(|e| panic!("making {}: {e}", dir.display()));
    }
    // A target directory of its own: cargo holds the lock on the one this
    // script is building in.
    let target_dir = out.join("plugins");
    let mut embedded = String::from(
        "/// The plugins built into doris: each tool's name and its component, in\n\
         /// the order the tools are listed.\n\
         pub const EMBEDDED: &[(&str, &[u8])] = &[\n",
    );
    for (name, krate) in PLUGINS {
        let file = format!("{name}.wasm");
        let component = if from_source {
            let module = build(&root, &target_dir, krate);
            wit_component::ComponentEncoder::default()
                .module(&module)
                .and_then(|e| e.validate(true).encode())
                .unwrap_or_else(|e| panic!("making a component of the {name} plugin: {e:#}"))
        } else {
            let path = prebuilt.join(&file);
            fs::read(&path).unwrap_or_else(|e| {
                panic!(
                    "reading the prebuilt {name} plugin, {}: {e}. A package of doris needs \
                     `scripts/prebuild-plugins.sh` run before it is made",
                    path.display()
                )
            })
        };
        if let Some(dir) = &export {
            let path = dir.join(&file);
            fs::write(&path, &component)
                .unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
        }
        let path = out.join(&file);
        fs::write(&path, component).expect("writing a plugin to OUT_DIR");
        embedded.push_str(&format!(
            "    ({name:?}, include_bytes!({:?})),\n",
            path.display().to_string()
        ));
    }
    embedded.push_str("];\n");
    fs::write(out.join("embedded.rs"), embedded).expect("writing embedded.rs");
}

/// Compile the plugin crate `krate` for wasm32, and read the module.
fn build(root: &Path, target_dir: &Path, krate: &str) -> Vec<u8> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root)
        .args(["rustc", "--locked", "--package", krate])
        .args([
            "--crate-type",
            "cdylib",
            "--profile",
            PROFILE,
            "--target",
            TARGET,
        ])
        .arg("--target-dir")
        .arg(target_dir)
        // What cargo or the shell set for the host build is not for wasm32,
        // such as clippy as the compiler or flags for the host's CPU.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET");
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("running cargo to build the {krate} plugin: {e}"));
    if !status.success() {
        panic!(
            "building the {krate} plugin for {TARGET} failed. It needs the {TARGET} standard \
             library and lld, which the dev shell has; with rustup, `rustup target add {TARGET}`"
        );
    }
    let file = target_dir
        .join(TARGET)
        .join(PROFILE)
        .join(format!("{}.wasm", krate.replace('-', "_")));
    fs::read(&file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display()))
}
