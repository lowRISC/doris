// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The control socket of `doris run`, with the setting `control.socket`: a
//! run's live status, and its step limit and pool sizes changed while it
//! runs, over HTTP/1.1 and JSON on a Unix socket. Linux and macOS only. It is for a coordinator
//! that shares licences between runs: it reads how much of each pool a
//! run holds and waits for, and sets each run's share.
//!
//! ```text
//! GET /v1/status    the run now: steps by phase, the limits, each pool
//! GET /v1/events    the status, then a line for each change, as NDJSON
//! PUT /v1/limits    {"jobs.max": 8, "pools.NAME": 3}: change limits
//! ```
//!
//! Each connection is answered once and then closed. The scheduler owns
//! the run: a status is what it last published, and a change is applied by
//! the scheduler, between steps, before the answer is sent. Nothing the
//! server does can fail the run.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::settings::{self, Ceilings};
use crate::status::Phase;
use crate::step;
use crate::sys::{LocalListener, LocalStream};

/// The `schema` of a status.
pub const SCHEMA: &str = "dv/control-status/1";

/// How many event lines a client may be behind before it is dropped.
const QUEUE: usize = 1024;

/// The largest request body: a change of limits is a few keys.
const MAX_BODY: u64 = 64 * 1024;

/// The time now, as events and the status give it.
pub fn now() -> String {
    humantime::format_rfc3339_millis(SystemTime::now()).to_string()
}

/// An answer to a client: an HTTP status code and a JSON body.
pub struct Reply {
    pub code: u16,
    pub body: Value,
}

impl Reply {
    fn error(code: u16, message: impl Into<String>) -> Reply {
        Reply {
            code,
            body: json!({ "error": message.into() }),
        }
    }

    fn key_error(code: u16, key: &str, message: impl Into<String>) -> Reply {
        Reply {
            code,
            body: json!({ "error": message.into(), "key": key }),
        }
    }
}

/// A change of limits a client asked for, for the scheduler to apply.
pub struct Request {
    pub body: Value,
    reply: mpsc::Sender<Reply>,
}

impl Request {
    pub fn answer(self, reply: Reply) {
        // The client may have gone; what was applied stays applied.
        let _ = self.reply.send(reply);
    }
}

/// One limit, as a change gives it, clamped to the site's limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    JobsMax(usize),
    /// A pool's size, `None` for unlimited.
    Pool(String, Option<u64>),
}

impl Change {
    fn key(&self) -> String {
        match self {
            Change::JobsMax(_) => "jobs.max".to_owned(),
            Change::Pool(pool, _) => format!("pools.{pool}"),
        }
    }

    fn value(&self) -> Value {
        match self {
            Change::JobsMax(n) => json!(n),
            Change::Pool(_, Some(n)) => json!(n),
            Change::Pool(_, None) => json!("unlimited"),
        }
    }
}

/// The JSON for a set of changes: `{"jobs.max": 8, "pools.lic": 3}`.
pub fn applied(changes: &[Change]) -> Value {
    let map: Map<String, Value> = changes.iter().map(|c| (c.key(), c.value())).collect();
    Value::Object(map)
}

/// One step as the status counts it.
pub struct View<'a> {
    pub name: &'a str,
    pub phase: Phase,
    /// What it holds from each pool if it runs, or holds as it runs.
    pub needs: &'a BTreeMap<String, u64>,
    /// The smallest size of each pool it can run with.
    pub fits: &'a BTreeMap<String, u64>,
    /// Whether it is waiting to run for room: it is not in the cache and
    /// is ready, and it is not waiting for another job's run of it.
    pub parked: bool,
}

impl View<'_> {
    fn done(&self) -> bool {
        matches!(
            self.phase,
            Phase::Passed | Phase::Failed | Phase::Error | Phase::Skipped
        )
    }
}

/// The smallest size each pool can be given without a step that has not
/// ended being unable to run: the largest of the sizes they can run with.
pub fn mins(views: &[View]) -> BTreeMap<String, u64> {
    let mut mins: BTreeMap<String, u64> = BTreeMap::new();
    for v in views.iter().filter(|v| !v.done()) {
        for (pool, &fit) in v.fits {
            let min = mins.entry(pool.clone()).or_insert(0);
            *min = (*min).max(fit);
        }
    }
    mins
}

