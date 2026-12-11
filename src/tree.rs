// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Hashing and copying files and directory trees.
//!
//! Two views of a directory are used. A step's outputs are taken whole:
//! every file, directory and symlink. A source tree in the repo is taken as
//! git sees it, tracked files plus untracked files that aren't ignored, so
//! build products left lying in it are neither hashed nor copied.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

/// Feeds length-prefixed fields to a hash, so that `("ab", "c")` and
/// `("a", "bc")` differ.
pub struct Hasher(Sha256);

impl Hasher {
    pub fn new(domain: &str) -> Hasher {
        let mut h = Hasher(Sha256::new());
        h.field(domain);
        h
    }

    pub fn field(&mut self, value: impl AsRef<[u8]>) {
        let value = value.as_ref();
        self.0.update((value.len() as u64).to_le_bytes());
        self.0.update(value);
    }

    pub fn finish(self) -> String {
        self.0
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut h = Sha256::new();
    io::copy(&mut file, &mut h).with_context(|| format!("reading {}", path.display()))?;
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The entries of a directory, sorted by name.
fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        out.push(e?.path());
    }
    out.sort();
    Ok(out)
}

/// Add `path` to a hash under the name `rel`: its kind, and its content or
/// link target. Directories are walked in name order. Timestamps and owners
/// are left out; of the mode, only whether a file is executable counts.
fn feed(h: &mut Hasher, path: &Path, rel: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    let name = crate::sys::path_bytes(rel);
    if meta.file_type().is_symlink() {
        h.field("link");
        h.field(&name);
        h.field(crate::sys::path_bytes(&fs::read_link(path)?));
    } else if meta.is_dir() {
        h.field("dir");
        h.field(&name);
        for e in entries(path)? {
            let child = rel.join(e.file_name().expect("a directory entry has a name"));
            feed(h, &e, &child)?;
        }
    } else {
        let exec = crate::sys::has_exec_bit(&meta);
        h.field(if exec { "exec" } else { "file" });
        h.field(&name);
        h.field(hash_file(path)?);
    }
    Ok(())
}

/// The content hash of a file or of everything in a directory.
pub fn hash_path(path: &Path) -> Result<String> {
    let mut h = Hasher::new("doris-tree/1");
    feed(&mut h, path, Path::new(""))?;
    Ok(h.finish())
}

/// The files of a source directory as git sees them, relative to it and
/// sorted: tracked files, plus untracked files that aren't ignored. `None` if
/// git can't say, because the directory isn't in a repo, or lists nothing,
/// because the whole directory is ignored. Then every file counts.
fn git_files(dir: &Path) -> Option<Vec<PathBuf>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let mut files: Vec<PathBuf> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(crate::sys::path_from_bytes)
        // A tracked file that has been deleted is still listed.
        .filter(|p| fs::symlink_metadata(dir.join(p)).is_ok())
        .collect();
    files.sort();
    files.dedup();
    (!files.is_empty()).then_some(files)
}

/// The content hash of a source file or directory in the repo. See the
/// module documentation for what counts in a directory.
pub fn hash_source(path: &Path) -> Result<String> {
    if !path.exists() {
        bail!("{} does not exist", path.display());
    }
    let listed = if path.is_dir() { git_files(path) } else { None };
    let Some(files) = listed else {
        return hash_path(path);
    };
    let mut h = Hasher::new("doris-source/1");
    for f in files {
        feed(&mut h, &path.join(&f), &f)?;
    }
    Ok(h.finish())
}

/// Copy a file, symlink or whole directory to `to`, which must not exist.
/// File modes are kept and symlinks stay symlinks.
pub fn copy_path(from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from).with_context(|| format!("reading {}", from.display()))?;
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    if meta.file_type().is_symlink() {
        crate::sys::copy_symlink(from, to).with_context(|| format!("linking {}", to.display()))?;
    } else if meta.is_dir() {
        fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
        for e in entries(from)? {
            copy_path(
                &e,
                &to.join(e.file_name().expect("a directory entry has a name")),
            )?;
        }
    } else {
        fs::copy(from, to)
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}

/// Copy a source directory in the repo to `to`, leaving out what git ignores.
pub fn copy_source(from: &Path, to: &Path) -> Result<()> {
    if !from.is_dir() {
        bail!("{} is not a directory", from.display());
    }
    let Some(files) = git_files(from) else {
        return copy_path(from, to);
    };
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for f in files {
        copy_path(&from.join(&f), &to.join(&f))?;
    }
    Ok(())
}

