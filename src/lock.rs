// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! `flock` locks: the cache's, and each job's working directory's.
//!
//! A run holds the lock of each job it runs, from before its first step
//! until it ends. Two runs in one checkout can then run at once: runs of
//! different jobs go ahead together, and a run that wants a job another run
//! holds waits for it. A run takes its jobs' locks in the order of their
//! directories, so two runs never each wait for the other.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The lock file in a job's working directory.
pub const JOB_LOCK: &str = ".doris-lock";

/// `flock(file, op)`: `Ok(false)` if `op` is non-blocking and the lock is
/// held.
pub fn flock(file: &File, op: libc::c_int) -> Result<bool> {
    loop {
        // SAFETY: `flock` on a descriptor that is open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(e).context("taking a lock"),
        }
    }
}

/// Open (making it if need be) the lock file `name` in `dir`.
pub fn open(dir: &Path, name: &str) -> Result<File> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(name);
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// The locks of the jobs a run holds. They are let go when it is dropped,
/// or when the process ends however it ends.
pub struct JobLocks(#[allow(dead_code)] Vec<File>);

impl JobLocks {
    /// Take the lock of each job directory in `dirs`. `waiting` is called
    /// with a directory whose lock another run holds, before waiting for it.
    pub fn take<'a>(
        dirs: impl IntoIterator<Item = &'a Path>,
        mut waiting: impl FnMut(&Path),
    ) -> Result<JobLocks> {
        let mut dirs: Vec<&Path> = dirs.into_iter().collect();
        dirs.sort();
        dirs.dedup();
        let mut held = Vec::with_capacity(dirs.len());
        for dir in dirs {
            let file = open(dir, JOB_LOCK)?;
            if !flock(&file, libc::LOCK_EX | libc::LOCK_NB)? {
                waiting(dir);
                flock(&file, libc::LOCK_EX)?;
            }
            held.push(file);
        }
        Ok(JobLocks(held))
    }
}

/// Record which job owns a directory while its exclusive lock is held. This
/// also catches collisions between jobs selected in separate invocations.
pub fn claim_job(dir: &Path, id: &str) -> Result<()> {
    let marker = dir.join(".doris-job");
    match fs::read_to_string(&marker) {
        Ok(owner) if owner == id => return Ok(()),
        Ok(owner) => anyhow::bail!("{} belongs to job `{owner}`, not `{id}`", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", marker.display())),
    }

    // Directories created before the marker was introduced carry the ID in the result.
    let result = dir.join("result.json");
    match fs::read(&result) {
        Ok(bytes) => {
            #[derive(serde::Deserialize)]
            struct Owner {
                job: String,
            }
            let owner: Owner = serde_json::from_slice(&bytes)
                .with_context(|| format!("reading job ID from {}", result.display()))?;
            anyhow::ensure!(
                owner.job == id,
                "{} holds the result of job `{}`, not `{id}`",
                dir.display(),
                owner.job
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", result.display())),
    }
    crate::tree::write_atomic(&marker, id)
}

/// Whether a run holds the lock of a job whose directory is `dir` or holds
/// it, looking no higher than `root`. A directory with no lock file in it
/// or above it is not in use.
pub fn in_use(dir: &Path, root: &Path) -> bool {
    let job_dirs: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|d| d.starts_with(root))
        .filter(|d| d.join(JOB_LOCK).is_file())
        .map(Path::to_owned)
        .collect();
    job_dirs.iter().any(|d| {
        File::open(d.join(JOB_LOCK))
            .ok()
            .and_then(|f| flock(&f, libc::LOCK_SH | libc::LOCK_NB).ok())
            .is_some_and(|got| !got)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colliding_jobs_cannot_claim_each_others_results() {
        let dir = std::env::temp_dir().join(format!("doris-claim-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let flat = "lint/a.b@verilator";
        let scoped = "lint/a/b@verilator";
        fs::write(
            dir.join("result.json"),
            serde_json::json!({"job": flat}).to_string(),
        )
        .unwrap();
        assert!(claim_job(&dir, scoped).is_err());
        claim_job(&dir, flat).unwrap();
        fs::remove_file(dir.join("result.json")).unwrap();
        assert!(claim_job(&dir, scoped).is_err());
        claim_job(&dir, flat).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_held_job_is_in_use_until_it_is_let_go() {
        let root = std::env::temp_dir().join(format!("doris-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let job = root.join("lint").join("aes");
        let step = job.join("lint");
        fs::create_dir_all(&step).unwrap();
        assert!(!in_use(&step, &root));

        let locks = JobLocks::take([job.as_path()], |_| panic!("nothing else holds it")).unwrap();
        assert!(in_use(&step, &root));
        assert!(in_use(&job, &root));
        assert!(!in_use(&root.join("lint").join("other"), &root));

        // A second holder of the same job would wait: the lock is a new
        // open file description, so `flock` treats it as another holder.
        let file = open(&job, JOB_LOCK).unwrap();
        assert!(!flock(&file, libc::LOCK_EX | libc::LOCK_NB).unwrap());

        drop(locks);
        assert!(!in_use(&step, &root));
        assert!(flock(&file, libc::LOCK_EX | libc::LOCK_NB).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }
}