/// What the scheduler has now, for a status.
pub struct Now<'a> {
    pub started: &'a str,
    pub ended: bool,
    pub generation: u64,
    pub jobs_max: usize,
    /// Every pool to show, with its size, `None` if it is not limited.
    pub pools: BTreeMap<String, Option<u64>>,
    pub in_use: &'a BTreeMap<String, u64>,
}

fn counts(phases: &[usize; 7]) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("total".to_owned(), json!(phases.iter().sum::<usize>()));
    for phase in Phase::ALL {
        map.insert(phase.key().to_owned(), json!(phases[phase as usize]));
    }
    map
}

/// A run's status: the steps by phase, overall and by name in the order
/// the names first come up, the step limit, and each pool.
pub fn status(views: &[View], now: &Now) -> Value {
    let mut all = [0; 7];
    let mut names: Vec<(&str, [usize; 7])> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for v in views {
        all[v.phase as usize] += 1;
        let row = *index.entry(v.name).or_insert_with(|| {
            names.push((v.name, [0; 7]));
            names.len() - 1
        });
        names[row].1[v.phase as usize] += 1;
    }
    let by_name: Vec<Value> = names
        .iter()
        .map(|(name, row)| {
            let mut entry = Map::new();
            entry.insert("name".to_owned(), json!(name));
            entry.extend(counts(row));
            Value::Object(entry)
        })
        .collect();
    let mins = mins(views);
    let mut pools = Map::new();
    for (pool, size) in &now.pools {
        let (mut waiting, mut remaining) = (0u64, 0u64);
        for v in views {
            let need = v.needs.get(pool).copied().unwrap_or(0);
            if v.parked {
                waiting = waiting.saturating_add(need);
            }
            if !v.done() {
                remaining = remaining.saturating_add(need);
            }
        }
        pools.insert(
            pool.clone(),
            json!({
                "size": size,
                "in_use": now.in_use.get(pool).copied().unwrap_or(0),
                "waiting": waiting,
                "remaining": remaining,
                "min": mins.get(pool).copied().unwrap_or(0),
            }),
        );
    }
    json!({
        "schema": SCHEMA,
        "state": if now.ended { "ended" } else { "running" },
        "generation": now.generation,
        "started": now.started,
        "steps": counts(&all),
        "by_name": by_name,
        "limits": { "jobs.max": now.jobs_max },
        "pools": pools,
    })
}

/// The event for a step that moved to `phase`.
pub fn step_event(job: &str, step: &str, phase: Phase) -> Value {
    json!({
        "event": "step",
        "job": job,
        "step": step,
        "phase": phase.key(),
        "at": now(),
    })
}

/// The event for limits a change set: every limit and pool size after it.
pub fn limits_event(
    generation: u64,
    jobs_max: usize,
    pools: &BTreeMap<String, Option<u64>>,
) -> Value {
    let pools: Map<String, Value> = pools
        .iter()
        .map(|(p, size)| (p.clone(), json!({ "size": size })))
        .collect();
    json!({
        "event": "limits",
        "generation": generation,
        "limits": { "jobs.max": jobs_max },
        "pools": pools,
    })
}

/// What a change may do, beyond what its keys name.
pub struct Rules<'a> {
    /// With `resources.pin`, the CPUs doris may run on: the `threads` pool
    /// can be no larger.
    pub pin_cpus: Option<u64>,
    /// The smallest size of each pool, from [`mins`].
    pub mins: &'a BTreeMap<String, u64>,
}

/// A value of a change as `--set` would have it.
fn text(key: &str, value: &Value) -> Result<String, Reply> {
    match value {
        Value::Number(n) if n.is_u64() => Ok(n.to_string()),
        Value::String(s) => Ok(s.clone()),
        _ => Err(Reply::key_error(
            400,
            key,
            format!("{key}: `{value}` is not a whole number or a string"),
        )),
    }
}