/// Write a file beside `path` and rename it there, so a reader, such as
/// another run making the reports, never sees half of it.
pub fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// Remove a file, symlink or directory, if it is there.
pub fn remove(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .with_context(|| format!("removing {}", path.display()))
}

/// The bytes held by a file or by everything in a directory: the sum of the
/// file sizes, not the disk blocks used. Whatever can't be read counts as
/// nothing.
pub fn size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| size(&e.path()))
        .sum()
}

/// `path` as seen from the directory `base`, both absolute and free of `.`
/// and `..`. Nothing on disk is looked at. A relative result has its parts
/// joined with `/` on every OS, as it is passed to tools and written into
/// files.
pub fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let p: Vec<_> = path.components().collect();
    let b: Vec<_> = base.components().collect();
    let common = p.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out = PathBuf::new();
    for _ in common..b.len() {
        out.push("..");
    }
    for c in &p[common..] {
        out.push(c);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    // On Windows `push` joins with `\`.
    if cfg!(windows) && out.is_relative() {
        out = PathBuf::from(crate::sys::slashed(&out));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("doris-tree-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn hashes_content_not_location() {
        let d = tmp("hash");
        fs::create_dir_all(d.join("a/sub")).unwrap();
        fs::write(d.join("a/sub/f"), "one").unwrap();
        fs::create_dir_all(d.join("a/empty")).unwrap();
        // Windows makes a symlink only with Developer Mode on.
        let linked = match crate::sys::symlink(&Path::new("sub").join("f"), &d.join("a/link")) {
            Ok(()) => true,
            Err(e) => {
                if !cfg!(windows) {
                    panic!("{e}");
                }
                false
            }
        };
        copy_path(&d.join("a"), &d.join("b")).unwrap();
        assert!(d.join("b/empty").is_dir());
        if linked {
            assert!(fs::symlink_metadata(d.join("b/link")).unwrap().is_symlink());
        }
        let a = hash_path(&d.join("a")).unwrap();
        assert_eq!(a, hash_path(&d.join("b")).unwrap());
        fs::write(d.join("b/sub/f"), "two").unwrap();
        assert_ne!(a, hash_path(&d.join("b")).unwrap());
        // A file and a directory holding it are different things.
        assert_ne!(
            hash_path(&d.join("a/sub")).unwrap(),
            hash_path(&d.join("a/sub/f")).unwrap()
        );
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_link_copied_before_its_target_keeps_its_kind() {
        let d = tmp("link-order");
        fs::create_dir_all(d.join("a/zdir")).unwrap();
        fs::write(d.join("a/zdir/f"), "one").unwrap();
        // `alink` sorts before `zdir`, so it is copied while `b/zdir` is
        // not there yet. Windows makes a symlink only with Developer Mode on.
        if let Err(e) = crate::sys::symlink(Path::new("zdir"), &d.join("a/alink")) {
            if !cfg!(windows) {
                panic!("{e}");
            }
            fs::remove_dir_all(d).unwrap();
            return;
        }
        copy_path(&d.join("a"), &d.join("b")).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            let kind = fs::symlink_metadata(d.join("b/alink")).unwrap().file_type();
            assert!(kind.is_symlink_dir());
        }
        assert_eq!(fs::read_to_string(d.join("b/alink/f")).unwrap(), "one");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn source_trees_leave_out_ignored_files() {
        let d = tmp("source");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&d)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        fs::write(d.join(".gitignore"), "build\n").unwrap();
        fs::create_dir_all(d.join("src/build")).unwrap();
        fs::write(d.join("src/a.c"), "int a;").unwrap();
        let before = hash_source(&d.join("src")).unwrap();
        fs::write(d.join("src/build/a.o"), "obj").unwrap();
        assert_eq!(before, hash_source(&d.join("src")).unwrap());
        // Untracked files count unless they are ignored.
        fs::write(d.join("src/b.c"), "int b;").unwrap();
        assert_ne!(before, hash_source(&d.join("src")).unwrap());
        copy_source(&d.join("src"), &d.join("copy")).unwrap();
        assert!(d.join("copy/a.c").is_file());
        assert!(d.join("copy/b.c").is_file());
        assert!(!d.join("copy/build").exists());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn relative_paths() {
        let rel = |p: &str, b: &str| relative_to(Path::new(p), Path::new(b));
        assert_eq!(rel("/w/a/x.sv", "/w/b"), Path::new("../a/x.sv"));
        assert_eq!(rel("/w/b/x.sv", "/w/b"), Path::new("x.sv"));
        assert_eq!(rel("/w/b", "/w/b"), Path::new("."));
        assert_eq!(rel("/x", "/w/b"), Path::new("../../x"));
    }
}