/// The changes a body asks for, each clamped to the site's limits, or why
/// none of them can be made. Either every key is applied or none is.
pub fn changes(body: &Value, ceilings: &Ceilings, rules: &Rules) -> Result<Vec<Change>, Reply> {
    let Value::Object(map) = body else {
        return Err(Reply::error(400, "the body is not a JSON object"));
    };
    if map.is_empty() {
        return Err(Reply::error(400, "the body sets nothing"));
    }
    let mut changes = Vec::new();
    for (key, value) in map {
        let text = text(key, value)?;
        if key == "jobs.max" {
            let n = match text.parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => {
                    return Err(Reply::key_error(
                        400,
                        key,
                        format!("jobs.max: `{text}` is not a whole number of at least 1"),
                    ));
                }
            };
            let n = ceilings.jobs_max.map_or(n, |max| n.min(max));
            changes.push(Change::JobsMax(n));
            continue;
        }
        let Some(pool) = key.strip_prefix("pools.") else {
            return Err(Reply::key_error(
                400,
                key,
                format!("there is no limit `{key}`: the limits are jobs.max and pools.NAME"),
            ));
        };
        if pool == step::DISK {
            return Err(Reply::key_error(
                400,
                key,
                "pools.disk can't be changed while a run runs",
            ));
        }
        let size = settings::pool_size(pool, &text)
            .map_err(|e| Reply::key_error(400, key, format!("{e:#}")))?;
        let size = match (size, ceilings.pools.get(pool)) {
            (None, Some(&max)) => Some(max),
            (Some(n), Some(&max)) => Some(n.min(max)),
            (size, None) => size,
        };
        if let (step::THREADS, Some(cpus)) = (pool, rules.pin_cpus) {
            match size {
                None => {
                    return Err(Reply::key_error(
                        400,
                        key,
                        "resources.pin is on, so the `threads` pool can't be unlimited",
                    ));
                }
                Some(n) if n > cpus => {
                    return Err(Reply::key_error(
                        400,
                        key,
                        format!(
                            "resources.pin is on, so the `threads` pool can be no larger than the {cpus} CPUs doris may run on"
                        ),
                    ));
                }
                Some(_) => {}
            }
        }
        let min = rules.mins.get(pool).copied().unwrap_or(0);
        if let Some(n) = size.filter(|&n| n < min) {
            return Err(Reply {
                code: 409,
                body: json!({
                    "error": format!(
                        "{key}: {} is less than {}, which a step that has not ended needs",
                        step::amount(pool, n),
                        step::amount(pool, min)
                    ),
                    "key": key,
                    "size": n,
                    "min": min,
                }),
            });
        }
        changes.push(Change::Pool(pool.to_owned(), size));
    }
    Ok(changes)
}

/// The state the server threads and the scheduler share.
#[derive(Default)]
struct Inner {
    /// What the scheduler last published. `None` before the run starts.
    status: Option<Value>,
    /// When the run ended, once it has.
    ended: Option<String>,
    /// A queue for each client following the events.
    followers: Vec<SyncSender<Arc<str>>>,
    requests: VecDeque<Request>,
    /// Wakes the scheduler, while it runs.
    wake: Option<Box<dyn Fn() + Send>>,
}

/// The control socket, served for as long as this lives. The socket is
/// removed when it is dropped.
pub struct Control {
    path: PathBuf,
    /// The socket's inode, so that one another process made at the same
    /// path is never removed.
    ino: u64,
    inner: Arc<Mutex<Inner>>,
    ceilings: Ceilings,
}

/// Lock the state. A server thread that panicked holding it leaves it as
/// it was, which is still whole.
fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

/// Make way for a socket at `path`: remove a socket nothing listens on.
fn clear(path: &Path) -> Result<()> {
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(());
    };
    if !crate::sys::is_socket(&meta) {
        bail!("`{}` is there and is not a socket", path.display());
    }
    match LocalStream::connect(path) {
        Ok(_) => bail!("another process is serving on `{}`", path.display()),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path).with_context(|| format!("removing `{}`", path.display()))
        }
        Err(e) => Err(e).with_context(|| format!("connecting to `{}`", path.display())),
    }
}

impl Control {
    /// Listen on `path`. A change of limits is clamped to `ceilings`.
    pub fn bind(path: &Path, ceilings: Ceilings) -> Result<Control> {
        let context = || format!("control.socket: listening on `{}`", path.display());
        clear(path).with_context(context)?;
        let listener = LocalListener::bind(path).with_context(context)?;
        let ino = crate::sys::file_id(&path.metadata().with_context(context)?);
        let inner = Arc::new(Mutex::new(Inner::default()));
        let shared = inner.clone();
        std::thread::spawn(move || {
            loop {
                let Ok((stream, _)) = listener.accept() else {
                    continue;
                };
                let shared = shared.clone();
                std::thread::spawn(move || {
                    // A client that goes away mid-answer is not worth
                    // reporting.
                    let _ = handle(stream, &shared);
                });
            }
        });
        Ok(Control {
            path: path.to_owned(),
            ino,
            inner,
            ceilings,
        })
    }

    pub fn ceilings(&self) -> &Ceilings {
        &self.ceilings
    }

    /// The scheduler has started: `wake` makes it look at the requests.
    pub fn attach(&self, wake: Box<dyn Fn() + Send>) {
        lock(&self.inner).wake = Some(wake);
    }

    /// The changes asked for since the last call, oldest first.
    pub fn requests(&self) -> Vec<Request> {
        lock(&self.inner).requests.drain(..).collect()
    }

    /// Publish the status, and send `events` to every client following
    /// them, with the status after them, at once: a client that starts to
    /// follow sees a status, then every event after it, and after each
    /// batch of events the status they led to.
    pub fn publish(&self, status: Value, events: &[Value]) {
        let mut inner = lock(&self.inner);
        if !events.is_empty() {
            let lines = events.iter().cloned().chain([status_event(&status)]);
            send(&mut inner, lines);
        }
        inner.status = Some(status);
    }

    /// The run has ended: publish its last status, end every client's
    /// events, and refuse changes from now on.
    pub fn end(&self, status: Value) {
        let at = now();
        let ended = json!({ "event": "ended", "at": at });
        let mut inner = lock(&self.inner);
        send(&mut inner, [status_event(&status), ended]);
        inner.status = Some(status);
        inner.ended = Some(at);
        inner.followers.clear();
        inner.wake = None;
        for r in inner.requests.drain(..) {
            r.answer(Reply::error(503, "the run has ended"));
        }
    }
}

/// A status as an event line: the status, with `"event": "status"` first.
fn status_event(status: &Value) -> Value {
    let mut event = Map::new();
    event.insert("event".to_owned(), json!("status"));
    if let Value::Object(status) = status {
        event.extend(status.clone());
    }
    Value::Object(event)
}

/// Send each of `lines` to every client following the events.
fn send(inner: &mut Inner, lines: impl IntoIterator<Item = Value>) {
    for line in lines {
        let line: Arc<str> = Arc::from(format!("{line}\n"));
        inner.followers.retain(|f| match f.try_send(line.clone()) {
            Ok(()) => true,
            // Too far behind, or gone: dropped.
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        });
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let ours = self
            .path
            .metadata()
            .is_ok_and(|m| crate::sys::file_id(&m) == self.ino);
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A request's line and what of its head and body matters.
struct Head {
    method: String,
    path: String,
    length: Option<u64>,
    chunked: bool,
}

fn read_head(reader: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(None);
    };
    let path = target.split(['?', '#']).next().unwrap_or("").to_owned();
    let mut head = Head {
        method: method.to_owned(),
        path,
        length: None,
        chunked: false,
    };
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line == "\r\n" || line == "\n" {
            return Ok(Some(head));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Ok(None);
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            match value.parse() {
                Ok(n) => head.length = Some(n),
                Err(_) => return Ok(None),
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            head.chunked = true;
        }
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        _ => "Service Unavailable",
    }
}

fn write_reply(stream: &mut LocalStream, reply: &Reply) -> io::Result<()> {
    let body = format!("{}\n", reply.body);
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        reply.code,
        reason(reply.code),
        body.len(),
    )?;
    stream.flush()
}

/// Answer one request, then close the connection.
fn handle(mut stream: LocalStream, inner: &Mutex<Inner>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?.take(64 * 1024 + MAX_BODY));
    let Some(head) = read_head(&mut reader)? else {
        return write_reply(&mut stream, &Reply::error(400, "not an HTTP request"));
    };
    let reply = match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/v1/status") => match &lock(inner).status {
            Some(status) => Reply {
                code: 200,
                body: status.clone(),
            },
            None => Reply::error(503, "the run has not started"),
        },
        ("GET", "/v1/events") => return follow(stream, inner),
        ("PUT", "/v1/limits") => {
            let body = match (head.chunked, head.length) {
                (true, _) | (false, None) => {
                    Err(Reply::error(411, "the body needs a Content-Length"))
                }
                (false, Some(n)) if n > MAX_BODY => Err(Reply::error(413, "the body is too large")),
                (false, Some(n)) => {
                    let mut bytes = vec![0; n as usize];
                    reader.read_exact(&mut bytes)?;
                    serde_json::from_slice(&bytes)
                        .map_err(|e| Reply::error(400, format!("the body is not JSON: {e}")))
                }
            };
            match body {
                Ok(body) => put(body, inner),
                Err(reply) => reply,
            }
        }
        (_, "/v1/status" | "/v1/events") => Reply::error(405, "only GET is served here"),
        (_, "/v1/limits") => Reply::error(405, "only PUT is served here"),
        (_, path) => Reply::error(404, format!("there is nothing at `{path}`")),
    };
    write_reply(&mut stream, &reply)
}

/// Hand a change to the scheduler, and wait for its answer.
fn put(body: Value, inner: &Mutex<Inner>) -> Reply {
    let (tx, rx) = mpsc::channel();
    {
        let mut inner = lock(inner);
        if inner.ended.is_some() {
            return Reply::error(503, "the run has ended");
        }
        if inner.wake.is_none() {
            return Reply::error(503, "the run has not started");
        }
        inner.requests.push_back(Request { body, reply: tx });
        if let Some(wake) = &inner.wake {
            wake();
        }
    }
    rx.recv()
        .unwrap_or_else(|_| Reply::error(503, "the run has ended"))
}

/// Send the status, then each event as it comes, until the run ends or the
/// client falls behind.
fn follow(mut stream: LocalStream, inner: &Mutex<Inner>) -> io::Result<()> {
    let (first, rx, ended) = {
        let mut inner = lock(inner);
        let Some(status) = &inner.status else {
            drop(inner);
            return write_reply(&mut stream, &Reply::error(503, "the run has not started"));
        };
        let first = status_event(status);
        let ended = inner.ended.clone();
        let rx = match ended {
            Some(_) => None,
            None => {
                let (tx, rx) = mpsc::sync_channel(QUEUE);
                inner.followers.push(tx);
                Some(rx)
            }
        };
        (first, rx, ended)
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{first}\n"
    )?;
    if let Some(at) = ended {
        writeln!(stream, "{}", json!({ "event": "ended", "at": at }))?;
    }
    stream.flush()?;
    // No write times out while the run is quiet; one that does, to a
    // client that stopped reading, ends the stream.
    for line in rx.into_iter().flatten() {
        stream.write_all(line.as_bytes())?;
        stream.flush()?;
    }
    Ok(())
}

/// A client of the control socket: one request, and its answer's status
/// code and body.
pub fn request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, String)> {
    let mut stream = LocalStream::connect(socket)
        .with_context(|| format!("connecting to `{}`", socket.display()))?;
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let code = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .with_context(|| format!("`{}` did not answer in HTTP", socket.display()))?;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
    }
    let mut rest = String::new();
    reader.read_to_string(&mut rest)?;
    Ok((code, rest))
}

/// Follow the events, writing each line to `out` as it comes.
pub fn follow_events(socket: &Path, out: &mut impl Write) -> Result<u16> {
    let mut stream = LocalStream::connect(socket)
        .with_context(|| format!("connecting to `{}`", socket.display()))?;
    write!(
        stream,
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .with_context(|| format!("`{}` did not answer in HTTP", socket.display()))?;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
    }
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(code);
        }
        out.write_all(line.as_bytes())?;
        out.flush()?;
    }
}
